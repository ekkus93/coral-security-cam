//! Decides when someone is in the room, and stores the visits.
//! Each visit is a directory: visit.json, snapshot.jpg, clip.mp4.

use crate::{Result, settings::write_atomic};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Visit {
    /// Start in ms since 1970; also the directory name.
    pub id: i64,
    /// Last time someone was seen; `None` while the visit goes on.
    pub end: Option<i64>,
    pub people: usize,
    pub clip_seconds: Option<f64>,
}

pub struct Store {
    dir: PathBuf,
    visits: Mutex<Vec<Visit>>,
}

impl Store {
    /// Reads all visits; one cut off by a crash or power cut is closed.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let mut visits = vec![];
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let data = match fs::read(path.join("visit.json")) {
                Ok(data) => data,
                // deleting was interrupted, see `delete`
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && path.file_name().is_some_and(|n| n.to_string_lossy().parse::<i64>().is_ok()) => {
                    fs::remove_dir_all(&path)?;
                    continue;
                }
                Err(_) => continue,
            };
            let Ok(mut v) = serde_json::from_slice::<Visit>(&data) else {
                eprintln!("ignoring damaged {}", path.display());
                continue;
            };
            if path.file_name().and_then(|n| n.to_str()) != Some(&v.id.to_string()) { continue }
            if v.end.is_none() {
                let modified = fs::metadata(path.join("visit.json"))?.modified()?;
                v.end = Some(modified.duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64);
                v.clip_seconds = crate::mp4::repair(&path.join("clip.mp4")).unwrap_or(None);
                write_atomic(&path.join("visit.json"), &serde_json::to_vec(&v)?)?;
            }
            visits.push(v);
        }
        visits.sort_by_key(|v| v.id);
        Ok(Self { dir: dir.into(), visits: Mutex::new(visits) })
    }

    pub fn path(&self, id: i64) -> PathBuf { self.dir.join(id.to_string()) }

    /// Newest first.
    pub fn list(&self) -> Vec<Visit> {
        self.visits.lock().unwrap().iter().rev().cloned().collect()
    }

    /// Bytes of the clips of visits that began at `since` or later.
    pub fn clip_bytes(&self, since: i64) -> u64 {
        let ids: Vec<i64> = self.visits.lock().unwrap().iter().map(|v| v.id).filter(|id| *id >= since).collect();
        ids.iter().filter_map(|id| fs::metadata(self.path(*id).join("clip.mp4")).ok()).map(|m| m.len()).sum()
    }

    pub fn add(&self, visit: Visit) -> Result<()> {
        fs::create_dir_all(self.path(visit.id))?;
        self.save(&visit)?;
        self.visits.lock().unwrap().push(visit);
        Ok(())
    }

    /// Changes a visit; does nothing if it was deleted meanwhile.
    pub fn update(&self, id: i64, change: impl FnOnce(&mut Visit)) -> Result<()> {
        let mut all = self.visits.lock().unwrap();
        if let Some(v) = all.iter_mut().find(|v| v.id == id) {
            change(v);
            self.save(v)?;
        }
        Ok(())
    }

    /// Deletes a finished visit. False if there is none with this id.
    pub fn delete(&self, id: i64) -> Result<bool> {
        let mut all = self.visits.lock().unwrap();
        let Some(i) = all.iter().position(|v| v.id == id && v.end.is_some()) else { return Ok(false) };
        // first, as a visit without this file no longer exists for emails and
        // after a restart
        fs::remove_file(self.path(id).join("visit.json"))?;
        all.remove(i);
        fs::remove_dir_all(self.path(id))?;
        Ok(true)
    }

    /// Deletes the oldest finished visits until they fit in `limit_mb` and
    /// at least `keep_free_mb` stay free on the disk.
    pub fn cleanup(&self, limit_mb: u32, keep_free_mb: u64) -> Result<()> {
        loop {
            let ids: Vec<i64> = self.visits.lock().unwrap().iter().filter(|v| v.end.is_some()).map(|v| v.id).collect();
            let used: u64 = self.visits.lock().unwrap().iter().map(|v| dir_size(&self.path(v.id))).sum();
            if used <= u64::from(limit_mb) << 20 && free_mb(&self.dir) >= keep_free_mb { return Ok(()) }
            let Some(&oldest) = ids.first() else { return Ok(()) };
            self.delete(oldest)?;
            eprintln!("deleted visit {oldest} to free space");
        }
    }

    fn save(&self, v: &Visit) -> Result<()> {
        write_atomic(&self.path(v.id).join("visit.json"), &serde_json::to_vec(v)?)
    }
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

pub fn free_mb(dir: &Path) -> u64 {
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else { return 0 };
    // SAFETY: statvfs fills the struct on success; the path is a C string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut s) != 0 { return 0 }
        (s.f_bavail as u64 * s.f_frsize as u64) >> 20
    }
}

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
        let store = Store::open(&dir).unwrap();
        for id in 1..=3 {
            store.add(Visit { id, end: None, people: 1, clip_seconds: None }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), vec![0; 600 << 10]).unwrap();
        }
        assert_eq!(store.clip_bytes(2), 1200 << 10);
        assert!(!store.delete(1).unwrap(), "a running visit can't be deleted");
        for id in 1..=2 { store.update(id, |v| v.end = Some(id + 10)).unwrap() }
        store.cleanup(1, 0).unwrap();
        assert_eq!(store.list().iter().map(|v| v.id).collect::<Vec<_>>(), [3]);
        // reopening closes the visit that was cut off
        let store = Store::open(&dir).unwrap();
        assert!(store.list()[0].end.is_some());
        assert!(store.delete(3).unwrap() && !store.path(3).exists());
        // an interrupted deletion is completed
        store.add(Visit { id: 4, end: Some(5), people: 1, clip_seconds: None }).unwrap();
        fs::write(store.path(4).join("more-4.jpg"), b"picture").unwrap();
        fs::remove_file(store.path(4).join("visit.json")).unwrap();
        fs::create_dir(dir.join("other")).unwrap();
        let store = Store::open(&dir).unwrap();
        assert!(store.list().is_empty() && !store.path(4).exists() && dir.join("other").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
