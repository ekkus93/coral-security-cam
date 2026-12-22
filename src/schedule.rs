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

    /// The next time that hours begin (ms since 1970).
    pub fn next_start(&self, now: i64) -> Option<i64> {
        let zone = self.zone();
        let mut date = Timestamp::from_millisecond(now).ok()?.to_zoned_datetime(zone.clone()).date();
        for _ in 0..=7 {
            let d = self.days[date.weekday().to_monday_zero_offset() as usize];
            if d.on {
                let start = date.at((d.from / 60) as i8, (d.from % 60) as i8, 0, 0).to_zoned_datetime(zone.clone()).ok()?.timestamp().as_millisecond();
                if start > now { return Some(start) }
            }
            date = date.tomorrow().ok()?;
        }
        None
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
}
