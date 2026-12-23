//! Decides when someone is in the room, and stores the visits.
//! Each visit is a directory: visit.json, snapshot.jpg, clip.mp4.

use crate::{Result, mp4, pipeline::now_ms, settings::write_atomic, usage::Usage};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::{Mutex, atomic::{AtomicU64, Ordering::Relaxed}};

/// A person must be seen in this many of the last `WINDOW` checks.
const NEEDED: usize = 3;
const WINDOW: usize = 5;
/// Checks used for counting people (3 s).
const COUNT_WINDOW: usize = 15;

#[derive(Debug, PartialEq, Eq)]
pub enum Change { Arrived, Left }

/// Turns single detections into "occupied" or "empty". Times in ms.
#[derive(Debug, Default)]
pub struct Presence {
    recent: VecDeque<bool>,
    pub occupied: bool,
    pub last_seen: i64,
}

impl Presence {
    pub fn update(&mut self, now: i64, seen: bool, empty_after: u32) -> Option<Change> {
        self.recent.push_back(seen);
        if self.recent.len() > WINDOW { self.recent.pop_front(); }
        // the clock was set back
        self.last_seen = self.last_seen.min(now);
        if self.occupied {
            if seen { self.last_seen = now }
            if now - self.last_seen >= i64::from(empty_after) * 1000 {
                self.occupied = false;
                self.recent.clear();
                return Some(Change::Left);
            }
        } else if self.recent.iter().filter(|s| **s).count() >= NEEDED {
            self.occupied = true;
            self.last_seen = now;
            return Some(Change::Arrived);
        }
        None
    }
}

/// Lists the ids of deleted visits, and how many.
const DELETED: &str = "deleted";
const DELETED_MAX: usize = 1000;

/// Space on the disk that visits leave free.
const KEEP_FREE: u64 = 300 << 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Visit {
    /// Start in ms since 1970, or a little later if that was taken; also the
    /// directory name.
    pub id: i64,
    /// Last time someone was seen; `None` while the visit goes on.
    pub end: Option<i64>,
    pub people: usize,
    pub clip_seconds: Option<f64>,
    /// The clip isn't complete yet, which can be so after the visit's end.
    #[serde(default)]
    pub saving: bool,
    /// Random, so that an email for another visit with this id can't be taken
    /// for one of this visit. 0 for visits from older versions.
    #[serde(default)]
    pub key: u32,
}

impl Visit {
    /// Nothing is written to it any more, so it can be deleted.
    fn finished(&self) -> bool { self.end.is_some() && !self.saving }
}

type Free = Box<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

pub struct Store {
    dir: PathBuf,
    visits: Mutex<Vec<Visit>>,
    changes: AtomicU64,
    /// Video written lately.
    pub usage: Usage,
    /// When writing last failed; `None` once it has worked again.
    trouble: Mutex<Option<Instant>>,
    /// Ids of the last deleted visits. Not used again, so that no link or
    /// email can lead to another visit.
    deleted: Mutex<VecDeque<i64>>,
    free: Free,
}

impl Store {
    /// Reads all visits; one cut off by a crash or power cut is completed.
    /// Writes at most until `daily` bytes are reached in 24 hours.
    pub fn open(dir: &Path, daily: u64) -> Result<Self> { Self::load(dir, daily, Box::new(free_bytes)) }

    #[cfg(test)]
    pub(crate) fn with_free(dir: &Path, free: Free) -> Result<Self> { Self::load(dir, u64::MAX, free) }

