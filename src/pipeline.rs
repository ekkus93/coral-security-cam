//! Camera -> detection, live JPEGs and clips. Runs on its own threads:
//! capture, detection, live view, visits, recorder, two encoders and the clip
//! writer. Only visits and the clip writer use the disk, which can take long.
//! Whatever is waiting for them has a limit, and beyond that it is dropped.

use crate::{
    Result,
    camera::Camera,
    convert::{Chroma, JpegEncoder, draw_boxes, yuyv_to_planar_420, yuyv_to_rgb_average},
    detect::{Detection, Detector},
    files::{Folder, in_place, sync_dir, write_atomic},
    gate::{Gate, Period, Stamp, allowed},
    mail::{CLIP_SECONDS, Mail},
    mp4::{Mp4Writer, Sample, TIMESCALE, sample_from_annex_b},
    settings::{Edit, Rejected, Settings},
    setup::Setup,
    sight::{self, Sight},
    sysinfo::temperature,
    usage::Refused,
    visits::{Change, Count, Crowd, Presence, Store, Visit},
};
use openh264::{
    OpenH264API,
    encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode},
    formats::YUVSlices,
};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock, mpsc::{self, SyncSender, TrySendError}};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
/// The camera runs at 30 fps; these take every n-th frame.
const RECORD_EVERY: u64 = 2;
const LIVE_EVERY: u64 = 3;
const DETECT_EVERY: u64 = 6;
/// Frames per independently decodable chunk (2 s).
const CHUNK: usize = 30;
/// Frames kept from before someone arrives (3 s).
const BEFORE: usize = 45;
/// Pictures of 1.8 MB each that may wait for the recorder (1 s) or for the visits (1 s).
const MAX_FRAMES: usize = 15;
const MAX_SEEN: usize = 5;
/// Chunks waiting for an encoder before new ones are dropped, 55 MB each.
const MAX_WAITING: usize = 6;
/// Chunks waiting for the disk, including those: a minute of video, or this many bytes.
const MAX_UNWRITTEN: usize = 30;
const MAX_BYTES: usize = 32 << 20;
/// When it shows that visits are waiting for the disk.
const STALLED: Duration = Duration::from_secs(3);
/// Recording pauses when nobody has been seen for this long.
const PAUSE_AFTER_MS: i64 = 5000;
const BITRATE: u32 = 2_000_000;
/// Two seconds of video that is hard to encode.
const NEXT_CHUNK: u64 = BITRATE as u64 / 2;
/// How often to find out whether storage works again after a failure.
const RETRY: Duration = Duration::from_secs(30);
/// How long the camera must have seen nothing before that is reported by email.
const WARN_AFTER: Duration = Duration::from_secs(5 * 60);
/// A snapshot must be this much better to replace the last one, to spare the flash storage.
const BETTER: f32 = 0.03;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Person { pub score: f32, pub bbox: [f32; 4], pub ignored: bool }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pause {
    /// The guided setup is going on.
    Setup,
    /// Switched off.
    Off,
    /// Outside the recording hours.
    Schedule,
    /// The visit goes on, but nobody has been seen for a few seconds.
    Nobody,
    /// The clip has its full length.
    ClipLimit,
    DailyLimit,
    /// Too little free space, or it can't be found out or written to, or not fast enough.
    Storage,
    /// More video than the encoders can handle.
    Overload,
}

/// What the recorder and the clip writer are doing.
#[derive(Default)]
pub struct Capture {
    /// The visit whose clip can't go on, and why.
    stopped: Option<(i64, Pause)>,
    /// The visit being recorded, and why it isn't right now.
    now: Option<(i64, Option<Pause>)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub occupied: bool,
    /// When `occupied` last changed (ms since 1970); 0 until the first change.
    pub since: i64,
    pub people: Vec<Person>,
    /// Since when the picture shows nothing, as if covered or without light (ms since 1970).
    pub covered: Option<i64>,
    /// The running visit. It can go on without video.
    pub visit: Option<i64>,
    /// Video is being saved right now.
    pub recording: bool,
    /// Why no video is saved, or would be if someone came.
    pub pause: Option<Pause>,
    /// Changes whenever the list of visits does.
    pub visits: u64,
    /// Outside the schedule: when recording starts again.
    pub starts: Option<i64>,
    pub temperature: f64,
    /// `None` if it can't be found out.
    pub free_mb: Option<u64>,
}

/// Shared by the pipeline and the web server.
pub struct App {
    pub settings: RwLock<Settings>,
    pub gate: Gate,
    pub store: Store,
    pub mail: Mail,
    pub setup: Mutex<Setup>,
    pub data: PathBuf,
    pub status: watch::Sender<Status>,
    /// Newest live JPEG; only produced while someone is watching.
    pub live: watch::Sender<Arc<Vec<u8>>>,
    pub capture: Mutex<Capture>,
    /// Set to end the pipeline: closes the camera and finishes the clip.
    pub stop: AtomicBool,
    /// The settings are in effect, but may not survive a power cut. Recording waits.
    pub unsynced: AtomicBool,
    /// The same for the accounts. They can't be changed on the website then.
    pub unsynced_users: AtomicBool,
    /// Failures to queue clips in a row, and when to try again.
    pub(crate) requeue: Mutex<(u32, Option<Instant>)>,
}

#[derive(Debug)]
pub enum NotSaved { Rejected(Rejected), Failed(crate::Error) }

impl App {
    /// Reads what is stored. Call `recover` for what the last stop interrupted.
    pub fn open(data: PathBuf) -> Result<Self> {
        let settings = Settings::load(&data.join("settings.json"))?;
        let store = Store::open(&data.join("visits"))?;
        let app = Self {
            gate: Gate::new(&settings),
            mail: Mail::open(&data, store.shared.clone())?,
            store,
            settings: settings.into(),
            setup: Default::default(),
            status: watch::channel(Status::default()).0,
            live: watch::channel(Arc::default()).0,
            capture: Default::default(),
            stop: Default::default(),
            unsynced: Default::default(),
            unsynced_users: Default::default(),
            requeue: Default::default(),
            data,
        };
        app.queue_clips(now_ms(), true);
        Ok(app)
    }

    /// Repairs clips, which can take a while, and sends those that had to wait.
    /// Call it now and then.
    pub fn recover(&self) {
        let daily = daily_bytes(&self.settings.read().unwrap());
        if let Err(e) = self.settle_settings(&self.settings.read().unwrap()) { eprintln!("the settings still can't be saved for good: {e}") }
        if let Err(e) = self.settle_users() { eprintln!("the accounts still can't be saved for good: {e}") }
        let ready = !self.store.recover(daily).is_empty();
        self.queue_clips(now_ms(), ready);
    }

    /// Queues what wasn't queued before, whatever the reason was. After a
    /// failure it waits longer each time, unless there is something new.
    fn queue_clips(&self, now: i64, new: bool) {
        let mut again = self.requeue.lock().unwrap();
        if !new && again.1.is_some_and(|t| Instant::now() < t) { return }
        *again = if self.mail.resume(&self.store.list(), now) { (0, None) } else {
            (again.0 + 1, Some(Instant::now() + Duration::from_secs(60 << again.0.min(4))))
        };
    }

    /// Changes the settings. After an `Unsynced` error they are in effect all
    /// the same, but nothing is recorded until that is certain to last.
    pub fn save_settings(&self, edit: &Edit) -> std::result::Result<Settings, NotSaved> {
        // held so that nothing changes between merging and saving, and file and memory agree
        let mut current = self.settings.write().unwrap();
        self.settle_settings(&current).map_err(NotSaved::Failed)?;
        let new = current.edited(edit).map_err(NotSaved::Rejected)?;
        let r = self.write_settings(&new);
        if !in_place(&r) { return Err(NotSaved::Failed(r.unwrap_err())) }
        *current = new.clone();
        self.unsynced.store(r.is_err(), Relaxed);
        self.gate.hold(r.is_err(), now_ms());
        self.gate.set_settings(&new, now_ms());
        r.map(|_| new).map_err(NotSaved::Failed)
    }

    /// Makes sure that the accounts' file will last as it is.
    pub fn settle_users(&self) -> Result<()> {
        if self.unsynced_users.load(Relaxed) {
            crate::web::update_users(&self.data, |_| Ok(true))?;
            self.unsynced_users.store(false, Relaxed);
        }
        Ok(())
    }

    fn write_settings(&self, s: &Settings) -> Result<()> { write_atomic(&self.data.join("settings.json"), &serde_json::to_vec_pretty(s)?) }

    /// Makes sure that the file has what is in effect.
    fn settle_settings(&self, s: &Settings) -> Result<()> {
        if !self.unsynced.load(Relaxed) { return Ok(()) }
        self.write_settings(s)?;
        self.unsynced.store(false, Relaxed);
        self.gate.hold(false, now_ms());
        Ok(())
    }

