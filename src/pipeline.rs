//! Camera -> detection, live JPEGs and clips. Runs on its own threads:
//! capture, detection, live view, recorder, two encoders and the clip writer.

use crate::{
    Result,
    camera::Camera,
    convert::{Chroma, JpegEncoder, draw_boxes, yuyv_to_planar_420, yuyv_to_rgb_average},
    detect::{Detection, Detector},
    gate::{Gate, Period, Stamp, allowed},
    mail::{CLIP_SECONDS, Mail},
    mp4::{Mp4Writer, Sample, TIMESCALE, sample_from_annex_b},
    settings::{Settings, write_atomic},
    setup::Setup,
    sysinfo::temperature,
    visits::{Change, Count, Crowd, Presence, Store, Visit, free_mb},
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
const KEEP_FREE_MB: u64 = 300;
/// A snapshot must be this much better to replace the last one, to spare the flash storage.
const BETTER: f32 = 0.03;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Person { pub score: f32, pub bbox: [f32; 4], pub ignored: bool }

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub occupied: bool,
    /// When `occupied` last changed (ms since 1970); 0 until the first change.
    pub since: i64,
    pub people: Vec<Person>,
    pub recording: bool,
    /// Visits are recorded now: switched on and within the schedule.
    pub armed: bool,
    /// Not recording because of the guided setup.
    pub paused: bool,
    /// Outside the schedule: when recording starts again.
    pub starts: Option<i64>,
    pub temperature: f64,
    pub free_mb: u64,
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
    /// Set to end the pipeline: closes the camera and finishes the clip.
    pub stop: AtomicBool,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

struct Frame { data: Vec<u8>, at: Instant, period: Period }

enum Record { Frame(Arc<Frame>), Start(i64, Period), Stop }

/// Encoded chunk, or an error.
type Encoded = Result<(Vec<Sample>, (Vec<u8>, Vec<u8>))>;
struct ChunkJob { frames: Vec<Arc<Frame>>, end: Instant, reply: mpsc::Sender<Encoded> }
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
    watcher.finish()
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
    slow_values: (Instant, f64, u64),
    last_save: Instant,
}