    fn load(dir: &Path, daily: u64, free: Free) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let mut visits = vec![];
        let mut unsure = vec![];
        // housekeeping can fail, for example on a full disk; the live view and
        // the older visits are still of use then
        let mut trouble = None;
        let mut failed = |what: &Path, e: &dyn std::fmt::Display| {
            eprintln!("can't tidy up {}: {e}", what.display());
            trouble = Some(Instant::now());
        };
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let data = match fs::read(path.join("visit.json")) {
                Ok(data) => data,
                // deleting was interrupted, see `delete`
                Err(e) if e.kind() == ErrorKind::NotFound && path.file_name().is_some_and(|n| n.to_string_lossy().parse::<i64>().is_ok()) => {
                    if let Err(e) = fs::remove_dir_all(&path) { failed(&path, &e) }
                    continue;
                }
                Err(_) => continue,
            };
            let Ok(mut v) = serde_json::from_slice::<Visit>(&data) else {
                eprintln!("ignoring damaged {}", path.display());
                continue;
            };
            if path.file_name().and_then(|n| n.to_str()) != Some(&v.id.to_string()) { continue }
            let clip = path.join("clip.mp4");
            let before = v.clone();
            if v.end.is_none() { v.end = Some(modified(&path.join("visit.json")).unwrap_or(v.id).max(v.id)) }
            // Also checks finished ones: saving the end of a clip can fail.
            // A pending clip may only look right because the system still has it
            // in memory; see below.
            if before.saving && before.end.is_some() { unsure.push(v.id) }
            else if let Err(e) = settle(&mut v, &clip, mp4::repair(&clip)) { failed(&clip, &e) }
            if v != before && let Err(e) = serde_json::to_vec(&v).map_err(Into::into).and_then(|b| write_atomic(&path.join("visit.json"), &b)) { failed(&path, &e) }
            visits.push(v);
        }
        visits.sort_by_key(|v| v.id);
        // Before this file existed, only the clips that are left tell what was
        // written; deleted ones can't be counted.
        let clips = || visits.iter().map(|v| dir.join(v.id.to_string()).join("clip.mp4"))
            .filter_map(|c| Some((modified(&c).ok()?, fs::metadata(&c).ok()?.len()))).collect();
        let usage = Usage::open(&dir.join("usage.log"), now_ms(), clips);
        if let Err(e) = usage.probe(now_ms()) { failed(&dir.join("usage.log"), &e) }
        let deleted = fs::read_to_string(dir.join(DELETED)).unwrap_or_default().lines().filter_map(|l| l.parse().ok()).collect();
        let store = Self { trouble: Mutex::new(trouble), deleted: Mutex::new(deleted), dir: dir.into(), visits: Mutex::new(visits), changes: AtomicU64::new(0), usage, free };
        for id in unsure {
            let clip = store.path(id).join("clip.mp4");
            let r = store.rewrite(id, daily);
            let mut problem = None;
            if let Err(e) = store.update(id, |v| problem = settle(v, &clip, r).err()) { eprintln!("can't save visit {id}: {e}") }
            if let Some(e) = problem { eprintln!("can't repair the clip of visit {id}: {e}"); store.failed() }
        }
        Ok(store)
    }

    /// Repairs a clip whose data may not have reached the disk, although it can
    /// still be read, by writing all of it again. Returns its length in seconds,
    /// or `None` if it can't be played. Fails, and leaves the clip to a later
    /// try, if there is no room for the copy.
    pub fn rewrite(&self, id: i64, daily: u64) -> Result<Option<f64>> {
        let clip = self.path(id).join("clip.mp4");
        let Some(seconds) = mp4::repair(&clip)? else { return Ok(None) };
        let (now, size) = (now_ms(), fs::metadata(&clip)?.len());
        if self.usage.recent(now).saturating_add(size) > daily { return Err("the daily limit leaves no room for a copy".into()) }
        if (self.free)(&self.dir)? < KEEP_FREE + size { return Err("there isn't enough free space for a copy".into()) }
        self.usage.add(now, size)?;
        mp4::copy(&clip).map_err(|(written, e)| { self.usage.correct(now, size, written); e })?;
        Ok(Some(seconds))
    }

    pub fn path(&self, id: i64) -> PathBuf { self.dir.join(id.to_string()) }

    /// Changes whenever `list` does.
    pub fn changes(&self) -> u64 { self.changes.load(Relaxed) }

    /// Newest first.
    pub fn list(&self) -> Vec<Visit> {
        self.visits.lock().unwrap().iter().rev().cloned().collect()
    }

    /// Returns the visit's id, which is a new one if there already is, or was,
    /// a visit with this start, as after the clock was set back.
    pub fn add(&self, mut visit: Visit) -> Result<i64> {
        loop {
            if self.deleted.lock().unwrap().contains(&visit.id) { visit.id += 1; continue }
            match fs::create_dir(self.path(visit.id)) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => visit.id += 1,
                r => { self.note(r.map_err(Into::into))?; break }
            }
        }
        let id = visit.id;
        let mut key = [0; 4];
        getrandom::fill(&mut key)?;
        visit.key = u32::from_ne_bytes(key).max(1);
        self.save(&visit).inspect_err(|_| { let _ = fs::remove_dir_all(self.path(id)); })?;
        self.visits.lock().unwrap().push(visit);
        self.changes.fetch_add(1, Relaxed);
        Ok(id)
    }

    /// Whether the visit's clip is complete and safely stored.
    pub fn has_clip(&self, id: i64) -> bool {
        self.visits.lock().unwrap().iter().any(|v| v.id == id && v.clip_seconds.is_some() && !v.saving)
    }

    /// Remembers that something couldn't be written.
    pub fn failed(&self) { *self.trouble.lock().unwrap() = Some(Instant::now()) }

    /// Video could be written, so nothing is wrong any more.
    pub fn worked(&self) { *self.trouble.lock().unwrap() = None }

    fn note<T>(&self, r: Result<T>) -> Result<T> { r.inspect_err(|_| self.failed()) }

    /// Whether writing failed and hasn't worked since.
    pub fn troubled(&self) -> bool { self.trouble.lock().unwrap().is_some() }

    /// Tries now and then whether writing works again. Does nothing otherwise.
    pub fn retry(&self, every: Duration) {
        if self.trouble.lock().unwrap().is_none_or(|t| t.elapsed() < every) { return }
        let file = self.dir.join("check");
        // as much as a visit needs without its clip
        let r = write_atomic(&file, &[0; 256 << 10]).and_then(|_| self.usage.probe(now_ms()));
        for f in [&file, &file.with_extension("tmp")] { let _ = fs::remove_file(f); }
        *self.trouble.lock().unwrap() = r.is_err().then(Instant::now);
    }

    /// Changes a visit; does nothing if it was deleted meanwhile.
    pub fn update(&self, id: i64, change: impl FnOnce(&mut Visit)) -> Result<()> {
        let mut all = self.visits.lock().unwrap();
        if let Some(v) = all.iter_mut().find(|v| v.id == id) {
            change(v);
            self.changes.fetch_add(1, Relaxed);
            self.save(v)?;
        }
        Ok(())
    }

    /// Deletes a finished visit. False if there is none with this id.
    pub fn delete(&self, id: i64) -> Result<bool> {
        let mut all = self.visits.lock().unwrap();
        let Some(i) = all.iter().position(|v| v.id == id && v.finished()) else { return Ok(false) };
        // first, as a visit without this file no longer exists for emails and
        // after a restart
        fs::remove_file(self.path(id).join("visit.json"))?;
        all.remove(i);
        self.changes.fetch_add(1, Relaxed);
        let removed = fs::remove_dir_all(self.path(id));
        let mut deleted = self.deleted.lock().unwrap();
        deleted.push_back(id);
        if deleted.len() > DELETED_MAX { deleted.pop_front(); }
        // now that there is space again; not worth failing for
        let text: String = deleted.iter().map(|id| format!("{id}\n")).collect();
        if let Err(e) = write_atomic(&self.dir.join(DELETED), text.as_bytes()) { eprintln!("can't note the deletion of visit {id}: {e}") }
        removed?;
        Ok(true)
    }

    /// Free space on the disk, or `None` if that can't be found out.
    pub fn free_mb(&self) -> Option<u64> { (self.free)(&self.dir).ok().map(|b| b >> 20) }

    /// Deletes the oldest finished visits until they fit in `limit_mb` and
    /// enough space stays free on the disk.
    pub fn cleanup(&self, limit_mb: u32) { self.make_room(Some(limit_mb), 0); }

    /// Whether `bytes` more can be written, after deleting old visits if needed.
    pub fn room_for(&self, bytes: u64) -> bool { self.make_room(None, bytes) }

    /// Like `room_for`, but only looks and deletes nothing.
    pub fn could_hold(&self, bytes: u64) -> bool {
        let Ok(free) = (self.free)(&self.dir) else { return false };
        let missing = (KEEP_FREE + bytes).saturating_sub(free);
        missing == 0 || self.visits.lock().unwrap().iter().filter(|v| v.finished()).map(|v| dir_size(&self.path(v.id))).sum::<u64>() >= missing
    }

    /// Stops deleting at the first problem: a wrong idea of the free space
    /// must not cost any visits.
    fn make_room(&self, limit_mb: Option<u32>, bytes: u64) -> bool {
        loop {
            let enough = match (self.free)(&self.dir) {
                Ok(free) => free >= KEEP_FREE + bytes,
                Err(e) => { eprintln!("can't find out the free space: {e}"); return false }
            };
            let fits = limit_mb.is_none_or(|mb| {
                self.visits.lock().unwrap().iter().map(|v| dir_size(&self.path(v.id))).sum::<u64>() <= u64::from(mb) << 20
            });
            if enough && fits { return true }
            let oldest = self.visits.lock().unwrap().iter().find(|v| v.finished()).map(|v| v.id);
            let Some(oldest) = oldest else { return enough };
            if let Err(e) = self.delete(oldest) { eprintln!("can't delete visit {oldest}: {e}"); return false }
            eprintln!("deleted visit {oldest} to free space");
        }
    }

    fn save(&self, v: &Visit) -> Result<()> {
        self.note(write_atomic(&self.path(v.id).join("visit.json"), &serde_json::to_vec(v)?))
    }
}