    fn clip_ready(&self, id: i64) {
        if let Err(e) = self.mail.clip_ready(id) { eprintln!("can't queue the clip of visit {id}: {e}") }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

struct Frame { data: Vec<u8>, at: Instant, period: Period }

enum Record {
    Frame(Arc<Frame>),
    /// The visit, the period it started in, and how many seconds its clip may
    /// have; `None` if the daily limit leaves no room for one.
    Start(i64, Period, Option<u32>),
    Stop,
}

/// The recorder can't look this up, as that may have to wait for the disk.
fn start_clip(app: &App, id: i64, period: Period) -> Record {
    let (max_clip, daily_mb) = { let s = app.settings.read().unwrap(); (s.max_clip, s.daily_mb) };
    Record::Start(id, period, worth_a_clip(daily_mb, app.store.usage.recent(now_ms())).then_some(max_clip))
}

/// Video between the recorder and the disk.
#[derive(Default)]
struct Backlog {
    /// Chunks that aren't encoded yet.
    raw: AtomicUsize,
    /// Chunks that aren't written yet, including those.
    unwritten: AtomicUsize,
    /// Size of what is encoded but not written.
    bytes: AtomicUsize,
}

impl Backlog {
    /// Why nothing more fits.
    fn full(&self) -> Option<Pause> {
        if self.unwritten.load(Relaxed) >= MAX_UNWRITTEN || self.bytes.load(Relaxed) >= MAX_BYTES { Some(Pause::Storage) }
        else if self.raw.load(Relaxed) >= MAX_WAITING { Some(Pause::Overload) }
        else { None }
    }
}

fn size(e: &Encoded) -> usize { e.as_ref().map_or(0, |e| e.0.iter().map(|s| s.data.len()).sum()) }

/// Encoded chunk, or an error.
type Encoded = Result<(Vec<Sample>, (Vec<u8>, Vec<u8>))>;
struct ChunkJob { frames: Vec<Arc<Frame>>, durations: Vec<u32>, reply: mpsc::Sender<Encoded> }
enum Write { Open(i64), Chunk(mpsc::Receiver<Encoded>), Close }

/// Runs until something fails (`Err`) or `app.stop` is set (`Ok`).
pub fn run(app: Arc<App>, tflite: String, model: String, device: String) -> Result<()> {
    let (failed_tx, failed) = mpsc::channel::<String>();
    let last_seen = Arc::new(AtomicI64::new(0));
    let backlog = Arc::new(Backlog::default());
    let mut threads = vec![];
    let stopping = app.clone();
    let mut start = |name: &'static str, work: Box<dyn FnOnce() -> Result<()> + Send>| {
        let (failed, app) = (failed_tx.clone(), stopping.clone());
        threads.push(thread::Builder::new().name(name.into()).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            let _ = failed.send(match r {
                Ok(Ok(())) => {
                    // stops because another part failed; let that one report first
                    if !app.stop.load(Relaxed) { thread::sleep(Duration::from_secs(1)) }
                    format!("{name} stopped")
                }
                Ok(Err(e)) => format!("{name}: {e}"),
                Err(_) => format!("{name} panicked"),
            });
        })?);
        Ok::<_, crate::Error>(())
    };

    let (detect_tx, detect_rx) = mpsc::sync_channel::<Arc<Frame>>(1);
    let (live_tx, live_rx) = mpsc::sync_channel::<Arc<Frame>>(1);
    let (seen_tx, seen_rx) = mpsc::sync_channel::<(Arc<Frame>, Seen)>(MAX_SEEN);
    let (record_tx, record_rx) = mpsc::sync_channel::<Record>(MAX_FRAMES);
    // `Backlog` limits these
    let (chunk_tx, chunk_rx) = mpsc::channel::<ChunkJob>();
    let (write_tx, write_rx) = mpsc::channel::<Write>();
    let chunk_rx = Arc::new(Mutex::new(chunk_rx));

    for name in ["encoder 1", "encoder 2"] {
        let (rx, backlog) = (chunk_rx.clone(), backlog.clone());
        start(name, Box::new(move || encode(&rx, &backlog)))?;
    }
    { let (app, backlog) = (app.clone(), backlog.clone()); start("clip writer", Box::new(move || write_clips(&app, &write_rx, &backlog)))?; }
    { let (app, seen) = (app.clone(), last_seen.clone());
      start("recorder", Box::new(move || record(&app, &record_rx, &chunk_tx, &write_tx, &seen, &backlog)))?; }
    { let app = app.clone(); start("live view", Box::new(move || live(&app, &live_rx)))?; }
    { let (app, tx) = (app.clone(), record_tx.clone());
      start("visits", Box::new(move || follow(&app, &seen_rx, &tx)))?; }
    { let app = app.clone(); start("detection", Box::new(move || detect(&app, &detect_rx, &seen_tx, &last_seen, &tflite, &model)))?; }
    start("camera", Box::new(move || {
        let mut cam = Camera::open(&device, WIDTH as u32, HEIGHT as u32, 30)?;
        let mut stamp = Stamp::new(cam.buffers());
        let mut lost = 0u64;
        for n in 0u64.. {
            if app.stop.load(Relaxed) { break }
            let to_record = n % RECORD_EVERY == 0;
            let to_live = n % LIVE_EVERY == 0 && app.live.receiver_count() > 0;
            let to_detect = n % DETECT_EVERY == 0;
            let mut frame = None;
            let damaged = cam.next(|f| {
                let period = stamp.next(app.gate.check(now_ms()));
                if let Some(f) = f && (to_record || to_live || to_detect) {
                    frame = Some(Arc::new(Frame { data: f.to_vec(), at: Instant::now(), period }));
                }
            })?;
            let Some(frame) = frame.filter(|_| !damaged) else { continue };
            // a busy detector or live encoder just misses a frame
            if to_detect { let _ = detect_tx.try_send(frame.clone()); }
            if to_live { let _ = live_tx.try_send(frame.clone()); }
            if to_record {
                match record_tx.try_send(Record::Frame(frame)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => { lost += 1; if lost % 100 == 1 { eprintln!("the recorder is behind: {lost} pictures dropped so far") } }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
        }
        Ok(())
    }))?;
    let reason = failed.recv()?;
    let asked = stopping.stop.swap(true, Relaxed);
    // Leaving while the camera streams may upset its driver, so let every
    // thread end; a stuck camera gives up after 3 s, long chunks take longer.
    let limit = Instant::now() + Duration::from_secs(15);
    while threads.iter().any(|t| !t.is_finished()) && Instant::now() < limit {
        thread::sleep(Duration::from_millis(20));
    }
    if asked { Ok(()) } else { Err(reason.into()) }
}

fn live(app: &App, frames: &mpsc::Receiver<Arc<Frame>>) -> Result<()> {
    let mut enc = JpegEncoder::new(75, Chroma::Half)?;
    for f in frames {
        app.live.send_replace(Arc::new(enc.encode(&f.data, WIDTH, HEIGHT)?));
    }
    Ok(())
}

/// The picture for an email, with a box around everyone who counts.
fn with_boxes(enc: &mut JpegEncoder, frame: &Frame, boxes: &[[f32; 4]]) -> Result<Vec<u8>> {
    let mut picture = frame.data.clone();
    draw_boxes(&mut picture, WIDTH, HEIGHT, boxes);
    enc.encode(&picture, WIDTH, HEIGHT)
}

fn detect(app: &App, frames: &mpsc::Receiver<Arc<Frame>>, visits: &SyncSender<(Arc<Frame>, Seen)>, last_seen: &AtomicI64, tflite: &str, model: &str) -> Result<()> {
    let mut det = Detector::new(tflite, model)?;
    let (w, h) = (det.width(), det.height());
    let mut room = Room::new(app, last_seen);
    for f in frames {
        yuyv_to_rgb_average(&f.data, WIDTH, HEIGHT, det.input(), w, h);
        let detail = sight::detail(det.input(), w, h);
        let found = det.run(0.1)?;
        let mut seen = room.see(&found, now_ms());
        room.look(&mut seen, detail, f.at);
        room.hand_over(visits, f, seen)?;
    }
    Ok(())
}

/// Stores visits, apart from the detection, as the disk can take long.
fn follow(app: &App, seen: &mpsc::Receiver<(Arc<Frame>, Seen)>, record: &SyncSender<Record>) -> Result<()> {
    let mut watcher = Watcher::new(app, record)?;
    for (f, s) in seen { watcher.see(&f, s)? }
    // the camera has closed
    watcher.finish();
    Ok(())
}

/// What a picture shows, by the settings at that time.
struct Seen { people: Vec<Person>, settings: Settings, /** For the guided setup. */ paused: bool, /** See `Status`. */ covered: Option<i64>, now: i64 }

/// Tells the status who is there. Never waits for the disk.
struct Room<'a> {
    app: &'a App,
    last_seen: &'a AtomicI64,
    presence: Presence,
    sight: Sight,
    settings: Settings,
    /// When a picture was last taken on for the visits.
    taken: Instant,
}

impl<'a> Room<'a> {
    fn new(app: &'a App, last_seen: &'a AtomicI64) -> Self {
        Self { app, last_seen, presence: Presence::default(), sight: Sight::default(), settings: app.settings.read().unwrap().clone(), taken: Instant::now() }
    }

    fn see(&mut self, found: &[Detection], now: i64) -> Seen {
        let app = self.app;
        // they are locked while a change is being saved; the gate already knows of a pause
        if let Ok(s) = app.settings.try_read() { self.settings.clone_from(&s) }
        let settings = &self.settings;
        let people: Vec<Person> = found.iter().filter(|d| d.class == 0 && d.score >= settings.threshold)
            .map(|d| Person { score: d.score, bbox: d.bbox.map(|v| v.clamp(0.0, 1.0)), ignored: settings.ignores(d) }).collect();
        // people who are too small anyway don't need an ignored area
        let large: Vec<_> = found.iter().filter(|d| !settings.too_small(d)).cloned().collect();
        let paused = {
            let mut setup = app.setup.lock().unwrap();
            let paused = setup.observe(now, &large);
            app.gate.set_setup(paused, now);
            paused
        };
        let someone = people.iter().any(|p| !p.ignored);
        if someone { self.last_seen.store(now, Relaxed) }
        self.presence.update(now, someone, settings.empty_after);
        app.status.send_modify(|s| {
            if s.occupied != self.presence.occupied || s.since == 0 { s.since = now }
            s.occupied = self.presence.occupied;
            s.people.clone_from(&people);
        });
        Seen { people, settings: settings.clone(), paused, covered: self.sight.covered, now }
    }

    /// Finds out whether the camera can see the room at all.
    fn look(&mut self, seen: &mut Seen, detail: f32, at: Instant) {
        self.sight.update(detail, seen.people.iter().any(|p| !p.ignored), at, seen.now);
        seen.covered = self.sight.covered;
        self.app.status.send_if_modified(|s| std::mem::replace(&mut s.covered, seen.covered) != seen.covered);
    }

    /// While the visits wait for the disk, pictures are left out.
    fn hand_over(&mut self, visits: &SyncSender<(Arc<Frame>, Seen)>, f: Arc<Frame>, seen: Seen) -> Result<()> {
        match visits.try_send((f, seen)) {
            Ok(()) => self.taken = Instant::now(),
            Err(TrySendError::Disconnected(_)) => return Err("visits are gone".into()),
            Err(TrySendError::Full(_)) => if self.taken.elapsed() > STALLED {
                // `Watcher` corrects this as soon as it goes on
                self.app.status.send_if_modified(|s| {
                    let new = s.recording || s.pause.is_none();
                    s.recording = false;
                    s.pause.get_or_insert(Pause::Storage);
                    new
                });
            },
        }
        Ok(())
    }
}

/// Readers see the old or the new picture, never half of one. The visit goes
/// on without it if that fails.
fn save_picture(path: &std::path::Path, jpeg: &[u8]) {
    if let Err(e) = write_atomic(path, jpeg) { eprintln!("can't save {}: {e}", path.display()) }
}

struct Running {
    visit: Visit,
    /// Score of the best snapshot so far.
    best: f32,
    crowd: Crowd,
    /// Whether it is reported by email.
    reported: bool,
}

/// What was seen since recording was last allowed. Starts afresh after each
/// pause, so that nothing from before or during a pause ends up in a visit.
#[derive(Default)]
struct Evidence {
    period: Period,
    presence: Presence,
    steady: Count,
    running: Option<Running>,
    /// The last picture that shows everyone, as single checks can miss someone.
    complete: Option<(Arc<Frame>, Vec<[f32; 4]>)>,
    /// Since when the camera sees nothing, and when that was first noticed here.
    covered: Option<(i64, Instant)>,
}

/// Turns what is seen into visits, and tells the status about them.
struct Watcher<'a> {
    app: &'a App,
    record: &'a SyncSender<Record>,
    enc: JpegEncoder,
    evidence: Evidence,
    /// Temperature, free space, and what would stop a new clip.
    slow_values: (Instant, f64, Option<u64>, Option<Pause>),
    last_save: Instant,
    last_problem: Option<Instant>,
    /// It was reported that the camera sees nothing since then.
    warned: Option<i64>,
}

impl<'a> Watcher<'a> {
    fn new(app: &'a App, record: &'a SyncSender<Record>) -> Result<Self> {
        Ok(Self {
            app, record, enc: JpegEncoder::new(85, Chroma::Half)?, evidence: Evidence::default(),
            slow_values: (Instant::now() - Duration::from_secs(60), 0.0, None, None), last_save: Instant::now(), last_problem: None, warned: None,
        })
    }

    /// Takes one picture.
    fn see(&mut self, f: &Arc<Frame>, Seen { people, settings, paused, covered, now }: Seen) -> Result<()> {
        let app = self.app;
        let planned = settings.armed && settings.schedule.active(now);

        // a picture that arrives late, after a change, doesn't count
        let current = app.gate.check(now);
        let period = if allowed(f.period) && f.period == current { current } else { 0 };
        if period != self.evidence.period {
            self.finish();
            self.evidence = Evidence { period, ..Evidence::default() };
        }
        if allowed(period) && let Err(e) = self.record_visit(f, &people, &settings, now) {
            // such as a full disk; the live view goes on
            self.problem(&*e);
            // tries again when the person is still there
            if self.evidence.running.is_none() { self.evidence = Evidence { period, ..Evidence::default() } }
        }
        self.warn(covered, f.at, allowed(period), now);

        let visit = self.evidence.running.as_ref().map(|r| r.visit.id);
        // a new visit must not start with an old idea of the space
        let new = visit.is_some() && app.status.borrow().visit != visit;
        if new || self.slow_values.0.elapsed() > Duration::from_secs(5) {
            app.store.retry(RETRY);
            // it could be written at the start, but maybe not any more
            if new && let Err(e) = app.store.usage.probe(now) { eprintln!("can't record: {e}"); app.store.failed() }
            let stop = if !app.store.could_hold(NEXT_CHUNK) { Some(Pause::Storage) }
                else { (!worth_a_clip(settings.daily_mb, app.store.usage.recent(now))).then_some(Pause::DailyLimit) };
            self.slow_values = (Instant::now(), temperature(), app.store.free_mb(), stop);
        }
        let blocked = if app.store.troubled() { Some(Pause::Storage) } else { self.slow_values.3 };
        // the recorder may still be busy with the last visit
        let capture = app.capture.lock().unwrap().now.filter(|c| Some(c.0) == visit);
        let pause = if paused { Some(Pause::Setup) }
            else if !settings.armed { Some(Pause::Off) }
            else if !planned { Some(Pause::Schedule) }
            else if app.unsynced.load(Relaxed) { Some(Pause::Storage) }
            // before the first piece of video is refused, too
            else { capture.and_then(|c| c.1).or(blocked) };
        let starts = if settings.armed && !planned { settings.schedule.next_start(now) } else { None };
        app.status.send_if_modified(|s| {
            let new = Status {
                visit, recording: capture.is_some() && pause.is_none(), pause, visits: app.store.changes(), starts,
                temperature: self.slow_values.1, free_mb: self.slow_values.2, ..s.clone()
            };
            let changed = new != *s;
            *s = new;
            changed
        });
        Ok(())
    }

