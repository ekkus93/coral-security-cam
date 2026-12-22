//! Software H.264 (OpenH264) benchmark. Frames stay in memory; nothing is saved.
//! Usage: bench_h264 <libtensorflowlite_c.so> [alone|together]

use coral_security_cam::{
    Result,
    camera::Camera,
    convert::{Chroma, JpegEncoder, yuyv_to_planar_420, yuyv_to_rgb_scaled},
    detect::Detector,
    sysinfo::{busy_percent, cpu_mhz, cpu_ticks, median_p95, temperature},
};
use openh264::{
    OpenH264API,
    decoder::Decoder,
    encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode},
    formats::{YUVSlices, YUVSource},
};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{env, thread};

const W: usize = 1280;
const H: usize = 720;
const FPS: u32 = 15;
/// Frames per independently decodable chunk (2 s).
const CHUNK: u32 = FPS * 2;
const MODEL: &str = "/usr/share/edgetpudemo/mobilenet_ssd_v1_coco_quant_postprocess_edgetpu.tflite";

fn encoder(kbps: u32, complexity: Complexity) -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(kbps * 1000))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(false)
        .complexity(complexity)
        .intra_frame_period(IntraFramePeriod::from_num_frames(CHUNK))
        .num_threads(1);
    Ok(Encoder::with_api_config(OpenH264API::from_source(), config)?)
}

fn slices(p: &[u8], w: usize, h: usize) -> YUVSlices<'_> {
    let (y, uv) = p.split_at(w * h);
    let (u, v) = uv.split_at(w * h / 4);
    YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2))
}

/// The three planes of a 4:2:0 image with their sizes.
fn planes(p: &mut [u8], w: usize, h: usize) -> [(&mut [u8], usize, usize); 3] {
    let (y, uv) = p.split_at_mut(w * h);
    let (u, v) = uv.split_at_mut(w * h / 4);
    [(y, w, 1), (u, w / 2, 2), (v, w / 2, 2)]
}

#[derive(Debug, Clone, Copy)]
enum Motion { Still, Person, Everything }

/// Adds artificial movement for frame `n`: a textured person-sized block
/// (240x480) crossing the room, or the whole picture sliding sideways.
fn animate(p: &mut [u8], n: usize, motion: Motion) {
    for (plane, w, div) in planes(p, W, H) {
        match motion {
            Motion::Still => {}
            Motion::Person => {
                let (bw, step) = (240 / div, n * 10 % 1000 / div);
                for row in plane.chunks_exact_mut(w).skip(200 / div).take(480 / div) {
                    let mut block = [0; 240];
                    block[..bw].copy_from_slice(&row[(320 / div)..][..bw]);
                    row[step..][..bw].copy_from_slice(&block[..bw]);
                }
            }
            Motion::Everything => {
                for row in plane.chunks_exact_mut(w) { row.rotate_left(n * 8 % W / div) }
            }
        }
    }
}

/// Halves a 4:2:0 image in both directions by averaging 2x2 pixels.
fn half_size(p: &mut [u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(p.len() / 4);
    for (plane, w, _) in planes(p, W, H) {
        for two in plane.chunks_exact(w * 2) {
            let (a, b) = two.split_at(w);
            for (a, b) in a.as_chunks::<2>().0.iter().zip(b.as_chunks::<2>().0) {
                out.push(((u16::from(a[0]) + u16::from(a[1]) + u16::from(b[0]) + u16::from(b[1]) + 2) / 4) as u8);
            }
        }
    }
    out
}

fn squared_error(a: &[u8], b: &[u8]) -> u64 {
    a.iter().zip(b).map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2)).sum()
}

/// Playing them forwards and backwards takes at least two.
fn enough(frames: &[Vec<u8>]) -> Result<()> {
    if frames.len() < 2 { return Err(format!("the camera gave {} usable pictures, but this needs at least 2; is it connected and free?", frames.len()).into()) }
    Ok(())
}

