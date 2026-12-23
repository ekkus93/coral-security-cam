//! How much video was written lately, to spare the flash storage. Deleting
//! clips doesn't change it, as the writing has worn the storage already.
//!
//! Each write is noted before and settled after it. If that was interrupted, the
//! file that was being written tells how far it got.

use crate::{Result, files::{Folder, checksum, write_atomic}, mp4};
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
/// `w time bytes` for what was written,
/// `r time bytes visit from` before writing to a clip from this position, and
/// `s time bytes visit from written` after that,
/// each with a checksum, as the last one may be cut off anywhere.
/// `p time visit` is there while it isn't known what was written for a visit
/// from before there was a log. Nothing more may be written then, for a day.
/// Times are in ms since 1970. Older versions had no `w`, `+` and `=` instead of
/// `r` and `s`, and no checksum.
pub struct Usage {
    path: PathBuf,
    state: Mutex<State>,
    /// As on a failing disk.
    #[cfg(test)]
    pub fail_sync: std::sync::atomic::AtomicBool,
    /// The same after so many more that work.
    #[cfg(test)]
    pub fail_sync_after: std::sync::atomic::AtomicU64,
}

struct Write {
    at: i64,
    bytes: u64,
    /// Not settled yet: number, visit and position.
    open: Option<(u64, i64, i64)>,
    /// So much certainly was written, by what may only be the start of a number.
    least: u64,
}

/// A write that was noted and has to be settled.
#[must_use]
pub struct Ticket(u64);

#[derive(Debug)]
pub enum Refused { Limit, Failed(crate::Error) }
impl<E: Into<crate::Error>> From<E> for Refused { fn from(e: E) -> Self { Refused::Failed(e.into()) } }

/// Times and bytes, and visits.
type First = (Vec<(i64, u64)>, Vec<i64>);

#[derive(Default)]
struct State {
    writes: Vec<Write>,
    /// Visits that couldn't be counted so far, and since when.
    missing: Vec<(i64, i64)>,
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

    /// Fails while more may have been written lately than is known.
    fn known(&self, now: i64) -> Result<()> {
        let Some((visit, _)) = self.missing.iter().find(|m| m.1 > now - DAY_MS) else { return Ok(()) };
        Err(format!("can't tell how much was recorded in the last day, because the clip of visit {visit} can't be read").into())
    }

    fn recent(&self, now: i64) -> u64 { self.writes.iter().filter(|w| w.at > now - DAY_MS).map(|w| w.bytes).sum() }

    /// Takes in one line of the file; a damaged one is ignored. Without its
    /// settlement, a write counts as an interrupted one.
    fn read(&mut self, line: &str) {
        let (sign, numbers) = match line.split_once(' ') {
            Some((new @ ("w" | "r" | "s" | "p"), _)) => match line.rsplit_once(' ') {
                Some((text, sum)) if sum == format!("{:08x}", checksum(text)) => (new, &text[2..]),
                _ => return,
            },
            Some(("+", rest)) => ("r", rest),
            Some(("=", rest)) => ("old s", rest),
            _ => ("w", line),
        };
        let Ok(n) = numbers.split(' ').map(|w| w.parse::<i64>()).collect::<std::result::Result<Vec<_>, _>>() else { return };
        if n.get(1).is_none_or(|b| *b < 0) { return }
        match (sign, n.len()) {
            ("p", 2) => self.missing.push((n[1], n[0])),
            ("w", 2) => self.writes.push(Write { at: n[0], bytes: n[1] as u64, open: None, least: 0 }),
            ("r", 4) => { self.tickets += 1; self.writes.push(Write { at: n[0], bytes: n[1] as u64, open: Some((self.tickets, n[2], n[3])), least: 0 }) }
            ("s" | "old s", 5) if (0..=n[1]).contains(&n[4]) => {
                // the number may have been cut off, which nothing else shows; then it was at least this
                let cut = sign == "old s" && n[4] != n[1] && n[1].to_string().starts_with(&n[4].to_string());
                let same = |w: &&mut Write| (w.at, w.bytes) == (n[0], n[1] as u64) && w.open.is_some_and(|(_, v, f)| (v, f) == (n[2], n[3]));
                if let Some(w) = self.writes.iter_mut().rev().find(same) { if cut { w.least = n[4] as u64 } else { (w.bytes, w.open) = (n[4] as u64, None) } }
            }
            _ => {}
        }
    }
}