    /// Reports once by email if the camera sees nothing for long, counting only
    /// time when visits would be recorded.
    fn warn(&mut self, covered: Option<i64>, at: Instant, allowed: bool, now: i64) {
        // may be another time already, as pictures are left out while the disk is slow
        if self.warned.is_some() && self.warned != covered { self.warned = None; self.app.mail.uncovered(now) }
        let Some(since) = covered else { self.evidence.covered = None; return };
        if !allowed || self.warned.is_some() { return }
        let from = match self.evidence.covered { Some((s, from)) if s == since => from, _ => at };
        self.evidence.covered = Some((since, from));
        // asks again if emails are off or the last one was too recent
        if at.saturating_duration_since(from) >= WARN_AFTER && self.app.mail.covered(since) { self.warned = Some(since) }
    }

    /// Starts, continues or ends a visit. Only for pictures that may be stored.
    fn record_visit(&mut self, f: &Arc<Frame>, people: &[Person], settings: &Settings, now: i64) -> Result<()> {
        let app = self.app;
        let boxes: Vec<[f32; 4]> = people.iter().filter(|p| !p.ignored).map(|p| p.bbox).collect();
        let best = people.iter().filter(|p| !p.ignored).map(|p| p.score).fold(0.0, f32::max);
        let count = boxes.len();
        let e = &mut self.evidence;
        let steady_count = e.steady.update(count);
        if count >= steady_count { e.complete = Some((f.clone(), boxes.clone())) }

        match e.presence.update(now, count > 0, settings.empty_after) {
            Some(Change::Left) => { self.finish(); return Ok(()) }
            Some(Change::Arrived) => {
                app.store.cleanup(settings.storage_mb);
                let people = steady_count.max(1);
                let id = app.store.begin(now, people)?;
                let visit = Visit { id, start: now, people, ..Visit::default() };
                let reported = app.mail.arrived(id).unwrap_or_else(|e| { eprintln!("can't queue the email for visit {id}: {e}"); false });
                self.record.send(start_clip(app, id, f.period))?;
                e.running = Some(Running { crowd: Crowd::new(now, visit.people), visit, best: 0.0, reported });
            }
            None => {}
        }
        let Some(r) = &mut e.running else { return Ok(()) };
        let id = r.visit.id;
        // keep the clearest picture of the first ten seconds
        if best > r.best + BETTER && now - r.visit.start < 10_000 {
            r.best = best;
            // open until both are saved
            let folder = app.store.folder(id)?.ok_or("the visit's directory is gone")?;
            let dir = folder.path();
            save_picture(&dir.join("snapshot.jpg"), &self.enc.encode(&f.data, WIDTH, HEIGHT)?);
            if r.reported { save_picture(&dir.join("alert.jpg"), &with_boxes(&mut self.enc, f, &boxes)?) }
        }
        if let Some(people) = r.crowd.update(now, steady_count) && app.mail.wants_more() {
            let (frame, boxes) = e.complete.as_ref().map_or((f, &boxes), |(f, b)| (f, b));
            app.mail.more(id, now, people, &with_boxes(&mut self.enc, frame, boxes)?)?;
        }
        let more = steady_count > r.visit.people;
        r.visit.people = r.visit.people.max(steady_count);
        // spare the flash storage
        if more || self.last_save.elapsed() > Duration::from_secs(600) {
            self.last_save = Instant::now();
            app.store.update(id, |s| s.people = r.visit.people)?;
            app.store.cleanup(settings.storage_mb);
        }
        Ok(())
    }

    /// Ends the running visit, if there is one.
    fn finish(&mut self) {
        let Some(r) = self.evidence.running.take() else { return };
        // the recorder is only gone if everything is about to stop
        let _ = self.record.send(Record::Stop);
        // the clock may have been set back meanwhile
        let end = self.evidence.presence.last_seen.max(r.visit.start);
        if let Err(e) = self.app.store.update(r.visit.id, |s| { s.end = Some(end); s.people = r.visit.people }) { self.problem(&*e) }
        let limit = self.app.settings.read().unwrap().storage_mb;
        self.app.store.cleanup(limit);
    }

    /// Logs a problem, but not five times a second.
    fn problem(&mut self, e: &dyn std::error::Error) {
        if self.last_problem.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) { return }
        self.last_problem = Some(Instant::now());
        eprintln!("can't store the visit: {e}");
    }
}

/// How much more a visit's clip can hold. Pauses don't refill it.
#[derive(Default)]
struct Budget { frames: usize, ticks: u64 }

impl Budget {
    fn new(seconds: u32) -> Self { Self { frames: seconds as usize * 15, ticks: u64::from(seconds) * TIMESCALE } }

    /// Takes as many of these frames as fit. The first that doesn't ends the clip.
    fn take(&mut self, durations: &[u32]) -> usize {
        for (i, d) in durations.iter().enumerate() {
            let Some(left) = self.ticks.checked_sub(u64::from(*d)).filter(|_| self.frames > 0) else {
                *self = Self::default();
                return i;
            };
            (self.frames, self.ticks) = (self.frames - 1, left);
        }
        durations.len()
    }

    fn is_empty(&self) -> bool { self.frames == 0 || self.ticks == 0 }
}

/// Hands chunks to the encoders and, in the same order, to the clip writer.
struct Chunks<'a> {
    encoders: &'a mpsc::Sender<ChunkJob>,
    writer: &'a mpsc::Sender<Write>,
    backlog: &'a Backlog,
    budget: Budget,
    /// Why the last chunk was dropped, and how many since it began.
    behind: Option<(Pause, u32)>,
}

impl Chunks<'_> {
    /// `end`: when the last frame stops being shown.
    fn send(&mut self, mut frames: Vec<Arc<Frame>>, end: Instant) -> Result<()> {
        if frames.is_empty() { return Ok(()) }
        if let Some(why) = self.backlog.full() {
            if self.behind.is_none() { eprintln!("{}, so video is left out", if why == Pause::Overload { "the encoders are too slow" } else { "the disk is too slow" }) }
            self.behind = Some((why, self.behind.map_or(0, |b| b.1) + 1));
            return Ok(());
        }
        if let Some((_, n)) = self.behind.take() { eprintln!("video goes on, {n} pieces of two seconds were left out") }
        let times: Vec<Instant> = frames.iter().map(|f| f.at).collect();
        let mut durations = durations(&times, end);
        let fit = self.budget.take(&durations);
        frames.truncate(fit);
        durations.truncate(fit);
        if fit == 0 { return Ok(()) }
        self.backlog.raw.fetch_add(1, Relaxed);
        self.backlog.unwritten.fetch_add(1, Relaxed);
        let (reply, encoded) = mpsc::channel();
        self.encoders.send(ChunkJob { frames, durations, reply })?;
        self.writer.send(Write::Chunk(encoded)).map_err(|_| "clip writer is gone")?;
        Ok(())
    }

    /// Sends what has been collected, although nothing follows directly.
    fn end(&mut self, chunk: &mut Vec<Arc<Frame>>) -> Result<()> {
        let Some(last) = chunk.last().map(|f| f.at) else { return Ok(()) };
        self.send(std::mem::take(chunk), last + Duration::from_millis(66))
    }
}

/// Keeps the last seconds in memory and turns visits into chunks. Never waits
/// for the disk or the encoders.
fn record(app: &App, rx: &mpsc::Receiver<Record>, encoders: &mpsc::Sender<ChunkJob>, writer: &mpsc::Sender<Write>, last_seen: &AtomicI64, backlog: &Backlog) -> Result<()> {
    let mut before: VecDeque<Arc<Frame>> = VecDeque::new();
    let mut chunk: Vec<Arc<Frame>> = vec![];
    // the visit being recorded
    let mut visit = None;
    // which limit it is if the budget is used up
    let mut limit = Pause::ClipLimit;
    let mut period = 0;
    let mut chunks = Chunks { encoders, writer, backlog, budget: Budget::default(), behind: None };
    for msg in rx {
        match msg {
            Record::Frame(f) => {
                if f.period != period {
                    // what is in the chunk was still allowed; the seconds before weren't used
                    chunks.end(&mut chunk)?;
                    before.clear();
                    visit = None;
                    period = f.period;
                }
                let on = {
                    let mut c = app.capture.lock().unwrap();
                    let pause = visit.map(|v| match c.stopped {
                        Some((id, why)) if id == v => Some(why),
                        _ if chunks.budget.is_empty() => Some(limit),
                        _ => (now_ms() - last_seen.load(Relaxed) >= PAUSE_AFTER_MS).then_some(Pause::Nobody),
                    });
                    // goes on by itself when there is room again
                    c.now = visit.zip(pause).map(|(v, p)| (v, p.or(chunks.behind.map(|b| b.0))));
                    pause == Some(None)
                };
                if !allowed(period) { continue }
                if on {
                    // after a pause this first adds the seconds before the person came back
                    chunk.extend(before.drain(..));
                    chunk.push(f.clone());
                    while chunk.len() > CHUNK {
                        let rest = chunk.split_off(CHUNK);
                        let full = std::mem::replace(&mut chunk, rest);
                        chunks.send(full, chunk[0].at)?;
                    }
                } else {
                    if !chunk.is_empty() { chunks.send(std::mem::take(&mut chunk), f.at)? }
                    before.push_back(f);
                    if before.len() > BEFORE { before.pop_front(); }
                }
            }
            Record::Start(id, from, seconds) => {
                writer.send(Write::Open(id)).map_err(|_| "clip writer is gone")?;
                // recording may have paused since this visit started
                visit = (from == period).then_some(id);
                limit = if seconds.is_some() { Pause::ClipLimit } else { Pause::DailyLimit };
                if seconds.is_none() { eprintln!("visit {id}: no clip, the daily limit is reached") }
                chunks.budget = seconds.map(Budget::new).unwrap_or_default();
            }
            Record::Stop => {
                chunks.end(&mut chunk)?;
                writer.send(Write::Close).map_err(|_| "clip writer is gone")?;
                visit = None;
            }
        }
    }
    Ok(())
}

fn daily_bytes(s: &Settings) -> u64 { u64::from(s.daily_mb) << 20 }

/// Whether the daily limit leaves more than a second or two of video.
fn worth_a_clip(daily_mb: u32, written: u64) -> bool {
    (u64::from(daily_mb) << 20).saturating_sub(written) >= u64::from(BITRATE) / 8 * 5
}

fn encoder() -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(BITRATE))
        .max_frame_rate(FrameRate::from_hz(15.0))
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(false)
        .complexity(Complexity::Low)
        .intra_frame_period(IntraFramePeriod::from_num_frames(CHUNK as u32))
        .num_threads(1);
    Ok(Encoder::with_api_config(OpenH264API::from_source(), config)?)
}

/// Time each frame is shown, in `TIMESCALE` ticks. A gap (dropped chunk or
/// pause) isn't stretched.
fn durations(at: &[Instant], end: Instant) -> Vec<u32> {
    let next = at.iter().skip(1).copied().chain([end]);
    at.iter().zip(next).map(|(a, b)| {
        let ticks = b.saturating_duration_since(*a).as_micros() as u64 * TIMESCALE / 1_000_000;
        if (1500..=30_000).contains(&ticks) { ticks as u32 } else { 6000 }
    }).collect()
}