fn alone(frames: &[Vec<u8>], motion: Motion, small: bool, kbps: u32, complexity: Complexity) -> Result<()> {
    enough(frames)?;
    const N: usize = 45;
    let (w, h) = if small { (W / 2, H / 2) } else { (W, H) };
    let mut enc = encoder(kbps, complexity)?;
    let mut dec = Decoder::new()?;
    let (mut times, mut bytes, mut empty) = (vec![], 0, 0);
    let (mut error, mut compared) = (0, 0u64);
    for n in 0..N {
        // forwards then backwards, so the real sensor noise changes every frame
        let k = n % (2 * frames.len() - 2);
        let mut p = frames[k.min(2 * frames.len() - 2 - k)].clone();
        animate(&mut p, n, motion);
        if small { p = half_size(&mut p) }
        let start = Instant::now();
        let stream = enc.encode(&slices(&p, w, h))?.to_vec();
        times.push(start.elapsed());
        bytes += stream.len();
        if stream.is_empty() { empty += 1; continue }
        if let Some(d) = dec.decode(&stream)? && n % 5 == 4 {
            let stride = d.strides().0;
            for (a, b) in p[..w * h].chunks_exact(w).zip(d.y().chunks(stride)) { error += squared_error(a, &b[..w]) }
            compared += (w * h) as u64;
        }
    }
    let (median, p95) = median_p95(&mut times);
    let actual = bytes as f64 * 8.0 * f64::from(FPS) / N as f64 / 1e6;
    let psnr = 10.0 * (255.0f64.powi(2) * compared as f64 / error.max(1) as f64).log10();
    println!("  {w}x{h} {motion:?} {complexity:?} target {kbps} kbit/s: median {median:.1} p95 {p95:.1} ms | {actual:.2} Mbit/s = {:.1} MB/min | PSNR {psnr:.1} dB | dropped {empty}", actual * 7.5);
    Ok(())
}

type Job = Arc<Vec<u8>>;
enum Done { Ready, H264(Duration, usize), Jpeg(Duration), Detect(Duration), Failed(String) }

/// Runs `work` for every job on its own thread and reports how it went.
fn spawn<'s, F, S>(scope: &'s thread::Scope<'s, '_>, done: &mpsc::Sender<Done>, queue: usize, setup: S) -> mpsc::SyncSender<Job>
where
    F: FnMut(&[u8]) -> Result<Done>,
    S: FnOnce() -> Result<F> + Send + 's,
{
    let (tx, rx) = mpsc::sync_channel::<Job>(queue);
    let done = done.clone();
    scope.spawn(move || {
        let r = (|| -> Result<()> {
            let mut work = setup()?;
            done.send(Done::Ready)?;
            for job in rx { done.send(work(&job)?)? }
            Ok(())
        })();
        if let Err(e) = r { let _ = done.send(Done::Failed(e.to_string())); }
    });
    tx
}

