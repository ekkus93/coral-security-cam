//! Benchmark of capture + Edge TPU detection + JPEG encoding at 720p.
//! Usage: bench <libtensorflowlite_c.so> <frame.jpg to write>
//! Same measurements and queue limits as the first Python version.

use coral_security_cam::{Result, camera::Camera, convert::{Chroma, JpegEncoder, yuyv_to_rgb_scaled}, detect::Detector, sysinfo::{busy_percent, cpu_mhz, cpu_ticks, median_p95, temperature}};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

const W: usize = 1280;
const H: usize = 720;
const QUALITY: i32 = 80;
const DEMO: &str = "/usr/share/edgetpudemo";

fn camera() -> Result<Camera> {
    Camera::open("/dev/video1", W as u32, H as u32, 30)
}
fn detector(lib: &str) -> Result<Detector> {
    Detector::new(lib, &format!("{DEMO}/mobilenet_ssd_v1_coco_quant_postprocess_edgetpu.tflite"))
}
fn stats(name: &str, mut v: Vec<Duration>) {
    let (median, p95) = median_p95(&mut v);
    println!("  {name:<16} median {median:6.1}  p95 {p95:6.1} ms");
}

fn stages(lib: &str, jpeg_path: &str) -> Result<()> {
    println!("STAGES (one at a time)");
    let mut det = detector(lib)?;
    let mut full = JpegEncoder::new(QUALITY, Chroma::Full)?;
    let mut half = JpegEncoder::new(QUALITY, Chroma::Half)?;
    let mut cam = camera()?;
    let (dw, dh) = (det.width(), det.height());
    let mut frame = vec![0; cam.frame_len()];
    let mut t: [Vec<Duration>; 7] = Default::default();
    let mut last = None;
    for k in 0..55 {
        let mut copy = Duration::ZERO;
        // an incomplete or damaged frame isn't worth measuring
        if cam.next(|f| if let Some(f) = f { let s = Instant::now(); frame.copy_from_slice(f); copy = s.elapsed(); })? { continue }
        let a = Instant::now();
        yuyv_to_rgb_scaled(&frame, W, H, det.input(), dw, dh);
        let b = Instant::now();
        let found = det.run(0.4)?;
        let c = Instant::now();
        let big = full.encode(&frame, W, H)?.len();
        let d = Instant::now();
        let jpeg = half.encode(&frame, W, H)?;
        let e = Instant::now();
        if k >= 5 {
            for (v, x) in t.iter_mut().zip([copy, b - a, c - b, full.split_time, d - c - full.split_time, half.split_time, e - d - half.split_time]) { v.push(x) }
        }
        last = Some((jpeg, big, found));
    }
    for (n, v) in ["copy", "prep", "invoke", "split 4:2:2", "jpeg 4:2:2", "split 4:2:0", "jpeg 4:2:0"].into_iter().zip(t) { stats(n, v) }
    let (jpeg, big, found) = last.ok_or("no frames")?;
    println!("  jpeg {} KB (4:2:2: {} KB), saved with these detections:", jpeg.len() / 1024, big / 1024);
    fs::write(jpeg_path, jpeg)?;
    let labels = fs::read_to_string(format!("{DEMO}/coco_labels.txt"))?;
    for d in found {
        // lines are "<id>  <name>"
        let name = labels.lines().filter_map(|l| l.trim().split_once(char::is_whitespace)).find(|(i, _)| i.parse() == Ok(d.class)).map_or("?", |(_, n)| n.trim());
        println!("    {name} {:.2} at y,x..y,x {:.2?}", d.score, d.bbox);
    }
    Ok(())
}

type Job = (Arc<Vec<u8>>, Instant);
enum Done { Ready, Detect(Duration), Jpeg(Duration, usize), Failed(String) }

