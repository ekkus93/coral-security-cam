//! Runs detection models over a directory of JPEGs and prints every "person".
//! Usage: compare_models <libtensorflowlite_c.so> <photo directory> <model>...
//! METHOD=nearest or METHOD=average limits it to one resize method.
//! Output, tab separated: model, resize method, photo, "score ymin xmin ymax xmax;..."

use coral_security_cam::{Result, convert::resize_rgb_average, detect::Detector};
use std::time::Instant;
use std::{env, fs, path::Path, thread};
use turbojpeg::{Image, PixelFormat};

struct Photo { name: String, image: Image<Vec<u8>> }

fn load(dir: &str) -> Result<Vec<Photo>> {
    let mut paths: Vec<_> = fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect::<std::result::Result<_, _>>()?;
    paths.sort();
    let part = paths.len().div_ceil(4).max(1);
    thread::scope(|s| {
        let threads: Vec<_> = paths.chunks(part).map(|c| s.spawn(move || c.iter().map(|p| {
            let image = turbojpeg::decompress(&fs::read(p)?, PixelFormat::RGB)?;
            Ok(Photo { name: p.file_name().unwrap_or_default().to_string_lossy().into(), image })
        }).collect::<Result<Vec<_>>>())).collect();
        let mut all = vec![];
        for t in threads { all.extend(t.join().map_err(|_| "decoder panicked")??) }
        Ok(all)
    })
}

/// The resize methods that METHOD asks for.
fn methods(only: Option<&str>) -> Result<Vec<&'static str>> {
    match only {
        None => Ok(vec!["nearest", "average"]),
        Some("nearest") => Ok(vec!["nearest"]),
        Some("average") => Ok(vec!["average"]),
        Some(other) => Err(format!("METHOD is \"{other}\", but must be nearest or average, or not set").into()),
    }
}

/// Checks everything that doesn't need the Edge TPU.
fn inputs(dir: &str, models: &[String], only: Option<&str>) -> Result<(Vec<Photo>, Vec<&'static str>)> {
    let methods = methods(only)?;
    if models.is_empty() { return Err("name at least one model (.tflite)".into()) }
    if let Some(m) = models.iter().find(|m| !Path::new(m).is_file()) { return Err(format!("there is no model {m}").into()) }
    let photos = load(dir).map_err(|e| format!("can't read the photos in {dir}: {e}"))?;
    if photos.is_empty() { return Err(format!("there are no photos in {dir}").into()) }
    Ok((photos, methods))
}

/// Picks one source pixel per output pixel, like `yuyv_to_rgb_scaled`.
fn resize_nearest(src: &Image<Vec<u8>>, out: &mut [u8], w: usize, h: usize) {
    for (oy, row) in out.chunks_exact_mut(w * 3).enumerate() {
        for (ox, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let i = (oy * src.height / h * src.width + ox * src.width / w) * 3;
            px.copy_from_slice(&src.pixels[i..i + 3]);
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let [_, lib, dir, models @ ..] = args.as_slice() else { return Err("usage: compare_models <lib> <photos> <model>...".into()) };
    let only = env::var_os("METHOD").map(|m| m.to_string_lossy().into_owned());
    let (photos, methods) = inputs(dir, models, only.as_deref())?;
    for path in models {
        let model = Path::new(path).file_stem().unwrap_or_default().to_string_lossy();
        let mut det = Detector::new(lib, path)?;
        let (w, h) = (det.width(), det.height());
        let mut times = vec![];
        for &method in &methods {
            for Photo { name, image } in &photos {
                if method == "nearest" { resize_nearest(image, det.input(), w, h) }
                else { resize_rgb_average(&image.pixels, image.width, image.height, det.input(), w, h) }
                let start = Instant::now();
                let found = det.run(0.1)?;
                times.push(start.elapsed());
                let people: Vec<String> = found.iter().filter(|d| d.class == 0)
                    .map(|d| format!("{:.3} {:.3} {:.3} {:.3} {:.3}", d.score, d.bbox[0], d.bbox[1], d.bbox[2], d.bbox[3])).collect();
                println!("{model}\t{method}\t{name}\t{}", people.join(";"));
            }
        }
        times.sort();
        println!("#\t{model}\t{w}x{h}\t{:.1}", times[times.len() / 2].as_secs_f64() * 1e3);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_what_it_cannot_use() {
        let dir = env::temp_dir().join(format!("compare-models-test-{}", std::process::id()));
        let photos = dir.join("photos");
        fs::create_dir_all(&photos).unwrap();
        let model = dir.join("m.tflite").to_string_lossy().into_owned();
        fs::write(&model, b"").unwrap();
        let run = |models: &[String], only: Option<&str>| inputs(photos.to_str().unwrap(), models, only)
            .map(|(p, m)| (p.len(), m)).map_err(|e| e.to_string());
        let one = [model];
        assert!(run(&one, None).unwrap_err().contains("no photos"));
        let picture = Image { pixels: vec![90u8; 16 * 16 * 3], width: 16, pitch: 48, height: 16, format: PixelFormat::RGB };
        fs::write(photos.join("a.jpg"), &*turbojpeg::compress(picture.as_deref(), 90, turbojpeg::Subsamp::Sub2x2).unwrap()).unwrap();
        assert_eq!(run(&one, None).unwrap(), (1, vec!["nearest", "average"]));
        for m in ["nearest", "average"] { assert_eq!(run(&one, Some(m)).unwrap(), (1, vec![m])) }
        for m in ["", "Nearest", "both"] { assert!(run(&one, Some(m)).unwrap_err().contains("must be nearest or average")) }
        assert!(run(&[], None).unwrap_err().contains("at least one model"));
        assert!(run(&["missing.tflite".into()], None).unwrap_err().contains("no model missing.tflite"));
        fs::write(photos.join("b.jpg"), b"not a photo").unwrap();
        assert!(run(&one, None).unwrap_err().contains("can't read the photos"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
