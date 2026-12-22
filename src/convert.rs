//! Pixel conversions from the camera's YUYV (4:2:2) frames.

use crate::Result;
use std::time::{Duration, Instant};
use turbojpeg::{Compressor, Subsamp, YuvImage};

/// Shrinks a YUYV frame to `out_w` x `out_h` RGB (nearest neighbour, full-range BT.601).
pub fn yuyv_to_rgb_scaled(src: &[u8], w: usize, h: usize, out: &mut [u8], out_w: usize, out_h: usize) {
    assert_eq!(src.len(), w * h * 2);
    assert_eq!(out.len(), out_w * out_h * 3);
    for (oy, row) in out.chunks_exact_mut(out_w * 3).enumerate() {
        let line = &src[oy * h / out_h * w * 2..][..w * 2];
        for (ox, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x = ox * w / out_w;
            let pair = x / 2 * 4;
            let y = i32::from(line[x * 2]);
            let u = i32::from(line[pair + 1]) - 128;
            let v = i32::from(line[pair + 3]) - 128;
            // coefficients scaled by 2^16
            let clamp = |c: i32| (y + ((c + 32768) >> 16)).clamp(0, 255) as u8;
            px[0] = clamp(91881 * v);
            px[1] = clamp(-22554 * u - 46802 * v);
            px[2] = clamp(116130 * u);
        }
    }
}

/// Shrinks YUYV to RGB by averaging all source pixels under each output pixel.
/// This is what the detection threshold was measured with.
pub fn yuyv_to_rgb_average(src: &[u8], w: usize, h: usize, out: &mut [u8], out_w: usize, out_h: usize) {
    assert_eq!(src.len(), w * h * 2);
    assert_eq!(out.len(), out_w * out_h * 3);
    let span = |o: usize, n: usize, out_n: usize| {
        let a = o * n / out_n;
        a..((o + 1) * n / out_n).max(a + 1)
    };
    let columns: Vec<_> = (0..out_w).map(|o| span(o, w, out_w)).collect();
    let mut sums = vec![[0i32; 3]; out_w];
    for (oy, row) in out.chunks_exact_mut(out_w * 3).enumerate() {
        let ys = span(oy, h, out_h);
        let lines = ys.len() as i32;
        sums.fill([0; 3]);
        for y in ys {
            let line = &src[y * w * 2..][..w * 2];
            for (sum, xs) in sums.iter_mut().zip(&columns) {
                for x in xs.clone() {
                    let pair = x / 2 * 4;
                    sum[0] += i32::from(line[x * 2]);
                    sum[1] += i32::from(line[pair + 1]) - 128;
                    sum[2] += i32::from(line[pair + 3]) - 128;
                }
            }
        }
        for ((px, sum), xs) in row.as_chunks_mut::<3>().0.iter_mut().zip(&sums).zip(&columns) {
            let n = (lines * xs.len() as i32) as f32;
            let [y, u, v] = sum.map(|s| s as f32 / n);
            *px = [y + 1.402 * v, y - 0.344_14 * u - 0.714_14 * v, y + 1.772 * u].map(|c| (c + 0.5) as u8);
        }
    }
}

/// Resizes an RGB image, averaging all source pixels under each output pixel
/// (slower than picking one, but keeps small objects recognisable).
pub fn resize_rgb_average(src: &[u8], w: usize, h: usize, out: &mut [u8], out_w: usize, out_h: usize) {
    assert_eq!(src.len(), w * h * 3);
    assert_eq!(out.len(), out_w * out_h * 3);
    let span = |o: usize, n: usize, out_n: usize| {
        let a = o * n / out_n;
        a..((o + 1) * n / out_n).max(a + 1)
    };
    for (oy, row) in out.chunks_exact_mut(out_w * 3).enumerate() {
        for (ox, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let (ys, xs) = (span(oy, h, out_h), span(ox, w, out_w));
            let count = (ys.len() * xs.len()) as u32;
            let mut sum = [count / 2; 3];
            for y in ys {
                for p in src[(y * w + xs.start) * 3..(y * w + xs.end) * 3].as_chunks::<3>().0 {
                    for (s, c) in sum.iter_mut().zip(p) { *s += u32::from(*c) }
                }
            }
            *px = sum.map(|s| (s / count) as u8);
        }
    }
}

/// Splits YUYV into consecutive Y, U and V planes (4:2:2).
pub fn yuyv_to_planar(src: &[u8], out: &mut [u8]) {
    assert_eq!(src.len(), out.len());
    assert_eq!(src.len() % 4, 0);
    let n = src.len() / 2;
    let (y, uv) = out.split_at_mut(n);
    let (u, v) = uv.split_at_mut(n / 2);
    for (((s, y), u), v) in src.as_chunks::<4>().0.iter().zip(y.as_chunks_mut::<2>().0).zip(u).zip(v) {
        y[0] = s[0];
        *u = s[1];
        y[1] = s[2];
        *v = s[3];
    }
}