/// Everything version 1 would do at once: H.264 15 fps, live JPEG 10 fps, detection 5 fps.
/// With several encoders, they take turns on whole chunks.
fn combined(lib: &str, secs: u64, encoders: usize, small: bool) -> Result<()> {
    thread::scope(|scope| {
        let (done_tx, done) = mpsc::channel();
        let kbps = if small { 700 } else { 2000 };
        // an encoder slower than the camera catches up while the other has its turn
        let queue = if encoders > 1 { 16 } else { 2 };
        let h264: Vec<_> = (0..encoders).map(|_| spawn(scope, &done_tx, queue, move || {
            let (mut enc, mut p, mut n) = (encoder(kbps, Complexity::Low)?, vec![0; W * H * 3 / 2], 0);
            Ok(move |f: &[u8]| {
                let start = Instant::now();
                yuyv_to_planar_420(f, W, H, &mut p);
                animate(&mut p, n, Motion::Person);
                n += 1;
                let len = if small {
                    enc.encode(&slices(&half_size(&mut p), W / 2, H / 2))?.to_vec().len()
                } else {
                    enc.encode(&slices(&p, W, H))?.to_vec().len()
                };
                Ok(Done::H264(start.elapsed(), len))
            })
        })).collect();
        let jpeg = spawn(scope, &done_tx, 2, || {
            let mut enc = JpegEncoder::new(75, Chroma::Half)?;
            Ok(move |f: &[u8]| {
                let start = Instant::now();
                enc.encode(f, W, H)?;
                Ok(Done::Jpeg(start.elapsed()))
            })
        });
        let detect = spawn(scope, &done_tx, 2, || {
            let mut det = Detector::new(lib, MODEL)?;
            let (w, h) = (det.width(), det.height());
            Ok(move |f: &[u8]| {
                let start = Instant::now();
                yuyv_to_rgb_scaled(f, W, H, det.input(), w, h);
                det.run(0.5)?;
                Ok(Done::Detect(start.elapsed()))
            })
        });
        for _ in 0..encoders + 2 {
            if let Done::Failed(e) = done.recv_timeout(Duration::from_secs(20))? { return Err(e.into()) }
        }

        let mut cam = Camera::open("/dev/video1", W as u32, H as u32, 30)?;
        let mut pool: Vec<Job> = (0..10 + encoders * queue).map(|_| Arc::new(vec![0; cam.frame_len()])).collect();
        let (mut times, mut bytes, mut dropped) = ([vec![], vec![], vec![]], 0, [0; 3]);
        let (mut frames, mut mhz) = (0u32, i64::MAX);
        const WARM_UP: u32 = 60;
        let mut start = (Instant::now(), cpu_ticks()?);
        for n in 0.. {
            if n == WARM_UP { start = (Instant::now(), cpu_ticks()?) }
            let measuring = n >= WARM_UP;
            let wanted = [n % 2 == 0, n % 3 == 0, n % 6 == 0];
            let slot = if wanted.contains(&true) { pool.iter_mut().position(|a| Arc::get_mut(a).is_some()) } else { None };
            let mut buf = slot.and_then(|i| Arc::get_mut(&mut pool[i]));
            let mut filled = false;
            cam.next(|f| if let (Some(f), Some(b)) = (f, &mut buf) { b.copy_from_slice(f); filled = true })?;
            // an incomplete frame leaves the buffer as it was
            let slot = slot.filter(|_| filled);
            for (i, tx) in [&h264[(n / 2 / CHUNK) as usize % encoders], &jpeg, &detect].into_iter().enumerate() {
                let sent = wanted[i] && slot.is_some_and(|s| tx.try_send(pool[s].clone()).is_ok());
                if wanted[i] && !sent && measuring { dropped[i] += 1 }
            }
            for d in done.try_iter() {
                let (i, t) = match d {
                    Done::H264(t, len) => { if measuring { bytes += len } (0, t) }
                    Done::Jpeg(t) => (1, t),
                    Done::Detect(t) => (2, t),
                    Done::Failed(e) => return Err(e.into()),
                    Done::Ready => continue,
                };
                if measuring { times[i].push(t) }
            }
            if measuring {
                frames += 1;
                if n % 30 == 0 { mhz = mhz.min(cpu_mhz()) }
                if start.0.elapsed() >= Duration::from_secs(secs) { break }
            }
        }
        let el = start.0.elapsed().as_secs_f64();
        println!("ALL TOGETHER, {}p H.264 on {encoders} thread(s), {el:.0}s: capture {:.1} fps | CPU {:.0}% of 4 cores | {:.1} C | lowest clock {mhz} MHz | H.264 {:.2} Mbit/s",
            if small { H / 2 } else { H }, f64::from(frames) / el, busy_percent(start.1, cpu_ticks()?), temperature(), bytes as f64 * 8.0 / el / 1e6);
        for ((name, t), d) in ["h264 (incl. split)", "jpeg", "detect"].iter().zip(&mut times).zip(dropped) {
            let (median, p95) = median_p95(t);
            println!("  {name:<19} {:.1} fps, dropped {d}, median {median:.1} p95 {p95:.1} ms", t.len() as f64 / el);
        }
        Ok(())
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let lib = args.get(1).ok_or("usage: bench_h264 <libtensorflowlite_c.so> [alone|together]")?;
    println!("start {:.1} C", temperature());
    let part = args.get(2).map_or("together", String::as_str);
    if part == "together" {
        combined(lib, 20, 2, false)?;
        return combined(lib, 12, 1, true);
    }
    let mut frames = vec![];
    {
        let mut cam = Camera::open("/dev/video1", W as u32, H as u32, 30)?;
        for n in 0..75 {
            // skip 45 frames of auto exposure, then keep every second one (15 fps)
            cam.next(|f| if let Some(f) = f && n >= 45 && n % 2 == 1 {
                let raw = f.to_vec();
                let mut p = vec![0; W * H * 3 / 2];
                yuyv_to_planar_420(&raw, W, H, &mut p);
                frames.push(p);
            })?;
        }
    }
    enough(&frames)?;
    println!("H.264 ALONE, one thread, played as {FPS} fps ({} real frames)", frames.len());
    for motion in [Motion::Still, Motion::Person, Motion::Everything] {
        alone(&frames, motion, false, 2000, Complexity::Low)?;
    }
    alone(&frames, Motion::Person, false, 2000, Complexity::Medium)?;
    alone(&frames, Motion::Person, false, 1000, Complexity::Low)?;
    alone(&frames, Motion::Person, true, 700, Complexity::Low)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_from_two_encoders_join() {
        // chunk 0 and 2 from one encoder, 1 from the other, decoded as one stream
        let base: Vec<u8> = (0..W * H * 3 / 2).map(|i| (i % W / 8 + i / W / 8) as u8).collect();
        let mut encs = [encoder(2000, Complexity::Low).unwrap(), encoder(2000, Complexity::Low).unwrap()];
        let mut dec = Decoder::new().unwrap();
        for n in 0..3 * CHUNK as usize {
            let mut p = base.clone();
            animate(&mut p, n, Motion::Person);
            let stream = encs[n / CHUNK as usize % 2].encode(&slices(&p, W, H)).unwrap().to_vec();
            let d = dec.decode(&stream).unwrap().expect("a picture for every frame");
            let stride = d.strides().0;
            let error: u64 = p[..W * H].as_chunks::<W>().0.iter().zip(d.y().chunks(stride)).map(|(a, b)| squared_error(a, &b[..W])).sum();
            assert!(error / ((W * H) as u64) < 60, "frame {n} looks wrong: {}", error / ((W * H) as u64));
        }
    }

    #[test]
    fn needs_two_pictures() {
        let run = |n| alone(&vec![vec![128; W * H * 3 / 2]; n], Motion::Still, true, 2000, Complexity::Low);
        for n in [0, 1] { assert!(run(n).unwrap_err().to_string().contains(&format!("{n} usable pictures"))) }
        run(2).unwrap();
    }

    #[test]
    fn encodes_decodably_and_moves() {
        let base: Vec<u8> = (0..W * H * 3 / 2).map(|i| (i % W / 8 + i / W / 8) as u8).collect();
        for motion in [Motion::Still, Motion::Person, Motion::Everything] {
            let mut p = base.clone();
            animate(&mut p, 7, motion);
            assert_eq!(p == base, matches!(motion, Motion::Still), "{motion:?}");
            let stream = encoder(2000, Complexity::Low).unwrap().encode(&slices(&p, W, H)).unwrap().to_vec();
            let mut dec = Decoder::new().unwrap();
            assert_eq!(dec.decode(&stream).unwrap().unwrap().dimensions(), (W, H));
        }
        assert_eq!(half_size(&mut base.clone()).len(), W / 2 * H / 2 * 3 / 2);
    }
}
