//! Camera -> detection, live JPEGs and clips. Runs on its own threads:
//! capture, detection, live view, recorder, two encoders and the clip writer.

use crate::{
    Result,
    camera::Camera,
    convert::{Chroma, JpegEncoder, draw_boxes, yuyv_to_planar_420, yuyv_to_rgb_average},
    detect::Detector,
    mail::{CLIP_SECONDS, Mail},
    mp4::{Mp4Writer, Sample, TIMESCALE, sample_from_annex_b},
    settings::Settings,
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

struct Frame { data: Vec<u8>, at: Instant }

enum Record { Frame(Arc<Frame>), Start(i64), Stop }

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
        for n in 0u64.. {
            if app.stop.load(Relaxed) { break }
            let to_record = n % RECORD_EVERY == 0;
            let to_live = n % LIVE_EVERY == 0 && app.live.receiver_count() > 0;
            let to_detect = n % DETECT_EVERY == 0;
            let mut frame = None;
            let damaged = cam.next(|f| if to_record || to_live || to_detect {
                frame = Some(Arc::new(Frame { data: f.to_vec(), at: Instant::now() }));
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
    let mut enc = JpegEncoder::new(85, Chroma::Half)?;
    let (w, h) = (det.width, det.height);
    let mut presence = Presence::default();
    let mut steady = Count::default();
    // the running visit and the best snapshot score so far
    let mut visit: Option<(Visit, f32)> = None;
    let mut crowd = Crowd::new(0, 0);
    // whether the running visit is reported by email
    let mut reported = false;
    // the last picture that shows everyone, as single checks can miss someone
    let mut complete: Option<(Arc<Frame>, Vec<[f32; 4]>)> = None;
    let mut slow_values = (Instant::now() - Duration::from_secs(60), 0.0, 0);
    let mut last_save = Instant::now();
    for f in frames {
        yuyv_to_rgb_average(&f.data, WIDTH, HEIGHT, det.input(), w, h);
        let found = det.run(0.1)?;
        let settings = app.settings.read().unwrap().clone();
        let people: Vec<Person> = found.iter().filter(|d| d.class == 0 && d.score >= settings.threshold)
            .map(|d| Person { score: d.score, bbox: d.bbox.map(|v| v.clamp(0.0, 1.0)), ignored: settings.ignores(d) }).collect();
        let boxes: Vec<[f32; 4]> = people.iter().filter(|p| !p.ignored).map(|p| p.bbox).collect();
        let count = boxes.len();
        let best = people.iter().filter(|p| !p.ignored).map(|p| p.score).fold(0.0, f32::max);
        let steady_count = steady.update(count);
        if count >= steady_count { complete = Some((f.clone(), boxes.clone())) }
        let now = now_ms();
        if count > 0 { last_seen.store(now, Relaxed) }

        // people who are too small anyway don't need an ignored area
        let large: Vec<_> = found.iter().filter(|d| !settings.too_small(d)).cloned().collect();
        let paused = app.setup.lock().unwrap().observe(now, &large);
        let planned = settings.armed && settings.schedule.active(now);
        let armed = planned && !paused;
        let change = presence.update(now, count > 0, settings.empty_after);
        let finish = |v: &Visit| app.store.update(v.id, |s| { s.end = Some(presence.last_seen); s.people = v.people });
        if let Some((v, _)) = &visit && (change == Some(Change::Left) || !armed) {
            record.send(Record::Stop)?;
            finish(v)?;
            visit = None;
            app.store.cleanup(settings.storage_mb, KEEP_FREE_MB)?;
        } else if visit.is_none() && presence.occupied && armed {
            // also when recording is switched on while someone is there
            let v = Visit { id: now, end: None, people: steady_count.max(1), clip_seconds: None };
            app.store.cleanup(settings.storage_mb, KEEP_FREE_MB)?;
            app.store.add(v.clone())?;
            reported = app.mail.arrived(v.id)?;
            record.send(Record::Start(v.id))?;
            crowd = Crowd::new(now, v.people);
            visit = Some((v, 0.0));
        }
        if let Some((v, best_so_far)) = &mut visit {
            // keep the clearest picture of the first ten seconds
            if best > *best_so_far && now - v.id < 10_000 {
                *best_so_far = best;
                std::fs::write(app.store.path(v.id).join("snapshot.jpg"), enc.encode(&f.data, WIDTH, HEIGHT)?)?;
                if reported { std::fs::write(app.store.path(v.id).join("alert.jpg"), with_boxes(&mut enc, &f, &boxes)?)? }
            }
            if let Some(people) = crowd.update(now, steady_count) && app.mail.wants_more() {
                let (frame, boxes) = complete.as_ref().map_or((&f, &boxes), |(f, b)| (f, b));
                app.mail.more(now, people, &with_boxes(&mut enc, frame, boxes)?)?;
            }
            let more = steady_count > v.people;
            v.people = v.people.max(steady_count);
            // spare the flash storage
            if more || last_save.elapsed() > Duration::from_secs(600) {
                last_save = Instant::now();
                app.store.update(v.id, |s| s.people = v.people)?;
                app.store.cleanup(settings.storage_mb, KEEP_FREE_MB)?;
            }
        }

        if slow_values.0.elapsed() > Duration::from_secs(5) {
            slow_values = (Instant::now(), temperature(), free_mb(&app.data));
        }
        app.status.send_modify(|s| {
            if s.occupied != presence.occupied || s.since == 0 { s.since = now }
            s.occupied = presence.occupied;
            s.people = people;
            s.recording = visit.is_some();
            s.armed = armed;
            s.paused = paused;
            s.starts = if settings.armed && !planned { settings.schedule.next_start(now) } else { None };
            (s.temperature, s.free_mb) = (slow_values.1, slow_values.2);
        });
    }
    // the camera has closed: finish the running visit
    if let Some((v, _)) = visit {
        record.send(Record::Stop)?;
        app.store.update(v.id, |s| { s.end = Some(presence.last_seen); s.people = v.people })?;
    }
    Ok(())
}

/// Keeps the last seconds in memory and turns visits into chunks.
fn record(app: &App, rx: &mpsc::Receiver<Record>, chunks: &mpsc::Sender<ChunkJob>, write: &mpsc::Sender<Write>, last_seen: &AtomicI64, waiting: &AtomicUsize) -> Result<()> {
    let mut before: VecDeque<Arc<Frame>> = VecDeque::new();
    let mut chunk: Vec<Arc<Frame>> = vec![];
    let mut recording = false;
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
            Record::Start(id) => {
                write.send(Write::Open(id)).map_err(|_| "clip writer is gone")?;
                recording = true;
                let (max_clip, daily_mb) = { let s = app.settings.read().unwrap(); (s.max_clip, s.daily_mb) };
                frames_left = frames_allowed(max_clip, daily_mb, app.store.clip_bytes(id - 24 * 3600 * 1000));
                if frames_left == 0 { eprintln!("visit {id}: no clip, the daily limit is reached") }
            }
            Record::Stop => {
                if let Some(last) = chunk.last().map(|f| f.at) { send(std::mem::take(&mut chunk), last + Duration::from_millis(67))? }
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
