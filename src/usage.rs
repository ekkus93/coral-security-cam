//! How much video was written lately, to spare the flash storage. Deleting
//! clips doesn't change it, as the writing has worn the storage already.

use crate::{Result, settings::write_atomic};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Lines in the file before old ones are dropped, at least.
const MANY: usize = 2000;

/// A file with one line per write: time (ms since 1970) and bytes.
pub struct Usage {
    path: PathBuf,
    state: Mutex<State>,
    /// As on a failing disk.
    #[cfg(test)]
    pub fail_sync: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct State {
    writes: Vec<(i64, u64)>,
    /// In the file, and how many of them the last pass had to keep.
    lines: usize,
    kept: usize,
    /// The file lacks something that is in `writes`, or the other way round.
    rewrite: bool,
    /// False if the file couldn't be read. Nothing may be written until then.
    loaded: bool,
}

impl State {
    /// Waits until the file has doubled, so that many recent lines don't
    /// cause a pass at every write.
    fn long(&self) -> bool { self.lines >= MANY.max(2 * self.kept) }
}

impl Usage {
    /// `first` gives the writes of the last day if there is no file yet.
    /// Works without space for writing, or even a readable file; `add` then fails.
    pub fn open(path: &Path, now: i64, first: impl FnOnce() -> Vec<(i64, u64)>) -> Self {
        let mut s = State::default();
        let usage = Self { path: path.into(), state: Mutex::default(), #[cfg(test)] fail_sync: Default::default() };
        if let Err(e) = usage.load(&mut s, now, first).and_then(|_| usage.tidy(&mut s, now)) {
            eprintln!("can't tidy up {}: {e}", path.display());
        }
        *usage.state.lock().unwrap() = s;
        usage
    }

    fn load(&self, s: &mut State, now: i64, first: impl FnOnce() -> Vec<(i64, u64)>) -> Result<()> {
        match fs::read(&self.path) {
            // a line may be damaged if the disk was full or the power was cut
            Ok(b) => {
                let text = String::from_utf8_lossy(&b);
                s.writes = text.lines().filter_map(|l| {
                    let (t, n) = l.split_once(' ')?;
                    Some((t.parse().ok()?, n.parse().ok()?))
                }).collect();
                s.lines = text.lines().filter(|l| !l.is_empty()).count();
                s.kept = s.writes.iter().filter(|w| w.0 > now - DAY_MS).count();
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (s.writes, s.rewrite) = (first(), true),
            Err(e) => return Err(e.into()),
        }
        // the clock was wrong; don't count these for longer than a day
        for w in s.writes.iter_mut().filter(|w| w.0 > now) { (w.0, s.rewrite) = (now, true) }
        s.loaded = true;
        Ok(())
    }

    /// Bytes written in the 24 hours before `now`.
    pub fn recent(&self, now: i64) -> u64 {
        self.state.lock().unwrap().writes.iter().filter(|w| w.0 > now - DAY_MS).map(|w| w.1).sum()
    }

    /// Makes sure that the file can be relied on.
    pub fn check(&self, now: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !s.loaded { self.load(&mut s, now, Vec::new)? }
        if s.rewrite { self.compact(&mut s, now)? }
        Ok(())
    }

    /// Call before writing, so that a crash can't hide a write. If it fails,
    /// don't write; then it doesn't count either.
    pub fn add(&self, now: i64, bytes: u64) -> Result<()> {
        self.check(now)?;
        let mut s = self.state.lock().unwrap();
        // it can wait if there is no space for it
        if s.long() && let Err(e) = self.compact(&mut s, now) { eprintln!("can't shorten {}: {e}", self.path.display()) }
        let mut f = File::options().append(true).create(true).open(&self.path)?;
        s.lines += 1;
        // starts a new line, as the last one may be damaged
        if let Err(e) = f.write_all(format!("\n{now} {bytes}\n").as_bytes()).and_then(|_| self.sync(&f)) {
            // the line may be there all the same
            s.rewrite = true;
            let _ = self.compact(&mut s, now);
            return Err(e.into());
        }
        s.writes.push((now, bytes));
        Ok(())
    }

    /// Only `written` of the bytes that were added at `at` were written. If the
    /// file can't say so either, a restart counts all of them.
    pub fn correct(&self, at: i64, bytes: u64, written: u64) {
        let mut s = self.state.lock().unwrap();
        let Some(w) = s.writes.iter_mut().rev().find(|w| **w == (at, bytes)) else { return };
        (w.1, s.rewrite) = (written, true);
        // otherwise the next `check` does it
        let _ = self.compact(&mut s, at);
    }

    fn sync(&self, f: &File) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_sync.load(std::sync::atomic::Ordering::Relaxed) { return Err(std::io::Error::other("sync failed")) }
        f.sync_data()
    }

    /// Finds out whether `add` would work, without adding anything.
    pub fn probe(&self, now: i64) -> Result<()> {
        self.check(now)?;
        let _s = self.state.lock().unwrap();
        let mut f = File::options().append(true).create(true).open(&self.path)?;
        f.write_all(b"\n")?;
        Ok(self.sync(&f)?)
    }

    fn tidy(&self, s: &mut State, now: i64) -> Result<()> {
        if s.rewrite || s.long() { self.compact(s, now)? }
        Ok(())
    }

    fn compact(&self, s: &mut State, now: i64) -> Result<()> {
        s.writes.retain(|w| w.0 > now - DAY_MS && w.1 > 0);
        let text: String = s.writes.iter().map(|(t, n)| format!("{t} {n}\n")).collect();
        write_atomic(&self.path, text.as_bytes())?;
        (s.lines, s.kept, s.rewrite) = (s.writes.len(), s.writes.len(), false);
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
        let u = Usage::open(&path, now, || vec![(now - 25 * hour, 1), (now - 23 * hour, 10)]);
        assert_eq!(u.recent(now), 10);
        u.add(now, 100).unwrap();
        // a damaged line, and one from when the clock was wrong
        fs::write(&path, [fs::read(&path).unwrap(), format!("12{}\n{} 1000", "\n\u{fffd} x", now + 900 * hour).into_bytes()].concat()).unwrap();
        let u = Usage::open(&path, now, || panic!("already there"));
        assert_eq!([0, 1, 2, 24].map(|h| u.recent(now + h * hour)), [1110, 1100, 1100, 0]);
        // stays short
        for i in 0..MANY as i64 + 10 { u.add(now + 24 * hour + i, 1).unwrap() }
        assert!(fs::read_to_string(&path).unwrap().lines().filter(|l| !l.is_empty()).count() <= MANY + 10);
        assert_eq!(Usage::open(&path, now + 25 * hour, Vec::new).recent(now + 25 * hour), MANY as u64 + 10);
        fs::remove_file(&path).unwrap();
    }

    /// Changes whenever the file is replaced.
    fn file(path: &Path) -> u64 { use std::os::unix::fs::MetadataExt; fs::metadata(path).unwrap().ino() }

    #[test]
    fn many_recent_writes_are_not_rewritten_each_time() {
        let path = crate::test_dir().join("usage-many.log");
        let now = 100 * DAY_MS;
        fs::write(&path, (0..MANY).map(|i| format!("{} 1\n", now - i as i64)).collect::<String>()).unwrap();
        let first = file(&path);
        let u = Usage::open(&path, now, Vec::new);
        let (mut last, mut replaced) = (first, 0);
        for i in 0..3 * MANY as i64 {
            u.add(now + i, 1).unwrap();
            if i == 3 { assert_eq!(file(&path), first) }
            if file(&path) != last { last = file(&path); replaced += 1 }
        }
        assert_eq!(replaced, 1, "at 4000 lines; the next would be at 8000");
        assert_eq!(Usage::open(&path, now + 6000, Vec::new).recent(now + 6000), 4 * MANY as u64);
        // interrupted while replacing the file
        fs::write(path.with_extension("tmp"), "1 ").unwrap();
        let later = now + DAY_MS + 100;
        let u = Usage::open(&path, later, Vec::new);
        let left = u.recent(later);
        u.add(later, 1).unwrap();
        assert!(left == 3 * MANY as u64 - 101 && Usage::open(&path, later, Vec::new).recent(later) == left + 1);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn counts_what_was_really_written() {
        let path = crate::test_dir().join("usage-correct.log");
        let _ = fs::remove_file(&path);
        let u = Usage::open(&path, 1000, Vec::new);
        for (at, bytes) in [(1000, 50), (1001, 70), (1002, 90)] { u.add(at, bytes).unwrap() }
        u.correct(1001, 70, 0);
        u.correct(1002, 90, 30);
        assert_eq!(u.recent(2000), 80);
        assert_eq!(Usage::open(&path, 2000, Vec::new).recent(2000), 80, "also right after a restart");
        // the correction can't be written: a restart counts too much, not too little
        fs::create_dir(path.with_extension("tmp")).unwrap();
        u.add(1003, 400).unwrap();
        u.correct(1003, 400, 0);
        assert_eq!((u.recent(2000), Usage::open(&path, 2000, Vec::new).recent(2000)), (80, 480));
        assert!(u.add(1004, 1).is_err() && u.probe(1004).is_err());
        fs::remove_dir(path.with_extension("tmp")).unwrap();
        u.probe(1004).unwrap();
        u.add(1004, 1).unwrap();
        assert_eq!(Usage::open(&path, 2000, Vec::new).recent(2000), 81);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_failed_reservation_does_not_count() {
        let path = crate::test_dir().join("usage-sync.log");
        let _ = fs::remove_file(&path);
        let u = Usage::open(&path, 1000, || vec![(900, 40)]);
        u.fail_sync.store(true, std::sync::atomic::Ordering::Relaxed);
        for at in [1000, 1001] { assert!(u.add(at, 400_753).is_err()) }
        assert!(u.probe(1002).is_err());
        assert_eq!((u.recent(1002), Usage::open(&path, 1002, Vec::new).recent(1002)), (40, 40));
        u.fail_sync.store(false, std::sync::atomic::Ordering::Relaxed);
        u.add(1003, 5).unwrap();
        assert_eq!(Usage::open(&path, 1003, Vec::new).recent(1003), 45);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn opens_without_being_able_to_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_dir().join("usage-locked");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("usage.log");
        let lock = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        // no file yet, and none can be made: what is known isn't forgotten
        lock(&dir, 0o500);
        let u = Usage::open(&path, 1000, || vec![(900, 40)]);
        assert!(u.recent(1000) == 40 && u.add(1000, 5).is_err() && u.recent(1000) == 40);
        lock(&dir, 0o700);
        u.add(1000, 5).unwrap();
        assert_eq!(Usage::open(&path, 1000, Vec::new).recent(1000), 45);
        // there, but unreadable for a while
        lock(&path, 0);
        let u = Usage::open(&path, 1000, Vec::new);
        assert!(u.add(1000, 5).is_err());
        lock(&path, 0o600);
        u.add(1000, 5).unwrap();
        assert_eq!(u.recent(1000), 50);
        fs::remove_dir_all(&dir).unwrap();
    }
}