/// Notes in the visit what a check of its clip found. Fails if that can't be
/// told yet; the clip then stays pending.
fn settle(v: &mut Visit, clip: &Path, checked: Result<Option<f64>>) -> Result<()> {
    let known = v.clip_seconds.is_some() || v.saving;
    let size = checked.and_then(|seconds| Ok((seconds, fs::metadata(clip)?.len())));
    (v.clip_seconds, v.saving) = (None, false);
    match size {
        Ok((Some(seconds), _)) => v.clip_seconds = Some(seconds),
        Ok((None, 0)) => fs::remove_file(clip)?,
        // kept for a rescue by hand
        Ok((None, _)) => if known { eprintln!("can't make sense of {}, so it isn't shown", clip.display()) },
        Err(e) if is_missing(&e) => {}
        // it may still be there, so the next start tries again
        Err(e) => { v.saving = true; return Err(e) }
    }
    Ok(())
}

fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
}

/// People in view: the middle value of the last few checks, so that
/// false detections lasting a second don't count.
#[derive(Debug, Default)]
pub struct Count(VecDeque<usize>);

impl Count {
    pub fn update(&mut self, now: usize) -> usize {
        self.0.push_back(now);
        if self.0.len() > COUNT_WINDOW { self.0.pop_front(); }
        let mut sorted: Vec<_> = self.0.iter().copied().collect();
        sorted.sort_unstable();
        sorted[(sorted.len() - 1) / 2]
    }
}