/// With what tells that it is complete.
fn line(text: &str) -> String { format!("{text} {:08x}\n", checksum(text)) }

impl Usage {
    /// `first` gives the earlier writes if there is no file yet, and the visits
    /// for which they can't be told; see `import`.
    /// Works without space for writing, or even a readable file; `reserve` then fails.
    /// Call this before any clip is changed, see `written`.
    pub fn open(path: &Path, now: i64, first: impl FnOnce() -> First) -> Self {
        let mut s = State::default();
        let usage = Self { path: path.into(), state: Mutex::default(), #[cfg(test)] fail_sync: Default::default(), #[cfg(test)] fail_sync_after: u64::MAX.into() };
        if let Err(e) = usage.load(&mut s, now, first).and_then(|_| usage.tidy(&mut s, now)) {
            eprintln!("can't tidy up {}: {e}", path.display());
        }
        *usage.state.lock().unwrap() = s;
        usage
    }

    fn load(&self, s: &mut State, now: i64, first: impl FnOnce() -> First) -> Result<()> {
        match fs::read(&self.path) {
            // a line may be damaged if the disk was full or the power was cut
            Ok(b) => {
                for line in String::from_utf8_lossy(&b).lines().filter(|l| !l.is_empty()) { s.read(line); s.lines += 1 }
                s.kept = s.writes.iter().filter(|w| w.at > now - DAY_MS).count();
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let (writes, missing) = first();
                s.writes = writes.into_iter().map(|(at, bytes)| Write { at, bytes, open: None, least: 0 }).collect();
                (s.missing, s.rewrite) = (missing.into_iter().map(|v| (v, now)).collect(), true);
            }
            Err(e) => return Err(e.into()),
        }
        for w in &mut s.writes {
            if let Some((_, visit, from)) = w.open.take() { (w.bytes, s.rewrite) = (self.written(visit, from, w.bytes, w.least), true) }
            // the clock was wrong; don't count these for longer than a day
            if w.at > now { (w.at, s.rewrite) = (now, true) }
        }
        for m in &mut s.missing { if m.1 > now { (m.1, s.rewrite) = (now, true) } }
        s.loaded = true;
        Ok(())
    }

    /// How much of an interrupted write was done; all of it if that isn't
    /// certain. `least`: so much is known, but what shows it may be gone, as the
    /// rest of a failed write is removed.
    fn written(&self, visit: i64, from: i64, bytes: u64, least: u64) -> u64 {
        let done = || -> Result<u64> {
            let folder = Folder::open(self.path.parent().ok_or("no directory")?, visit)?.ok_or("deleted")?;
            let file = |name: &str| match folder.file(name) {
                Ok(f) => Ok(Some(f)),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            };
            let size = |f: Option<File>| f.map_or(Ok(0), |f| Ok::<_, crate::Error>(f.metadata()?.len()));
            if from != COPY {
                let clip = size(file("clip.mp4")?)?;
                // it was longer than that before, so this isn't what was written to
                if least > 0 && (clip == 0 || clip < from as u64) { return Err("shortened".into()) }
                return Ok(clip.saturating_sub(from as u64));
            }
            // the copy gets the clip's name once it is complete
            if let Some(f) = file("clip.tmp")? { return size(Some(f)) }
            Ok(if file("clip.mp4")?.is_some_and(|f| mp4::is_copy(&f).unwrap_or(true)) { bytes } else { 0 })
        };
        done().map_or(bytes, |n| n.max(least).min(bytes))
    }

    /// Visits that `import` is needed for.
    pub fn missing(&self) -> Vec<i64> { self.state.lock().unwrap().missing.iter().map(|m| m.0).collect() }

    /// Counts what was written for a visit before there was a log, if that is
    /// still missing: when and how much, or `None` if there is no clip.
    pub fn import(&self, visit: i64, clip: Option<(i64, u64)>, now: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        self.ready(&mut s, now)?;
        let Some(i) = s.missing.iter().position(|m| m.0 == visit) else { return Ok(()) };
        s.missing.remove(i);
        s.writes.extend(clip.map(|(at, bytes)| Write { at: at.min(now), bytes, open: None, least: 0 }));
        // both at once; until that works, a restart finds neither
        s.rewrite = true;
        self.compact(&mut s, now)
    }

    /// Bytes written in the 24 hours before `now`, or about to be.
    pub fn recent(&self, now: i64) -> u64 { self.state.lock().unwrap().recent(now) }

    /// Makes sure that the file can be relied on.
    pub fn check(&self, now: i64) -> Result<()> { self.ready(&mut self.state.lock().unwrap(), now) }

    fn ready(&self, s: &mut State, now: i64) -> Result<()> {
        if !s.loaded { *s = State::default(); self.load(s, now, Default::default)? }
        if s.rewrite { self.compact(s, now)? }
        Ok(())
    }

    /// Call before writing `bytes` to a visit's clip from this position, or
    /// `COPY`, so that a crash can't hide it. If this fails, don't write; then
    /// it doesn't count either.
    pub fn reserve(&self, now: i64, bytes: u64, limit: u64, visit: i64, from: i64) -> std::result::Result<Ticket, Refused> {
        let mut s = self.state.lock().unwrap();
        self.ready(&mut s, now)?;
        s.known(now)?;
        if s.recent(now).saturating_add(bytes) > limit { return Err(Refused::Limit) }
        // it can wait if there is no space for it
        if s.long() && let Err(e) = self.compact(&mut s, now) { eprintln!("can't shorten {}: {e}", self.path.display()) }
        if let Err(e) = self.append(&mut s, &line(&format!("r {now} {bytes} {visit} {from}")), true) {
            // it may be there all the same
            s.rewrite = true;
            let _ = self.compact(&mut s, now);
            return Err(e.into());
        }
        s.tickets += 1;
        let ticket = s.tickets;
        s.writes.push(Write { at: now, bytes, open: Some((ticket, visit, from)), least: 0 });
        Ok(Ticket(ticket))
    }

    /// All of it was written, and the clip shows that until this is noted.
    pub fn settle(&self, ticket: Ticket) {
        let mut s = self.state.lock().unwrap();
        if let Some(text) = close(&mut s, ticket, None) { s.later += &text }
    }

    /// So many bytes were written before a failure. Until this has succeeded,
    /// or `check` has, only the unchanged clip or copy tells that. So don't
    /// change or remove it before; a visit as a whole may be deleted, as then
    /// all of the write counts.
    pub fn settle_part(&self, ticket: Ticket, written: u64, now: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        let Some(text) = close(&mut s, ticket, Some(written)) else { return Ok(()) };
        if self.append(&mut s, &text, true).is_ok() { return Ok(()) }
        s.rewrite = true;
        self.compact(&mut s, now)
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

    /// Bytes that the log takes up, and may need once more to be shortened.
    pub fn size(&self) -> u64 { fs::metadata(&self.path).map_or(0, |m| m.len()) }

    fn sync(&self, f: &File) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_sync.load(std::sync::atomic::Ordering::Relaxed) { return Err(std::io::Error::other("sync failed")) }
        #[cfg(test)]
        if self.fail_sync_after.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |n| n.checked_sub(u64::from(n < u64::MAX))).is_err() { return Err(std::io::Error::other("sync failed")) }
        f.sync_data()
    }

