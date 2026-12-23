//! Notices when the picture shows next to nothing, as with a covered lens or
//! without light. Nobody can be seen then, so "empty" would be misleading.

use std::time::{Duration, Instant};

/// The picture is compared in this many cells per side, which evens out noise.
const CELLS: usize = 30;
/// Difference in brightness (of 255) between neighbours that counts as something to see.
const EDGE: f32 = 4.0;
/// Share of neighbours that differ. Rooms had more than 0.5 in measurements, a
/// covered lens 0. In between, the last answer holds.
const NOTHING: f32 = 0.05;
const SOMETHING: f32 = 0.08;
/// Someone may just walk by closely, or switch the light on.
const COVERED_AFTER: Duration = Duration::from_secs(10);
const CLEAR_AFTER: Duration = Duration::from_secs(3);

/// How much there is to see in an RGB picture: 0 for a plain or smooth one, at most 1.
pub fn detail(rgb: &[u8], w: usize, h: usize) -> f32 {
    assert!(rgb.len() == w * h * 3 && w >= CELLS && h >= CELLS);
    let mut cells = [[(0u32, 0u32); CELLS]; CELLS];
    for (y, row) in rgb.chunks_exact(w * 3).enumerate() {
        for (x, [r, g, b]) in row.as_chunks::<3>().0.iter().enumerate() {
            let c = &mut cells[y * CELLS / h][x * CELLS / w];
            c.0 += (77 * u32::from(*r) + 150 * u32::from(*g) + 29 * u32::from(*b)) >> 8;
            c.1 += 1;
        }
    }
    let cells = cells.map(|row| row.map(|(sum, n)| sum as f32 / n as f32));
    let differ = |a: f32, b: f32| usize::from((a - b).abs() > EDGE);
    let across: usize = cells.iter().flat_map(|r| r.windows(2)).map(|p| differ(p[0], p[1])).sum();
    let down: usize = cells.windows(2).flat_map(|r| r[0].iter().zip(&r[1])).map(|(a, b)| differ(*a, *b)).sum();
    (across + down) as f32 / (2 * CELLS * (CELLS - 1)) as f32
}

/// Whether the camera can see the room.
#[derive(Default)]
pub struct Sight {
    /// When it began to be the other way round than `covered` says.
    turned: Option<Instant>,
    /// Since when nothing is to be seen (ms since 1970).
    pub covered: Option<i64>,
}

impl Sight {
    /// Takes a picture's `detail`. `at` measures how long, as the clock may be
    /// set meanwhile; `now` is only what the clock says.
    pub fn update(&mut self, detail: f32, someone: bool, at: Instant, now: i64) {
        // who can see someone isn't covered
        let turned = if self.covered.is_some() { someone || detail >= SOMETHING } else { !someone && detail < NOTHING };
        if !turned { self.turned = None; return }
        let lasted = at.saturating_duration_since(*self.turned.get_or_insert(at));
        if lasted < if self.covered.is_some() { CLEAR_AFTER } else { COVERED_AFTER } { return }
        self.covered = if self.covered.is_some() { None } else { Some(now - lasted.as_millis() as i64) };
        self.turned = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 300;
    fn picture(f: impl Fn(usize, usize) -> u8) -> Vec<u8> { (0..N).flat_map(|y| (0..N).map(move |x| (x, y))).flat_map(|(x, y)| [f(x, y); 3]).collect() }
    /// Repeatable noise from 0 to 15.
    fn noise(x: usize, y: usize) -> u8 { ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(1_597_334_677)) >> 7) as u8 % 16 }

    #[test]
    fn a_covered_lens_shows_no_detail() {
        // black, noisy, and light that comes in from one side
        for p in [picture(|_, _| 0), picture(|x, y| 20 + noise(x, y)), picture(|x, y| 20 + (x / 10) as u8 + noise(x, y)), picture(|x, _| (x * 90 / N) as u8), picture(|_, _| 255)] {
            assert!(detail(&p, N, N) < NOTHING, "{}", detail(&p, N, N));
        }
        // a room, also with little light
        let room = |light: usize| picture(move |x, y| (((x / 25 + y / 25) % 2 * 100 + 40) * light / 100) as u8);
        for light in [100, 30, 10] { assert!(detail(&room(light), N, N) > SOMETHING, "{light}: {}", detail(&room(light), N, N)) }
        // a small lamp in the dark isn't enough to see someone
        assert!(detail(&picture(|x, y| if x < 20 && y < 20 { 255 } else { 0 }), N, N) < NOTHING);
    }

    #[test]
    fn only_lasting_changes_count() {
        let (start, mut s) = (Instant::now(), Sight::default());
        let mut at = |seconds: u64, detail, someone| { s.update(detail, someone, start + Duration::from_secs(seconds), 1_000_000 + seconds as i64 * 1000); s.covered };
        assert_eq!([at(0, 0.0, false), at(9, 0.0, false)], [None; 2]);
        // a short look at the room starts it again
        assert_eq!([at(10, 0.5, false), at(11, 0.0, false), at(20, 0.0, false)], [None; 3]);
        assert_eq!(at(21, 0.0, false), Some(1_011_000));
        // neither one nor the other
        assert_eq!([at(30, 0.06, false), at(40, 0.06, false)], [Some(1_011_000); 2]);
        assert_eq!([at(41, 0.5, false), at(43, 0.5, false), at(44, 0.0, false), at(45, 0.5, false), at(47, 0.5, false)], [Some(1_011_000); 5]);
        assert_eq!([at(48, 0.5, false), at(49, 0.06, false), at(70, 0.06, false)], [None; 3]);
        // someone who can be seen counts more than the measure
        assert_eq!([at(80, 0.0, true), at(100, 0.0, true)], [None; 2]);
        assert_eq!([at(101, 0.0, false), at(111, 0.0, false)], [None, Some(1_101_000)]);
        assert_eq!([at(112, 0.0, true), at(115, 0.0, true)], [Some(1_101_000), None]);
    }
}
