//! Camera -> detection, live JPEGs and clips. Runs on its own threads:
//! capture, detection, live view, recorder, two encoders and the clip writer.

use crate::{
    Result,
    camera::Camera,
    convert::{Chroma, JpegEncoder, draw_boxes, yuyv_to_planar_420, yuyv_to_rgb_average},
    detect::{Detection, Detector},
    gate::{Gate, Period, Stamp, allowed},
    mail::{CLIP_SECONDS, Mail},
    mp4::{Mp4Writer, Sample, TIMESCALE, sample_from_annex_b, sync_dir},
    settings::{Settings, write_atomic},
    setup::Setup,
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
use std::sync::{Arc, Mutex, RwLock, mpsc};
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
/// Chunks waiting for an encoder before new ones are dropped.
const MAX_WAITING: usize = 6;
/// Recording pauses when nobody has been seen for this long.
const PAUSE_AFTER_MS: i64 = 5000;
const BITRATE: u32 = 2_000_000;
/// Space for what is written along with a chunk, such as pictures.
const SPARE: u64 = 1 << 20;
/// Two seconds of video that is hard to encode.
const NEXT_CHUNK: u64 = BITRATE as u64 / 2 + SPARE;
/// How often to find out whether storage works again after a failure.
const RETRY: Duration = Duration::from_secs(30);
/// A snapshot must be this much better to replace the last one, to spare the flash storage.
const BETTER: f32 = 0.03;

#[derive(Debug, Clone, Default, Serialize)]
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
    /// Too little free space, or it can't be found out or written to.
    Storage,
}

