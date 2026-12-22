//! Weekly recording hours, in local time.

use crate::Result;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

const DAY: u16 = 24 * 60;

/// Recording hours that start on one weekday, in minutes since midnight.
/// `to` before `from` ends the next day; equal times mean 24 hours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hours { pub on: bool, pub from: u16, pub to: u16 }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Schedule {
    /// When off, recording isn't limited to certain hours.
    pub enabled: bool,
    /// Monday first.
    pub days: [Hours; 7],
    /// Such as America/Los_Angeles.
    pub timezone: String,
}

impl Default for Schedule {
    fn default() -> Self {
        // evenings and nights
        Self { enabled: false, days: [Hours { on: true, from: 18 * 60, to: 8 * 60 }; 7], timezone: "UTC".into() }
    }
}

impl Schedule {
    pub fn check(&self) -> Result<()> {
        if TimeZone::get(&self.timezone).is_err() { return Err("Unknown time zone".into()) }
        if self.days.iter().any(|d| d.from >= DAY || d.to >= DAY) { return Err("Bad time in the schedule".into()) }
        if self.enabled && !self.days.iter().any(|d| d.on) { return Err("Choose at least one day, or turn the schedule off".into()) }
        Ok(())
    }

    fn zone(&self) -> TimeZone { TimeZone::get(&self.timezone).unwrap_or(TimeZone::UTC) }

    /// Whether to record at this time (ms since 1970).
    pub fn active(&self, now: i64) -> bool {
        if !self.enabled { return true }
        let Ok(t) = Timestamp::from_millisecond(now) else { return true };
        let t = t.to_zoned_datetime(self.zone());
        let day = t.weekday().to_monday_zero_offset() as usize;
        let minute = t.hour() as u16 * 60 + t.minute() as u16;
        let (today, yesterday) = (self.days[day], self.days[(day + 6) % 7]);
        let from_today = today.on && minute >= today.from && (minute < today.to || today.to <= today.from);
        // equal times run until the same time the next day
        let from_yesterday = yesterday.on && yesterday.to <= yesterday.from && minute < yesterday.to;
        from_today || from_yesterday
    }