fn combined(lib: &str, workers: usize, secs: u64) -> Result<()> {
    let (done_tx, done) = mpsc::channel();
    let (det_tx, det_rx) = mpsc::channel::<Job>();
    let (jpg_tx, jpg_rx) = mpsc::channel::<Job>();
    let jpg_rx = Mutex::new(jpg_rx);
    thread::scope(|s| {
        // owned here so that every return path closes the queues and ends the workers
        let (det_tx, jpg_tx) = (det_tx, jpg_tx);
        let tx = done_tx.clone();
        s.spawn(move || {
            let r = (|| -> Result<()> {
                let mut det = detector(lib)?;
                let (dw, dh) = (det.width(), det.height());
                det.run(0.5)?;
                tx.send(Done::Ready)?;
                for (frame, t0) in det_rx {
                    yuyv_to_rgb_scaled(&frame, W, H, det.input(), dw, dh);
                    drop(frame);
                    det.run(0.5)?;
                    tx.send(Done::Detect(t0.elapsed()))?;
                }
                Ok(())
            })();
            if let Err(e) = r { let _ = tx.send(Done::Failed(e.to_string())); }
        });
        for _ in 0..workers {
            let (tx, rx) = (done_tx.clone(), &jpg_rx);
            s.spawn(move || {
                let r = (|| -> Result<()> {
                    let mut enc = JpegEncoder::new(QUALITY, Chroma::Half)?;
                    tx.send(Done::Ready)?;
                    loop {
                        let job = rx.lock().map_err(|_| "worker panicked")?.recv();
                        let Ok((frame, t0)) = job else { return Ok(()) };
                        let n = enc.encode(&frame, W, H)?.len();
                        drop(frame);
                        tx.send(Done::Jpeg(t0.elapsed(), n))?;
                    }
                })();
                if let Err(e) = r { let _ = tx.send(Done::Failed(e.to_string())); }
            });
        }
        for _ in 0..=workers {
            if let Done::Failed(e) = done.recv_timeout(Duration::from_secs(20))? { return Err(e.into()) }
        }

        let mut cam = camera()?;
        let mut pool: Vec<Arc<Vec<u8>>> = (0..8).map(|_| Arc::new(vec![0; cam.frame_len()])).collect();
        let (mut det_pending, mut jpg_pending) = (0, 0);
        let (mut det_lat, mut jpg_lat) = (vec![], vec![]);
        let (mut bytes, mut frames, mut damaged) = (0, 0u32, 0);
        let mut max_gap = Duration::ZERO;
        let (mut mhz_min, mut mhz_max) = (i64::MAX, 0);
        let opened = Instant::now();
        let mut start: Option<(Instant, (u64, u64))> = None;
        let mut last = opened;
        loop {
            let slot = pool.iter_mut().find_map(Arc::get_mut);
            let want = det_pending < 2 || jpg_pending < workers + 1;
            let mut now = Instant::now();
            let mut index = None;
            let bad = cam.next(|f| {
                now = Instant::now();
                if let (true, Some(buf), Some(f)) = (want, slot, f) {
                    buf.copy_from_slice(f);
                    index = Some(buf.as_ptr());
                }
            })?;
            if start.is_none() && now - opened > Duration::from_secs(2) {
                start = Some((now, cpu_ticks()?));
            } else if start.is_some() {
                frames += 1;
                damaged += u32::from(bad);
                max_gap = max_gap.max(now - last);
                if frames % 30 == 0 {
                    let f = cpu_mhz();
                    (mhz_min, mhz_max) = (mhz_min.min(f), mhz_max.max(f));
                }
            }
            last = now;
            if let Some(frame) = index.and_then(|p| pool.iter().find(|a| a.as_ptr() == p)) {
                if det_pending < 2 { det_tx.send((frame.clone(), now))?; det_pending += 1; }
                if jpg_pending < workers + 1 { jpg_tx.send((frame.clone(), now))?; jpg_pending += 1; }
            }
            for d in done.try_iter() {
                match d {
                    Done::Detect(l) => { det_pending -= 1; if start.is_some() { det_lat.push(l) } }
                    Done::Jpeg(l, n) => { jpg_pending -= 1; if start.is_some() { jpg_lat.push(l); bytes += n } }
                    Done::Failed(e) => return Err(e.into()),
                    Done::Ready => {}
                }
            }
            if let Some((t, c0)) = start && now - t >= Duration::from_secs(secs) {
                let (el, c1) = ((now - t).as_secs_f64(), cpu_ticks()?);
                let busy = busy_percent(c0, c1);
                println!("COMBINED jpeg workers={workers}, {el:.0}s: capture {:.1} fps (max gap {} ms, errors {damaged}) | detect {:.1} fps | jpeg {:.1} fps, {:.1} Mbit/s | CPU {busy:.0}% of 4 cores | {:.1} C, {mhz_min}-{mhz_max} MHz",
                    f64::from(frames) / el, max_gap.as_millis(), det_lat.len() as f64 / el, jpg_lat.len() as f64 / el, bytes as f64 * 8.0 / el / 1e6, temperature());
                stats("detect latency", det_lat);
                stats("jpeg latency", jpg_lat);
                return Ok(());
            }
        }
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let [_, lib, jpeg] = args.as_slice() else { return Err("usage: bench <libtensorflowlite_c.so> <frame.jpg>".into()) };
    println!("start {:.1} C", temperature());
    stages(lib, jpeg)?;
    combined(lib, 1, 15)?;
    combined(lib, 2, 15)
}