/// More people must be in view for this long before it counts.
const MORE_MS: i64 = 10_000;
/// People who arrive together aren't always seen at once.
const TOGETHER_MS: i64 = 10_000;
/// Someone back in view within this time isn't new.
const FORGET_MS: i64 = 5 * 60_000;

/// Notices when more people come into an occupied room.
#[derive(Debug)]
pub struct Crowd {
    start: i64,
    /// People already known about.
    known: usize,
    /// Since when there are more than that, and the lowest number since.
    more: Option<(i64, usize)>,
    /// Since when there are fewer, and the highest number since.
    fewer: Option<(i64, usize)>,
}

impl Crowd {
    pub fn new(now: i64, count: usize) -> Self { Self { start: now, known: count.max(1), more: None, fewer: None } }

    /// The number of people, once when it has grown.
    pub fn update(&mut self, now: i64, count: usize) -> Option<usize> {
        if count > self.known {
            self.fewer = None;
            if now - self.start < TOGETHER_MS { self.known = count; return None }
            let (since, lowest) = self.more.map_or((now, count), |(t, n)| (t, n.min(count)));
            self.more = Some((since, lowest));
            if now - since < MORE_MS { return None }
            (self.known, self.more) = (lowest, None);
            return Some(lowest);
        }
        self.more = None;
        if count == self.known { self.fewer = None; return None }
        let (since, highest) = self.fewer.map_or((now, count), |(t, n)| (t, n.max(count)));
        self.fewer = Some((since, highest));
        if now - since >= FORGET_MS { (self.known, self.fewer) = (highest.max(1), None) }
        None
    }
}

