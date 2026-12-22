//! How much video was written lately, to spare the flash storage. Deleting
//! clips doesn't change it, as the writing has worn the storage already.

use crate::{Result, settings::write_atomic};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Lines in the file before old ones are dropped.
const MANY: usize = 2000;

/// A file with one line per write: time (ms since 1970) and bytes.
pub struct Usage { path: PathBuf, state: Mutex<State> }

struct State { writes: Vec<(i64, u64)>, lines: usize }

impl Usage {
    /// `first` gives the writes of the last day if there is no file yet.
    pub fn open(path: &Path, now: i64, first: impl FnOnce() -> Vec<(i64, u64)>) -> Result<Self> {
        let mut writes = match fs::read(path) {
            // a line may be damaged if the disk was full or the power was cut
            Ok(b) => String::from_utf8_lossy(&b).lines().filter_map(|l| {
                let (t, n) = l.split_once(' ')?;
                Some((t.parse().ok()?, n.parse().ok()?))
            }).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => first(),
            Err(e) => return Err(e.into()),
        };
        // the clock was wrong; don't count these for longer than a day
        for w in &mut writes { w.0 = w.0.min(now) }
        let usage = Self { path: path.into(), state: Mutex::new(State { writes, lines: 0 }) };
        usage.compact(&mut usage.state.lock().unwrap(), now)?;
        Ok(usage)
    }

    /// Bytes written in the 24 hours before `now`.
    pub fn recent(&self, now: i64) -> u64 {
        self.state.lock().unwrap().writes.iter().filter(|w| w.0 > now - DAY_MS).map(|w| w.1).sum()
    }

    /// Call before writing, so that a crash can't hide a write.
    pub fn add(&self, now: i64, bytes: u64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if s.lines >= MANY { self.compact(&mut s, now)? }
        // counts even if the line can't be written
        s.writes.push((now, bytes));
        s.lines += 1;
        let mut f = File::options().append(true).create(true).open(&self.path)?;
        // starts a new line, as the last one may be damaged
        f.write_all(format!("\n{now} {bytes}\n").as_bytes())?;
        f.sync_data()?;
        Ok(())
    }

    fn compact(&self, s: &mut State, now: i64) -> Result<()> {
        s.writes.retain(|w| w.0 > now - DAY_MS);
        let text: String = s.writes.iter().map(|(t, n)| format!("{t} {n}\n")).collect();
        write_atomic(&self.path, text.as_bytes())?;
        s.lines = s.writes.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgets_after_a_day_and_not_before() {
        let path = crate::test_dir().join("usage-test.log");
        let _ = fs::remove_file(&path);
        let hour = 3600 * 1000;
        let now = 100 * hour;
        let u = Usage::open(&path, now, || vec![(now - 25 * hour, 1), (now - 23 * hour, 10)]).unwrap();
        assert_eq!(u.recent(now), 10);
        u.add(now, 100).unwrap();
        // a damaged line, and one from when the clock was wrong
        fs::write(&path, [fs::read(&path).unwrap(), format!("12{}\n{} 1000", "\n\u{fffd} x", now + 900 * hour).into_bytes()].concat()).unwrap();
        let u = Usage::open(&path, now, || panic!("already there")).unwrap();
        assert_eq!([0, 1, 2, 24].map(|h| u.recent(now + h * hour)), [1110, 1100, 1100, 0]);
        // stays short
        for i in 0..MANY as i64 + 10 { u.add(now + 24 * hour + i, 1).unwrap() }
        assert!(fs::read_to_string(&path).unwrap().lines().filter(|l| !l.is_empty()).count() <= MANY + 10);
        assert_eq!(Usage::open(&path, now + 25 * hour, Vec::new).unwrap().recent(now + 25 * hour), MANY as u64 + 10);
        fs::remove_file(&path).unwrap();
    }
}