impl<'a> Watcher<'a> {
    fn new(app: &'a App, record: &'a mpsc::Sender<Record>, last_seen: &'a AtomicI64) -> Result<Self> {
        Ok(Self {
            app, record, last_seen, enc: JpegEncoder::new(85, Chroma::Half)?,
            presence: Presence::default(), evidence: Evidence::default(),
            slow_values: (Instant::now() - Duration::from_secs(60), 0.0, 0), last_save: Instant::now(),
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
            self.finish()?;
            self.evidence = Evidence { period, ..Evidence::default() };
        }
        if allowed(period) { self.record_visit(f, &people, &settings, now)? }

        if self.slow_values.0.elapsed() > Duration::from_secs(5) {
            self.slow_values = (Instant::now(), temperature(), free_mb(&app.data));
        }
        app.status.send_modify(|s| {
            if s.occupied != self.presence.occupied || s.since == 0 { s.since = now }
            s.occupied = self.presence.occupied;
            s.people = people;
            s.recording = self.evidence.running.is_some();
            s.armed = planned && !paused;
            s.paused = paused;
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
            Some(Change::Left) => return self.finish(),
            Some(Change::Arrived) => {
                let visit = Visit { id: now, end: None, people: steady_count.max(1), clip_seconds: None };
                app.store.cleanup(settings.storage_mb, KEEP_FREE_MB)?;
                app.store.add(visit.clone())?;
                let reported = app.mail.arrived(now)?;
                self.record.send(Record::Start(now, f.period))?;
                e.running = Some(Running { crowd: Crowd::new(now, visit.people), visit, best: 0.0, reported });
            }
            None => {}
        }
        let Some(r) = &mut e.running else { return Ok(()) };
        let id = r.visit.id;
        // keep the clearest picture of the first ten seconds
        if best > r.best + BETTER && now - id < 10_000 {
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
            app.store.cleanup(settings.storage_mb, KEEP_FREE_MB)?;
        }
        Ok(())
    }

    /// Ends the running visit, if there is one.
    fn finish(&mut self) -> Result<()> {
        let Some(r) = self.evidence.running.take() else { return Ok(()) };
        self.record.send(Record::Stop)?;
        // the clock may have been set back meanwhile
        let end = self.evidence.presence.last_seen.max(r.visit.id);
        self.app.store.update(r.visit.id, |s| { s.end = Some(end); s.people = r.visit.people })?;
        let limit = self.app.settings.read().unwrap().storage_mb;
        self.app.store.cleanup(limit, KEEP_FREE_MB)
    }
}

/// Sends what has been collected, although nothing follows directly.
fn end_chunk(chunk: &mut Vec<Arc<Frame>>, send: &mut impl FnMut(Vec<Arc<Frame>>, Instant) -> Result<()>) -> Result<()> {
    let Some(last) = chunk.last().map(|f| f.at) else { return Ok(()) };
    send(std::mem::take(chunk), last + Duration::from_millis(67))
}

/// Keeps the last seconds in memory and turns visits into chunks.
fn record(app: &App, rx: &mpsc::Receiver<Record>, chunks: &mpsc::Sender<ChunkJob>, write: &mpsc::Sender<Write>, last_seen: &AtomicI64, waiting: &AtomicUsize) -> Result<()> {
    let mut before: VecDeque<Arc<Frame>> = VecDeque::new();
    let mut chunk: Vec<Arc<Frame>> = vec![];
    let mut recording = false;
    let mut period = 0;
    let mut frames_left = 0usize;
    let mut dropped = 0;
    let mut send = |frames: Vec<Arc<Frame>>, end: Instant| -> Result<()> {
        if frames.is_empty() { return Ok(()) }
        if waiting.load(Relaxed) >= MAX_WAITING {
            dropped += 1;
            eprintln!("encoders too slow: dropped {dropped} chunks so far");
            return Ok(());
        }
        waiting.fetch_add(1, Relaxed);
        let (reply, encoded) = mpsc::channel();
        chunks.send(ChunkJob { frames, end, reply })?;
        write.send(Write::Chunk(encoded)).map_err(|_| "clip writer is gone")?;
        Ok(())
    };
    for msg in rx {
        match msg {
            Record::Frame(f) => {
                if f.period != period {
                    // what is in the chunk was still allowed; the seconds before weren't used
                    end_chunk(&mut chunk, &mut send)?;
                    before.clear();
                    recording = false;
                    period = f.period;
                }
                if !allowed(period) { continue }
                let active = recording && frames_left > 0 && now_ms() - last_seen.load(Relaxed) < PAUSE_AFTER_MS;
                if active {
                    // after a pause this first adds the seconds before the person came back
                    chunk.extend(before.drain(..));
                    chunk.push(f.clone());
                    while chunk.len() > CHUNK {
                        let rest = chunk.split_off(CHUNK);
                        let full = std::mem::replace(&mut chunk, rest);
                        frames_left = frames_left.saturating_sub(full.len());
                        send(full, chunk[0].at)?;
                    }
                } else {
                    if !chunk.is_empty() { send(std::mem::take(&mut chunk), f.at)? }
                    before.push_back(f);
                    if before.len() > BEFORE { before.pop_front(); }
                }
            }
            Record::Start(id, from) => {
                write.send(Write::Open(id)).map_err(|_| "clip writer is gone")?;
                // recording may have paused since this visit started
                recording = from == period;
                let (max_clip, daily_mb) = { let s = app.settings.read().unwrap(); (s.max_clip, s.daily_mb) };
                frames_left = frames_allowed(max_clip, daily_mb, app.store.clip_bytes(id - 24 * 3600 * 1000));
                if frames_left == 0 { eprintln!("visit {id}: no clip, the daily limit is reached") }
            }
            Record::Stop => {
                end_chunk(&mut chunk, &mut send)?;
                write.send(Write::Close).map_err(|_| "clip writer is gone")?;
                recording = false;
            }
        }
    }
    Ok(())
}

/// Length of the next clip in frames, given the bytes already written today.
fn frames_allowed(max_clip: u32, daily_mb: u32, written: u64) -> usize {
    let left = (u64::from(daily_mb) << 20).saturating_sub(written);
    let frames = (left / (u64::from(BITRATE) / 8 / 15)).min(u64::from(max_clip) * 15) as usize;
    // not worth a clip of a second or two
    if frames < 5 * 15 { 0 } else { frames }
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
    let times: Vec<Instant> = job.frames.iter().map(|f| f.at).collect();
    let mut sets = None;
    let mut samples = Vec::with_capacity(job.frames.len());
    enc.force_intra_frame();
    for (frame, duration) in job.frames.drain(..).zip(durations(&times, job.end)) {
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

fn write_clips(app: &App, rx: &mpsc::Receiver<Write>) -> Result<()> {
    let mut clip: Option<(i64, Mp4Writer)> = None;
    let mut mailed = false;
    for msg in rx {
        match msg {
            Write::Open(id) => {
                clip = Some((id, Mp4Writer::create(&app.store.path(id).join("clip.mp4"), WIDTH as u16, HEIGHT as u16)?));
                mailed = false;
            }
            Write::Chunk(encoded) => {
                let (samples, sets) = encoded.recv()??;
                if let Some((id, w)) = &mut clip {
                    w.write_chunk(&samples, &sets)?;
                    if !mailed && w.seconds() >= CLIP_SECONDS { mailed = true; app.mail.clip_ready(*id)? }
                }
            }
            Write::Close => if let Some((id, w)) = clip.take() {
                let seconds = w.finish()?;
                app.store.update(id, |v| v.clip_seconds = (seconds > 0.0).then_some(seconds))?;
                if !mailed { app.mail.clip_ready(id)? }
            }
        }
    }
    Ok(())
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
        let mut w = Mp4Writer::create(&path, WIDTH as u16, HEIGHT as u16).unwrap();
        for (i, range) in [0..30, 30..60, 60..61, 61..90].into_iter().enumerate() {
            let end = start + Duration::from_millis(range.end as u64 * 67);
            let mut job = ChunkJob { frames: range.map(frame).collect(), end, reply: mpsc::channel().0 };
            let (samples, sets) = encode_chunk(&mut encs[i % 2], &mut planar, &mut job).unwrap();
            w.write_chunk(&samples, &sets).unwrap();
        }
        assert!((w.finish().unwrap() - 90.0 * 0.067).abs() < 0.01);
        std::fs::write(crate::test_dir().join("clip-test-short.mp4"), crate::mp4::first_seconds(&path, 3.0).unwrap().unwrap()).unwrap();
    }

    fn app(name: &str) -> App {
        let data = crate::test_dir().join(name);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let settings = Settings::default();
        App {
            gate: Gate::new(&settings), settings: settings.into(), store: Store::open(&data.join("visits")).unwrap(), mail: Mail::open(&data).unwrap(),
            setup: Default::default(), data, status: watch::channel(Status::default()).0, live: watch::channel(Default::default()).0, stop: Default::default(),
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
        let t = t + 60_000;
        for i in 0..5 { w.see(&day, &person(), t + i * 200).unwrap() }
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 1)) if id == t + 400));
        assert!(app.status.borrow().recording);
        set(false, t + 1000);
        // a late picture must not continue the visit
        w.see(&day, &person(), t + 1000).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Record::Stop)) && !app.status.borrow().recording);
        set(true, t + 2000);
        let later = grey(120, 3);
        w.see(&later, &person(), t + 2000).unwrap();
        w.see(&later, &person(), t + 2200).unwrap();
        assert!(rx.try_recv().is_err(), "one or two sightings aren't enough");
        w.see(&later, &person(), t + 2400).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Record::Start(id, 3)) if id == t + 2400));
        // the clock is set back, then the guided setup pauses
        for i in 0..3 { w.see(&later, &person(), t - 5000 + i).unwrap() }
        app.gate.set_setup(true, t);
        *app.setup.lock().unwrap() = Setup::walk(t);
        w.see(&later, &person(), t).unwrap();
        assert!(app.status.borrow().paused && matches!(rx.try_recv(), Ok(Record::Stop)));

        let visits = app.store.list();
        assert_eq!(visits.len(), 2);
        assert!(visits.iter().all(|v| v.end.is_some_and(|e| e >= v.id)), "{visits:?}");
        for (v, level) in visits.iter().map(|v| (v.id, if v.id == t + 400 { 200u8 } else { 120 })) {
            let picture = turbojpeg::decompress(&std::fs::read(app.store.path(v).join("snapshot.jpg")).unwrap(), turbojpeg::PixelFormat::GRAY).unwrap();
            assert!(picture.pixels.iter().all(|p| p.abs_diff(level) < 4));
        }
    }

    #[test]
    fn deleting_a_visit_cancels_its_emails() {
        let app = app("delete-test");
        app.mail.save(crate::mail::Config { enabled: true, gap: 0, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "x".into(), ..Default::default() }).unwrap();
        for id in [1000, 2000] {
            app.store.add(Visit { id, end: Some(id), people: 1, clip_seconds: None }).unwrap();
            app.mail.arrived(id).unwrap();
            app.mail.clip_ready(id).unwrap();
            app.mail.more(id, id + 9, 2, &[0; 2 << 20]).unwrap();
        }
        let waiting = || app.mail.view()["waiting"].as_u64().unwrap();
        assert_eq!(waiting(), 6);
        assert!(app.store.delete(1000).unwrap());
        assert_eq!(waiting(), 3);
        // too little space
        app.store.cleanup(1, 0).unwrap();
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

    #[test]
    fn daily_limit() {
        assert_eq!(frames_allowed(60, 500, 0), 900);
        // 10 MB left are about 42 s
        assert_eq!(frames_allowed(60, 500, 490 << 20) / 15, 41);
        assert_eq!(frames_allowed(60, 500, 499 << 20), 0);
        assert_eq!(frames_allowed(60, 500, 900 << 20), 0);
    }

    #[test]
    fn gaps_are_not_stretched() {
        let t = Instant::now();
        let at = [t, t + Duration::from_millis(100), t + Duration::from_secs(9)];
        assert_eq!(durations(&at, at[2] + Duration::from_millis(50)), [9000, 6000, 4500]);
    }
}
