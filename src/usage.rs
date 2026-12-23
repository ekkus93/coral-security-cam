//! How much video was written lately, to spare the flash storage. Deleting
//! clips doesn't change it, as the writing has worn the storage already.
//!
//! Each write is noted before and settled after it. If that was interrupted, the
//! file that was being written tells how far it got.

use crate::{Result, mp4, settings::write_atomic};
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Lines in the file before old ones are dropped, at least.
const MANY: usize = 2000;
/// Instead of a position in the clip: all of it is written to a new file.
pub const COPY: i64 = -1;

/// The log, next to the visits' directories. Its lines are
/// `time bytes` for what was written,
/// `+ time bytes visit from` before writing to a clip from this position, and
/// `= time bytes visit from written` after that.
/// Times are in ms since 1970.
pub struct Usage {
    path: PathBuf,
    state: Mutex<State>,
    /// As on a failing disk.
    #[cfg(test)]
    pub fail_sync: std::sync::atomic::AtomicBool,
}

struct Write {
    at: i64,
    bytes: u64,
    /// Not settled yet: number, visit and position.
    open: Option<(u64, i64, i64)>,
}

/// A write that was noted and has to be settled.
#[must_use]
pub struct Ticket(u64);

#[derive(Debug)]
pub enum Refused { Limit, Failed(crate::Error) }
impl<E: Into<crate::Error>> From<E> for Refused { fn from(e: E) -> Self { Refused::Failed(e.into()) } }

#[derive(Default)]
struct State {
    writes: Vec<Write>,
    tickets: u64,
    /// Lines that can wait for the next write. If they are lost, the clip tells the same.
    later: String,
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

    fn recent(&self, now: i64) -> u64 { self.writes.iter().filter(|w| w.at > now - DAY_MS).map(|w| w.bytes).sum() }

    /// Takes in one line of the file; a damaged one is ignored.
    fn read(&mut self, line: &str) {
        let words: Vec<&str> = line.split(' ').collect();
        let sign = if matches!(words[0], "+" | "=") { words[0] } else { "" };
        let Ok(n) = words[usize::from(!sign.is_empty())..].iter().map(|w| w.parse::<i64>()).collect::<std::result::Result<Vec<_>, _>>() else { return };
        if n.get(1).is_none_or(|b| *b < 0) { return }
        match (sign, n[..].len()) {
            ("", 2) => self.writes.push(Write { at: n[0], bytes: n[1] as u64, open: None }),
            ("+", 4) => { self.tickets += 1; self.writes.push(Write { at: n[0], bytes: n[1] as u64, open: Some((self.tickets, n[2], n[3])) }) }
            ("=", 5) if n[4] >= 0 => {
                let same = |w: &&mut Write| (w.at, w.bytes) == (n[0], n[1] as u64) && w.open.is_some_and(|(_, v, f)| (v, f) == (n[2], n[3]));
                if let Some(w) = self.writes.iter_mut().rev().find(same) { (w.bytes, w.open) = (n[4] as u64, None) }
            }
            _ => {}
        }
    }
}