/// Like `yuyv_to_planar`, but with half the colour rows (4:2:0): each pair of
/// rows is averaged. Less to compress; width and height must be even.
pub fn yuyv_to_planar_420(src: &[u8], w: usize, h: usize, out: &mut [u8]) {
    assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
    assert_eq!(src.len(), w * h * 2);
    assert_eq!(out.len(), w * h * 3 / 2);
    let (y, uv) = out.split_at_mut(w * h);
    let (u, v) = uv.split_at_mut(w * h / 4);
    let rows = src.chunks_exact(w * 4).zip(y.chunks_exact_mut(w * 2));
    for ((src, y), (u, v)) in rows.zip(u.chunks_exact_mut(w / 2).zip(v.chunks_exact_mut(w / 2))) {
        let (s0, s1) = src.split_at(w * 2);
        let (y0, y1) = y.split_at_mut(w);
        let (s0, s1) = (s0.as_chunks::<4>().0, s1.as_chunks::<4>().0);
        let (y0, y1) = (y0.as_chunks_mut::<2>().0, y1.as_chunks_mut::<2>().0);
        let mean = |a: u8, b: u8| (u16::from(a) + u16::from(b)).div_ceil(2) as u8;
        for (((((a, b), y0), y1), u), v) in s0.iter().zip(s1).zip(y0).zip(y1).zip(u).zip(v) {
            *y0 = [a[0], a[2]];
            *y1 = [b[0], b[2]];
            *u = mean(a[1], b[1]);
            *v = mean(a[3], b[3]);
        }
    }
}

/// Outlines boxes (top, left, bottom, right; 0 to 1) on a YUYV picture: teal
/// with a dark edge, so that they show on any background.
pub fn draw_boxes(yuyv: &mut [u8], width: usize, height: usize, boxes: &[[f32; 4]]) {
    const DARK: [u8; 3] = [20, 128, 128];
    const TEAL: [u8; 3] = [195, 143, 71];
    // two pixels share their colour, so all sizes across are even
    const EDGE: usize = 2;
    const LINE: usize = 6;
    for b in boxes {
        let at = |v: f32, size: usize| (v.clamp(0.0, 1.0) * size as f32) as usize & !1;
        let (top, left, bottom, right) = (at(b[0], height), at(b[1], width), at(b[2], height), at(b[3], width));
        for y in top..bottom {
            for x in (left..right).step_by(2) {
                // distance to the nearest side
                let d = (y - top).min(bottom - 1 - y).min(x - left).min(right - 2 - x);
                if d >= LINE + EDGE { continue }
                let [l, u, v] = if (EDGE..LINE).contains(&d) { TEAL } else { DARK };
                let i = (y * width + x) * 2;
                yuyv[i..i + 4].copy_from_slice(&[l, u, l, v]);
            }
        }
    }
}

/// Colour detail kept in the JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    /// Everything the camera delivers (4:2:2).
    Full,
    /// Half the colour rows (4:2:0): smaller and faster.
    Half,
}

/// JPEG encoder for YUYV frames; keeps its buffers between frames.
pub struct JpegEncoder {
    compressor: Compressor,
    planar: Vec<u8>,
    chroma: Chroma,
    /// How long the last frame's plane split took (the rest is compression).
    pub split_time: Duration,
}

impl JpegEncoder {
    pub fn new(quality: i32, chroma: Chroma) -> Result<Self> {
        let mut compressor = Compressor::new()?;
        compressor.set_quality(quality)?;
        Ok(Self { compressor, planar: Vec::new(), chroma, split_time: Duration::ZERO })
    }