/// What the recorder and the clip writer are doing.
#[derive(Default)]
pub struct Capture {
    /// The visit whose clip can't go on, and why.
    stopped: Option<(i64, Pause)>,
    /// The visit being recorded, and why it isn't right now.
    now: Option<(i64, Option<Pause>)>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub occupied: bool,
    /// When `occupied` last changed (ms since 1970); 0 until the first change.
    pub since: i64,
    pub people: Vec<Person>,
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
}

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
            data,
        };
        app.mail.resume(&app.store.list(), now_ms());
        Ok(app)
    }

    /// Repairs clips, which can take a while, and sends those that had to wait.
    /// Call it now and then.
    pub fn recover(&self) {
        let daily = daily_bytes(&self.settings.read().unwrap());
        let ready = self.store.recover(daily);
        self.mail.resume(&self.store.list().into_iter().filter(|v| ready.contains(&v.id)).collect::<Vec<_>>(), now_ms());
    }

    fn clip_ready(&self, id: i64) {
        if let Err(e) = self.mail.clip_ready(id) { eprintln!("can't queue the clip of visit {id}: {e}") }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

struct Frame { data: Vec<u8>, at: Instant, period: Period }

enum Record { Frame(Arc<Frame>), Start(i64, Period), Stop }

/// Encoded chunk, or an error.
type Encoded = Result<(Vec<Sample>, (Vec<u8>, Vec<u8>))>;
struct ChunkJob { frames: Vec<Arc<Frame>>, durations: Vec<u32>, reply: mpsc::Sender<Encoded> }
enum Write { Open(i64), Chunk(mpsc::Receiver<Encoded>), Close }

/// Runs until something fails (`Err`) or `app.stop` is set (`Ok`).
pub fn run(app: Arc<App>, tflite: String, model: String, device: String) -> Result<()> {
    let (failed_tx, failed) = mpsc::channel::<String>();
    let last_seen = Arc::new(AtomicI64::new(0));
    let waiting = Arc::new(AtomicUsize::new(0));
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
    let (record_tx, record_rx) = mpsc::channel::<Record>();
    let (chunk_tx, chunk_rx) = mpsc::channel::<ChunkJob>();
    let (write_tx, write_rx) = mpsc::channel::<Write>();
    let chunk_rx = Arc::new(Mutex::new(chunk_rx));

    for name in ["encoder 1", "encoder 2"] {
        let (rx, waiting) = (chunk_rx.clone(), waiting.clone());
        start(name, Box::new(move || encode(&rx, &waiting)))?;
    }
    { let app = app.clone(); start("clip writer", Box::new(move || write_clips(&app, &write_rx)))?; }
    { let (app, seen, waiting) = (app.clone(), last_seen.clone(), waiting.clone());
      start("recorder", Box::new(move || record(&app, &record_rx, &chunk_tx, &write_tx, &seen, &waiting)))?; }
    { let app = app.clone(); start("live view", Box::new(move || live(&app, &live_rx)))?; }
    { let (app, tx) = (app.clone(), record_tx.clone());
      start("detection", Box::new(move || detect(&app, &detect_rx, &tx, &last_seen, &tflite, &model)))?; }
    start("camera", Box::new(move || {
        let mut cam = Camera::open(&device, WIDTH as u32, HEIGHT as u32, 30)?;
        let mut stamp = Stamp::new(cam.buffers());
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
            if to_record && record_tx.send(Record::Frame(frame)).is_err() { break }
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

fn detect(app: &App, frames: &mpsc::Receiver<Arc<Frame>>, record: &mpsc::Sender<Record>, last_seen: &AtomicI64, tflite: &str, model: &str) -> Result<()> {
    let mut det = Detector::new(tflite, model)?;
    let (w, h) = (det.width(), det.height());
    let mut watcher = Watcher::new(app, record, last_seen)?;
    for f in frames {
        yuyv_to_rgb_average(&f.data, WIDTH, HEIGHT, det.input(), w, h);
        let found = det.run(0.1)?;
        watcher.see(&f, &found, now_ms())?;
    }
    // the camera has closed
    watcher.finish();
    Ok(())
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
}

/// Turns detections into visits and the room's status.
struct Watcher<'a> {
    app: &'a App,
    record: &'a mpsc::Sender<Record>,
    last_seen: &'a AtomicI64,
    enc: JpegEncoder,
    /// For the live status, which goes on during pauses.
    presence: Presence,
    evidence: Evidence,
    /// Temperature, free space, and what would stop a new clip.
    slow_values: (Instant, f64, Option<u64>, Option<Pause>),
    last_save: Instant,
    last_problem: Option<Instant>,
}

impl<'a> Watcher<'a> {
    fn new(app: &'a App, record: &'a mpsc::Sender<Record>, last_seen: &'a AtomicI64) -> Result<Self> {
        Ok(Self {
            app, record, last_seen, enc: JpegEncoder::new(85, Chroma::Half)?,
            presence: Presence::default(), evidence: Evidence::default(),
            slow_values: (Instant::now() - Duration::from_secs(60), 0.0, None, None), last_save: Instant::now(), last_problem: None,
        })
    }

    /// Takes the detections of one picture.
    fn see(&mut self, f: &Arc<Frame>, found: &[Detection], now: i64) -> Result<()> {
        let app = self.app;
        let settings = app.settings.read().unwrap().clone();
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
        let planned = settings.armed && settings.schedule.active(now);
        self.presence.update(now, people.iter().any(|p| !p.ignored), settings.empty_after);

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
            // before the first piece of video is refused, too
            else { capture.and_then(|c| c.1).or(blocked) };
        app.status.send_modify(|s| {
            if s.occupied != self.presence.occupied || s.since == 0 { s.since = now }
            s.occupied = self.presence.occupied;
            s.people = people;
            s.visit = visit;
            s.recording = capture.is_some() && pause.is_none();
            s.pause = pause;
            s.visits = app.store.changes();
            s.starts = if settings.armed && !planned { settings.schedule.next_start(now) } else { None };
            (s.temperature, s.free_mb) = (self.slow_values.1, self.slow_values.2);
        });
        Ok(())
    }

    /// Starts, continues or ends a visit. Only for pictures that may be stored.
    fn record_visit(&mut self, f: &Arc<Frame>, people: &[Person], settings: &Settings, now: i64) -> Result<()> {
        let app = self.app;
        let boxes: Vec<[f32; 4]> = people.iter().filter(|p| !p.ignored).map(|p| p.bbox).collect();
        let best = people.iter().filter(|p| !p.ignored).map(|p| p.score).fold(0.0, f32::max);
        let count = boxes.len();
        if count > 0 { self.last_seen.store(now, Relaxed) }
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
                self.record.send(Record::Start(id, f.period))?;
                e.running = Some(Running { crowd: Crowd::new(now, visit.people), visit, best: 0.0, reported });
            }
            None => {}
        }
        let Some(r) = &mut e.running else { return Ok(()) };
        let id = r.visit.id;
        // keep the clearest picture of the first ten seconds
        if best > r.best + BETTER && now - r.visit.start < 10_000 {
            r.best = best;
            let dir = app.store.path(id);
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
    waiting: &'a AtomicUsize,
    budget: Budget,
    dropped: usize,
}

impl Chunks<'_> {
    /// `end`: when the last frame stops being shown.
    fn send(&mut self, mut frames: Vec<Arc<Frame>>, end: Instant) -> Result<()> {
        if frames.is_empty() { return Ok(()) }
        if self.waiting.load(Relaxed) >= MAX_WAITING {
            self.dropped += 1;
            eprintln!("encoders too slow: dropped {} chunks so far", self.dropped);
            return Ok(());
        }
        let times: Vec<Instant> = frames.iter().map(|f| f.at).collect();
        let mut durations = durations(&times, end);
        let fit = self.budget.take(&durations);
        frames.truncate(fit);
        durations.truncate(fit);
        if fit == 0 { return Ok(()) }
        self.waiting.fetch_add(1, Relaxed);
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

/// Keeps the last seconds in memory and turns visits into chunks.
fn record(app: &App, rx: &mpsc::Receiver<Record>, encoders: &mpsc::Sender<ChunkJob>, writer: &mpsc::Sender<Write>, last_seen: &AtomicI64, waiting: &AtomicUsize) -> Result<()> {
    let mut before: VecDeque<Arc<Frame>> = VecDeque::new();
    let mut chunk: Vec<Arc<Frame>> = vec![];
    // the visit being recorded
    let mut visit = None;
    // which limit it is if the budget is used up
    let mut limit = Pause::ClipLimit;
    let mut period = 0;
    let mut chunks = Chunks { encoders, writer, waiting, budget: Budget::default(), dropped: 0 };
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
                let now = {
                    let mut c = app.capture.lock().unwrap();
                    c.now = visit.map(|v| (v, match c.stopped {
                        Some((id, why)) if id == v => Some(why),
                        _ if chunks.budget.is_empty() => Some(limit),
                        _ => (now_ms() - last_seen.load(Relaxed) >= PAUSE_AFTER_MS).then_some(Pause::Nobody),
                    }));
                    c.now
                };
                if !allowed(period) { continue }
                if matches!(now, Some((_, None))) {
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
            Record::Start(id, from) => {
                writer.send(Write::Open(id)).map_err(|_| "clip writer is gone")?;
                // recording may have paused since this visit started
                visit = (from == period).then_some(id);
                let (max_clip, daily_mb) = { let s = app.settings.read().unwrap(); (s.max_clip, s.daily_mb) };
                let worth = worth_a_clip(daily_mb, app.store.usage.recent(now_ms()));
                limit = if worth { Pause::ClipLimit } else { Pause::DailyLimit };
                chunks.budget = if worth { Budget::new(max_clip) } else {
                    eprintln!("visit {id}: no clip, the daily limit is reached");
                    Budget::default()
                };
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

fn encode(jobs: &Mutex<mpsc::Receiver<ChunkJob>>, waiting: &AtomicUsize) -> Result<()> {
    let mut enc = encoder()?;
    let mut planar = vec![0; WIDTH * HEIGHT * 3 / 2];
    loop {
        let job = jobs.lock().map_err(|_| "other encoder panicked")?.recv();
        let Ok(mut job) = job else { return Ok(()) };
        let encoded = encode_chunk(&mut enc, &mut planar, &mut job);
        waiting.fetch_sub(1, Relaxed);
        let _ = job.reply.send(encoded);
    }
}

struct Clip { id: i64, writer: Mp4Writer, stopped: bool, mailed: bool }

/// Why a clip can't go on.
type Stopped = (Pause, crate::Error);

/// Writes a chunk if the daily limit and the free space allow it.
fn write_chunk(app: &App, id: i64, w: &mut Mp4Writer, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> std::result::Result<(), Stopped> {
    let storage = |e| (Pause::Storage, e);
    let part = w.prepare(samples, sets).map_err(storage)?;
    let now = now_ms();
    let limit = daily_bytes(&app.settings.read().unwrap());
    let size = part.size();
    if !app.store.room_for(size + SPARE) { return Err(storage("there isn't enough free space".into())) }
    let ticket = app.store.usage.reserve(now, size, limit, id, w.size() as i64).map_err(|e| match e {
        Refused::Limit => (Pause::DailyLimit, "the daily limit is reached".into()),
        Refused::Failed(e) => { app.store.failed(); storage(e) }
    })?;
    match w.append(part) {
        Ok(_) => app.store.usage.settle(ticket, size),
        Err((written, e)) => {
            // first, as the clip tells what was written until then
            app.store.usage.settle(ticket, written);
            w.trim();
            app.store.failed();
            return Err(storage(e));
        }
    }
    app.store.worked();
    Ok(())
}

/// A clip that can't go on keeps what it has; the next visit tries again.
fn write_clips(app: &App, rx: &mpsc::Receiver<Write>) -> Result<()> {
    let mut clip: Option<Clip> = None;
    for msg in rx {
        match msg {
            Write::Open(id) => {
                let writer = Mp4Writer::new(&app.store.path(id).join("clip.mp4"), WIDTH as u16, HEIGHT as u16);
                clip = Some(Clip { id, writer, stopped: false, mailed: false });
            }
            Write::Chunk(encoded) => {
                let (samples, sets) = encoded.recv()??;
                let Some(c) = clip.as_mut().filter(|c| !c.stopped) else { continue };
                if let Err((why, e)) = write_chunk(app, c.id, &mut c.writer, &samples, &sets) {
                    eprintln!("the clip of visit {} ends early: {e}", c.id);
                    c.stopped = true;
                    app.capture.lock().unwrap().stopped = Some((c.id, why));
                }
                if !c.mailed && c.writer.seconds() >= CLIP_SECONDS {
                    match c.writer.sync().and_then(|_| Ok(sync_dir(&app.store.path(c.id))?)) {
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
fn close(app: &App, Clip { id, writer, .. }: Clip) {
    let path = app.store.path(id);
    app.store.shared.set_early(id, None);
    let finished = writer.finish().and_then(|seconds| {
        app.store.usage.flush();
        // what can't be played is kept for a rescue by hand
        let clip = path.join("clip.mp4");
        if std::fs::metadata(&clip).is_ok_and(|m| m.len() == 0) { let _ = std::fs::remove_file(&clip); }
        sync_dir(&path)?;
        Ok(seconds)
    });
    let stored = match finished {
        Ok(seconds) => {
            let seconds = (seconds > 0.0).then_some(seconds);
            if let Err(e) = app.store.update(id, |v| (v.clip_seconds, v.saving) = (seconds, false)) { eprintln!("can't save visit {id}: {e}") }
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
        std::fs::write(crate::test_dir().join("clip-test-short.mp4"), crate::mp4::first_seconds(&path, 3.0, None).unwrap().unwrap()).unwrap();
    }

    fn app(name: &str) -> App {
        let data = crate::test_dir().join(name);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let settings = Settings::default();
        let store = Store::recovered(&data.join("visits"), u64::MAX).unwrap();
        App {
            gate: Gate::new(&settings), settings: settings.into(), mail: Mail::open(&data, store.shared.clone()).unwrap(), store,
            setup: Default::default(), data, status: watch::channel(Status::default()).0, live: watch::channel(Default::default()).0, capture: Default::default(), stop: Default::default(),
        }
    }
    fn small(mark: u8, period: Period) -> Record { Record::Frame(Arc::new(Frame { data: vec![mark], at: Instant::now(), period })) }
    /// The marks of all frames that would be saved, per chunk, and the number of clips.
    fn saved(app: &App, messages: Vec<Record>) -> (Vec<Vec<u8>>, usize) {
        let (tx, rx) = mpsc::channel();
        let (chunk_tx, chunks) = mpsc::channel();
        let (write_tx, writes) = mpsc::channel();
        for m in messages { tx.send(m).unwrap() }
        drop(tx);
        record(app, &rx, &chunk_tx, &write_tx, &AtomicI64::new(now_ms()), &AtomicUsize::new(0)).unwrap();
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
        m.push(Record::Start(now_ms(), 1));
        m.extend(run(2, 1, 5));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m).0.concat(), [vec![1; 45], vec![2; 5]].concat());

        // paused while nobody was there: the seconds from before the pause go too
        let mut m: Vec<_> = run(1, 1, 20).chain(run(PAUSED, 2, 20)).chain(run(3, 3, 5)).collect();
        m.push(Record::Start(now_ms(), 3));
        m.extend(run(4, 3, 2));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m).0, [[3, 3, 3, 3, 3, 4, 4]]);

        // paused during a visit; the detector's messages arrive late
        let mut m: Vec<_> = run(1, 1, 5).collect();
        m.push(Record::Start(now_ms(), 1));
        m.extend(run(2, 1, 5).chain(run(PAUSED, 2, 60)).chain(run(3, 3, 5)));
        m.push(Record::Stop);
        m.extend(run(4, 3, 3));
        m.push(Record::Start(now_ms(), 3));
        m.extend(run(5, 3, 2));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m), (vec![vec![1, 1, 1, 1, 1, 2, 2, 2, 2, 2], vec![3, 3, 3, 3, 3, 4, 4, 4, 5, 5]], 2));

        // the pause began before the start of the visit got here
        let mut m: Vec<_> = run(1, 1, 5).chain(run(PAUSED, 2, 1)).collect();
        m.push(Record::Start(now_ms(), 1));
        m.extend(run(PAUSED, 2, 40).chain(run(3, 3, 40)));
        m.push(Record::Stop);
        assert_eq!(saved(&app, m), (vec![], 1));
    }

    fn person() -> Vec<Detection> { vec![Detection { class: 0, score: 0.9, bbox: [0.2, 0.2, 0.8, 0.5] }] }

    #[test]
    fn a_pause_needs_fresh_evidence() {
        let app = app("pause-test-2");
        app.mail.save(crate::mail::Config { enabled: true, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        let (tx, rx) = mpsc::channel();
        let seen = AtomicI64::new(0);
        let mut w = Watcher::new(&app, &tx, &seen).unwrap();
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
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 1)) if start(id) == t + 400));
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
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 3)) if start(id) == t + 2400));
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
        let (tx, rx) = mpsc::channel();
        let (chunk_tx, chunks) = mpsc::channel();
        let (write_tx, _writes) = mpsc::channel();
        let (start, seen) = (Instant::now(), AtomicI64::new(now_ms()));
        let waiting = AtomicUsize::new(0);
        thread::scope(|s| {
            let (seen, waiting) = (&seen, &waiting);
            s.spawn(move || record(app, &rx, &chunk_tx, &write_tx, seen, waiting).unwrap());
            // in place of the encoders
            let encoded = s.spawn(move || chunks.iter().map(|c| {
                waiting.fetch_sub(1, Relaxed);
                assert_eq!(c.frames.len(), c.durations.len());
                c.durations
            }).collect());
            let mut there = true;
            for (i, (ms, person)) in frames.into_iter().enumerate() {
                if i == BEFORE { tx.send(Record::Start(now_ms(), 1)).unwrap() }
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
            tx.send(Ok((vec![Sample { data: vec![7; 400_000], key: true, duration: 90_000 }], sets.clone()))).unwrap();
            Write::Chunk(rx)
        };
        // the free space before each chunk; returns the clip's length
        let clip = |id: i64, space: &[u64]| {
            app.store.add(Visit { id, end: None, people: 1, clip_seconds: None, saving: true, key: 0, start: 0 }).unwrap();
            let (tx, rx) = mpsc::channel();
            thread::scope(|s| {
                let app = &app;
                s.spawn(move || write_clips(app, &rx).unwrap());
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
            if path.exists() { let f = crate::mp4::inspect(&path).unwrap().unwrap(); assert!(f.complete && Some(f.seconds) == v.clip_seconds) }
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
            let (tx, rx) = mpsc::channel();
            let (chunk_tx, chunks) = mpsc::channel();
            let (write_tx, _writes) = mpsc::channel();
            let start = Instant::now();
            let frame = |i: u64, period| Record::Frame(Arc::new(Frame { data: vec![], at: start + Duration::from_millis(i * 66), period }));
            tx.send(frame(0, 1)).unwrap();
            tx.send(Record::Start(7, 1)).unwrap();
            for i in 1..=n { tx.send(frame(i, 1)).unwrap() }
            drop(tx);
            record(&app, &rx, &chunk_tx, &write_tx, &AtomicI64::new(seen), &AtomicUsize::new(0)).unwrap();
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
        let (tx, _rx) = mpsc::channel();
        let seen = AtomicI64::new(0);
        let picture = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
        let status = |app: &App| {
            app.gate.set_settings(&app.settings.read().unwrap(), now_ms());
            Watcher::new(app, &tx, &seen).unwrap().see(&picture, &[], now_ms()).unwrap();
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
        let (tx, _rx) = mpsc::channel();
        let seen = AtomicI64::new(0);
        let found = [Detection { class: 0, score: 0.9, bbox: [0.1, 0.1, 0.9, 0.5] }];
        // three pictures with a person; the recorder says that all is well
        let arrive = |app: &App| {
            let mut w = Watcher::new(app, &tx, &seen).unwrap();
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
        let mut w = Watcher::new(&app, &tx, &seen).unwrap();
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
        let mut writer = Mp4Writer::new(&app.store.path(id).join("clip.mp4"), 1280, 720);
        for _ in 0..2 { writer.write_chunk(&[Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        Clip { id, writer, stopped: false, mailed: false }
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

    /// Needs a small file system of its own; see scripts/test-full-disk.sh.
    const SMALL_DISK: u64 = 8 << 20;

    /// Opens a directory if it is the root of an empty file system in memory, of
    /// the expected size, that nobody else can see. Anything else must not be
    /// filled. What is checked is what is open, so use it through `/proc/self/fd`:
    /// another directory with the same name later on changes nothing then.
    fn small_disk(dir: &std::path::Path) -> Option<std::fs::File> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        if !dir.is_absolute() { return None }
        let f = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(dir).ok()?;
        let fd = f.as_raw_fd();
        // SAFETY: fstatfs fills the struct on success.
        let fs = unsafe {
            let mut s: libc::statfs = std::mem::zeroed();
            if libc::fstatfs(fd, &mut s) != 0 { return None }
            s
        };
        if fs.f_type as i64 != 0x0102_1994 || fs.f_blocks as u64 * fs.f_bsize as u64 != SMALL_DISK { return None }
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
        let id = info.lines().find_map(|l| l.strip_prefix("mnt_id:"))?.trim().to_string();
        // number, parent, device, root in it, where it is, options, tags, "-", type
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let mounts: Vec<Vec<&str>> = mounts.lines().map(|l| l.split(' ').collect()).collect();
        let m = mounts.iter().find(|m| m[0] == id)?;
        let place = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
        let private = m.get(6) == Some(&"-") && m.get(7) == Some(&"tmpfs");
        let once = mounts.iter().filter(|o| o[2] == m[2]).count() == 1;
        let empty = std::fs::read_dir(format!("/proc/self/fd/{fd}")).ok()?.next().is_none();
        (private && once && empty && m[3] == "/" && std::path::Path::new(m[4]) == place).then_some(f)
    }

    #[test]
    fn only_fills_the_small_disk() {
        for dir in [&*crate::test_dir(), "/dev/shm".as_ref(), "/".as_ref(), "/proc".as_ref(), "/not/there".as_ref(), "tmp".as_ref()] { assert!(small_disk(dir).is_none(), "{}", dir.display()) }
    }

    #[test]
    #[ignore]
    fn works_on_a_full_disk() {
        use std::os::fd::AsRawFd;
        let dir = PathBuf::from(std::env::var("SMALL_DISK").expect("SMALL_DISK isn't set"));
        let disk = small_disk(&dir).unwrap_or_else(|| panic!("{} isn't the disk made by scripts/test-full-disk.sh", dir.display()));
        let data = PathBuf::from(format!("/proc/self/fd/{}", disk.as_raw_fd()));
        // a directory on it, a link to it, and the disk once it was used
        std::fs::create_dir(data.join("inside")).unwrap();
        std::os::unix::fs::symlink(&dir, data.join("link")).unwrap();
        for d in [dir.join("inside"), dir.join("link"), dir.clone()] { assert!(small_disk(&d).is_none(), "{}", d.display()) }
        std::fs::remove_dir(data.join("inside")).unwrap();
        std::fs::remove_file(data.join("link")).unwrap();
        assert!(small_disk(&dir).is_some());
        // pretends to have space, so that writing itself fails
        let open = || { let mut a = App::open(data.clone()).unwrap(); a.store = Store::with_free(&data.join("visits"), Box::new(|_| Ok(1 << 40))).unwrap(); a };
        let record = |app: &App, id: i64, chunks: usize| {
            app.store.add(Visit { id, saving: true, ..Visit::default() }).unwrap();
            let (tx, rx) = mpsc::channel();
            tx.send(Write::Open(id)).unwrap();
            // hardly more than the disk holds, even if nothing stopped it
            assert!(chunks as u64 * 400_000 <= SMALL_DISK + 400_000);
            for _ in 0..chunks {
                let (reply, chunk) = mpsc::channel();
                reply.send(Ok((vec![Sample { data: vec![7; 400_000], key: true, duration: 90_000 }], (vec![0x67, 66, 0, 31], vec![0x68, 1])))).unwrap();
                tx.send(Write::Chunk(chunk)).unwrap();
            }
            tx.send(Write::Close).unwrap();
            drop(tx);
            write_clips(app, &rx).unwrap();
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
        let mut f = std::fs::File::create(&filler).unwrap();
        let mut left = SMALL_DISK;
        for size in [1 << 16, 1] {
            while left > 0 && let Ok(n) = std::io::Write::write(&mut f, &vec![0; size.min(left as usize)]) { left -= n as u64 }
        }
        assert!(left > 0, "the disk wasn't full");
        std::fs::remove_file(data.join("visits/check")).unwrap_err();

        let app = App::open(data.clone()).unwrap();
        let (tx, _rx) = mpsc::channel();
        let seen = AtomicI64::new(0);
        let picture = Arc::new(Frame { data: vec![128; WIDTH * HEIGHT * 2], at: Instant::now(), period: 1 });
        let see = |app: &App| { Watcher::new(app, &tx, &seen).unwrap().see(&picture, &[], now_ms()).unwrap(); app.status.borrow().pause };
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
}