    /// Finds out whether `reserve` would work, without adding anything.
    pub fn probe(&self, now: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        self.ready(&mut s, now)?;
        s.known(now)?;
        Ok(self.append(&mut s, "", true)?)
    }

    fn tidy(&self, s: &mut State, now: i64) -> Result<()> {
        if s.rewrite || s.long() { self.compact(s, now)? }
        Ok(())
    }

    fn compact(&self, s: &mut State, now: i64) -> Result<()> {
        s.writes.retain(|w| w.at > now - DAY_MS && w.bytes > 0 || w.open.is_some());
        s.missing.retain(|m| m.1 > now - DAY_MS);
        let missing = s.missing.iter().map(|(visit, at)| line(&format!("p {at} {visit}")));
        let text: String = s.writes.iter().map(|w| line(&match w.open {
            None => format!("w {} {}", w.at, w.bytes),
            Some((_, visit, from)) => format!("r {} {} {visit} {from}", w.at, w.bytes),
        })).chain(missing).collect();
        write_atomic(&self.path, text.as_bytes())?;
        s.later.clear();
        (s.lines, s.kept, s.rewrite) = (s.writes.len() + s.missing.len(), s.writes.len(), false);
        Ok(())
    }

    /// A write that was done completely.
    #[cfg(test)]
    pub fn add(&self, now: i64, bytes: u64) -> std::result::Result<(), Refused> {
        let t = self.reserve(now, bytes, u64::MAX, 0, 0)?;
        self.settle(t);
        self.flush();
        Ok(())
    }
}