    pub fn encode(&mut self, yuyv: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
        let start = Instant::now();
        let subsamp = match self.chroma {
            Chroma::Full => {
                self.planar.resize(width * height * 2, 0);
                yuyv_to_planar(yuyv, &mut self.planar);
                Subsamp::Sub2x1
            }
            Chroma::Half => {
                self.planar.resize(width * height * 3 / 2, 0);
                yuyv_to_planar_420(yuyv, width, height, &mut self.planar);
                Subsamp::Sub2x2
            }
        };
        self.split_time = start.elapsed();
        let image = YuvImage { pixels: self.planar.as_slice(), width, align: 1, height, subsamp };
        Ok(self.compressor.compress_yuv_to_vec(image)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_split() {
        let mut out = [0; 8];
        yuyv_to_planar(&[1, 2, 3, 4, 5, 6, 7, 8], &mut out);
        assert_eq!(out, [1, 3, 5, 7, 2, 6, 4, 8]);
    }

    #[test]
    fn colours() {
        // (y, u, v) -> RGB of pure red, green, blue, grey in full-range BT.601
        for (yuv, rgb) in [
            ([76, 85, 255], [254, 0, 0]),
            ([150, 44, 21], [0, 255, 1]),
            ([29, 255, 107], [0, 0, 254]),
            ([128, 128, 128], [128, 128, 128]),
        ] {
            let mut out = [0; 3];
            yuyv_to_rgb_scaled(&[yuv[0], yuv[1], yuv[0], yuv[2]], 2, 1, &mut out, 1, 1);
            for (a, b) in out.iter().zip(rgb) {
                assert!(i32::from(*a).abs_diff(b) <= 2, "{yuv:?} -> {out:?}, expected {rgb:?}");
            }
        }
    }

    #[test]
    fn yuyv_average_matches_rgb_average() {
        let (w, h) = (64, 36);
        // smooth, moderate colours, so that no single pixel is clipped
        let src: Vec<u8> = (0..w * h * 2).map(|i| if i % 2 == 0 { 90 + (i * 7 % 60) as u8 } else { 118 + (i * 5 % 20) as u8 }).collect();
        let mut full = vec![0; w * h * 3];
        yuyv_to_rgb_scaled(&src, w, h, &mut full, w, h);
        let (mut a, mut b) = (vec![0; 15 * 15 * 3], vec![0; 15 * 15 * 3]);
        resize_rgb_average(&full, w, h, &mut a, 15, 15);
        yuyv_to_rgb_average(&src, w, h, &mut b, 15, 15);
        assert!(a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 1));
    }

    #[test]
    fn average_resize() {
        let mut out = [0; 6];
        // 4x1 -> 2x1 averages pairs, then 2x1 -> 2x1 copies
        resize_rgb_average(&[0, 10, 20, 10, 20, 40, 100, 100, 100, 200, 200, 200], 4, 1, &mut out, 2, 1);
        assert_eq!(out, [5, 15, 30, 150, 150, 150]);
        let src = out;
        resize_rgb_average(&src, 2, 1, &mut out, 2, 1);
        assert_eq!(out, src);
        let mut big = [0; 12];
        resize_rgb_average(&src, 2, 1, &mut big, 4, 1);
        assert_eq!(big, [5, 15, 30, 5, 15, 30, 150, 150, 150, 150, 150, 150]);
    }

    #[test]
    fn scaling_picks_the_right_pixels() {
        // 4x2, grey levels per pixel -> 2x1 takes columns 0 and 2 of row 0
        let src = [10, 128, 20, 128, 30, 128, 40, 128, 50, 128, 60, 128, 70, 128, 80, 128];
        let mut out = [0; 6];
        yuyv_to_rgb_scaled(&src, 4, 2, &mut out, 2, 1);
        assert_eq!(out, [10, 10, 10, 30, 30, 30]);
    }

    #[test]
    fn jpeg_round_trip() {
        let (w, h) = (64, 32);
        let src: Vec<u8> = [90, 100, 90, 160].repeat(w * h / 2);
        for chroma in [Chroma::Full, Chroma::Half] {
            let jpeg = JpegEncoder::new(90, chroma).unwrap().encode(&src, w, h).unwrap();
            let image = turbojpeg::decompress(&jpeg, turbojpeg::PixelFormat::RGB).unwrap();
            assert_eq!((image.width, image.height), (w, h));
            let mut want = [0; 3];
            yuyv_to_rgb_scaled(&src[..4], 2, 1, &mut want, 1, 1);
            for (a, b) in image.pixels[..3].iter().zip(want) {
                assert!(a.abs_diff(b) <= 4, "{:?} vs {want:?}", &image.pixels[..3]);
            }
        }
    }

    #[test]
    fn boxes_are_outlines() {
        let (w, h) = (64, 48);
        let mut p = [100, 128].repeat(w * h);
        draw_boxes(&mut p, w, h, &[[0.25, 0.25, 0.75, 0.75]]);
        let luma = |x: usize, y: usize| p[(y * w + x) * 2];
        // dark, teal, dark, then the untouched inside
        assert_eq!([15, 16, 18, 21, 22, 24].map(|x| luma(x, 24)), [100, 20, 195, 195, 20, 100]);
        assert_eq!([11, 12, 14, 17, 18, 20].map(|y| luma(32, y)), [100, 20, 195, 195, 20, 100]);
        assert_eq!((luma(47, 24), luma(48, 24), luma(32, 35), luma(32, 36)), (20, 100, 20, 100));
        // empty, reversed and overhanging boxes are harmless
        draw_boxes(&mut p, w, h, &[[0.5; 4], [0.9, 0.9, 0.1, 0.1], [-1.0, -1.0, 2.0, 2.0], [0.0, 0.0, 0.05, 0.05]]);
    }

    #[test]
    fn planar_split_420() {
        // 2x2: colour is the rounded mean of the two rows
        let mut out = [0; 6];
        yuyv_to_planar_420(&[1, 10, 2, 20, 3, 13, 4, 30], 2, 2, &mut out);
        assert_eq!(out, [1, 2, 3, 4, 12, 25]);
    }
}