impl Usage {
    /// `first` gives the writes of the last day if there is no file yet.
    /// Works without space for writing, or even a readable file; `reserve` then fails.
    /// Call this before any clip is changed, see `written`.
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
                for line in String::from_utf8_lossy(&b).lines().filter(|l| !l.is_empty()) { s.read(line); s.lines += 1 }
                s.kept = s.writes.iter().filter(|w| w.at > now - DAY_MS).count();
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (s.writes, s.rewrite) = (first().into_iter().map(|(at, bytes)| Write { at, bytes, open: None }).collect(), true),
            Err(e) => return Err(e.into()),
        }
        for w in &mut s.writes {
            if let Some((_, visit, from)) = w.open.take() { (w.bytes, s.rewrite) = (self.written(visit, from, w.bytes), true) }
            // the clock was wrong; don't count these for longer than a day
            if w.at > now { (w.at, s.rewrite) = (now, true) }
        }
        s.loaded = true;
        Ok(())
    }

    /// How much of an interrupted write was done; all of it if that isn't certain.
    fn written(&self, visit: i64, from: i64, bytes: u64) -> u64 {
        let dir = self.path.with_file_name(visit.to_string());
        let size = |name: &str| match fs::metadata(dir.join(name)) {
            Ok(m) => Ok(Some(m.len())),
            Err(e) if e.kind() == ErrorKind::NotFound && dir.is_dir() => Ok(None),
            Err(e) => Err(e),
        };
        let done = if from == COPY {
            // the copy gets the clip's name once it is complete
            size("clip.tmp").and_then(|s| Ok(match s {
                Some(n) => n,
                None if mp4::is_copy(&dir.join("clip.mp4"))? => bytes,
                None => 0,
            }))
        } else { size("clip.mp4").map(|s| s.unwrap_or(0).saturating_sub(from as u64)) };
        done.map_or(bytes, |n| n.min(bytes))
    }

    /// Bytes written in the 24 hours before `now`, or about to be.
    pub fn recent(&self, now: i64) -> u64 { self.state.lock().unwrap().recent(now) }

    /// Makes sure that the file can be relied on.
    pub fn check(&self, now: i64) -> Result<()> { self.ready(&mut self.state.lock().unwrap(), now) }

    fn ready(&self, s: &mut State, now: i64) -> Result<()> {
        if !s.loaded { *s = State::default(); self.load(s, now, Vec::new)? }
        if s.rewrite { self.compact(s, now)? }
        Ok(())
    }

    /// Call before writing `bytes` to a visit's clip from this position, or
    /// `COPY`, so that a crash can't hide it. If this fails, don't write; then
    /// it doesn't count either.
    pub fn reserve(&self, now: i64, bytes: u64, limit: u64, visit: i64, from: i64) -> std::result::Result<Ticket, Refused> {
        let mut s = self.state.lock().unwrap();
        self.ready(&mut s, now)?;
        if s.recent(now).saturating_add(bytes) > limit { return Err(Refused::Limit) }
        // it can wait if there is no space for it
        if s.long() && let Err(e) = self.compact(&mut s, now) { eprintln!("can't shorten {}: {e}", self.path.display()) }
        let line = format!("+ {now} {bytes} {visit} {from}\n");
        if let Err(e) = self.append(&mut s, &line, true) {
            // it may be there all the same
            s.rewrite = true;
            let _ = self.compact(&mut s, now);
            return Err(e.into());
        }
        s.tickets += 1;
        let ticket = s.tickets;
        s.writes.push(Write { at: now, bytes, open: Some((ticket, visit, from)) });
        Ok(Ticket(ticket))
    }

    /// So many bytes were really written. Call this before changing the clip
    /// in any other way.
    pub fn settle(&self, ticket: Ticket, written: u64) {
        let mut s = self.state.lock().unwrap();
        let Some(w) = s.writes.iter_mut().find(|w| w.open.is_some_and(|o| o.0 == ticket.0)) else { return };
        let Some((_, visit, from)) = w.open.take() else { return };
        let whole = w.bytes == written;
        let line = format!("= {} {} {visit} {from} {written}\n", w.at, w.bytes);
        let at = w.at;
        w.bytes = written;
        if whole { s.later += &line; return }
        if self.append(&mut s, &line, true).is_err() {
            s.rewrite = true;
            // otherwise the next `check` does it, and nothing is written before
            let _ = self.compact(&mut s, at);
        }
    }

    /// Notes what could wait, as when a clip is complete.
    pub fn flush(&self) {
        let mut s = self.state.lock().unwrap();
        if !s.later.is_empty() && let Err(e) = self.append(&mut s, "", false) { eprintln!("can't write to {}: {e}", self.path.display()) }
    }

    /// Adds what could wait, then this line. The file stays as it was if that fails
    /// and it can still be changed.
    fn append(&self, s: &mut State, line: &str, sync: bool) -> std::io::Result<()> {
        let mut f = File::options().append(true).create(true).open(&self.path)?;
        let before = f.metadata()?.len();
        // starts a new line, as the last one may be damaged
        let text = format!("\n{}{line}", s.later);
        f.write_all(text.as_bytes()).and_then(|_| if sync { self.sync(&f) } else { Ok(()) }).inspect_err(|_| { let _ = f.set_len(before).and_then(|_| f.sync_data()); })?;
        s.lines += text.lines().count() - 1;
        s.later.clear();
        Ok(())
    }

    fn sync(&self, f: &File) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_sync.load(std::sync::atomic::Ordering::Relaxed) { return Err(std::io::Error::other("sync failed")) }
        f.sync_data()
    }

    /// Finds out whether `reserve` would work, without adding anything.
    pub fn probe(&self, now: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        self.ready(&mut s, now)?;
        Ok(self.append(&mut s, "", true)?)
    }

    fn tidy(&self, s: &mut State, now: i64) -> Result<()> {
        if s.rewrite || s.long() { self.compact(s, now)? }
        Ok(())
    }

    fn compact(&self, s: &mut State, now: i64) -> Result<()> {
        s.writes.retain(|w| w.at > now - DAY_MS && w.bytes > 0 || w.open.is_some());
        let text: String = s.writes.iter().map(|w| match w.open {
            None => format!("{} {}\n", w.at, w.bytes),
            Some((_, visit, from)) => format!("+ {} {} {visit} {from}\n", w.at, w.bytes),
        }).collect();
        write_atomic(&self.path, text.as_bytes())?;
        s.later.clear();
        (s.lines, s.kept, s.rewrite) = (s.writes.len(), s.writes.len(), false);
        Ok(())
    }

    /// A write that was done completely.
    #[cfg(test)]
    pub fn add(&self, now: i64, bytes: u64) -> std::result::Result<(), Refused> {
        let t = self.reserve(now, bytes, u64::MAX, 0, 0)?;
        self.settle(t, bytes);
        self.flush();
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
        assert!(fs::read_to_string(&path).unwrap().lines().filter(|l| !l.is_empty()).count() <= 2 * MANY + 20);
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
        assert_eq!(replaced, 3, "at 4000, 6000 and 9000 lines, with two for each write");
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

    /// A log in an empty directory, with the clip of visit 7.
    fn with_clip(name: &str, size: usize) -> (PathBuf, PathBuf) {
        let dir = crate::test_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("7")).unwrap();
        fs::write(dir.join("7/clip.mp4"), vec![0; size]).unwrap();
        (dir.join("usage.log"), dir.join("7"))
    }

    #[test]
    fn counts_what_was_really_written() {
        let (path, visit) = with_clip("usage-correct", 100);
        // what a restart would find; puts the log back as it was
        let again = || { let log = fs::read(&path).unwrap(); let n = Usage::open(&path, 2000, Vec::new).recent(2000); fs::write(&path, log).unwrap(); n };
        let grow = |n| fs::write(visit.join("clip.mp4"), vec![0; n]).unwrap();
        let u = Usage::open(&path, 1000, Vec::new);
        // whole, not at all, and partly; whatever is only noted later
        for (at, bytes, written) in [(1000, 50, 50), (1001, 70, 0), (1002, 90, 30)] {
            let t = u.reserve(at, bytes, u64::MAX, 7, 100).unwrap();
            assert_eq!(again(), u.recent(2000) - bytes, "nothing was written yet");
            grow(100 + written as usize);
            assert_eq!(again(), u.recent(2000) - bytes + written);
            u.settle(t, written);
            assert_eq!(again(), u.recent(2000));
            u.flush();
            grow(100);
        }
        assert_eq!((u.recent(2000), again()), (80, 80));
        // nothing about it can be written after the reservation
        let t = u.reserve(1003, 400, u64::MAX, 7, 100).unwrap();
        fs::create_dir(path.with_extension("tmp")).unwrap();
        u.fail_sync.store(true, std::sync::atomic::Ordering::Relaxed);
        u.settle(t, 0);
        assert_eq!((u.recent(2000), again()), (80, 80), "not a byte of it, also after a restart");
        // nothing more is written until the log is right
        assert!(u.add(1004, 1).is_err() && u.probe(1004).is_err() && u.check(1004).is_err());
        u.fail_sync.store(false, std::sync::atomic::Ordering::Relaxed);
        fs::remove_dir(path.with_extension("tmp")).unwrap();
        u.check(1004).unwrap();
        // corrected before the clip goes on, which would look like that write
        assert!(!fs::read_to_string(&path).unwrap().contains("+ 1003"));
        grow(500);
        u.add(1004, 1).unwrap();
        assert_eq!((again(), u.recent(2000)), (81, 81));
        assert!(matches!(u.reserve(1005, 20, 100, 7, 100), Err(Refused::Limit)) && u.recent(2000) == 81);
    }

    #[test]
    fn an_interrupted_copy_is_counted_exactly() {
        let (path, visit) = with_clip("usage-copy", 0);
        let mut w = mp4::Mp4Writer::new(&visit.join("clip.mp4"), 1280, 720);
        w.write_chunk(&[mp4::Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
        let found = mp4::inspect(&visit.join("clip.mp4")).unwrap().unwrap();
        // the program ends at each point, so each try starts with the same log
        Usage::open(&path, 1000, Vec::new).add(1000, 5).unwrap();
        let first = fs::read(&path).unwrap();
        let again = || Usage::open(&path, 2000, Vec::new).recent(2000);
        let reserve = || { fs::write(&path, &first).unwrap(); Usage::open(&path, 1000, Vec::new).reserve(1001, found.size, u64::MAX, 7, COPY).unwrap() };
        let _ = reserve();
        assert_eq!(again(), 5);
        let _ = reserve();
        fs::write(visit.join("clip.tmp"), [0; 9]).unwrap();
        assert_eq!(again(), 14);
        let _ = reserve();
        mp4::copy(&visit.join("clip.mp4"), &found).unwrap();
        assert_eq!(again(), 5 + found.size);
        // nobody can tell any more
        let _ = reserve();
        fs::remove_dir_all(&visit).unwrap();
        assert_eq!(again(), 5 + found.size);
    }

    #[test]
    fn reads_old_and_damaged_lines() {
        let (path, _) = with_clip("usage-lines", 10);
        fs::write(&path, "\n900 40\n\n+ 901 50 7 0\n\n+ 902 60 7 0\n= 902 60 7 0 20\n+ 903 5 7\n= 904 1 7 0 9\n= 902 60 7 0 -5\n+ 9 -3 7 0\n+\n=\n- 1 2\n905 -1\n").unwrap();
        for _ in 0..2 { assert_eq!(Usage::open(&path, 1000, Vec::new).recent(1000), 40 + 10 + 20) }
        // replaced by lines that every version can read
        assert_eq!(fs::read_to_string(&path).unwrap(), "900 40\n901 10\n902 20\n");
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
