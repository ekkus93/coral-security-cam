//! Takes test photos for comparing detection models and prints what the
//! current model sees in each.
//! Usage: photos <libtensorflowlite_c.so> <directory> <count> <seconds between>

use coral_security_cam::{Result, camera::Camera, convert::{Chroma, JpegEncoder, yuyv_to_rgb_scaled}, detect::Detector};
use std::time::{Duration, Instant};
use std::{env, fs};

const W: usize = 1280;
const H: usize = 720;
const MODEL: &str = "/usr/share/edgetpudemo/mobilenet_ssd_v1_coco_quant_postprocess_edgetpu.tflite";

/// The number of photos and the time between them.
fn schedule(count: &str, gap: &str) -> Result<(u32, Duration)> {
    let count = count.parse::<u32>().map_err(|_| format!("\"{count}\" isn't a number of photos"))?;
    let gap = gap.parse().ok().and_then(|s| Duration::try_from_secs_f64(s).ok()).ok_or_else(|| format!("\"{gap}\" isn't a possible number of seconds"))?;
    // the clock has to be able to reach the last one
    if gap.checked_mul(count).and_then(|all| Instant::now().checked_add(all)).is_none() { return Err("that would take too long".into()) }
    Ok((count, gap))
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let [_, lib, dir, count, gap] = args.as_slice() else { return Err("usage: photos <lib> <dir> <count> <seconds>".into()) };
    let (count, gap) = schedule(count, gap)?;
    let mut det = Detector::new(lib, MODEL)?;
    let (w, h) = (det.width(), det.height());
    let mut enc = JpegEncoder::new(95, Chroma::Full)?;
    let mut cam = Camera::open("/dev/video1", W as u32, H as u32, 30)?;
    let mut frame = vec![0; cam.frame_len()];
    for _ in 0..45 { cam.next(|_| ())?; } // auto exposure
    let start = Instant::now();
    for n in 0..count {
        while start.elapsed() < gap * n { cam.next(|_| ())?; }
        let mut copied = false;
        while !copied { cam.next(|f| if let Some(f) = f { frame.copy_from_slice(f); copied = true })?; }
        fs::write(format!("{dir}/{n:02}.jpg"), enc.encode(&frame, W, H)?)?;
        yuyv_to_rgb_scaled(&frame, W, H, det.input(), w, h);
        let people: Vec<String> = det.run(0.3)?.iter().filter(|d| d.class == 0)
            .map(|d| format!("{:.2} at y,x..y,x {:.2?}", d.score, d.bbox)).collect();
        println!("{n:02}.jpg person: {}", if people.is_empty() { "none".into() } else { people.join("; ") });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_impossible_schedules() {
        for (count, gap) in [("1", "-1"), ("1", "-0.001"), ("1", "nan"), ("0", "inf"), ("1", "-inf"), ("1", "1e300"), ("4000000000", "1e19"), ("2", "1e19"), ("1", ""), ("-1", "1"), ("x", "1")] {
            assert!(schedule(count, gap).is_err(), "{count} {gap}");
        }
        for (count, gap, ms) in [("0", "0", 0), ("1", "2", 2000), ("20", "0.5", 500), ("3", "0", 0)] {
            assert_eq!(schedule(count, gap).unwrap(), (count.parse().unwrap(), Duration::from_millis(ms)));
        }
    }
}