fn free_bytes(dir: &Path) -> io::Result<u64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: statvfs fills the struct on success; the path is a C string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut s) != 0 { return Err(io::Error::last_os_error()) }
        Ok(s.f_bavail as u64 * s.f_frsize as u64)
    }
}

/// In ms since 1970.
fn modified(path: &Path) -> Result<i64> {
    Ok(fs::metadata(path)?.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64)
}

fn is_missing(e: &crate::Error) -> bool { e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrives_and_leaves() {
        let mut p = Presence::default();
        let mut run = |from: i64, seen: &[bool]| seen.iter().enumerate().filter_map(|(i, s)| p.update(from + i as i64 * 200, *s, 10)).collect::<Vec<_>>();
        // two hits in five checks are not enough
        assert!(run(0, &[true, false, false, true, false, false]).is_empty());
        assert_eq!(run(2000, &[true, true, true]), [Change::Arrived]);
        // a gap shorter than the limit keeps the visit going
        assert!(run(3000, &[false; 40]).is_empty());
        assert!(run(11000, &[true]).is_empty());
        assert!(run(12000, &[false; 40]).is_empty());
        assert_eq!(run(20800, &[false; 5]), [Change::Left]);
        assert!(run(22000, &[false; 5]).is_empty());
    }

    #[test]
    fn count_ignores_short_mistakes() {
        let mut c = Count::default();
        let mut run = |n, times| (0..times).map(|_| c.update(n)).max().unwrap();
        assert_eq!(run(1, 15), 1);
        assert_eq!(run(4, 5), 1);
        assert_eq!(run(1, 15), 1);
        assert_eq!(run(2, 7), 1);
        assert_eq!(run(2, 1), 2);
    }

    #[test]
    fn notices_more_people() {
        let mut c = Crowd::new(0, 1);
        // feeds one number for some seconds; returns what was reported
        let mut now = 0;
        let mut run = |n, seconds: i64| (0..seconds * 5).filter_map(|_| { now += 200; c.update(now, n) }).collect::<Vec<_>>();
        assert!(run(2, 5).is_empty(), "came in together");
        assert!(run(2, 60).is_empty());
        assert!(run(3, 8).is_empty() && run(2, 1).is_empty() && run(3, 8).is_empty(), "too short");
        assert_eq!(run(3, 30), [3]);
        assert!(run(1, 200).is_empty() && run(3, 60).is_empty(), "back after a short time");
        assert!(run(1, 301).is_empty());
        assert_eq!(run(2, 30), [2], "one of them left long ago");
        // the lower number counts if it changes meanwhile
        assert!(run(4, 5).is_empty());
        assert_eq!(run(3, 6), [3]);
        assert_eq!(run(4, 11), [4]);
        assert!(run(0, 400).is_empty() && run(1, 60).is_empty(), "the visit reports the first person");
    }

    #[test]
    fn stores_and_cleans_up() {
        let dir = crate::test_dir().join(format!("visits-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::with_free(&dir, Box::new(|_| Ok(1 << 40))).unwrap();
        for id in 1..=3 {
            store.add(Visit { id, end: None, people: 1, clip_seconds: None, saving: false, key: 0 }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), vec![0; 600 << 10]).unwrap();
        }
        assert!(!store.delete(1).unwrap(), "a running visit can't be deleted");
        for id in 1..=2 { store.update(id, |v| v.end = Some(id + 10)).unwrap() }
        store.cleanup(1);
        assert_eq!(store.list().iter().map(|v| v.id).collect::<Vec<_>>(), [3]);
        // reopening closes the visit that was cut off
        let store = Store::open(&dir, u64::MAX).unwrap();
        assert!(store.list()[0].end.is_some());
        assert!(store.delete(3).unwrap() && !store.path(3).exists());
        // an interrupted deletion is completed
        store.add(Visit { id: 4, end: Some(5), people: 1, clip_seconds: None, saving: false, key: 0 }).unwrap();
        fs::write(store.path(4).join("more-4.jpg"), b"picture").unwrap();
        fs::remove_file(store.path(4).join("visit.json")).unwrap();
        fs::create_dir(dir.join("other")).unwrap();
        let store = Store::open(&dir, u64::MAX).unwrap();
        assert!(store.list().is_empty() && !store.path(4).exists() && dir.join("other").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    fn fresh(name: &str) -> PathBuf {
        let dir = crate::test_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        dir
    }
    fn ids(s: &Store) -> Vec<i64> { s.list().iter().rev().map(|v| v.id).collect() }

    #[test]
    fn unknown_free_space_deletes_nothing() {
        use std::sync::Arc;
        const FAILS: u64 = u64::MAX;
        // free space, and how many readings are left before it can't be read
        let (free, good) = (Arc::new(AtomicU64::new(FAILS)), Arc::new(AtomicU64::new(100)));
        let (f, g) = (free.clone(), good.clone());
        let store = Store::with_free(&fresh("space-test"), Box::new(move |_| {
            let bytes = f.load(Relaxed);
            if bytes == FAILS || g.fetch_sub(1, Relaxed) == 0 { f.store(FAILS, Relaxed); return Err(io::Error::other("no reading")) }
            Ok(bytes)
        })).unwrap();
        for id in 1..=4 { store.add(Visit { id, end: Some(id), ..Default::default() }).unwrap(); }
        store.update(1, |v| v.saving = true).unwrap();
        store.cleanup(1000);
        assert!(!store.room_for(1) && store.free_mb().is_none());
        assert_eq!(ids(&store), [1, 2, 3, 4]);
        // really full, but the second reading fails
        free.store(0, Relaxed);
        good.store(1, Relaxed);
        store.cleanup(1000);
        assert_eq!(ids(&store), [1, 3, 4], "the oldest one that is finished");
        free.store(0, Relaxed);
        good.store(100, Relaxed);
        assert!(store.free_mb() == Some(0) && !store.room_for(1));
        assert_eq!(ids(&store), [1]);
        assert!(!store.delete(1).unwrap(), "its clip is still being saved");
        free.store(KEEP_FREE + 5, Relaxed);
        assert!(store.room_for(5) && !store.room_for(6));
    }

    #[test]
    fn completes_interrupted_clips() {
        let dir = fresh("recover-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let clip = |id: i64, chunks: usize| {
            let mut w = mp4::Mp4Writer::new(&store.path(id).join("clip.mp4"), 1280, 720);
            for _ in 0..chunks { w.write_chunk(&[mp4::Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &sets).unwrap() }
        };
        for id in 1..=6 { store.add(Visit { id, end: Some(id + 5), saving: id != 2, ..Default::default() }).unwrap(); }
        clip(1, 2);
        clip(2, 2); // as left by an older version
        clip(3, 2);
        let path = store.path(3).join("clip.mp4");
        let whole = fs::read(&path).unwrap();
        fs::write(&path, &whole[..whole.len() - 3]).unwrap();
        fs::write(store.path(4).join("clip.mp4"), b"").unwrap();
        // 5 never got a clip, 6 was still going on
        store.update(6, |v| v.end = None).unwrap();
        for _ in 0..2 {
            let all = Store::open(&dir, u64::MAX).unwrap();
            let mut seen = all.list();
            seen.reverse();
            assert_eq!(seen.iter().map(|v| v.clip_seconds).collect::<Vec<_>>(), [Some(2.0), Some(2.0), Some(1.0), None, None, None]);
            assert!(seen.iter().all(|v| v.finished() && v.end.unwrap() >= v.id) && seen[0].end == Some(6));
            assert!(!all.path(4).join("clip.mp4").exists());
        }
    }

    #[test]
    fn deleting_a_clip_does_not_refund_its_bytes() {
        let dir = fresh("refund-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), clip_seconds: Some(1.0), ..Default::default() }).unwrap();
        fs::write(store.path(1).join("clip.mp4"), vec![0; 5000]).unwrap();
        // an update from a version that didn't keep count
        fs::remove_file(dir.join("usage.log")).unwrap();
        let store = Store::open(&dir, u64::MAX).unwrap();
        store.usage.add(now_ms(), 70).unwrap();
        let before = store.changes();
        assert!(store.delete(1).unwrap() && store.changes() != before);
        assert_eq!(Store::open(&dir, u64::MAX).unwrap().usage.recent(now_ms()), 5070);
    }

    #[test]
    fn a_repeated_time_makes_a_new_visit() {
        let store = Store::open(&fresh("repeat-test"), u64::MAX).unwrap();
        let add = |people| store.add(Visit { id: 5, people, saving: true, ..Default::default() }).unwrap();
        assert_eq!([add(1), add(2)], [5, 6]);
        store.update(5, |v| (v.end, v.saving) = (Some(7), false)).unwrap();
        fs::write(store.path(5).join("snapshot.jpg"), b"first").unwrap();
        // also after a restart
        let store = Store::open(&store.dir, u64::MAX).unwrap();
        assert_eq!(store.add(Visit { id: 5, people: 3, saving: true, ..Default::default() }).unwrap(), 7);
        assert!(!store.path(7).join("snapshot.jpg").exists());
        assert!(store.delete(5).unwrap());
        assert_eq!(store.list().iter().map(|v| (v.id, v.people)).collect::<Vec<_>>(), [(7, 3), (6, 2)]);
        assert!(!store.delete(7).unwrap() && store.path(7).join("visit.json").exists());

        let mut p = Presence::default();
        for i in 0..5 { p.update(1_000_000 + i, true, 10); }
        assert!(p.occupied);
        // an hour back: the visit still ends on time
        assert_eq!((0..60).filter_map(|i| p.update(i * 200, false, 10)).count(), 1);
    }

    #[test]
    fn checks_finished_clips_too() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh("stale-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        for id in 1..=5 {
            store.add(Visit { id, end: Some(id), clip_seconds: Some(2.0), ..Default::default() }).unwrap();
            let mut w = mp4::Mp4Writer::new(&store.path(id).join("clip.mp4"), 1280, 720);
            for _ in 0..2 { w.write_chunk(&[mp4::Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
            // the length of the second one was never filled in
            if id != 2 { w.finish().unwrap(); }
        }
        let clip = |id: i64| dir.join(id.to_string()).join("clip.mp4");
        let good = fs::read(clip(1)).unwrap();
        fs::write(clip(3), &good[..good.len() - 1]).unwrap();
        fs::remove_file(clip(4)).unwrap();
        let mode = |m| fs::set_permissions(clip(5), fs::Permissions::from_mode(m)).unwrap();
        mode(0);
        let read = |s: &Store| s.list().iter().rev().map(|v| (v.clip_seconds, v.saving)).collect::<Vec<_>>();
        for _ in 0..2 {
            let s = Store::open(&dir, u64::MAX).unwrap();
            assert_eq!(read(&s), [(Some(2.0), false), (Some(2.0), false), (Some(1.0), false), (None, false), (None, true)]);
            assert!(s.troubled() && !s.has_clip(5) && !s.delete(5).unwrap(), "can't be read, so nobody knows");
            assert!(fs::read(clip(1)).unwrap() == good && fs::read(clip(2)).unwrap() == good);
        }
        mode(0o600);
        let s = Store::open(&dir, u64::MAX).unwrap();
        assert!(read(&s)[4] == (Some(2.0), false) && !s.troubled() && s.has_clip(5));
    }

    #[test]
    fn looks_for_space_without_deleting() {
        let store = Store::with_free(&fresh("look-test"), Box::new(|_| Ok(KEEP_FREE - 1000))).unwrap();
        for id in 1..=2 {
            store.add(Visit { id, end: Some(id), saving: id == 2, ..Default::default() }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), vec![0; 5000]).unwrap();
        }
        assert!(store.could_hold(4000) && !store.could_hold(5000));
        assert_eq!(ids(&store), [1, 2]);
    }

    #[test]
    fn a_deleted_visit_is_never_replaced() {
        let dir = fresh("tombstone-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        let add = |s: &Store| s.add(Visit { id: 5, end: Some(5), ..Default::default() }).unwrap();
        assert_eq!(add(&store), 5);
        assert!(store.delete(5).unwrap());
        assert_eq!(add(&store), 6);
        // by the cleanup, and after a restart
        store.cleanup(0);
        assert!(store.list().is_empty());
        let store = Store::open(&dir, u64::MAX).unwrap();
        assert!(add(&store) == 7 && !store.path(5).exists());
        // only so many are remembered
        for id in 0..=DELETED_MAX as i64 { store.deleted.lock().unwrap().push_back(id) }
        assert!(store.delete(7).unwrap());
        assert!(fs::read_to_string(dir.join(DELETED)).unwrap().lines().count() >= DELETED_MAX);
    }

    #[test]
    fn a_destroyed_clip_is_kept_but_not_shown() {
        let dir = fresh("damaged-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        let garbage: [&[u8]; 4] = [b"x", b"not a video at all", &[0; 5000], b""];
        for (i, bytes) in garbage.iter().enumerate() {
            let id = store.add(Visit { id: i as i64 + 1, end: Some(9), clip_seconds: Some(6.03), ..Default::default() }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), bytes).unwrap();
        }
        for _ in 0..3 {
            let s = Store::open(&dir, u64::MAX).unwrap();
            assert!(s.list().iter().all(|v| v.clip_seconds.is_none() && v.finished() && !s.has_clip(v.id)));
            for (i, bytes) in garbage.iter().enumerate() { assert_eq!(fs::read(s.path(i as i64 + 1).join("clip.mp4")).ok().as_deref(), (!bytes.is_empty()).then_some(*bytes)) }
        }
    }

    fn write_clip(path: &Path, chunks: usize) {
        let mut w = mp4::Mp4Writer::new(path, 1280, 720);
        for _ in 0..chunks { w.write_chunk(&[mp4::Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        w.finish().unwrap();
    }

    #[test]
    fn a_read_failure_does_not_cost_a_damaged_clip() {
        use std::os::unix::fs::PermissionsExt;
        for saving in [false, true] {
            let dir = fresh("unreadable-test");
            let store = Store::open(&dir, u64::MAX).unwrap();
            store.add(Visit { id: 1, end: Some(2), clip_seconds: Some(6.0), saving, ..Default::default() }).unwrap();
            let clip = store.path(1).join("clip.mp4");
            fs::write(&clip, b"x").unwrap();
            // first the file, then its directory can't be read
            for path in [clip.clone(), clip.parent().unwrap().into()] {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                let s = Store::open(&dir, u64::MAX).unwrap();
                assert!(s.list().iter().all(|v| v.clip_seconds.is_none() && v.saving));
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            for _ in 0..2 {
                let s = Store::open(&dir, u64::MAX).unwrap();
                assert!(s.list()[0].finished() && !s.has_clip(1) && fs::read(&clip).unwrap() == b"x");
            }
        }
    }

    #[test]
    fn a_repair_needs_room_and_is_counted_once() {
        let dir = fresh("rewrite-test");
        let store = Store::open(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), saving: true, ..Default::default() }).unwrap();
        let clip = store.path(1).join("clip.mp4");
        write_clip(&clip, 3);
        let whole = fs::read(&clip).unwrap();
        let size = whole.len() as u64;
        store.usage.add(now_ms(), size).unwrap();
        let state = |s: &Store| (s.list()[0].clip_seconds, s.list()[0].saving, s.usage.recent(now_ms()));
        let waits = (None, true, size);
        let free = |bytes: Option<u64>| -> Free { Box::new(move |_| bytes.ok_or_else(|| io::Error::other("no reading"))) };
        assert_eq!(state(&Store::open(&dir, 2 * size - 1).unwrap()), waits, "the daily limit");
        assert_eq!(state(&Store::with_free(&dir, free(Some(KEEP_FREE + size - 1))).unwrap()), waits);
        assert_eq!(state(&Store::with_free(&dir, free(None)).unwrap()), waits);
        // the copy fails
        fs::create_dir(clip.with_extension("tmp")).unwrap();
        assert_eq!(state(&Store::open(&dir, u64::MAX).unwrap()), waits);
        fs::remove_dir(clip.with_extension("tmp")).unwrap();
        assert!(fs::read(&clip).unwrap() == whole);
        // just enough
        for _ in 0..2 { assert_eq!(state(&Store::load(&dir, 2 * size, free(Some(KEEP_FREE + size))).unwrap()), (Some(3.0), false, 2 * size)) }
        assert!(fs::read(&clip).unwrap() == whole);
    }
}
