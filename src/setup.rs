//! Guided setup: watches the empty room for a while, and suggests a threshold
//! and areas to ignore from everything that was mistaken for a person.

use crate::{detect::Detection, settings::{Settings, Zone}};
use serde::Serialize;

/// Time to leave the room before learning starts.
const LEAVE_MS: i64 = 30_000;
/// Recording is paused at most this long for the walk test.
const WALK_MS: i64 = 10 * 60_000;
/// Mistakes whose middles are this close belong together (picture fractions).
const NEAR: f32 = 0.04;
/// Safety margin above the highest score seen.
const MARGIN: f32 = 0.05;
/// More ignored areas than this would hide too much of the room.
const FEW: usize = 3;

/// Mistakes at one spot.
#[derive(Debug, Clone, Serialize)]
pub struct Spot { x0: f32, y0: f32, x1: f32, y1: f32, score: f32, times: u32 }

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub threshold: f32,
    /// Existing areas that were kept, and new ones.
    pub ignore: Vec<Zone>,
    /// Places where something looked like a person, and the highest score.
    pub spots: usize,
    pub highest: f32,
    /// Something moved or was very clearly a person: the room wasn't empty.
    pub not_empty: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
pub enum Setup {
    #[default]
    Idle,
    Learning { start: i64, end: i64, #[serde(skip)] keep: Vec<Zone>, #[serde(skip)] spots: Vec<Spot>, checks: u32 },
    Done { suggestion: Suggestion },
    Walk { end: i64 },
}

impl Setup {
    pub fn learn(now: i64, minutes: u32, keep: Vec<Zone>) -> Self {
        let start = now + LEAVE_MS;
        Self::Learning { start, end: start + i64::from(minutes) * 60_000, keep, spots: vec![], checks: 0 }
    }

    pub fn walk(now: i64) -> Self { Self::Walk { end: now + WALK_MS } }

    /// Whether recording has to pause.
    pub fn pausing(&self) -> bool { matches!(self, Self::Learning { .. } | Self::Walk { .. }) }