/// Settles a write in memory and returns the line that tells so.
fn close(s: &mut State, ticket: Ticket, written: Option<u64>) -> Option<String> {
    let w = s.writes.iter_mut().find(|w| w.open.is_some_and(|o| o.0 == ticket.0))?;
    let (_, visit, from) = w.open.take()?;
    let written = written.unwrap_or(w.bytes).min(w.bytes);
    let text = line(&format!("s {} {} {visit} {from} {written}", w.at, w.bytes));
    w.bytes = written;
    Some(text)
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
        let u = Usage::open(&path, now, || (vec![(now - 25 * hour, 1), (now - 23 * hour, 10)], vec![]));
        assert_eq!(u.recent(now), 10);
        u.add(now, 100).unwrap();
        // a damaged line, and one from when the clock was wrong
        fs::write(&path, [fs::read(&path).unwrap(), format!("12{}\n{} 1000", "\n\u{fffd} x", now + 900 * hour).into_bytes()].concat()).unwrap();
        let u = Usage::open(&path, now, || panic!("already there"));
        assert_eq!([0, 1, 2, 24].map(|h| u.recent(now + h * hour)), [1110, 1100, 1100, 0]);
        // stays short
        for i in 0..MANY as i64 + 10 { u.add(now + 24 * hour + i, 1).unwrap() }
        assert!(fs::read_to_string(&path).unwrap().lines().filter(|l| !l.is_empty()).count() <= 2 * MANY + 20);
        assert_eq!(Usage::open(&path, now + 25 * hour, Default::default).recent(now + 25 * hour), MANY as u64 + 10);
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
        let u = Usage::open(&path, now, Default::default);
        let (mut last, mut replaced) = (first, 0);
        for i in 0..3 * MANY as i64 {
            u.add(now + i, 1).unwrap();
            if i == 3 { assert_eq!(file(&path), first) }
            if file(&path) != last { last = file(&path); replaced += 1 }
        }
        assert_eq!(replaced, 3, "at 4000, 6000 and 9000 lines, with two for each write");
        assert_eq!(Usage::open(&path, now + 6000, Default::default).recent(now + 6000), 4 * MANY as u64);
        // interrupted while replacing the file
        fs::write(path.with_extension("tmp"), "1 ").unwrap();
        let later = now + DAY_MS + 100;
        let u = Usage::open(&path, later, Default::default);
        let left = u.recent(later);
        u.add(later, 1).unwrap();
        assert!(left == 3 * MANY as u64 - 101 && Usage::open(&path, later, Default::default).recent(later) == left + 1);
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
        let again = || { let log = fs::read(&path).unwrap(); let n = Usage::open(&path, 2000, Default::default).recent(2000); fs::write(&path, log).unwrap(); n };
        let grow = |n| fs::write(visit.join("clip.mp4"), vec![0; n]).unwrap();
        let u = Usage::open(&path, 1000, Default::default);
        // whole, not at all, and partly; whatever is only noted later
        for (at, bytes, written) in [(1000, 50, 50), (1001, 70, 0), (1002, 90, 30)] {
            let t = u.reserve(at, bytes, u64::MAX, 7, 100).unwrap();
            assert_eq!(again(), u.recent(2000) - bytes, "nothing was written yet");
            grow(100 + written as usize);
            assert_eq!(again(), u.recent(2000) - bytes + written);
            if written == bytes { u.settle(t) } else { u.settle_part(t, written, at).unwrap() }
            assert_eq!(again(), u.recent(2000));
            u.flush();
            grow(100);
        }
        assert_eq!((u.recent(2000), again()), (80, 80));
        // nothing about it can be written after the reservation
        let t = u.reserve(1003, 400, u64::MAX, 7, 100).unwrap();
        fs::create_dir(path.with_extension("tmp")).unwrap();
        u.fail_sync.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(u.settle_part(t, 0, 1004).is_err());
        assert_eq!((u.recent(2000), again()), (80, 80), "not a byte of it, also after a restart");
        // nothing more is written until the log is right
        assert!(u.check(1004).is_err() && u.add(1004, 1).is_err() && u.probe(1004).is_err());
        u.fail_sync.store(false, std::sync::atomic::Ordering::Relaxed);
        fs::remove_dir(path.with_extension("tmp")).unwrap();
        u.check(1004).unwrap();
        // corrected before the clip goes on, which would look like that write
        assert!(!fs::read_to_string(&path).unwrap().contains("r 1003"));
        grow(500);
        u.add(1004, 1).unwrap();
        assert_eq!((again(), u.recent(2000)), (81, 81));
        assert!(matches!(u.reserve(1005, 20, 100, 7, 100), Err(Refused::Limit)) && u.recent(2000) == 81);
    }

    #[test]
    fn an_interrupted_copy_is_counted_exactly() {
        let (path, visit) = with_clip("usage-copy", 0);
        let mut w = mp4::Mp4Writer::new(&visit.join("clip.mp4"), 1280, 720);
        w.write_chunk(&[mp4::fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
        let clip = File::open(visit.join("clip.mp4")).unwrap();
        let found = mp4::inspect(clip.try_clone().unwrap(), mp4::Look::Full).unwrap().unwrap();
        // the program ends at each point, so each try starts with the same log
        Usage::open(&path, 1000, Default::default).add(1000, 5).unwrap();
        let first = fs::read(&path).unwrap();
        let again = || Usage::open(&path, 2000, Default::default).recent(2000);
        let reserve = || { fs::write(&path, &first).unwrap(); Usage::open(&path, 1000, Default::default).reserve(1001, found.size, u64::MAX, 7, COPY).unwrap() };
        let _ = reserve();
        assert_eq!(again(), 5);
        let _ = reserve();
        fs::write(visit.join("clip.tmp"), [0; 9]).unwrap();
        assert_eq!(again(), 14);
        let _ = reserve();
        fs::remove_file(visit.join("clip.tmp")).unwrap();
        mp4::copy_over(&visit.join("clip.mp4"), &clip, &found, |_| ()).unwrap();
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
        for _ in 0..2 { assert_eq!(Usage::open(&path, 1000, Default::default).recent(1000), 40 + 10 + 20) }
        // replaced by lines that show whether they are complete
        assert_eq!(fs::read_to_string(&path).unwrap(), ["w 900 40", "w 901 10", "w 902 20"].map(line).concat());
    }

    #[test]
    fn a_failed_reservation_does_not_count() {
        let path = crate::test_dir().join("usage-sync.log");
        let _ = fs::remove_file(&path);
        let u = Usage::open(&path, 1000, || (vec![(900, 40)], vec![]));
        u.fail_sync.store(true, std::sync::atomic::Ordering::Relaxed);
        for at in [1000, 1001] { assert!(u.add(at, 400_753).is_err()) }
        assert!(u.probe(1002).is_err());
        assert_eq!((u.recent(1002), Usage::open(&path, 1002, Default::default).recent(1002)), (40, 40));
        u.fail_sync.store(false, std::sync::atomic::Ordering::Relaxed);
        u.add(1003, 5).unwrap();
        assert_eq!(Usage::open(&path, 1003, Default::default).recent(1003), 45);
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
        let u = Usage::open(&path, 1000, || (vec![(900, 40)], vec![]));
        assert!(u.recent(1000) == 40 && u.add(1000, 5).is_err() && u.recent(1000) == 40);
        lock(&dir, 0o700);
        u.add(1000, 5).unwrap();
        assert_eq!(Usage::open(&path, 1000, Default::default).recent(1000), 45);
        // there, but unreadable for a while
        lock(&path, 0);
        let u = Usage::open(&path, 1000, Default::default);
        assert!(u.add(1000, 5).is_err());
        lock(&path, 0o600);
        u.add(1000, 5).unwrap();
        assert_eq!(u.recent(1000), 50);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cut_off_line_is_noticed() {
        let (path, visit) = with_clip("usage-torn", 500_000);
        let now = 100 * DAY_MS;
        let opened = |text: &str| { fs::write(&path, text).unwrap(); Usage::open(&path, now, Default::default) };
        let start = line(&format!("r {now} 400753 7 0"));
        let end = line(&format!("s {now} 400753 7 0 400753"));
        assert_eq!(opened(&format!("{start}{end}")).recent(now), 400_753);
        for cut in 0..end.len() {
            // also after more was added behind it
            for rest in ["".to_string(), format!("\n{}", line(&format!("w {now} 5")))] {
                let u = opened(&format!("{start}\n{}{rest}", &end[..cut]));
                assert_eq!(u.recent(now), 400_753 + if rest.is_empty() { 0 } else { 5 }, "{cut}");
                assert_eq!(Usage::open(&path, now, Default::default).recent(now), u.recent(now));
            }
        }
        // a cut-off beginning was never followed by a write
        for cut in 0..start.len() - 1 { assert_eq!(opened(&start[..cut]).recent(now), 0, "{cut}") }
        // the same in the lines of older versions, where only a shorter number can show it
        let old = format!("+ {now} 400753 7 0\n");
        for (end, expected) in [("400753", 400_753), ("4007", 400_753), ("4", 400_753), ("", 400_753), ("12345", 12_345), ("0", 0), ("400754", 400_753), ("-1", 400_753)] {
            assert_eq!(opened(&format!("{old}\n= {now} 400753 7 0 {end}\n")).recent(now), expected, "{end}");
        }
        // complete, but not about this write, or impossible
        for wrong in ["400753 7 1 9", "400753 8 0 9", "400752 7 0 9", "400753 7 0 400754", "400753 7 0 -9", "400753 7 0"] {
            assert_eq!(opened(&format!("{start}{}", line(&format!("s {now} {wrong}")))).recent(now), 400_753, "{wrong}");
        }
        assert_eq!(opened(&format!("{start}{}", line(&format!("s {now} 400753 7 0 9")).replace(" 9 ", " 8 "))).recent(now), 400_753);
        // deleted: all of it counts, until a day has passed
        fs::remove_dir_all(visit).unwrap();
        assert_eq!(opened(&start).recent(now), 400_753);
        assert_eq!(Usage::open(&path, now + DAY_MS, Default::default).recent(now + DAY_MS), 0);
    }

    #[test]
    fn many_old_lines_keep_their_sum() {
        let (path, _) = with_clip("usage-old", 50);
        let now = 100 * DAY_MS;
        let old: String = (0..1500).flat_map(|i| [format!("+ {} 10 7 0\n\n", now - i), format!("= {} 10 7 0 {}\n", now - i, i % 2 * 10)]).collect();
        fs::write(&path, format!("{old}{} 7\n", now - 5)).unwrap();
        // "0" isn't the start of "10", so these are certain
        for _ in 0..2 { assert_eq!(Usage::open(&path, now, Default::default).recent(now), 7507) }
        let u = Usage::open(&path, now, Default::default);
        for i in 0..2500 { u.add(now + i, 1).unwrap() }
        assert_eq!(Usage::open(&path, now + 2500, Default::default).recent(now + 2500), 7507 + 2500);
    }

    #[test]
    fn a_number_that_may_be_cut_off_still_counts() {
        let dir = crate::test_dir().join("usage-least");
        let _ = fs::remove_dir_all(&dir);
        let visit = dir.join("7");
        fs::create_dir_all(&visit).unwrap();
        let (now, log, clip) = (100 * DAY_MS, dir.join("usage.log"), visit.join("clip.mp4"));
        let opened = |text: &str| { fs::write(&log, text).unwrap(); Usage::open(&log, now, || panic!("already there")) };
        let (full, part) = (400_753, 4007);
        for (from, size, expected) in [
            // the rest was removed, or it was all written, or something between
            (100, Some(100), part), (100, Some(100 + full), full), (100, Some(100 + 50_000), 50_000), (100, Some(9_000_000), full),
            (0, Some(part), part),
            // nothing tells any more
            (100, Some(99), full), (100, None, full), (0, None, full),
            (COPY, Some(5), part),
        ] {
            let _ = fs::remove_file(&clip);
            if let Some(n) = size { File::create(&clip).unwrap().set_len(n).unwrap() }
            let u = opened(&format!("\n+ {now} {full} 7 {from}\n= {now} {full} 7 {from} {part}\n"));
            assert_eq!(u.recent(now), expected, "{from} {size:?}");
            // it stays so, whatever happens to the clip
            fs::write(&clip, "").unwrap();
            for _ in 0..2 { assert_eq!(Usage::open(&log, now, || panic!("already there")).recent(now), expected) }
        }
        // these aren't cut off, or about something else
        for (end, expected) in [("0", 0), ("4008", 4008), ("400753", full), ("400754", 0), ("4007530", 0)] {
            assert_eq!(opened(&format!("\n+ {now} {full} 7 0\n= {now} {full} 7 0 {end}\n")).recent(now), expected, "{end}");
        }
    }

    #[test]
    fn nothing_is_written_while_old_clips_are_not_counted() {
        let log = crate::test_dir().join("usage-missing.log");
        let _ = fs::remove_file(&log);
        let now = 100 * DAY_MS;
        let first = || (vec![(now - 1000, 10)], vec![5, 6]);
        let again = |at| Usage::open(&log, at, || panic!("already there"));
        let refused = |u: &Usage, at| matches!(u.reserve(at, 1, u64::MAX, 1, 0), Err(Refused::Failed(e)) if e.to_string().contains("visit")) && u.probe(at).is_err();
        let u = Usage::open(&log, now, first);
        assert!(refused(&u, now) && u.recent(now) == 10);
        let u = again(now + 1);
        assert_eq!(u.missing(), [5, 6]);
        for _ in 0..2 { u.import(5, Some((now - 500, 873)), now).unwrap() }
        assert!(refused(&u, now) && u.recent(now) == 883);
        let u = again(now + 2);
        assert!(u.missing() == [6] && refused(&u, now + 2));
        // after a day it doesn't matter any more
        let later = now + DAY_MS + 1;
        assert!(u.reserve(later, 1, 100, 1, 0).is_ok());
        let u = again(now + 3);
        u.import(6, None, now).unwrap();
        for _ in 0..2 { let u = again(now + 4); assert!(u.missing().is_empty() && u.probe(now).is_ok() && u.recent(now + 4) >= 883) }
    }
}