    /// The next time after `now` that `active` becomes true (ms since 1970), if it ever does.
    pub fn next_start(&self, now: i64) -> Option<i64> {
        if !self.enabled { return None }
        let zone = self.zone();
        let from = Timestamp::from_millisecond(now).ok()?;
        let starts = |t: &i64| *t > now && self.active(*t) && !self.active(*t - 1);
        // hours lost to a clock change leave up to two weeks between starts
        let until = now + 16 * 24 * 60 * 60 * 1000;
        // Hours can begin when a clock change lands inside them, by skipping past
        // their start or going back to before their end.
        let best = zone.following(from).map(|t| t.timestamp().as_millisecond()).take_while(|&t| t < until).find(starts);
        // Otherwise they begin at their start time, which may happen twice.
        let mut date = from.to_zoned_datetime(zone.clone()).date();
        for _ in 0..=15 {
            let d = self.days[date.weekday().to_monday_zero_offset() as usize];
            if d.on {
                let start = zone.to_ambiguous_zoned_datetime(date.at((d.from / 60) as i8, (d.from % 60) as i8, 0, 0));
                let found = [start.clone().earlier(), start.later()].into_iter()
                    .filter_map(|t| Some(t.ok()?.timestamp().as_millisecond())).find(starts);
                if let Some(found) = found { return Some(best.map_or(found, |b| b.min(found))) }
            }
            date = date.tomorrow().ok()?;
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 { s.parse::<jiff::Timestamp>().unwrap().as_millisecond() }
    fn only(day: usize, from: u16, to: u16) -> Schedule {
        let mut s = Schedule { enabled: true, days: [Hours::default(); 7], timezone: "America/Los_Angeles".into() };
        s.days[day] = Hours { on: true, from, to };
        s.check().unwrap();
        s
    }

    #[test]
    fn hours_within_a_day() {
        let s = only(1, 9 * 60, 17 * 60 + 30); // Tuesday; 2026-12-22 is one, and the zone is 8 h behind
        assert!(!s.active(at("2026-12-22T08:59:00-08:00")) && s.active(at("2026-12-22T09:00:00-08:00")));
        assert!(s.active(at("2026-12-22T17:29:59-08:00")) && !s.active(at("2026-12-22T17:30:00-08:00")));
        assert!(!s.active(at("2026-12-23T12:00:00-08:00")));
        assert_eq!(s.next_start(at("2026-12-22T08:00:00-08:00")), Some(at("2026-12-22T09:00:00-08:00")));
        assert_eq!(s.next_start(at("2026-12-22T09:00:00-08:00")), Some(at("2026-12-29T09:00:00-08:00")));
    }

    #[test]
    fn hours_past_midnight() {
        let s = only(6, 22 * 60, 6 * 60); // Sunday night into Monday
        assert!(s.active(at("2026-12-20T23:00:00-08:00")) && s.active(at("2026-12-21T05:59:00-08:00")));
        assert!(!s.active(at("2026-12-21T06:00:00-08:00")) && !s.active(at("2026-12-21T23:00:00-08:00")));
        assert!(!s.active(at("2026-12-20T05:00:00-08:00")), "Saturday night isn't on");
        let day = only(1, 8 * 60, 8 * 60); // 24 hours from Tuesday 8:00
        assert!(day.active(at("2026-12-22T08:00:00-08:00")) && day.active(at("2026-12-23T07:59:00-08:00")));
        assert!(!day.active(at("2026-12-22T07:59:00-08:00")) && !day.active(at("2026-12-23T08:00:00-08:00")));
    }

    #[test]
    fn clock_changes_and_checks() {
        // summer time: the same wall clock time is an hour earlier in UTC
        let s = only(0, 9 * 60, 10 * 60);
        assert!(s.active(at("2026-07-06T09:30:00-07:00")) && !s.active(at("2026-07-06T08:30:00-07:00")));
        let night = only(6, 60 + 30, 5 * 60); // 2:30 is skipped on 2026-03-08, 1:30 isn't
        assert_eq!(night.next_start(at("2026-03-08T00:00:00-08:00")), Some(at("2026-03-08T01:30:00-08:00")));
        assert!(Schedule::default().active(0));
        assert!(Schedule { enabled: true, days: [Hours::default(); 7], ..Schedule::default() }.check().is_err());
        assert!(Schedule { days: [Hours { on: true, from: 1440, to: 0 }; 7], ..Schedule::default() }.check().is_err());
        assert!(Schedule { timezone: "Mars/Base".into(), ..Schedule::default() }.check().is_err());
    }

    fn next(s: &Schedule, now: &str) -> Option<i64> { s.next_start(at(now)) }

    #[test]
    fn next_start_when_clocks_jump_forward() {
        // 2:00 to 3:00 doesn't happen on 2026-03-08
        let cut = only(6, 2 * 60 + 30, 4 * 60);
        assert_eq!(next(&cut, "2026-03-08T00:00:00-08:00"), Some(at("2026-03-08T03:00:00-07:00")));
        let lost = only(6, 2 * 60 + 15, 2 * 60 + 45);
        assert_eq!(next(&lost, "2026-03-08T00:00:00-08:00"), Some(at("2026-03-15T02:15:00-07:00")));
        // two weeks away
        assert_eq!(next(&lost, "2026-03-01T02:45:00-08:00"), Some(at("2026-03-15T02:15:00-07:00")));
    }

    #[test]
    fn next_start_when_clocks_repeat_an_hour() {
        // 1:00 to 2:00 happens twice on 2026-11-01
        let s = only(6, 60 + 30, 2 * 60);
        assert_eq!(next(&s, "2026-11-01T00:00:00-07:00"), Some(at("2026-11-01T01:30:00-07:00")));
        assert_eq!(next(&s, "2026-11-01T01:30:00-07:00"), Some(at("2026-11-01T01:30:00-08:00")));
        // ends in the first pass, and going back to 1:00 resumes it
        let ends = only(6, 0, 60 + 30);
        assert_eq!(next(&ends, "2026-11-01T01:45:00-07:00"), Some(at("2026-11-01T01:00:00-08:00")));
    }

    #[test]
    fn next_start_skips_hours_that_continue() {
        let mut s = only(0, 22 * 60, 0); // Monday night runs into Tuesday's hours
        s.days[1] = Hours { on: true, from: 0, to: 60 };
        assert_eq!(next(&s, "2026-12-21T23:00:00-08:00"), Some(at("2026-12-28T22:00:00-08:00")));
        s.days = [Hours { on: true, from: 8 * 60, to: 8 * 60 }; 7];
        assert_eq!(next(&s, "2026-12-22T12:00:00-08:00"), None, "never stops, so never starts");
        assert_eq!(Schedule::default().next_start(0), None, "not limited to hours");
    }

    /// Compares with a minute-by-minute scan of `active` around clock changes.
    #[test]
    fn next_start_agrees_with_active() {
        const MIN: i64 = 60_000;
        let daily = |from, to| [Hours { on: true, from, to }; 7];
        let one = |day: usize, from, to| only(day, from, to).days;
        let mut mixed = daily(23 * 60 + 30, 30);
        mixed[5] = Hours { on: true, from: 60 + 15, to: 60 + 15 };
        mixed[6] = Hours { on: true, from: 2 * 60 + 30, to: 60 + 45 };
        let schedules = [
            daily(18 * 60, 8 * 60), daily(60 + 30, 2 * 60 + 30), daily(0, 60 + 30), daily(2 * 60 + 15, 2 * 60 + 45), mixed,
            one(6, 2 * 60 + 30, 4 * 60), one(6, 2 * 60, 3 * 60), one(6, 60, 60), one(5, 22 * 60, 60 + 30),
        ];
        // Havana changes at midnight, Lord Howe by half an hour
        for (zone, change) in [("America/Los_Angeles", "2026-03-08"), ("America/Los_Angeles", "2026-11-01"),
            ("America/Havana", "2026-03-08"), ("America/Havana", "2026-11-01"),
            ("Australia/Lord_Howe", "2026-04-05"), ("Australia/Lord_Howe", "2026-10-04")] {
            let change = at(&format!("{change}T00:00:00Z"));
            let (first, last) = (change - 9 * 24 * 60 * MIN, change + 9 * 24 * 60 * MIN);
            for days in schedules {
                let s = Schedule { enabled: true, days, timezone: zone.into() };
                let mut starts = vec![];
                let (mut t, mut was) = (first, s.active(first));
                while t < last + 16 * 24 * 60 * MIN {
                    t += MIN;
                    let is = s.active(t);
                    if is && !was { starts.push(t) }
                    was = is;
                }
                let around = starts.iter().flat_map(|&t| [t - 1, t]).filter(|&t| t < last);
                for now in (first..last).step_by(13 * MIN as usize).chain(around) {
                    let expected = starts.iter().copied().find(|&t| t > now);
                    assert_eq!(s.next_start(now), expected, "{zone} {now} {:?}", s.days);
                }
            }
        }
    }
}