    /// Takes the detections of one picture. True while recording has to pause.
    pub fn observe(&mut self, now: i64, found: &[Detection]) -> bool {
        match self {
            Self::Idle | Self::Done { .. } => false,
            Self::Walk { end } => {
                let going = now < *end;
                if !going { *self = Self::Idle }
                going
            }
            Self::Learning { start, end, keep, spots, checks } => {
                if now >= *end {
                    *self = Self::Done { suggestion: suggest(spots, keep) };
                    return false;
                }
                if now >= *start {
                    *checks += 1;
                    for d in found.iter().filter(|d| d.class == 0) {
                        let [y0, x0, y1, x1] = d.bbox;
                        let (x, y) = (((x0 + x1) / 2.0).clamp(0.0, 1.0), ((y0 + y1) / 2.0).clamp(0.0, 1.0));
                        if !keep.iter().any(|z| z.contains(x, y)) { add(spots, x, y, d.score) }
                    }
                }
                true
            }
        }
    }
}

fn add(spots: &mut Vec<Spot>, x: f32, y: f32, score: f32) {
    let near = |s: &Spot| x > s.x0 - NEAR && x < s.x1 + NEAR && y > s.y0 - NEAR && y < s.y1 + NEAR;
    let mut merged = Spot { x0: x, y0: y, x1: x, y1: y, score, times: 1 };
    // a detection between two spots joins them
    spots.retain(|s| {
        if !near(s) { return true }
        merged = Spot {
            x0: merged.x0.min(s.x0), y0: merged.y0.min(s.y0), x1: merged.x1.max(s.x1), y1: merged.y1.max(s.y1),
            score: merged.score.max(s.score), times: merged.times + s.times,
        };
        false
    });
    spots.push(merged);
}

fn suggest(spots: &[Spot], keep: &[Zone]) -> Suggestion {
    let over = |t: f32| spots.iter().filter(move |s| s.score > t - MARGIN);
    let count = |n: &u8| over(f32::from(*n) / 20.0).count();
    // 35 to 50 %: the fewest areas, then the lowest threshold; up to 70 % if
    // that still leaves many
    let best = (7..=10).min_by_key(|n| (count(n), *n)).filter(|n| count(n) <= FEW);
    let threshold = f32::from(best.or_else(|| (11..=14).find(|n| count(n) <= FEW)).unwrap_or(14)) / 20.0;
    let mut worst: Vec<_> = over(threshold).collect();
    worst.sort_by(|a, b| b.score.total_cmp(&a.score));
    let new = worst.into_iter().map(|s| {
        let pad = NEAR / 2.0;
        let (x, y) = ((s.x0 - pad).max(0.0), (s.y0 - pad).max(0.0));
        Zone { x, y, w: (s.x1 + pad).min(1.0) - x, h: (s.y1 + pad).min(1.0) - y }
    });
    Suggestion {
        threshold,
        ignore: keep.iter().copied().chain(new).take(Settings::MAX_ZONES).collect(),
        spots: over(0.35).count(),
        highest: spots.iter().map(|s| s.score).fold(0.0, f32::max),
        not_empty: over(0.35).any(|s| s.score > 0.8 || s.x1 - s.x0 > 0.2 || s.y1 - s.y0 > 0.2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32, score: f32) -> Detection {
        Detection { class: 0, score, bbox: [y - 0.05, x - 0.02, y + 0.05, x + 0.02] }
    }
    /// Result after one minute of the same detections, with a little jitter.
    fn learned(found: &[Detection], keep: Vec<Zone>) -> Suggestion {
        let mut s = Setup::learn(0, 1, keep);
        assert!(s.observe(1000, &[at(0.5, 0.5, 0.95)]), "someone leaving the room doesn't count");
        for i in 0..300 {
            let shift = (i % 3) as f32 * 0.005;
            let moved: Vec<_> = found.iter().map(|d| Detection { bbox: d.bbox.map(|v| v + shift), ..*d }).collect();
            assert!(s.observe(30_000 + i * 200, &moved));
        }
        assert!(!s.observe(90_000, &[]));
        match s { Setup::Done { suggestion } => suggestion, s => panic!("{s:?}") }
    }

    #[test]
    fn quiet_room() {
        let s = learned(&[at(0.3, 0.3, 0.2)], vec![]);
        assert_eq!((s.threshold, s.ignore.len(), s.spots, s.not_empty), (0.35, 0, 0, false));
    }

    #[test]
    fn weak_mistakes_raise_the_threshold() {
        let s = learned(&[at(0.3, 0.5, 0.38), at(0.6, 0.5, 0.42)], vec![]);
        assert_eq!((s.threshold, s.ignore.len(), s.spots), (0.5, 0, 2));
    }

    #[test]
    fn strong_mistakes_become_small_areas() {
        let s = learned(&[at(0.3, 0.5, 0.61), at(0.8, 0.5, 0.33)], vec![]);
        assert_eq!((s.ignore.len(), s.not_empty), (1, false));
        let z = s.ignore[0];
        assert!(z.contains(0.3, 0.5) && z.contains(0.31, 0.51) && z.w < 0.06 && z.h < 0.06, "{z:?}");
        // together they must silence everything that was seen
        assert_eq!(s.threshold, 0.4);
    }

    #[test]
    fn existing_areas_are_kept_and_not_repeated() {
        let old = Zone { x: 0.2, y: 0.4, w: 0.2, h: 0.2 };
        let s = learned(&[at(0.3, 0.5, 0.7)], vec![old]);
        assert_eq!((s.ignore, s.spots), (vec![old], 0));
    }

    #[test]
    fn notices_people() {
        assert!(learned(&[at(0.5, 0.5, 0.9)], vec![]).not_empty);
        let mut s = Setup::learn(0, 1, vec![]);
        for i in 0..100 { s.observe(30_000 + i * 200, &[at(0.2 + i as f32 * 0.005, 0.5, 0.6)]); }
        s.observe(90_000, &[]);
        assert!(matches!(s, Setup::Done { suggestion } if suggestion.not_empty && suggestion.spots == 1));
    }

    #[test]
    fn many_mistakes_stay_within_limits() {
        let found: Vec<_> = (0..40).map(|i| at(0.05 + (i % 8) as f32 * 0.12, 0.1 + (i / 8) as f32 * 0.18, 0.75)).collect();
        let s = learned(&found, vec![]);
        assert_eq!((s.threshold, s.ignore.len()), (0.7, Settings::MAX_ZONES));
        Settings { threshold: s.threshold, ignore: s.ignore, ..Settings::default() }.check().unwrap();
        let mut walk = Setup::walk(0);
        assert!(walk.observe(WALK_MS - 1, &[]) && !walk.observe(WALK_MS, &[]) && matches!(walk, Setup::Idle));
    }
}