fn encode_chunk(enc: &mut Encoder, planar: &mut [u8], job: &mut ChunkJob) -> Encoded {
    let mut sets = None;
    let mut samples = Vec::with_capacity(job.frames.len());
    enc.force_intra_frame();
    for (frame, duration) in job.frames.drain(..).zip(job.durations.drain(..)) {
        yuyv_to_planar_420(&frame.data, WIDTH, HEIGHT, planar);
        drop(frame); // frees memory early
        let (y, uv) = planar.split_at(WIDTH * HEIGHT);
        let (u, v) = uv.split_at(WIDTH * HEIGHT / 4);
        let picture = YUVSlices::new((y, u, v), (WIDTH, HEIGHT), (WIDTH, WIDTH / 2, WIDTH / 2));
        samples.push(sample_from_annex_b(&enc.encode(&picture)?.to_vec(), duration, &mut sets));
    }
    Ok((samples, sets.ok_or("encoder sent no parameter sets")?))
}

fn encode(jobs: &Mutex<mpsc::Receiver<ChunkJob>>, backlog: &Backlog) -> Result<()> {
    let mut enc = encoder()?;
    let mut planar = vec![0; WIDTH * HEIGHT * 3 / 2];
    loop {
        let job = jobs.lock().map_err(|_| "other encoder panicked")?.recv();
        let Ok(mut job) = job else { return Ok(()) };
        let encoded = encode_chunk(&mut enc, &mut planar, &mut job);
        backlog.bytes.fetch_add(size(&encoded), Relaxed);
        backlog.raw.fetch_sub(1, Relaxed);
        let _ = job.reply.send(encoded);
    }
}

/// A chunk that takes up memory until this is dropped.
struct Written<'a>(&'a Backlog, usize);
impl Drop for Written<'_> {
    fn drop(&mut self) {
        self.0.bytes.fetch_sub(self.1, Relaxed);
        self.0.unwritten.fetch_sub(1, Relaxed);
    }
}

struct Clip { id: i64, /** Where the writer's path leads. */ folder: Folder, writer: Mp4Writer, stopped: bool, mailed: bool }

/// Why a clip can't go on.
type Stopped = (Pause, crate::Error);

