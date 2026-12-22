//! Takes test photos for comparing detection models and prints what the
//! current model sees in each.
//! Usage: photos <libtensorflowlite_c.so> <directory> <count> <seconds between>

use coral_security_cam::{Result, camera::Camera, convert::{Chroma, JpegEncoder, yuyv_to_rgb_scaled}, detect::Detector};
use std::time::{Duration, Instant};
use std::{env, fs};

const W: usize = 1280;
const H: usize = 720;
const MODEL: &str = "/usr/share/edgetpudemo/mobilenet_ssd_v1_coco_quant_postprocess_edgetpu.tflite";

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let [_, lib, dir, count, gap] = args.as_slice() else { return Err("usage: photos <lib> <dir> <count> <seconds>".into()) };
    let (count, gap) = (count.parse::<u32>()?, Duration::from_secs_f64(gap.parse()?));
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
