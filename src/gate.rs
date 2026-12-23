//! Decides, when a picture is taken, whether it may be stored.

use crate::{schedule::Schedule, settings::Settings};
use std::sync::Mutex;

/// Names one uninterrupted period: odd while recording is allowed, even
/// during a pause. Pictures of different periods must never be mixed.
pub type Period = u64;

pub fn allowed(p: Period) -> bool { p % 2 == 1 }

/// Has its own copy of what it needs, so that asking never waits for a
/// settings file to be written.
pub struct Gate(Mutex<State>);

struct State { armed: bool, schedule: Schedule, setup: bool, held: bool, period: Period }

impl State {
    fn check(&mut self, now: i64) -> Period {
        let open = self.armed && !self.setup && !self.held && self.schedule.active(now);
        if open != allowed(self.period) { self.period += 1 }
        self.period
    }
}

impl Gate {
    pub fn new(s: &Settings) -> Self {
        Self(Mutex::new(State { armed: s.armed, schedule: s.schedule.clone(), setup: false, held: false, period: 0 }))
    }

    /// The period at `now` (ms since 1970).
    pub fn check(&self, now: i64) -> Period { self.0.lock().unwrap().check(now) }

    /// Call when settings change, so that even the shortest pause counts.
    pub fn set_settings(&self, s: &Settings, now: i64) {
        let mut state = self.0.lock().unwrap();
        (state.armed, state.schedule) = (s.armed, s.schedule.clone());
        state.check(now);
    }

    /// Stops recording while it isn't certain which settings would survive a power cut.
    pub fn hold(&self, held: bool, now: i64) {
        let mut state = self.0.lock().unwrap();
        state.held = held;
        state.check(now);
    }

    /// Call when the guided setup starts or stops pausing the recording.
    pub fn set_setup(&self, pausing: bool, now: i64) {
        let mut state = self.0.lock().unwrap();
        state.setup = pausing;
        state.check(now);
    }
}

/// Gives each picture from the camera its period.
pub struct Stamp { last: Period, old: usize, buffers: usize }

impl Stamp {
    /// `buffers`: pictures that the camera driver can hold back.
    pub fn new(buffers: usize) -> Self { Self { last: 0, old: 0, buffers } }

    /// Call for every picture, with the gate's answer after receiving it.
    pub fn next(&mut self, now: Period) -> Period {
        if now != self.last {
            // these may have been taken before the change: all that were
            // waiting, and the one that was being exposed
            (self.last, self.old) = (now, self.buffers + 1);
        }
        if self.old > 0 && allowed(now) {
            self.old -= 1;
            return now - 1;
        }
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Hours;

    #[test]
    fn every_pause_starts_a_new_period() {
        let mut s = Settings::default();
        let g = Gate::new(&s);
        assert_eq!((g.check(0), g.check(1)), (1, 1));
        s.max_clip = 10;
        g.set_settings(&s, 2);
        assert_eq!(g.check(2), 1, "other settings don't interrupt");
        // off and on again before anyone asks
        g.set_settings(&Settings { armed: false, ..s.clone() }, 3);
        g.set_settings(&s, 3);
        assert_eq!(g.check(3), 3);
        g.set_setup(true, 4);
        assert_eq!(g.check(4), 4);
        g.set_settings(&Settings { armed: false, ..s.clone() }, 5);
        g.set_setup(false, 6);
        assert_eq!(g.check(6), 4, "still switched off");
        g.set_settings(&s, 7);
        assert_eq!(g.check(7), 5);
    }

    #[test]
    fn follows_the_schedule() {
        let mut days = [Hours::default(); 7];
        // 1970-01-01 was a Thursday
        days[3] = Hours { on: true, from: 60, to: 120 };
        let g = Gate::new(&Settings { schedule: Schedule { enabled: true, days, timezone: "UTC".into() }, ..Settings::default() });
        let minute = 60_000;
        assert_eq!([0, 60 * minute - 1, 60 * minute, 120 * minute - 1, 120 * minute].map(|t| g.check(t)), [0, 0, 1, 1, 2]);
    }

    #[test]
    fn pictures_from_before_a_resume_stay_out() {
        let mut s = Stamp::new(2);
        assert_eq!([1, 1, 1, 1, 1].map(|p| s.next(p)), [0, 0, 0, 1, 1]);
        assert_eq!([2, 2].map(|p| s.next(p)), [2, 2]);
        // resumed, and paused and resumed again while old pictures were waiting
        assert_eq!([3, 3, 5, 5, 5, 5].map(|p| s.next(p)), [2, 2, 4, 4, 4, 5]);
    }

    #[test]
    fn nothing_is_recorded_while_the_settings_are_uncertain() {
        let g = Gate::new(&Settings::default());
        assert_eq!(g.check(0), 1);
        g.hold(true, 1);
        assert_eq!(g.check(1), 2);
        g.set_settings(&Settings { max_clip: 10, ..Settings::default() }, 2);
        assert_eq!(g.check(2), 2, "still not");
        g.hold(false, 3);
        assert_eq!(g.check(3), 3);
    }
}
