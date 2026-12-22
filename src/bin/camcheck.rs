//! Checks that the camera delivers frames: camcheck WIDTHxHEIGHT@FPS ...
//! Saves nothing.
use coral_security_cam::camera::Camera;
use std::time::Instant;

fn main() {
    for mode in std::env::args().skip(1) {
        let n: Vec<u32> = mode.split(['x', '@']).filter_map(|v| v.parse().ok()).collect();
        let &[w, h, fps] = &n[..] else { eprintln!("bad mode {mode}"); std::process::exit(2) };
        let start = Instant::now();
        let (mut frames, mut short) = (0, 0);
        let r = Camera::open("/dev/video1", w, h, fps).and_then(|mut c| {
            while frames < 30 { c.next(|f| if f.is_some() { frames += 1 } else { short += 1 })?; }
            Ok(())
        });
        println!("{mode}: {frames} frames ({short} incomplete) in {:.1} s {}", start.elapsed().as_secs_f32(), r.err().map_or("ok".into(), |e| e.to_string()));
    }
}