/// Writes a chunk if the daily limit and the free space allow it.
fn write_chunk(app: &App, id: i64, w: &mut Mp4Writer, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> std::result::Result<(), Stopped> {
    let storage = |e| (Pause::Storage, e);
    let part = w.prepare(samples, sets).map_err(storage)?;
    let now = now_ms();
    let limit = daily_bytes(&app.settings.read().unwrap());
    let size = part.size();
    // before old visits are deleted for it
    let ticket = app.store.usage.reserve(now, size, limit, id, w.size() as i64).map_err(|e| match e {
        Refused::Limit => (Pause::DailyLimit, "the daily limit is reached".into()),
        Refused::Failed(e) => { app.store.failed(); storage(e) }
    })?;
    // stays set aside until it is written
    let Some(_claim) = app.store.room_for(size) else {
        if let Err(e) = app.store.usage.settle_part(ticket, 0, now) { eprintln!("can't note that nothing was written: {e}") }
        return Err(storage("there isn't enough free space".into()));
    };
    if let Err((written, e)) = w.append(part) {
        // first, as the clip tells what was written until then; `close` trims it otherwise
        match app.store.usage.settle_part(ticket, written, now) {
            Ok(()) => w.trim(),
            Err(e) => eprintln!("can't note yet how much was written: {e}"),
        }
        app.store.failed();
        return Err(storage(e));
    }
    app.store.usage.settle(ticket);
    app.store.worked();
    Ok(())
}

/// A clip that can't go on keeps what it has; the next visit tries again.
fn write_clips(app: &App, rx: &mpsc::Receiver<Write>, backlog: &Backlog) -> Result<()> {
    let mut clip: Option<Clip> = None;
    for msg in rx {
        match msg {
            Write::Open(id) => {
                match app.store.folder(id).and_then(|f| f.ok_or_else(|| "its directory is gone".into())) {
                    Ok(folder) => {
                        let writer = Mp4Writer::new(&folder.path().join("clip.mp4"), WIDTH as u16, HEIGHT as u16);
                        clip = Some(Clip { id, folder, writer, stopped: false, mailed: false });
                    }
                    Err(e) => {
                        eprintln!("no clip for visit {id}: {e}");
                        app.capture.lock().unwrap().stopped = Some((id, Pause::Storage));
                    }
                }
            }
            Write::Chunk(encoded) => {
                let encoded = encoded.recv()?;
                let _written = Written(backlog, size(&encoded));
                let (samples, sets) = encoded?;
                let Some(c) = clip.as_mut().filter(|c| !c.stopped) else { continue };
                if let Err((why, e)) = write_chunk(app, c.id, &mut c.writer, &samples, &sets) {
                    eprintln!("the clip of visit {} ends early: {e}", c.id);
                    c.stopped = true;
                    app.capture.lock().unwrap().stopped = Some((c.id, why));
                }
                if !c.mailed && c.writer.seconds() >= CLIP_SECONDS {
                    match c.writer.sync().and_then(|_| Ok(sync_dir(&c.folder.path())?)) {
                        Ok(()) => {
                            c.mailed = true;
                            app.store.shared.set_early(c.id, Some(c.writer.size()));
                            app.clip_ready(c.id);
                        }
                        // then it is sent when the clip is complete
                        Err(e) => eprintln!("can't sync the clip of visit {}: {e}", c.id),
                    }
                }
            }
            Write::Close => if let Some(c) = clip.take() { close(app, c) },
        }
    }
    Ok(())
}

/// Completes a clip. It is only shown or sent once it is safely stored; until
/// then `App::recover` goes on trying.
fn close(app: &App, Clip { id, folder, writer, .. }: Clip) {
    app.store.shared.set_early(id, None);
    // this also removes what a failed write left, which may still be needed to tell how much that was
    let finished = app.store.usage.check(now_ms()).and_then(|_| writer.finish()).and_then(|seconds| {
        app.store.usage.flush();
        // what can't be played is kept for a rescue by hand
        let _ = folder.remove_own("clip.mp4", |f| f.metadata().is_ok_and(|m| m.len() == 0));
        sync_dir(&folder.path())?;
        Ok(seconds)
    });
    let stored = match finished {
        Ok(seconds) => {
            let seconds = (seconds > 0.0).then_some(seconds);
            if let Err(e) = app.store.update(id, |v| (v.clip_seconds, v.saving) = (seconds, false)) { eprintln!("can't save visit {id}: {e}") }
            // all of it, once, before it is shown or sent; `recover` does it again if this fails
            if seconds.is_some() && let Err(e) = app.store.clip(id) { eprintln!("can't check the clip of visit {id}: {e}") }
            seconds.is_some()
        }
        // what can still be read may not be on the disk, so a check isn't enough
        Err(e) => {
            eprintln!("can't finish the clip of visit {id}, trying to repair it: {e}");
            app.store.failed();
            let daily = daily_bytes(&app.settings.read().unwrap());
            app.store.repair_now(id, daily)
        }
    };
    // asking again is harmless
    if stored { app.clip_ready(id) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detection and visits in one, as if the disk were fast.
    struct Eyes<'a> { room: Room<'a>, watcher: Watcher<'a> }
    impl<'a> Eyes<'a> {
        fn new(app: &'a App, record: &'a SyncSender<Record>, last_seen: &'a AtomicI64) -> Result<Self> { Ok(Self { room: Room::new(app, last_seen), watcher: Watcher::new(app, record)? }) }
        fn see(&mut self, f: &Arc<Frame>, found: &[Detection], now: i64) -> Result<()> { let seen = self.room.see(found, now); self.watcher.see(f, seen) }
    }

    /// Encodes chunks on two encoders, as in operation, into a clip for ffmpeg to check.
    #[test]
    fn clip_from_two_encoders_is_valid() {
        let start = Instant::now();
        let frame = |n: usize| Arc::new(Frame {
            data: (0..HEIGHT).flat_map(|y| (0..WIDTH / 2).flat_map(move |x| [((x + n * 4) / 4 + y / 8) as u8, 110, (x / 4) as u8, 140])).collect(),
            at: start + Duration::from_millis(n as u64 * 67),
            period: 1,
        });
        let mut encs = [encoder().unwrap(), encoder().unwrap()];
        let mut planar = vec![0; WIDTH * HEIGHT * 3 / 2];
        let path = crate::test_dir().join("clip-test.mp4");
        let mut w = Mp4Writer::new(&path, WIDTH as u16, HEIGHT as u16);
        for (i, range) in [0..30, 30..60, 60..61, 61..90].into_iter().enumerate() {
            let end = start + Duration::from_millis(range.end as u64 * 67);
            let frames: Vec<_> = range.map(frame).collect();
            let durations = durations(&frames.iter().map(|f| f.at).collect::<Vec<_>>(), end);
            let mut job = ChunkJob { frames, durations, reply: mpsc::channel().0 };
            let (samples, sets) = encode_chunk(&mut encs[i % 2], &mut planar, &mut job).unwrap();
            w.write_chunk(&samples, &sets).unwrap();
        }
        assert!((w.finish().unwrap() - 90.0 * 0.067).abs() < 0.01);
        std::fs::write(crate::test_dir().join("clip-test-short.mp4"), crate::mp4::first_seconds(std::fs::File::open(&path).unwrap(), 3.0, None).unwrap().unwrap()).unwrap();
    }

    fn app(name: &str) -> App {
        let data = crate::test_dir().join(name);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let settings = Settings::default();
        let store = Store::recovered(&data.join("visits"), u64::MAX).unwrap();
        App {
            gate: Gate::new(&settings), settings: settings.into(), mail: Mail::open(&data, store.shared.clone()).unwrap(), store,
            setup: Default::default(), data, status: watch::channel(Status::default()).0, live: watch::channel(Default::default()).0, capture: Default::default(), stop: Default::default(), unsynced: Default::default(), unsynced_users: Default::default(), requeue: Default::default(),
        }
    }
    fn small(mark: u8, period: Period) -> Record { Record::Frame(Arc::new(Frame { data: vec![mark], at: Instant::now(), period })) }
    /// The marks of all frames that would be saved, per chunk, and the number of clips.
    fn saved(app: &App, messages: Vec<Record>) -> (Vec<Vec<u8>>, usize) {
        let (tx, rx) = mpsc::sync_channel(9999);
        let (chunk_tx, chunks) = mpsc::channel();
        let (write_tx, writes) = mpsc::channel();
        for m in messages { tx.send(m).unwrap() }
        drop(tx);
        record(app, &rx, &chunk_tx, &write_tx, &AtomicI64::new(now_ms()), &Backlog::default()).unwrap();
        drop((chunk_tx, write_tx));
        (chunks.iter().map(|c| c.frames.iter().map(|f| f.data[0]).collect()).collect(), writes.iter().filter(|w| matches!(w, Write::Open(_))).count())
    }

    #[test]
    fn paused_frames_are_never_saved() {
        let app = app("pause-test-1");
        const PAUSED: u8 = 99;
        let run = |mark, period, n: usize| (0..n).map(move |_| small(mark, period));
        // the usual three seconds from before the visit
        let mut m: Vec<_> = run(0, 1, 10).chain(run(1, 1, 45)).collect();
        m.push(start_clip(&app, now_ms(), 1));
        m.extend(run(2, 1, 5));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m).0.concat(), [vec![1; 45], vec![2; 5]].concat());

        // paused while nobody was there: the seconds from before the pause go too
        let mut m: Vec<_> = run(1, 1, 20).chain(run(PAUSED, 2, 20)).chain(run(3, 3, 5)).collect();
        m.push(start_clip(&app, now_ms(), 3));
        m.extend(run(4, 3, 2));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m).0, [[3, 3, 3, 3, 3, 4, 4]]);

        // paused during a visit; the detector's messages arrive late
        let mut m: Vec<_> = run(1, 1, 5).collect();
        m.push(start_clip(&app, now_ms(), 1));
        m.extend(run(2, 1, 5).chain(run(PAUSED, 2, 60)).chain(run(3, 3, 5)));
        m.push(Record::Stop);
        m.extend(run(4, 3, 3));
        m.push(start_clip(&app, now_ms(), 3));
        m.extend(run(5, 3, 2));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m), (vec![vec![1, 1, 1, 1, 1, 2, 2, 2, 2, 2], vec![3, 3, 3, 3, 3, 4, 4, 4, 5, 5]], 2));

        // the pause began before the start of the visit got here
        let mut m: Vec<_> = run(1, 1, 5).chain(run(PAUSED, 2, 1)).collect();
        m.push(start_clip(&app, now_ms(), 1));
        m.extend(run(PAUSED, 2, 40).chain(run(3, 3, 40)));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m), (vec![], 1));
    }

    fn person() -> Vec<Detection> { vec![Detection { class: 0, score: 0.9, bbox: [0.2, 0.2, 0.8, 0.5] }] }

    #[test]
    fn a_pause_needs_fresh_evidence() {
        let app = app("pause-test-2");
        app.mail.save(crate::mail::Config { enabled: true, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        let (tx, rx) = mpsc::sync_channel(9999);
        let seen = AtomicI64::new(0);
        let mut w = Eyes::new(&app, &tx, &seen).unwrap();
        let grey = |level: u8, period| Arc::new(Frame { data: [level, 128].repeat(WIDTH * HEIGHT), at: Instant::now(), period });
        let set = |armed, now| {
            let mut s = app.settings.write().unwrap();
            s.armed = armed;
            app.gate.set_settings(&s, now);
        };
        let t = 1_800_000_000_000;
        let (day, night) = (grey(200, 1), grey(50, 2));

        // paused while someone is there: live status only
        set(false, t);
        for i in 0..52 { w.see(&night, &person(), t + i * 200).unwrap() }
        assert!(app.status.borrow().occupied && !app.status.borrow().recording);
        for i in 52..150 { w.see(&night, &[], t + i * 200).unwrap() }
        // switched on 20 s after they left: the room still counts as occupied
        set(true, t + 30_000);
        assert_eq!(app.gate.check(t + 30_000), 1);
        for i in 150..200 {
            // a picture from the pause that arrives late doesn't count either
            if i < 160 { w.see(&night, &person(), t + i * 200).unwrap() }
            w.see(&day, &[], t + i * 200).unwrap();
        }
        assert!(app.store.list().is_empty() && !app.data.join("last-alert").exists() && rx.try_recv().is_err());

        // someone comes, and stays there during a pause
        let start = |id| app.store.list().iter().find(|v| v.id == id).unwrap().start;
        let t = t + 60_000;
        for i in 0..5 { w.see(&day, &person(), t + i * 200).unwrap() }
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 1, _)) if start(id) == t + 400));
        assert_eq!((app.status.borrow().visit.map(start), app.status.borrow().pause), (Some(t + 400), None));
        set(false, t + 1000);
        // a late picture must not continue the visit
        w.see(&day, &person(), t + 1000).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Record::Stop)) && app.status.borrow().visit.is_none() && app.status.borrow().pause == Some(Pause::Off));
        set(true, t + 2000);
        let later = grey(120, 3);
        w.see(&later, &person(), t + 2000).unwrap();
        w.see(&later, &person(), t + 2200).unwrap();
        assert!(rx.try_recv().is_err(), "one or two sightings aren't enough");
        w.see(&later, &person(), t + 2400).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 3, _)) if start(id) == t + 2400));
        // the clock is set back, then the guided setup pauses
        for i in 0..3 { w.see(&later, &person(), t - 5000 + i).unwrap() }
        app.gate.set_setup(true, t);
        *app.setup.lock().unwrap() = Setup::walk(t);
        w.see(&later, &person(), t).unwrap();
        assert!(app.status.borrow().pause == Some(Pause::Setup) && matches!(rx.try_recv(), Ok(Record::Stop)));

        let visits = app.store.list();
        assert_eq!(visits.len(), 2);
        assert!(visits.iter().all(|v| v.end.is_some_and(|e| e >= v.start)), "{visits:?}");
        for (v, level) in visits.iter().map(|v| (v.id, if v.start == t + 400 { 200u8 } else { 120 })) {
            let picture = turbojpeg::decompress(&std::fs::read(app.store.path(v).join("snapshot.jpg")).unwrap(), turbojpeg::PixelFormat::GRAY).unwrap();
            assert!(picture.pixels.iter().all(|p| p.abs_diff(level) < 4));
        }
    }

    #[test]
    fn deleting_a_visit_cancels_its_emails() {
        let app = app("delete-test");
        app.mail.save(crate::mail::Config { enabled: true, gap: 0, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        for id in [1000, 2000] {
            app.store.add(Visit { id, end: Some(id), people: 1, clip_seconds: Some(1.0), saving: false, key: 0, start: 0 }).unwrap();
            app.mail.arrived(id).unwrap();
            app.mail.clip_ready(id).unwrap();
            app.mail.more(id, id + 9, 2, &[0; 2 << 20]).unwrap();
        }
        let waiting = || app.mail.view()["waiting"].as_u64().unwrap();
        assert_eq!(waiting(), 6);
        assert!(app.store.delete(1000).unwrap());
        assert_eq!(waiting(), 3);
        // too little space
        app.store.cleanup(1);
        assert_eq!(waiting(), 0);
        assert!(!app.store.path(1000).exists() && !app.store.path(2000).exists());
    }

    #[test]
    fn pictures_are_replaced_whole() {
        let dir = crate::test_dir().join("picture-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.jpg");
        let picture = |level: u8| JpegEncoder::new(85, Chroma::Half).unwrap().encode(&[level, 128].repeat(WIDTH * HEIGHT), WIDTH, HEIGHT).unwrap();
        let pictures = [picture(40), picture(200)];
        save_picture(&path, &pictures[0]);
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| while !done.load(Relaxed) { assert!(pictures.contains(&std::fs::read(&path).unwrap())) });
            }
            for i in 0..100 { save_picture(&path, &pictures[i % 2]) }
            done.store(true, Relaxed);
        });
        // a directory in the way makes writing fail
        std::fs::create_dir(path.with_extension("tmp")).unwrap();
        save_picture(&path, &pictures[0]);
        assert!(std::fs::read(&path).unwrap() == pictures[1]);
    }

    /// Lengths in ticks of the chunks that a visit with these frames gets.
    fn clip_ticks(app: &App, seconds: u32, frames: Vec<(u64, bool)>) -> Vec<Vec<u32>> {
        app.settings.write().unwrap().max_clip = seconds;
        let (tx, rx) = mpsc::sync_channel(9999);
        let (chunk_tx, chunks) = mpsc::channel();
        let (write_tx, _writes) = mpsc::channel();
        let (start, seen) = (Instant::now(), AtomicI64::new(now_ms()));
        let backlog = Backlog::default();
        thread::scope(|s| {
            let (seen, backlog) = (&seen, &backlog);
            s.spawn(move || record(app, &rx, &chunk_tx, &write_tx, seen, backlog).unwrap());
            // in place of the encoders
            let encoded = s.spawn(move || chunks.iter().map(|c| {
                backlog.raw.fetch_sub(1, Relaxed);
                backlog.unwritten.fetch_sub(1, Relaxed);
                assert_eq!(c.frames.len(), c.durations.len());
                c.durations
            }).collect());
            let mut there = true;
            for (i, (ms, person)) in frames.into_iter().enumerate() {
                if i == BEFORE { tx.send(start_clip(app, now_ms(), 1)).unwrap() }
                if person != there {
                    // let the recorder catch up before this changes
                    thread::sleep(Duration::from_millis(50));
                    seen.store(if person { now_ms() } else { 0 }, Relaxed);
                    there = person;
                }
                tx.send(Record::Frame(Arc::new(Frame { data: vec![], at: start + Duration::from_millis(ms), period: 1 }))).unwrap();
            }
            tx.send(Record::Stop).unwrap();
            drop(tx);
            encoded.join().unwrap()
        })
    }

    #[test]
    fn clips_are_never_too_long() {
        let app = app("length-test");
        let steady = |every: u64| (0..400).map(|i| (i * every, true)).collect::<Vec<_>>();
        let uneven: Vec<_> = (0..600).map(|i| (i * 66 + i % 3 * 20, true)).collect();
        // nobody in view for a while, several times
        let pauses: Vec<_> = (0..900).map(|i| (i * 66, i / 70 % 2 == 0)).collect();
        for (seconds, most) in [(10, 150), (11, 165)] {
            for frames in [steady(66), steady(70), steady(30), uneven.clone(), pauses.clone()] {
                let chunks = clip_ticks(&app, seconds, frames);
                let (n, ticks) = (chunks.iter().map(Vec::len).sum::<usize>(), chunks.iter().flatten().map(|d| u64::from(*d)).sum::<u64>());
                assert!(n <= most && ticks <= u64::from(seconds) * TIMESCALE, "{n} frames, {ticks} ticks");
                assert!(n > most * 3 / 4, "{n} frames");
            }
            assert_eq!(clip_ticks(&app, seconds, steady(66)).iter().map(Vec::len).sum::<usize>(), most);
        }
    }

    #[test]
    fn storage_limits_end_the_clip_and_nothing_else() {
        use std::sync::atomic::AtomicU64;
        const UNKNOWN: u64 = u64::MAX;
        let mut app = app("full-test");
        let free = Arc::new(AtomicU64::new(1 << 40));
        let f = free.clone();
        app.store = Store::with_free(&app.data.join("visits"), Box::new(move |_| match f.load(Relaxed) {
            UNKNOWN => Err(std::io::Error::other("no reading")),
            n => Ok(n),
        })).unwrap();
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        // one second and 400 kB
        let chunk = || {
            let (tx, rx) = mpsc::channel();
            tx.send(Ok((vec![crate::mp4::fake(400_000, 7, true, 90_000)], sets.clone()))).unwrap();
            Write::Chunk(rx)
        };
        // the free space before each chunk; returns the clip's length
        let clip = |id: i64, space: &[u64]| {
            app.store.add(Visit { id, end: None, people: 1, clip_seconds: None, saving: true, key: 0, start: 0 }).unwrap();
            let (tx, rx) = mpsc::channel();
            thread::scope(|s| {
                let app = &app;
                s.spawn(move || write_clips(app, &rx, &Backlog::default()).unwrap());
                tx.send(Write::Open(id)).unwrap();
                for n in space { free.store(*n, Relaxed); tx.send(chunk()).unwrap(); thread::sleep(Duration::from_millis(30)) }
                tx.send(Write::Close).unwrap();
                drop(tx);
            });
            app.store.update(id, |v| v.end = Some(id)).unwrap();
            let v = app.store.list().into_iter().find(|v| v.id == id).unwrap();
            assert!(!v.saving);
            let path = app.store.path(id).join("clip.mp4");
            assert_eq!(v.clip_seconds.is_some(), path.exists());
            if path.exists() { let f = crate::mp4::inspect(std::fs::File::open(&path).unwrap(), crate::mp4::Look::Full).unwrap().unwrap(); assert!(f.complete && Some(f.seconds) == v.clip_seconds) }
            v.clip_seconds
        };
        let (much, full) = (1 << 40, 300 << 20);
        assert_eq!(clip(1, &[much, much, UNKNOWN, much]), Some(2.0));
        let stopped = || app.capture.lock().unwrap().stopped;
        assert_eq!(stopped(), Some((1, Pause::Storage)));
        assert_eq!(app.store.list().len(), 1);
        assert_eq!(clip(2, &[much, full, much]), Some(1.0));
        assert_eq!(app.store.list().len(), 1, "the older visit made room");
        assert_eq!(clip(3, &[UNKNOWN]), None);
        assert_eq!(clip(4, &[much; 3]), Some(3.0));
        // six chunks so far; 1 MB a day has room for none, 3 MB for one more
        for (daily, seconds) in [(0, None), (1, None), (3, Some(1.0))] {
            app.settings.write().unwrap().daily_mb = daily;
            assert_eq!(clip(10 + i64::from(daily), &[much; 3]), seconds);
            assert_eq!(stopped(), Some((10 + i64::from(daily), Pause::DailyLimit)));
        }
        assert!(app.store.usage.recent(now_ms()) <= 3 << 20);
    }

    #[test]
    fn tells_why_nothing_is_recorded() {
        let app = app("reason-test");
        // what the recorder says after `n` frames of visit 7
        let recorder = |daily_mb, n, seen, stopped| {
            (app.settings.write().unwrap().daily_mb, app.settings.write().unwrap().max_clip) = (daily_mb, 10);
            *app.capture.lock().unwrap() = Capture { stopped, now: None };
            let (tx, rx) = mpsc::sync_channel(9999);
            let (chunk_tx, chunks) = mpsc::channel();
            let (write_tx, _writes) = mpsc::channel();
            let start = Instant::now();
            let frame = |i: u64, period| Record::Frame(Arc::new(Frame { data: vec![], at: start + Duration::from_millis(i * 66), period }));
            tx.send(frame(0, 1)).unwrap();
            tx.send(start_clip(&app, 7, 1)).unwrap();
            for i in 1..=n { tx.send(frame(i, 1)).unwrap() }
            drop(tx);
            record(&app, &rx, &chunk_tx, &write_tx, &AtomicI64::new(seen), &Backlog::default()).unwrap();
            drop(chunks);
            app.capture.lock().unwrap().now
        };
        let now = now_ms();
        assert_eq!(recorder(500, 20, now, Some((6, Pause::Storage))), Some((7, None)), "only the last visit had a problem");
        assert_eq!(recorder(500, 20, now - 60_000, None), Some((7, Some(Pause::Nobody))));
        assert_eq!(recorder(500, 200, now, None), Some((7, Some(Pause::ClipLimit))));
        assert_eq!(recorder(0, 20, now, None), Some((7, Some(Pause::DailyLimit))));
        assert_eq!(recorder(500, 20, now, Some((7, Pause::Storage))), Some((7, Some(Pause::Storage))));

        // what the website gets when nobody is there
        let (tx, _rx) = mpsc::sync_channel(9999);
        let seen = AtomicI64::new(0);
        let picture = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
        let status = |app: &App| {
            app.gate.set_settings(&app.settings.read().unwrap(), now_ms());
            Eyes::new(app, &tx, &seen).unwrap().see(&picture, &[], now_ms()).unwrap();
            let s = app.status.borrow().clone();
            assert!(!s.recording && s.visit.is_none());
            (s.pause, s.starts.is_some())
        };
        let set = |change: fn(&mut Settings)| { let mut s = Settings::default(); change(&mut s); *app.settings.write().unwrap() = s };
        set(|_| ());
        assert_eq!(status(&app), (None, false));
        set(|s| s.daily_mb = 0);
        assert_eq!(status(&app), (Some(Pause::DailyLimit), false));
        set(|s| s.armed = false);
        assert_eq!(status(&app), (Some(Pause::Off), false));
        // only the day before yesterday, so not now
        set(|s| {
            s.schedule.enabled = true;
            let today = (now_ms() / 86_400_000 + 3) as usize % 7;
            for (i, d) in s.schedule.days.iter_mut().enumerate() { (d.on, d.from, d.to) = (i == (today + 5) % 7, 60, 120) }
        });
        assert_eq!(status(&app), (Some(Pause::Schedule), true));
        set(|_| ());
        *app.setup.lock().unwrap() = Setup::walk(now_ms());
        assert_eq!(status(&app), (Some(Pause::Setup), false));
        let mut app = app;
        *app.setup.lock().unwrap() = Setup::Idle;
        app.store = Store::with_free(&app.data.join("visits"), Box::new(|_| Err(std::io::Error::other("no reading")))).unwrap();
        assert_eq!(status(&app), (Some(Pause::Storage), false));
        // too full, unless deleting old visits would help
        app.store = Store::with_free(&app.data.join("visits"), Box::new(|_| Ok(300 << 20))).unwrap();
        assert_eq!(status(&app), (Some(Pause::Storage), false));
        app.store.add(Visit { id: 1, end: Some(1), ..Visit::default() }).unwrap();
        std::fs::File::create(app.store.path(1).join("clip.mp4")).unwrap().set_len(5 << 20).unwrap();
        assert_eq!((status(&app), app.store.list().len()), ((None, false), 1));
        // a visit couldn't be stored
        app.store.failed();
        assert_eq!(status(&app), (Some(Pause::Storage), false));
        app.store.retry(Duration::from_secs(9));
        assert_eq!(status(&app), (Some(Pause::Storage), false), "too early to try again");
        app.store.retry(Duration::ZERO);
        assert_eq!(status(&app), (None, false));
        app.store.failed();
        assert_eq!(status(&app), (Some(Pause::Storage), false));
        assert_eq!(serde_json::to_value(app.status.borrow().clone()).unwrap()["pause"], "storage");
    }

    fn wait_for(what: &str, ready: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(20);
        while !ready() { assert!(Instant::now() < limit, "{what}"); thread::sleep(Duration::from_millis(2)) }
    }

    #[test]
    fn a_stalled_disk_limits_what_is_kept_in_memory() {
        let mut app = app("stall-test");
        // the disk hangs as long as this is held
        let disk = Arc::new(Mutex::new(()));
        let d = disk.clone();
        app.store = Store::with_free(&app.data.join("visits"), Box::new(move |_| { drop(d.lock().unwrap()); Ok(1 << 40) })).unwrap();
        for id in [1, 2] { app.store.add(Visit { id, people: 1, saving: true, ..Visit::default() }).unwrap(); }
        let (tx, rx) = mpsc::sync_channel(MAX_FRAMES);
        let (chunk_tx, chunks) = mpsc::channel::<ChunkJob>();
        let (write_tx, writes) = mpsc::channel();
        let (backlog, seen) = (Backlog::default(), AtomicI64::new(i64::MAX / 2));
        let pause = || app.capture.lock().unwrap().now.and_then(|n| n.1);
        thread::scope(|s| {
            let (app, backlog, seen) = (&app, &backlog, &seen);
            s.spawn(move || record(app, &rx, &chunk_tx, &write_tx, seen, backlog).unwrap());
            s.spawn(move || write_clips(app, &writes, backlog).unwrap());
            // in place of the encoders: one picture of 10 kB for each, marked with the visit
            s.spawn(move || for c in chunks {
                let samples = c.frames.iter().zip(&c.durations).enumerate().map(|(i, (f, d))| crate::mp4::fake(10_000, f.data[0], i == 0, *d)).collect();
                let encoded = Ok((samples, (vec![0x67, 66, 0, 31], vec![0x68, 1])));
                backlog.bytes.fetch_add(size(&encoded), Relaxed);
                backlog.raw.fetch_sub(1, Relaxed);
                let _ = c.reply.send(encoded);
            });
            let start = Instant::now();
            let mut n = 0;
            let mut film = |mark, seconds: u64| for _ in 0..seconds * 15 {
                n += 1;
                tx.send(Record::Frame(Arc::new(Frame { data: vec![mark], at: start + Duration::from_millis(n * 66), period: 1 }))).unwrap();
                wait_for("encoders", || backlog.raw.load(Relaxed) < 2);
                assert!(backlog.unwritten.load(Relaxed) <= MAX_UNWRITTEN);
            };
            film(1, 1);
            tx.send(Record::Start(1, 1, Some(600))).unwrap();
            film(1, 10);
            assert_eq!(pause(), None);
            let stalled = disk.lock().unwrap();
            // the settings are being changed, too
            let locked = app.settings.write().unwrap();
            film(1, 200);
            assert_eq!((backlog.unwritten.load(Relaxed), pause()), (MAX_UNWRITTEN, Some(Pause::Storage)));
            assert!(backlog.bytes.load(Relaxed) <= MAX_UNWRITTEN * CHUNK * 10_000);
            // the visit changes meanwhile
            tx.send(Record::Stop).unwrap();
            tx.send(Record::Start(2, 1, Some(600))).unwrap();
            film(2, 20);
            assert_eq!(pause(), Some(Pause::Storage));
            drop((stalled, locked));
            wait_for("the disk", || backlog.unwritten.load(Relaxed) == 0);
            film(2, 20);
            assert_eq!(pause(), None);
            // ends with the queues full
            wait_for("the disk", || backlog.unwritten.load(Relaxed) == 0);
            let stalled = disk.lock().unwrap();
            film(2, 100);
            tx.send(Record::Stop).unwrap();
            drop(tx);
            drop(stalled);
        });
        assert_eq!((backlog.raw.load(Relaxed), backlog.unwritten.load(Relaxed), backlog.bytes.load(Relaxed)), (0, 0, 0));
        let mut bytes = 0;
        for (id, seconds) in [(1, 55.0..80.0), (2, 60.0..90.0)] {
            let clip = std::fs::read(app.store.path(id).join("clip.mp4")).unwrap();
            let f = crate::mp4::inspect(std::fs::File::open(app.store.path(id).join("clip.mp4")).unwrap(), crate::mp4::Look::Full).unwrap().unwrap();
            assert!(f.complete && seconds.contains(&f.seconds), "{}", f.seconds);
            // nothing of the other visit
            assert!(clip.windows(500).step_by(500).filter(|w| w.iter().all(|b| *b == w[0])).all(|w| w[0] == id as u8 || w[0] == 0));
            bytes += clip.len() as u64;
        }
        let written = app.store.usage.recent(now_ms());
        assert!(written.abs_diff(bytes) < 2000, "{written} noted, {bytes} there");
    }

    #[test]
    fn encoders_that_fall_behind_are_reported() {
        let app = app("overload-test");
        let (tx, rx) = mpsc::sync_channel(9999);
        let (chunk_tx, chunks) = mpsc::channel();
        let (write_tx, _writes) = mpsc::channel();
        tx.send(small(0, 1)).unwrap();
        tx.send(Record::Start(7, 1, Some(600))).unwrap();
        for _ in 0..CHUNK * 20 { tx.send(small(0, 1)).unwrap() }
        drop(tx);
        record(&app, &rx, &chunk_tx, &write_tx, &AtomicI64::new(now_ms()), &Backlog::default()).unwrap();
        drop(chunk_tx);
        assert_eq!((chunks.iter().count(), app.capture.lock().unwrap().now), (MAX_WAITING, Some((7, Some(Pause::Overload)))));
    }

    #[test]
    fn large_chunks_count_by_their_size() {
        let b = Backlog::default();
        assert_eq!(b.full(), None);
        b.bytes.store(MAX_BYTES, Relaxed);
        assert_eq!(b.full(), Some(Pause::Storage));
    }

    #[test]
    fn the_status_goes_on_while_visits_wait_for_the_disk() {
        let app = app("busy-test");
        let seen = AtomicI64::new(0);
        let mut room = Room::new(&app, &seen);
        let (tx, rx) = mpsc::sync_channel(MAX_SEEN);
        let picture = Arc::new(Frame { data: vec![], at: Instant::now(), period: 1 });
        app.status.send_modify(|s| s.recording = true);
        // a change is being saved
        let locked = app.settings.write().unwrap();
        for i in 0..20 { let s = room.see(&person(), 1000 + i * 200); room.hand_over(&tx, picture.clone(), s).unwrap() }
        let status = || { let s = app.status.borrow(); (s.occupied, s.people.len(), s.recording, s.pause) };
        assert_eq!((status(), Arc::strong_count(&picture)), ((true, 1, true, None), 1 + MAX_SEEN));
        room.taken -= STALLED;
        for i in 20..400 { let s = room.see(&[], 1000 + i * 200); room.hand_over(&tx, picture.clone(), s).unwrap() }
        assert_eq!((status(), seen.load(Relaxed)), ((false, 0, false, Some(Pause::Storage)), 1000 + 19 * 200));
        drop(locked);
        // goes on, and the status is right again
        let (records, _rx) = mpsc::sync_channel(9);
        let mut w = Watcher::new(&app, &records).unwrap();
        for (f, s) in rx.try_iter().filter(|(_, s)| s.now < 1200) { w.see(&f, s).unwrap() }
        assert_eq!(status(), (false, 0, false, None));
        drop(rx);
        let s = room.see(&[], 99_000);
        assert!(room.hand_over(&tx, picture, s).is_err());
    }

    #[test]
    fn a_covered_camera_is_shown_and_reported_once() {
        let app = app("covered-test");
        let config = || crate::mail::Config { enabled: true, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), gap: 0, ..Default::default() };
        app.mail.save(config()).unwrap();
        let (tx, _rx) = mpsc::sync_channel(9999);
        let seen = AtomicI64::new(0);
        let mut eyes = Eyes::new(&app, &tx, &seen).unwrap();
        let start = Instant::now();
        let mut look = |second: u64, detail: f32, found: &[Detection]| {
            let now = 1_000_000 + second as i64 * 1000;
            let f = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: start + Duration::from_secs(second), period: app.gate.check(now) });
            let mut s = eyes.room.see(found, now);
            eyes.room.look(&mut s, detail, f.at);
            eyes.watcher.see(&f, s).unwrap();
            (app.status.borrow().covered, app.mail.view()["waiting"].as_u64().unwrap())
        };
        assert_eq!(look(0, 0.5, &[]), (None, 0));
        assert_eq!(look(1, 0.0, &[]), (None, 0));
        assert_eq!(look(11, 0.0, &[]), (Some(1_001_000), 0));
        assert_eq!(look(310, 0.0, &[]), (Some(1_001_000), 0));
        assert_eq!(look(311, 0.0, &[]), (Some(1_001_000), 1));
        // saving again without them cancels it for good, and once is enough
        app.mail.save(crate::mail::Config { covered: false, ..config() }).unwrap();
        app.mail.save(config()).unwrap();
        assert_eq!(look(900, 0.0, &[]).1, 0);
        // the room is back
        look(901, 0.5, &[]);
        assert_eq!(look(904, 0.5, &[]), (None, 0));
        // while recording is off, it is shown but not reported, and that time doesn't count
        let off = Settings { armed: false, ..Settings::default() };
        app.gate.set_settings(&off, 0);
        for s in [1000, 1010, 1400] { assert_eq!(look(s, 0.0, &[]).1, 0) }
        app.gate.set_settings(&Settings::default(), 0);
        assert_eq!([look(1401, 0.0, &[]), look(1700, 0.0, &[]), look(1701, 0.0, &[])], [(Some(2_000_000), 0), (Some(2_000_000), 0), (Some(2_000_000), 1)]);
        // someone who is seen ends it at once
        look(1702, 0.0, &person());
        assert_eq!(app.mail.notice(), Some((2_000_000, None)));
        assert_eq!(look(1705, 0.0, &person()).0, None);
        assert_eq!(app.mail.notice(), Some((2_000_000, Some(2_705_000))));
    }

    #[test]
    fn another_time_without_a_view_counts_by_itself() {
        let app = app("covered-test-2");
        app.mail.save(crate::mail::Config { enabled: true, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), gap: 0, ..Default::default() }).unwrap();
        let (tx, _rx) = mpsc::sync_channel(9);
        let mut w = Watcher::new(&app, &tx).unwrap();
        let start = Instant::now();
        let mut warn = |second: u64, since| { w.warn(Some(since), start + Duration::from_secs(second), true, second as i64); app.mail.notice() };
        // the pictures in between, with a view of the room, were left out
        assert_eq!([warn(0, 1), warn(200, 1), warn(300, 2), warn(599, 2)], [None; 4]);
        assert_eq!(warn(600, 2), Some((2, None)));
        assert_eq!(warn(700, 3), Some((2, Some(700))));
        assert_eq!(warn(1000, 3), Some((3, None)));
    }

    #[test]
    fn small_remainders_are_not_worth_a_clip() {
        assert!(worth_a_clip(500, 0) && worth_a_clip(500, 490 << 20));
        assert!(!worth_a_clip(500, 499 << 20) && !worth_a_clip(500, 900 << 20) && !worth_a_clip(0, 0));
    }

    #[test]
    fn gaps_are_not_stretched() {
        let t = Instant::now();
        let at = [t, t + Duration::from_millis(100), t + Duration::from_secs(9)];
        assert_eq!(durations(&at, at[2] + Duration::from_millis(50)), [9000, 6000, 4500]);
    }

    #[test]
    fn never_claims_to_record_without_space() {
        let mut app = app("claim-test");
        let (tx, _rx) = mpsc::sync_channel(9999);
        let seen = AtomicI64::new(0);
        let found = [Detection { class: 0, score: 0.9, bbox: [0.1, 0.1, 0.9, 0.5] }];
        // three pictures with a person; the recorder says that all is well
        let arrive = |app: &App| {
            let mut w = Eyes::new(app, &tx, &seen).unwrap();
            for i in 0..4 {
                let f = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
                w.see(&f, &found, now_ms() + i * 200).unwrap();
                let visit = app.status.borrow().visit;
                app.capture.lock().unwrap().now = visit.map(|v| (v, None));
            }
            let s = app.status.borrow().clone();
            assert!(s.visit.is_some() && app.store.list().len() == 1);
            (s.recording, s.pause)
        };
        for (free, expected) in [(Some(0), (false, Some(Pause::Storage))), (None, (false, Some(Pause::Storage))), (Some(1 << 40), (true, None))] {
            let dir = app.data.join("visits");
            std::fs::remove_dir_all(&dir).unwrap();
            app.store = Store::with_free(&dir, Box::new(move |_| free.ok_or_else(|| std::io::Error::other("no reading")))).unwrap();
            assert_eq!(arrive(&app), expected);
        }
        // the space ran out right after the last look at it
        let free = Arc::new(std::sync::atomic::AtomicU64::new(1 << 40));
        let f = free.clone();
        let dir = app.data.join("visits");
        std::fs::remove_dir_all(&dir).unwrap();
        app.store = Store::with_free(&dir, Box::new(move |_| Ok(f.load(Relaxed)))).unwrap();
        let mut w = Eyes::new(&app, &tx, &seen).unwrap();
        for i in 0..4 {
            let f = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
            w.see(&f, if i == 0 { &[] } else { &found }, now_ms() + i * 200).unwrap();
            if i == 0 { assert_eq!(app.status.borrow().pause, None); free.store(0, Relaxed) }
        }
        assert!(app.status.borrow().visit.is_some() && app.status.borrow().pause == Some(Pause::Storage));
        drop(w);
        // the usage log can't be written, from the start or just before the visit
        for early in [true, false] {
            let dir = app.data.join("visits");
            std::fs::remove_dir_all(&dir).unwrap();
            let log = dir.join("usage.log");
            let mode = |m| { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&log, std::fs::Permissions::from_mode(m)).unwrap() };
            let open = || Store::with_free(&dir, Box::new(|_| Ok(1 << 40))).unwrap();
            app.store = open();
            assert!(!app.store.troubled());
            mode(0o400);
            if early { app.store = open(); }
            assert_eq!(app.store.troubled(), early);
            assert_eq!(arrive(&app), (false, Some(Pause::Storage)));
            mode(0o600);
            app.store.retry(Duration::ZERO);
            let id = app.store.list()[0].id;
            app.store.update(id, |v| (v.end, v.saving) = (Some(i64::MAX), false)).unwrap();
            assert!(!app.store.troubled() && app.store.delete(id).unwrap());
            assert_eq!(arrive(&app), (true, None));
        }
        // other files can be written, but not the usage log
        let log = app.data.join("visits/usage.log");
        let mode = |m| { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&log, std::fs::Permissions::from_mode(m)).unwrap() };
        mode(0o400);
        app.store.failed();
        app.store.retry(Duration::ZERO);
        assert!(app.store.troubled());
        mode(0o600);
        app.store.retry(Duration::ZERO);
        assert!(!app.store.troubled());
    }

    /// A clip of two seconds that isn't finished.
    fn two_seconds(app: &App, id: i64) -> Clip {
        let folder = app.store.folder(id).unwrap().unwrap();
        let mut writer = Mp4Writer::new(&folder.path().join("clip.mp4"), 1280, 720);
        for _ in 0..2 { writer.write_chunk(&[crate::mp4::fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        Clip { id, folder, writer, stopped: false, mailed: false }
    }

    #[test]
    fn a_clip_that_cannot_be_finished_stays_pending() {
        use std::os::unix::fs::PermissionsExt;
        let app = app("pending-test");
        app.mail.save(crate::mail::Config { enabled: true, gap: 0, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        let sent = || std::fs::read_dir(app.data.join("outbox")).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with("-b.json")).count();
        let add = |id| { app.store.add(Visit { id, end: Some(id), saving: true, ..Visit::default() }).unwrap(); app.mail.arrived(id).unwrap(); };
        for id in 1..=3 { add(id) }
        let state = |id| { let v = app.store.list().into_iter().find(|v| v.id == id).unwrap(); (v.clip_seconds, v.saving) };
        close(&app, two_seconds(&app, 1));
        assert!(state(1) == (Some(2.0), false) && !app.store.troubled());
        // failed, but repairing works
        let mut c = two_seconds(&app, 2);
        c.writer.break_file();
        close(&app, c);
        assert!(state(2) == (Some(2.0), false) && app.store.troubled() && sent() == 2);
        // a failed sync isn't forgotten, although everything looks right; the
        // rewritten file replaces the one that may not be on the disk
        use std::os::unix::fs::MetadataExt;
        add(4);
        let mut c = two_seconds(&app, 4);
        let file = app.store.path(4).join("clip.mp4");
        let first = std::fs::metadata(&file).unwrap().ino();
        c.writer.fail_sync();
        close(&app, c);
        assert!(state(4) == (Some(2.0), false) && sent() == 3 && std::fs::metadata(&file).unwrap().ino() != first);
        // and stays pending if that can't be written
        add(5);
        let mut c = two_seconds(&app, 5);
        c.writer.fail_sync();
        let block = app.store.path(5).join("clip.tmp");
        std::fs::create_dir(&block).unwrap();
        close(&app, c);
        assert!(state(5) == (None, true) && !app.store.delete(5).unwrap());
        for _ in 0..2 { assert!(!Store::recovered(&app.data.join("visits"), u64::MAX).unwrap().has_clip(5)) }
        std::fs::remove_dir(&block).unwrap();
        for _ in 0..2 { assert!(Store::recovered(&app.data.join("visits"), u64::MAX).unwrap().has_clip(5)) }
        // that fails too
        let mut c = two_seconds(&app, 3);
        c.writer.break_file();
        let mode = |m| std::fs::set_permissions(app.store.path(3).join("clip.mp4"), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0);
        close(&app, c);
        assert!(state(3) == (None, true) && !app.store.has_clip(3) && !app.store.delete(3).unwrap() && sent() == 3);
        mode(0o600);
        let store = Store::recovered(&app.data.join("visits"), u64::MAX).unwrap();
        assert!(store.has_clip(3) && store.has_clip(2));
    }

    #[test]
    fn a_start_queues_clips_the_last_stop_prevented() {
        let data = app("resume-test").data;
        let clips = || std::fs::read_dir(data.join("outbox")).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with("-b.json")).count();
        let on = crate::mail::Config { enabled: true, gap: 15, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() };
        let start = || { let a = App::open(data.clone()).unwrap(); a.recover(); a };
        let a = start();
        a.mail.save(on.clone()).unwrap();
        let now = now_ms();
        // reported; within the gap; reported, but too long ago
        for (id, reported) in [(now - 49 * 3_600_000, true), (now - 60_000, true), (now - 30_000, false)] {
            a.store.add(Visit { id, saving: true, ..Visit::default() }).unwrap();
            assert_eq!(a.mail.arrived(id).unwrap(), reported);
            drop(two_seconds(&a, id));
        }
        // the power went off before any clip was complete
        assert_eq!(clips(), 0);
        drop(a);
        for _ in 0..2 { start(); assert_eq!(clips(), 1); }
        let job = data.join("outbox").join(format!("{}-b.json", now - 60_000));
        // interrupted between queueing it and taking note of that
        let note = data.join("visits").join((now - 60_000).to_string()).join("mail.json");
        let noted = std::fs::read_to_string(&note).unwrap();
        std::fs::write(&note, noted.replace("true", "false")).unwrap();
        start();
        assert!(job.exists() && clips() == 1 && std::fs::read_to_string(&note).unwrap() == noted);
        // sent, or cancelled
        std::fs::remove_file(&job).unwrap();
        start();
        assert_eq!(clips(), 0);
        std::fs::write(&note, noted.replace("true", "false")).unwrap();
        let a = start();
        assert_eq!(clips(), 1);
        a.mail.save(crate::mail::Config { enabled: false, ..on.clone() }).unwrap();
        a.mail.save(on).unwrap();
        drop(a);
        start();
        assert_eq!(clips(), 0);
    }

    #[test]
    #[ignore]
    fn works_on_a_full_disk() {
        use std::{cell::Cell, os::fd::AsRawFd};
        use crate::small_disk::{self, SIZE};
        // a disk of its own; nothing is written unless it gets one
        let disk = small_disk::new().unwrap_or_else(|why| panic!("{why}"));
        let data = PathBuf::from(format!("/proc/self/fd/{}", disk.as_raw_fd()));
        // pretends to have space, so that writing itself fails
        let open = || { let mut a = App::open(data.clone()).unwrap(); a.store = Store::with_free(&data.join("visits"), Box::new(|_| Ok(1 << 40))).unwrap(); a };
        // hardly more than the disk holds, even if nothing stopped it
        let video = Cell::new(SIZE + 1_200_000);
        let record = |app: &App, id: i64, chunks: usize| {
            app.store.add(Visit { id, saving: true, ..Visit::default() }).unwrap();
            let (tx, rx) = mpsc::sync_channel(9999);
            tx.send(Write::Open(id)).unwrap();
            for _ in 0..chunks {
                let mut left = video.get();
                let bytes = small_disk::media(&mut left, 400_000).expect("more video than the disk is meant to get");
                video.set(left);
                let (reply, chunk) = mpsc::channel();
                reply.send(Ok((vec![Sample { data: bytes, key: true, duration: 90_000 }], (vec![0x67, 66, 0, 31], vec![0x68, 1])))).unwrap();
                tx.send(Write::Chunk(chunk)).unwrap();
            }
            tx.send(Write::Close).unwrap();
            drop(tx);
            write_clips(app, &rx, &Backlog::default()).unwrap();
            app.store.update(id, |v| v.end = Some(id)).unwrap();
            app.store.list().into_iter().find(|v| v.id == id).unwrap().clip_seconds
        };
        let app = open();
        let seconds = record(&app, 1, 21).unwrap();
        assert!(seconds > 5.0 && seconds < 21.0 && app.store.troubled() && app.capture.lock().unwrap().stopped == Some((1, Pause::Storage)));
        let used = app.store.usage.recent(now_ms());
        assert!(used >= std::fs::metadata(app.store.path(1).join("clip.mp4")).unwrap().len());
        drop(app);
        // not one byte left
        let filler = data.join("filler");
        let mut f = std::fs::File::create_new(&filler).unwrap();
        let (_, why) = small_disk::fill(&mut f, SIZE);
        assert_eq!(why, Some(std::io::ErrorKind::StorageFull), "the disk wasn't full");
        std::fs::remove_file(data.join("visits/check")).unwrap_err();

        let app = App::open(data.clone()).unwrap();
        let (tx, _rx) = mpsc::sync_channel(9999);
        let seen = AtomicI64::new(0);
        let picture = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
        let see = |app: &App| { Eyes::new(app, &tx, &seen).unwrap().see(&picture, &[], now_ms()).unwrap(); app.status.borrow().pause };
        assert_eq!(see(&app), Some(Pause::Storage));
        assert!(app.store.usage.recent(now_ms()) >= used && app.store.list()[0].clip_seconds == Some(seconds));
        let app = open();
        assert!(app.store.add(Visit { id: 2, ..Visit::default() }).is_err() && !app.store.path(2).exists());
        app.store.retry(Duration::ZERO);
        assert_eq!(see(&app), Some(Pause::Storage));
        // works again by itself
        std::fs::remove_file(&filler).unwrap();
        app.store.delete(1).unwrap();
        app.store.retry(Duration::ZERO);
        assert_eq!(see(&app), None);
        assert_eq!(record(&app, 3, 2), Some(2.0));
        assert!(app.store.usage.recent(now_ms()) >= used + 800_000, "deleted video still counts");
    }

    #[test]
    fn uncertain_settings_are_in_effect_but_record_nothing() {
        use crate::files::{Unsynced, broken};
        let app = app("unsure-test");
        let edit = |base: &str, changes: &str| serde_json::from_str::<Edit>(&format!(r#"{{"base":{base},"changes":{changes}}}"#)).unwrap();
        let file = || Settings::load(&app.data.join("settings.json")).unwrap();
        let shown = || {
            let (tx, _rx) = mpsc::sync_channel(9999);
            let picture = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
            Eyes::new(&app, &tx, &AtomicI64::new(0)).unwrap().see(&picture, &[], now_ms()).unwrap();
            app.status.borrow().pause
        };
        let period = app.gate.check(now_ms());
        assert!(period % 2 == 1 && shown().is_none());
        broken::set(&app.data, true);
        let e = app.save_settings(&edit(r#"{"max_clip":60}"#, r#"{"max_clip":77}"#));
        assert!(matches!(e, Err(NotSaved::Failed(e)) if e.is::<Unsynced>()));
        // the same everywhere
        assert!(app.settings.read().unwrap().max_clip == 77 && file().max_clip == 77);
        assert!(app.gate.check(now_ms()).is_multiple_of(2) && shown() == Some(Pause::Storage));
        // no other change until that is certain, also not the way back
        assert!(app.save_settings(&edit(r#"{"max_clip":77}"#, r#"{"max_clip":60}"#)).is_err());
        assert!(app.settings.read().unwrap().max_clip == 77 && file().max_clip == 77);
        app.recover();
        assert!(app.gate.check(now_ms()).is_multiple_of(2));
        broken::set(&app.data, false);
        app.recover();
        assert!(app.gate.check(now_ms()) > period && app.gate.check(now_ms()) % 2 == 1 && shown().is_none());
        // not saved at all: nothing changes
        std::fs::create_dir(app.data.join("settings.tmp")).unwrap();
        let e = app.save_settings(&edit(r#"{"max_clip":77}"#, r#"{"max_clip":60}"#));
        assert!(matches!(e, Err(NotSaved::Failed(e)) if !e.is::<Unsynced>()));
        assert!(app.settings.read().unwrap().max_clip == 77 && file().max_clip == 77 && app.gate.check(now_ms()) % 2 == 1);
    }

    #[test]
    fn a_clip_email_that_could_not_be_queued_is_tried_again() {
        let app = app("requeue-test");
        app.mail.save(crate::mail::Config { enabled: true, gap: 0, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        let id = now_ms();
        app.store.add(Visit { id, end: Some(id), saving: true, ..Visit::default() }).unwrap();
        app.mail.arrived(id).unwrap();
        let outbox = app.data.join("outbox");
        let clip = || outbox.join(format!("{id}-b.json")).exists();
        // in the way of the new file
        std::fs::create_dir(outbox.join(format!("{id}-b.tmp"))).unwrap();
        close(&app, two_seconds(&app, id));
        assert!(app.store.has_clip(id) && !clip());
        app.recover();
        assert!(!clip() && app.requeue.lock().unwrap().0 == 1);
        std::fs::remove_dir(outbox.join(format!("{id}-b.tmp"))).unwrap();
        app.recover();
        assert!(!clip(), "waits a minute");
        app.requeue.lock().unwrap().1 = Some(Instant::now());
        app.recover();
        assert!(clip() && *app.requeue.lock().unwrap() == (0, None));
        // only once
        std::fs::remove_file(outbox.join(format!("{id}-b.json"))).unwrap();
        app.recover();
        assert!(!clip());
    }

    /// Fails after the last byte, with nothing to tell how much that was.
    #[test]
    fn an_unknown_remainder_is_kept_until_it_is_counted() {
        use std::sync::atomic::Ordering::Relaxed;
        let app = app("remainder-test");
        app.store.add(Visit { id: 1, end: Some(1), saving: true, ..Visit::default() }).unwrap();
        let file = app.store.path(1).join("clip.mp4");
        // the start of what would come next
        let mut longer = two_seconds(&app, 1);
        let before = std::fs::metadata(&file).unwrap().len();
        longer.writer.write_chunk(&[crate::mp4::fake(4000, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        let next = std::fs::read(&file).unwrap()[before as usize..].to_vec();
        std::fs::remove_file(&file).unwrap();
        let c = two_seconds(&app, 1);
        let now = now_ms();
        let ticket = app.store.usage.reserve(now, 5000, u64::MAX, 1, before as i64).unwrap_or_else(|_| panic!());
        std::io::Write::write_all(&mut std::fs::File::options().append(true).open(&file).unwrap(), &next[..1234]).unwrap();
        app.store.usage.fail_sync_after.store(0, Relaxed);
        std::fs::create_dir(app.data.join("visits/usage.tmp")).unwrap();
        assert!(app.store.usage.settle_part(ticket, 1234, now).is_err());
        close(&app, c);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), before + 1234, "the only proof");
        assert!(!app.store.has_clip(1));
        std::fs::remove_dir(app.data.join("visits/usage.tmp")).unwrap();
        app.store.usage.fail_sync_after.store(u64::MAX, Relaxed);
        app.recover();
        assert!(app.store.has_clip(1));
        let copy = std::fs::metadata(&file).unwrap().len();
        assert!(copy == before && app.store.usage.recent(now_ms()) == 1234 + copy);
    }

    #[test]
    fn the_daily_limit_never_costs_an_old_visit() {
        let mut app = app("order-test");
        app.store = Store::with_free(&app.data.join("visits"), Box::new(|_| Ok(0))).unwrap();
        for id in 1..=2 { app.store.add(Visit { id, end: Some(id), ..Visit::default() }).unwrap(); }
        let record = |app: &App| {
            app.store.add(Visit { id: 3, saving: true, ..Visit::default() }).unwrap();
            let (tx, rx) = mpsc::sync_channel(9999);
            let (reply, chunk) = mpsc::channel();
            reply.send(Ok((vec![crate::mp4::fake(400_000, 7, true, 90_000)], (vec![0x67, 66, 0, 31], vec![0x68, 1])))).unwrap();
            for w in [Write::Open(3), Write::Chunk(chunk), Write::Close] { tx.send(w).unwrap() }
            drop(tx);
            write_clips(app, &rx, &Backlog::default()).unwrap();
            app.capture.lock().unwrap().stopped.unwrap().1
        };
        app.settings.write().unwrap().daily_mb = 0;
        assert_eq!(record(&app), Pause::DailyLimit);
        assert_eq!(app.store.list().iter().map(|v| v.id).collect::<Vec<_>>(), [3, 2, 1]);
        // allowed, but there is no room even without them; that costs nothing of the daily limit
        app.settings.write().unwrap().daily_mb = 500;
        app.store.update(3, |v| (v.end, v.saving) = (None, false)).unwrap();
        app.store.update(3, |v| v.saving = true).unwrap();
        *app.capture.lock().unwrap() = Default::default();
        let (tx, rx) = mpsc::channel();
        let (reply, chunk) = mpsc::channel();
        reply.send(Ok((vec![crate::mp4::fake(400_000, 7, true, 90_000)], (vec![0x67, 66, 0, 31], vec![0x68, 1])))).unwrap();
        for w in [Write::Open(3), Write::Chunk(chunk), Write::Close] { tx.send(w).unwrap() }
        drop(tx);
        write_clips(&app, &rx, &Backlog::default()).unwrap();
        assert_eq!(app.capture.lock().unwrap().stopped.unwrap().1, Pause::Storage);
        assert_eq!(app.store.usage.recent(now_ms()), 0);
    }
}
