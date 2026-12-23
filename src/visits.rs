//! Decides when someone is in the room, and stores the visits.
//! Each visit is a directory: visit.json, snapshot.jpg, clip.mp4.

use crate::{Result, files::{Folder, Stamp, sync_dir, write_atomic}, ids::Ids, mp4::{self, Look}, pipeline::now_ms, shared::{Clip, Shared}, usage::{COPY, Refused, Usage}};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering::Relaxed}};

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

/// Space on the disk that visits leave free.
const KEEP_FREE: u64 = 300 << 20;
/// Written along with video: pictures, visit.json and the file system's own notes.
const ALONG: u64 = 1 << 20;
/// At least the size of the pieces that file systems hand out.
const PIECE: u64 = 4096;
/// Deleted visits have this before their number until all of their files are gone.
const DELETED: &str = "deleted-";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Visit {
    /// Never changes and is never used again; also the directory name.
    pub id: i64,
    /// In ms since 1970, by the clock at that time.
    #[serde(default = "missing")]
    pub start: i64,
    /// Last time someone was seen; `None` while the visit goes on.
    pub end: Option<i64>,
    #[serde(default)]
    pub people: usize,
    pub clip_seconds: Option<f64>,
    /// The clip isn't complete yet, which can be so after the visit's end.
    #[serde(default)]
    pub saving: bool,
    /// Tells visits of an older version apart, which could get the same id.
    #[serde(default)]
    pub key: u32,
}

/// Older versions had no `start`. 0 is a real time.
fn missing() -> i64 { i64::MIN }

impl Visit {
    /// Reads a visit's directory. `None` if there is none any more. Everything
    /// else that is wrong is an error, as it doesn't mean that it was deleted.
    pub fn read(visits: &Path, id: i64) -> Result<Option<(Folder, Self)>> {
        let read = || -> Result<_> {
            let Some(folder) = Folder::open(visits, id)? else { return Ok(None) };
            let mut v: Self = serde_json::from_slice(&folder.read("visit.json")?)?;
            if v.id != id { return Err(format!("it is about visit {}", v.id).into()) }
            // then the id was the start
            if v.start == missing() { v.start = id }
            Ok(Some((folder, v)))
        };
        read().map_err(|e| format!("{}: {e}", visits.join(id.to_string()).join("visit.json").display()).into())
    }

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
    /// Visits whose clips have to be checked or repaired, and what prevented it.
    repairs: Mutex<BTreeMap<i64, String>>,
    /// Held during a repair.
    repairing: Mutex<()>,
    /// Visits that couldn't be saved as they are now.
    unsaved: Mutex<BTreeSet<i64>>,
    /// Visits that couldn't be read, and why. They aren't shown, sent or deleted.
    unread: Mutex<BTreeMap<i64, String>>,
    /// Clips that were looked at closely, as they were then.
    checked: Mutex<HashMap<i64, Stamp>>,
    /// Space that is about to be used, by what is being written.
    claims: Mutex<u64>,
    ids: Ids,
    /// Which clips are safely stored, also for emails.
    pub shared: Arc<Shared>,
    free: Free,
}

impl Store {
    /// Reads all visits. Clips that an interruption left in doubt stay pending
    /// until `recover` has dealt with them.
    pub fn open(dir: &Path) -> Result<Self> { Self::load(dir, Box::new(free_bytes)) }

    fn load(dir: &Path, free: Free) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let (mut visits, mut unread) = (vec![], BTreeMap::new());
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let Some(id) = name.parse::<i64>().ok().filter(|id| id.to_string() == name) else { continue };
            match Visit::read(dir, id) {
                Ok(v) => visits.extend(v.map(|v| v.1)),
                Err(e) => {
                    // only just begun when the power went
                    let empty = Folder::open(dir, id).ok().flatten().and_then(|f| f.names().ok()).is_some_and(|n| n.iter().all(|n| n == "visit.tmp"));
                    if empty && fs::remove_dir_all(dir.join(&name)).is_ok() { continue }
                    eprintln!("can't read a visit, so it isn't shown for now: {e}");
                    unread.insert(id, e.to_string());
                }
            }
        }
        visits.sort_by_key(|v| (v.start, v.id));
        // Before this file existed, only the clips that are left tell what was
        // written; deleted ones can't be counted.
        let clips = || visits.iter().map(|v| dir.join(v.id.to_string()).join("clip.mp4"))
            .filter_map(|c| Some((modified(&c).ok()?, fs::metadata(&c).ok()?.len()))).collect();
        // before any clip is changed, as they tell how far interrupted writes got
        let usage = Usage::open(&dir.join("usage.log"), now_ms(), clips);
        let s = Self {
            dir: dir.into(), visits: Mutex::default(), changes: AtomicU64::new(0), usage, trouble: Mutex::default(), repairs: Mutex::default(), repairing: Mutex::default(),
            unsaved: Mutex::default(), unread: unread.into(), checked: Mutex::default(), claims: Mutex::default(), ids: Ids::new(dir), shared: Arc::default(), free,
        };
        // housekeeping can fail, for example on a full disk; the live view and
        // the older visits are still of use then
        if let Err(e) = s.usage.probe(now_ms()) { eprintln!("can't tidy up {}: {e}", dir.join("usage.log").display()); s.failed() }
        if let Err(e) = s.clear_deleted() { eprintln!("can't remove deleted visits: {e}"); s.failed() }
        for v in visits { s.admit(v) }
        // listed deleted visits, for older versions
        let _ = fs::remove_file(dir.join("deleted"));
        Ok(s)
    }

    /// Takes in a visit from before the last start.
    fn admit(&self, mut v: Visit) {
        let before = v.clone();
        let path = self.path(v.id);
        // Nobody writes to it any more. It may only look right because the
        // system still has it in memory.
        let interrupted = !v.finished();
        if v.end.is_none() { v.end = Some(modified(&path.join("visit.json")).unwrap_or(v.start).max(v.start)) }
        // also checks finished ones, as older versions could leave them incomplete
        match if interrupted { None } else { self.look(v.id, Look::Quick).ok() } {
            Some(None) => v.clip_seconds = None,
            Some(Some((_, f))) if f.complete => v.clip_seconds = Some(f.seconds),
            _ => { (v.clip_seconds, v.saving) = (None, true); self.repairs.lock().unwrap().insert(v.id, String::new()); }
        }
        if v != before && let Err(e) = self.save(&v) {
            eprintln!("can't save visit {}: {e}", v.id);
            self.unsaved.lock().unwrap().insert(v.id);
        }
        self.list_visit(v);
    }

    fn list_visit(&self, v: Visit) {
        self.shared.set_pending(v.id, v.saving);
        let mut all = self.visits.lock().unwrap();
        // the clock may have been set back
        let at = all.partition_point(|o| (o.start, o.id) < (v.start, v.id));
        all.insert(at, v);
        self.changes.fetch_add(1, Relaxed);
    }

    /// Deals with what couldn't be done before: reads and saves visits, repairs
    /// clips and looks closely at the others. Writes at most until `daily`
    /// bytes are reached in 24 hours. Returns the visits whose clips are safely
    /// stored now. Call it now and then.
    pub fn recover(&self, daily: u64) -> Vec<i64> {
        let ids: Vec<i64> = self.unread.lock().unwrap().keys().copied().collect();
        for id in ids {
            match Visit::read(&self.dir, id) {
                Ok(v) => {
                    // from here on it is known, with whatever is still in doubt
                    if let Some((_, v)) = v { eprintln!("visit {id} can be read again"); self.admit(v) }
                    self.unread.lock().unwrap().remove(&id);
                }
                Err(e) => {
                    let e = e.to_string();
                    if self.unread.lock().unwrap().insert(id, e.clone()).as_ref() != Some(&e) { eprintln!("can't read a visit: {e}") }
                }
            }
        }
        let _ = self.clear_deleted();
        let unsaved = std::mem::take(&mut *self.unsaved.lock().unwrap());
        // if this fails, it is noted again
        for id in unsaved { let _ = self.update(id, |_| ()); }
        let ids: Vec<i64> = self.repairs.lock().unwrap().keys().copied().collect();
        let ready = ids.into_iter().filter(|id| self.repair(*id, daily)).collect();
        // The start doesn't wait for this. Until then, `clip` does it when needed.
        for v in self.list().iter().filter(|v| v.clip_seconds.is_some()) { let _ = self.clip(v.id); }
        ready
    }

    fn clear_deleted(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().strip_prefix(DELETED).is_some_and(|n| n.parse::<i64>().is_ok()) && entry.file_type()?.is_dir() { fs::remove_dir_all(entry.path())? }
        }
        Ok(())
    }

    /// For a clip that couldn't be finished; nothing may write to it any more.
    /// Returns whether it is safely stored now. If not, `recover` tries again.
    pub fn repair_now(&self, id: i64, daily: u64) -> bool {
        self.repairs.lock().unwrap().insert(id, String::new());
        self.repair(id, daily)
    }

    fn repair(&self, id: i64, daily: u64) -> bool {
        let _one = self.repairing.lock().unwrap();
        // done meanwhile
        if !self.repairs.lock().unwrap().contains_key(&id) { return false }
        let (e, broken) = match self.secure(id, daily) {
            Ok(seconds) => {
                self.repairs.lock().unwrap().remove(&id);
                // if this can't be saved, `recover` does it without another copy
                if let Err(e) = self.update(id, |v| (v.clip_seconds, v.saving) = (seconds, false)) { eprintln!("can't save visit {id}: {e}") }
                return seconds.is_some();
            }
            Err(Refused::Limit) => ("the daily limit leaves no room for a copy".into(), false),
            Err(Refused::Failed(e)) => (e.to_string(), true),
        };
        // the same problem isn't reported every minute
        if self.repairs.lock().unwrap().insert(id, e.clone()).as_ref() != Some(&e) {
            eprintln!("can't repair the clip of visit {id}: {e}");
            if broken { self.failed() }
        }
        false
    }

    /// Makes sure that a clip is on the disk, by writing it again unless that was
    /// already done. Returns its length in seconds, or `None` if it can't be
    /// played. If this fails, the clip is as it was.
    fn secure(&self, id: i64, daily: u64) -> std::result::Result<Option<f64>, Refused> {
        let clip = self.path(id).join("clip.mp4");
        let tmp = clip.with_extension("tmp");
        // an earlier copy tells how much was written, so that has to be noted first
        let clear = || -> Result<()> {
            if fs::symlink_metadata(&tmp).is_err_and(|e| e.kind() == ErrorKind::NotFound) { return Ok(()) }
            self.usage.check(now_ms())?;
            Ok(fs::remove_file(&tmp)?)
        };
        clear()?;
        let Some((file, found)) = self.look(id, Look::Full)? else { return Ok(None) };
        if !(found.complete && found.copied) {
            // nothing is deleted for this
            let mut claim = self.claim(found.size)?.ok_or("there isn't enough free space for a copy")?;
            let ticket = self.usage.reserve(now_ms(), found.size, daily, id, COPY)?;
            if let Err((written, e)) = mp4::copy(&clip, &file, &found, |n| claim.used(n)) {
                // otherwise it stays, and the next try begins with that
                if self.usage.settle_part(ticket, written, now_ms()).is_ok() { let _ = fs::remove_file(&tmp); }
                return Err(e.into());
            }
            self.usage.settle(ticket);
            self.usage.flush();
        }
        // the copy's name, also if this failed the last time
        sync_dir(&self.path(id))?;
        Ok(Some(found.seconds))
    }

    /// What is in a visit's clip; `None` if there is nothing to play.
    fn look(&self, id: i64, how: Look) -> Result<Option<(File, mp4::Found)>> {
        let Some(folder) = Folder::open(&self.dir, id)? else { return Ok(None) };
        let file = match folder.file("clip.mp4") {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            f => f?,
        };
        let stamp = Stamp::of(&file)?;
        if file.metadata()?.len() == 0 { folder.remove("clip.mp4", Some(stamp.id))?; return Ok(None) }
        match mp4::inspect(file.try_clone()?, how)? {
            Some(f) => {
                if f.complete && how == Look::Full { self.checked.lock().unwrap().insert(id, stamp); }
                Ok(Some((file, f)))
            }
            // kept for a rescue by hand
            None => { eprintln!("can't make sense of {}, so it is left as it is and isn't shown", self.path(id).join("clip.mp4").display()); Ok(None) }
        }
    }

    /// The visit's clip, if it is complete, safely stored and what it should be.
    pub fn clip(&self, id: i64) -> Result<Option<File>> {
        let known = || self.shared.clip(id) == Clip::Stored && self.visits.lock().unwrap().iter().any(|v| v.id == id && v.clip_seconds.is_some());
        if !known() { return Ok(None) }
        let Some(folder) = Folder::open(&self.dir, id)? else { return Ok(None) };
        let file = folder.file("clip.mp4")?;
        if self.checked.lock().unwrap().get(&id) == Some(&Stamp::of(&file)?) { return Ok(Some(file)) }
        match self.look(id, Look::Full)? {
            Some((file, f)) if f.complete => Ok(Some(file)),
            found => {
                // unless it was deleted meanwhile
                if known() {
                    // only its end is missing, which `recover` can deal with
                    let cut = found.is_some();
                    if cut { self.repairs.lock().unwrap().insert(id, String::new()); }
                    self.update(id, |v| (v.clip_seconds, v.saving) = (None, cut))?;
                }
                Ok(None)
            }
        }
    }

    /// A picture of a visit.
    pub fn picture(&self, id: i64, name: &str) -> Result<Option<File>> {
        // also one that couldn't be read so far
        let Some((folder, _)) = Visit::read(&self.dir, id)? else { return Ok(None) };
        match folder.file(name) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            f => Ok(Some(f?)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_free(dir: &Path, free: Free) -> Result<Self> { Self::load(dir, free) }

    /// With what is done in the background after a start.
    #[cfg(test)]
    pub(crate) fn recovered(dir: &Path, daily: u64) -> Result<Self> { let s = Self::open(dir)?; s.recover(daily); Ok(s) }

    /// With the given id, as from an older version.
    #[cfg(test)]
    pub(crate) fn add(&self, mut visit: Visit) -> Result<i64> {
        if visit.start == 0 { visit.start = visit.id }
        Ok(self.insert(visit)?.expect("a new id"))
    }

    pub fn path(&self, id: i64) -> PathBuf { self.dir.join(id.to_string()) }

    /// Changes whenever `list` does.
    pub fn changes(&self) -> u64 { self.changes.load(Relaxed) }

    /// Newest first.
    pub fn list(&self) -> Vec<Visit> {
        self.visits.lock().unwrap().iter().rev().cloned().collect()
    }

    /// Starts a visit and returns its id. Fails if it isn't certain that the id is new.
    pub fn begin(&self, start: i64, people: usize) -> Result<i64> {
        loop {
            let id = self.note(self.ids.next())?;
            if let Some(id) = self.insert(Visit { id, start, people, saving: true, ..Visit::default() })? { return Ok(id) }
        }
    }

    /// `None` if there already is something with this id.
    fn insert(&self, visit: Visit) -> Result<Option<i64>> {
        let id = visit.id;
        match fs::create_dir(self.path(id)) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(None),
            r => self.note(r.map_err(Into::into))?,
        }
        self.save(&visit).and_then(|_| self.note(sync_dir(&self.dir).map_err(Into::into))).inspect_err(|_| { let _ = fs::remove_dir_all(self.path(id)); })?;
        self.list_visit(visit);
        Ok(Some(id))
    }

    /// Whether the visit's clip is complete and safely stored.
    #[cfg(test)]
    pub fn has_clip(&self, id: i64) -> bool { self.clip(id).is_ok_and(|c| c.is_some()) }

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
            self.shared.set_pending(id, v.saving);
            self.save(v).inspect_err(|_| { self.unsaved.lock().unwrap().insert(id); })?;
        }
        Ok(())
    }

    /// Deletes a finished visit. False if there is none with this id. Waits
    /// while an email is being sent for it.
    pub fn delete(&self, id: i64) -> Result<bool> {
        loop {
            match self.try_delete(id)? {
                Some(found) => return Ok(found),
                None => self.shared.settle(Some(id)),
            }
        }
    }

    /// `None` if an email is being sent for it right now.
    fn try_delete(&self, id: i64) -> Result<Option<bool>> {
        let mut all = self.visits.lock().unwrap();
        let Some(i) = all.iter().position(|v| v.id == id && v.finished()) else { return Ok(Some(false)) };
        let gone = self.dir.join(format!("{DELETED}{id}"));
        // At once, for emails and also after a restart. A visit that only lost
        // some files is something else.
        match self.shared.remove(id, || fs::rename(self.path(id), &gone)) {
            Some(r) => r?,
            None => return Ok(None),
        }
        all.remove(i);
        drop(all);
        self.shared.forget(id);
        self.checked.lock().unwrap().remove(&id);
        self.changes.fetch_add(1, Relaxed);
        if let Err(e) = sync_dir(&self.dir) { eprintln!("the deletion of visit {id} may not survive a power cut: {e}") }
        // `recover` tries this again
        fs::remove_dir_all(&gone)?;
        Ok(Some(true))
    }

    /// Free space on the disk, or `None` if that can't be found out.
    pub fn free_mb(&self) -> Option<u64> { (self.free)(&self.dir).ok().map(|b| b >> 20) }

    /// Deletes the oldest finished visits until they fit in `limit_mb` and
    /// enough space stays free on the disk.
    pub fn cleanup(&self, limit_mb: u32) { self.make_room(Some(limit_mb), 0); }

    /// Sets space aside for so much video, after deleting old visits if needed.
    pub fn room_for(&self, bytes: u64) -> Option<Claim<'_>> { self.make_room(None, bytes) }

    /// All that writing so much video takes: whole pieces, what is written
    /// along with it, and the log, which grows and may be written anew.
    fn footprint(&self, bytes: u64) -> u64 {
        if bytes == 0 { 0 } else { bytes.next_multiple_of(PIECE) + ALONG + 2 * self.usage.size().next_multiple_of(PIECE) }
    }

    /// Sets space aside without deleting anything. `None` if there isn't enough.
    fn claim(&self, bytes: u64) -> io::Result<Option<Claim<'_>>> {
        let need = self.footprint(bytes);
        let mut claims = self.claims.lock().unwrap();
        if (self.free)(&self.dir)? < KEEP_FREE + *claims + need { return Ok(None) }
        *claims += need;
        Ok(Some(Claim { store: self, left: need }))
    }

    /// Whether `room_for` would work, without deleting anything.
    pub fn could_hold(&self, bytes: u64) -> bool {
        let Ok(free) = (self.free)(&self.dir) else { return false };
        let missing = (KEEP_FREE + *self.claims.lock().unwrap() + self.footprint(bytes)).saturating_sub(free);
        missing == 0 || self.visits.lock().unwrap().iter().filter(|v| v.finished()).map(|v| dir_size(&self.path(v.id))).sum::<u64>() >= missing
    }

    /// Stops deleting at the first problem: a wrong idea of the free space
    /// must not cost any visits.
    fn make_room(&self, limit_mb: Option<u32>, bytes: u64) -> Option<Claim<'_>> {
        // an email is being sent for these, which can take long
        let mut busy = BTreeSet::new();
        loop {
            let claim = match self.claim(bytes) {
                Ok(c) => c,
                Err(e) => { eprintln!("can't find out the free space: {e}"); return None }
            };
            let fits = limit_mb.is_none_or(|mb| {
                self.visits.lock().unwrap().iter().map(|v| dir_size(&self.path(v.id))).sum::<u64>() <= u64::from(mb) << 20
            });
            if claim.is_some() && fits { return claim }
            let oldest = self.visits.lock().unwrap().iter().find(|v| v.finished() && !busy.contains(&v.id)).map(|v| v.id);
            let Some(oldest) = oldest else { return claim };
            match self.try_delete(oldest) {
                Err(e) => { eprintln!("can't delete visit {oldest}: {e}"); return None }
                Ok(None) => { busy.insert(oldest); }
                Ok(_) => eprintln!("deleted visit {oldest} to free space"),
            }
        }
    }

    fn save(&self, v: &Visit) -> Result<()> {
        self.note(write_atomic(&self.path(v.id).join("visit.json"), &serde_json::to_vec(v)?))
    }
}

/// Space that is set aside until this is dropped.
#[must_use]
pub struct Claim<'a> { store: &'a Store, left: u64 }

impl Claim<'_> {
    /// So much of it was written, and is missing from the free space from now on.
    fn used(&mut self, bytes: u64) {
        let bytes = bytes.min(self.left);
        self.left -= bytes;
        *self.store.claims.lock().unwrap() -= bytes;
    }
}

impl Drop for Claim<'_> { fn drop(&mut self) { self.used(self.left) } }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::NEW_IDS;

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
            store.add(Visit { id, end: None, people: 1, clip_seconds: None, saving: false, key: 0, start: 0 }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), vec![0; 600 << 10]).unwrap();
        }
        assert!(!store.delete(1).unwrap(), "a running visit can't be deleted");
        for id in 1..=2 { store.update(id, |v| v.end = Some(id + 10)).unwrap() }
        store.cleanup(1);
        assert_eq!(store.list().iter().map(|v| v.id).collect::<Vec<_>>(), [3]);
        // reopening closes the visit that was cut off
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        assert!(store.list()[0].end.is_some());
        assert!(store.delete(3).unwrap() && !store.path(3).exists());
        // an interrupted deletion is completed, and so is an interrupted start
        fs::create_dir(dir.join("deleted-4")).unwrap();
        fs::write(dir.join("deleted-4/more-4.jpg"), b"picture").unwrap();
        fs::create_dir(store.path(6)).unwrap();
        fs::write(store.path(6).join("visit.tmp"), b"{").unwrap();
        // nobody knows what happened to this one
        store.add(Visit { id: 5, end: Some(5), ..Default::default() }).unwrap();
        fs::write(store.path(5).join("more-5.jpg"), b"picture").unwrap();
        fs::remove_file(store.path(5).join("visit.json")).unwrap();
        for other in ["other", "deleted-x"] { fs::create_dir(dir.join(other)).unwrap() }
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        assert!(store.list().is_empty() && !dir.join("deleted-4").exists() && !store.path(6).exists());
        assert!(store.path(5).join("more-5.jpg").exists() && dir.join("other").exists() && dir.join("deleted-x").exists());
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
        assert!(!store.room_for(1).is_some() && store.free_mb().is_none());
        assert_eq!(ids(&store), [1, 2, 3, 4]);
        // really full, but the second reading fails
        free.store(0, Relaxed);
        good.store(1, Relaxed);
        store.cleanup(1000);
        assert_eq!(ids(&store), [1, 3, 4], "the oldest one that is finished");
        free.store(0, Relaxed);
        good.store(100, Relaxed);
        assert!(store.free_mb() == Some(0) && !store.room_for(1).is_some());
        assert_eq!(ids(&store), [1]);
        assert!(!store.delete(1).unwrap(), "its clip is still being saved");
        free.store(KEEP_FREE + store.footprint(4096), Relaxed);
        assert!(store.room_for(4096).is_some() && store.room_for(1).is_some() && store.room_for(4097).is_none());
    }

    #[test]
    fn completes_interrupted_clips() {
        let dir = fresh("recover-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let clip = |id: i64, chunks: usize| {
            let mut w = mp4::Mp4Writer::new(&store.path(id).join("clip.mp4"), 1280, 720);
            for _ in 0..chunks { w.write_chunk(&[mp4::fake(6, 1, true, 90_000)], &sets).unwrap() }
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
            let all = Store::recovered(&dir, u64::MAX).unwrap();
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
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), clip_seconds: Some(1.0), ..Default::default() }).unwrap();
        fs::write(store.path(1).join("clip.mp4"), vec![0; 5000]).unwrap();
        // an update from a version that didn't keep count
        fs::remove_file(dir.join("usage.log")).unwrap();
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        store.usage.add(now_ms(), 70).unwrap();
        let before = store.changes();
        assert!(store.delete(1).unwrap() && store.changes() != before);
        assert_eq!(Store::recovered(&dir, u64::MAX).unwrap().usage.recent(now_ms()), 5070);
    }

    #[test]
    fn a_repeated_time_makes_a_new_visit() {
        let store = Store::recovered(&fresh("repeat-test"), u64::MAX).unwrap();
        // from an older version, where the start was the id
        store.add(Visit { id: 5, end: Some(6), people: 9, ..Default::default() }).unwrap();
        let new: Vec<i64> = (1..=3).map(|people| store.begin(5, people).unwrap()).collect();
        assert!(new.iter().all(|id| (NEW_IDS..1 << 52).contains(id)) && new[0] != new[1] && new[1] != new[2]);
        // set back even further: the order is that of the clock, newest first
        let early = store.begin(4, 4).unwrap();
        let store = Store::recovered(&store.dir, u64::MAX).unwrap();
        let starts = || store.list().iter().map(|v| v.start).collect::<Vec<_>>();
        assert_eq!(starts(), [5, 5, 5, 5, 4]);
        let order: Vec<i64> = store.list().iter().map(|v| v.id).collect();
        assert_eq!(Store::recovered(&store.dir, u64::MAX).unwrap().list().iter().map(|v| v.id).collect::<Vec<_>>(), order);
        assert!(order[4] == early && store.list()[3].people == 9);
        assert!(store.delete(5).unwrap() && !store.path(5).exists() && new.iter().all(|id| store.path(*id).exists()));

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
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        for id in 1..=5 {
            store.add(Visit { id, end: Some(id), clip_seconds: Some(2.0), ..Default::default() }).unwrap();
            let mut w = mp4::Mp4Writer::new(&store.path(id).join("clip.mp4"), 1280, 720);
            for _ in 0..2 { w.write_chunk(&[mp4::fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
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
            let s = Store::recovered(&dir, u64::MAX).unwrap();
            assert_eq!(read(&s), [(Some(2.0), false), (Some(2.0), false), (Some(1.0), false), (None, false), (None, true)]);
            assert!(s.troubled() && !s.has_clip(5) && !s.delete(5).unwrap(), "can't be read, so nobody knows");
            assert!(fs::read(clip(1)).unwrap() == good && plain(&clip(2)) == good);
        }
        mode(0o600);
        let s = Store::recovered(&dir, u64::MAX).unwrap();
        assert!(read(&s)[4] == (Some(2.0), false) && !s.troubled() && s.has_clip(5));
    }

    #[test]
    fn looks_for_space_without_deleting() {
        let free = Arc::new(AtomicU64::new(0));
        let f = free.clone();
        let store = Store::with_free(&fresh("look-test"), Box::new(move |_| Ok(f.load(Relaxed)))).unwrap();
        for id in 1..=2 {
            store.add(Visit { id, end: Some(id), saving: id == 2, ..Default::default() }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), vec![0; 5000]).unwrap();
        }
        // one of them could go
        let need = KEEP_FREE + store.footprint(8192) - dir_size(&store.path(1));
        free.store(need, Relaxed);
        assert!(store.could_hold(1) && store.could_hold(8192) && !store.could_hold(8193));
        free.store(need - 1, Relaxed);
        assert!(!store.could_hold(8192));
        assert_eq!(ids(&store), [1, 2]);
    }

    #[test]
    fn a_deleted_visit_is_never_replaced() {
        let dir = fresh("tombstone-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        // whatever happened to a list of deleted visits
        let mut used: Vec<i64> = (0..1001).map(|i| { let id = store.add(Visit { id: 1000 + i, end: Some(1), ..Default::default() }).unwrap(); store.delete(id).unwrap(); id }).collect();
        for lost in [false, true] {
            if lost { fs::create_dir(dir.join("deleted")).unwrap() } else { fs::write(dir.join("deleted"), "1000\n").unwrap() }
            let store = Store::recovered(&dir, u64::MAX).unwrap();
            for start in [1000, 1000, 2000] {
                let id = store.begin(start, 1).unwrap();
                assert!(!used.contains(&id));
                used.push(id);
                store.update(id, |v| (v.end, v.saving) = (Some(start), false)).unwrap();
            }
            // by the cleanup
            store.cleanup(0);
            assert!(store.list().is_empty() && used.iter().all(|id| !store.path(*id).exists()));
        }
    }

    #[test]
    fn a_visit_without_a_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh("refuse-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(store.begin(5, 1).is_err() && store.list().is_empty() && store.troubled());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let id = store.begin(5, 1).unwrap();
        // the same id again changes nothing
        assert!(store.insert(Visit { id, people: 7, ..Default::default() }).unwrap().is_none() && store.list()[0].people == 1);
    }

    /// Without the mark of a copy.
    fn plain(clip: &Path) -> Vec<u8> { let mut b = fs::read(clip).unwrap(); b[15] = 0; b }

    #[test]
    fn an_interrupted_clip_is_secured_once() {
        use std::os::unix::fs::MetadataExt;
        let dir = fresh("secure-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        // ended or not, complete or not: none of them may be on the disk
        for (id, end, whole) in [(1, None, true), (2, None, false), (3, Some(3), true), (4, Some(4), false)] {
            store.add(Visit { id, end, saving: true, ..Default::default() }).unwrap();
            let clip = store.path(id).join("clip.mp4");
            write_clip(&clip, 2);
            if !whole { let b = fs::read(&clip).unwrap(); fs::write(&clip, &b[..b.len() - 1]).unwrap() }
        }
        let inode = |id: i64| fs::metadata(dir.join(id.to_string()).join("clip.mp4")).unwrap().ino();
        let first: Vec<u64> = (1..=4).map(inode).collect();
        let store = Store::open(&dir).unwrap();
        // the website works, but none of these is shown, deleted or changed yet
        assert!(store.list().iter().all(|v| v.saving && v.end.is_some() && !store.has_clip(v.id) && !store.delete(v.id).unwrap()));
        store.cleanup(0);
        assert_eq!((1..=4).map(inode).collect::<Vec<_>>(), first);
        // no visit can be saved after its clip was replaced
        for id in 1..=4 { fs::create_dir(dir.join(id.to_string()).join("visit.tmp")).unwrap() }
        let mut ready = store.recover(u64::MAX);
        ready.sort_unstable();
        assert_eq!(ready, [1, 2, 3, 4]);
        let (second, used) = ((1..=4).map(inode).collect::<Vec<_>>(), store.usage.recent(now_ms()));
        assert!(second.iter().zip(&first).all(|(a, b)| a != b));
        // not even after restarts, with no room for another copy
        for _ in 0..3 {
            let s = Store::recovered(&dir, 0).unwrap();
            assert!((1..=4).all(|id| s.has_clip(id)) && s.usage.recent(now_ms()) == used);
        }
        for id in 1..=4 { fs::remove_dir(dir.join(id.to_string()).join("visit.tmp")).unwrap() }
        // as soon as it works, without a restart
        assert!(store.recover(0).is_empty());
        let noted: Vec<Visit> = (1..=4).map(|id| serde_json::from_slice(&fs::read(dir.join(id.to_string()).join("visit.json")).unwrap()).unwrap()).collect();
        assert_eq!(noted.iter().map(|v| (v.clip_seconds, v.saving)).collect::<Vec<_>>(), [(Some(2.0), false), (Some(1.0), false), (Some(2.0), false), (Some(1.0), false)]);
        let s = Store::open(&dir).unwrap();
        assert!((1..=4).all(|id| s.has_clip(id)) && (1..=4).map(inode).collect::<Vec<_>>() == second);
    }

    #[test]
    fn a_destroyed_clip_is_kept_but_not_shown() {
        let dir = fresh("damaged-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        let garbage: [&[u8]; 4] = [b"x", b"not a video at all", &[0; 5000], b""];
        for (i, bytes) in garbage.iter().enumerate() {
            let id = store.add(Visit { id: i as i64 + 1, end: Some(9), clip_seconds: Some(6.03), ..Default::default() }).unwrap();
            fs::write(store.path(id).join("clip.mp4"), bytes).unwrap();
        }
        for _ in 0..3 {
            let s = Store::recovered(&dir, u64::MAX).unwrap();
            assert!(s.list().iter().all(|v| v.clip_seconds.is_none() && v.finished() && !s.has_clip(v.id)));
            for (i, bytes) in garbage.iter().enumerate() { assert_eq!(fs::read(s.path(i as i64 + 1).join("clip.mp4")).ok().as_deref(), (!bytes.is_empty()).then_some(*bytes)) }
        }
    }

    fn write_clip(path: &Path, chunks: usize) {
        let mut w = mp4::Mp4Writer::new(path, 1280, 720);
        for _ in 0..chunks { w.write_chunk(&[mp4::fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        w.finish().unwrap();
    }

    #[test]
    fn a_read_failure_does_not_cost_a_damaged_clip() {
        use std::os::unix::fs::PermissionsExt;
        for saving in [false, true] {
            let dir = fresh("unreadable-test");
            let store = Store::recovered(&dir, u64::MAX).unwrap();
            store.add(Visit { id: 1, end: Some(2), clip_seconds: Some(6.0), saving, ..Default::default() }).unwrap();
            let clip = store.path(1).join("clip.mp4");
            fs::write(&clip, b"x").unwrap();
            // first the file, then its directory can't be read
            for path in [clip.clone(), clip.parent().unwrap().into()] {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                let s = Store::recovered(&dir, u64::MAX).unwrap();
                assert!(s.list().iter().all(|v| v.clip_seconds.is_none() && v.saving));
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            for _ in 0..2 {
                let s = Store::recovered(&dir, u64::MAX).unwrap();
                assert!(s.list()[0].finished() && !s.has_clip(1) && fs::read(&clip).unwrap() == b"x");
            }
        }
    }

    #[test]
    fn a_repair_needs_room_and_is_counted_once() {
        let dir = fresh("rewrite-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), saving: true, ..Default::default() }).unwrap();
        let clip = store.path(1).join("clip.mp4");
        write_clip(&clip, 3);
        let whole = fs::read(&clip).unwrap();
        let size = whole.len() as u64;
        store.usage.add(now_ms(), size).unwrap();
        let state = |s: &Store| (s.list()[0].clip_seconds, s.list()[0].saving, s.usage.recent(now_ms()));
        let waits = (None, true, size);
        let free = |bytes: Option<u64>| -> Free { Box::new(move |_| bytes.ok_or_else(|| io::Error::other("no reading"))) };
        let opened = |daily, bytes| { let s = Store::with_free(&dir, free(bytes)).unwrap(); s.recover(daily); s };
        assert_eq!(state(&Store::recovered(&dir, 2 * size - 1).unwrap()), waits, "the daily limit");
        assert_eq!(state(&opened(u64::MAX, Some(KEEP_FREE + size))), waits, "that isn't all that it takes");
        let need = store.footprint(size);
        assert_eq!(state(&opened(u64::MAX, Some(KEEP_FREE + need - 1))), waits);
        assert_eq!(state(&opened(u64::MAX, None)), waits);
        // the copy fails
        fs::create_dir(clip.with_extension("tmp")).unwrap();
        assert_eq!(state(&Store::recovered(&dir, u64::MAX).unwrap()), waits);
        fs::remove_dir(clip.with_extension("tmp")).unwrap();
        assert!(fs::read(&clip).unwrap() == whole);
        // just enough
        for _ in 0..2 { assert_eq!(state(&opened(2 * size, Some(KEEP_FREE + need))), (Some(3.0), false, 2 * size)) }
        assert!(plain(&clip) == whole);
    }

    fn mode(path: &Path, mode: u32) { use std::os::unix::fs::PermissionsExt; fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap() }

    #[test]
    fn a_visit_that_cannot_be_read_is_tried_again() {
        let dir = fresh("unread-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        for id in 1..=4 {
            // the first two were still going on
            store.add(Visit { id, end: (id > 2).then_some(id), saving: id <= 2, clip_seconds: (id > 2).then_some(2.0), ..Default::default() }).unwrap();
            write_clip(&store.path(id).join("clip.mp4"), 2);
        }
        for id in 1..=3 { mode(&store.path(id), 0) }
        let good = fs::read(store.path(4).join("visit.json")).unwrap();
        fs::write(store.path(4).join("visit.json"), b"damaged").unwrap();
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        let known = |id| store.shared.clip(id);
        store.recover(u64::MAX);
        store.cleanup(0);
        assert!(store.list().is_empty() && (1..=4).all(|id| known(id) == Clip::Unknown && !store.has_clip(id) && !store.delete(id).unwrap()));
        for id in 1..=3 { mode(&store.path(id), 0o700) }
        // that alone changes nothing: nobody has looked at them
        assert!((1..=4).all(|id| known(id) == Clip::Unknown && !store.has_clip(id)));
        let mut ready = store.recover(0);
        assert!(ready.is_empty() && (1..=2).all(|id| known(id) == Clip::Pending && !store.has_clip(id)), "no room for copies today");
        assert!(store.has_clip(3) && known(4) == Clip::Unknown);
        ready = store.recover(u64::MAX);
        assert_eq!(ready, [1, 2]);
        fs::write(store.path(4).join("visit.json"), good).unwrap();
        store.recover(0);
        assert!((1..=4).all(|id| store.has_clip(id)) && ids(&store) == [1, 2, 3, 4] && store.list().iter().all(|v| v.end.is_some()));
        // gone for good meanwhile
        mode(&store.path(1), 0);
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        mode(&store.path(1), 0o700);
        fs::remove_dir_all(store.path(1)).unwrap();
        store.recover(0);
        assert!(ids(&store) == [2, 3, 4] && store.unread.lock().unwrap().is_empty());
    }

    #[test]
    fn shows_only_the_clip_that_was_checked() {
        use std::os::unix::fs::symlink;
        let dir = fresh("checked-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        for id in 1..=5 {
            store.add(Visit { id, end: Some(id), clip_seconds: Some(2.0), ..Default::default() }).unwrap();
            write_clip(&store.path(id).join("clip.mp4"), 2);
            fs::write(store.path(id).join("snapshot.jpg"), id.to_string()).unwrap();
        }
        let clip = |id: i64| dir.join(id.to_string()).join("clip.mp4");
        assert!((1..=5).all(|id| store.has_clip(id)));
        // damage that the headers don't show, after it was checked
        let mut b = fs::read(clip(1)).unwrap();
        let at = b.windows(4).position(|w| w == b"mdat").unwrap() + 8;
        b[at] = 0x41;
        fs::write(clip(1), &b).unwrap();
        assert!(!store.has_clip(1) && store.list().iter().find(|v| v.id == 1).unwrap().clip_seconds.is_none() && fs::read(clip(1)).unwrap() == b);
        // only the end is missing: repaired later
        let whole = fs::read(clip(2)).unwrap();
        fs::write(clip(2), &whole[..whole.len() - 1]).unwrap();
        assert!(!store.has_clip(2) && !store.delete(2).unwrap());
        assert_eq!(store.recover(u64::MAX), [2]);
        assert!(store.has_clip(2) && store.list().iter().find(|v| v.id == 2).unwrap().clip_seconds == Some(1.0));
        // links to what belongs to another visit
        fs::remove_file(clip(3)).unwrap();
        symlink("../5/clip.mp4", clip(3)).unwrap();
        assert!(store.clip(3).is_err());
        fs::remove_file(dir.join("3/snapshot.jpg")).unwrap();
        fs::hard_link(dir.join("5/snapshot.jpg"), dir.join("3/snapshot.jpg")).unwrap();
        assert!(store.picture(3, "snapshot.jpg").is_err());
        fs::rename(dir.join("4"), dir.join("moved")).unwrap();
        symlink("5", dir.join("4")).unwrap();
        assert!(store.clip(4).is_err() && store.picture(4, "snapshot.jpg").is_err());
        fs::remove_file(dir.join("3/snapshot.jpg")).unwrap();
        assert!(store.picture(3, "snapshot.jpg").unwrap().is_none() && store.picture(2, "snapshot.jpg").unwrap().is_some() && store.picture(9, "snapshot.jpg").unwrap().is_none());
        // a start finds the same, and the damaged one again
        fs::remove_file(dir.join("4")).unwrap();
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        assert_eq!([1, 2, 3].map(|id| store.has_clip(id)), [false, true, false]);
        assert!(fs::symlink_metadata(clip(3)).unwrap().is_symlink() && fs::read(clip(1)).unwrap() == b);
    }

    #[test]
    fn a_failed_copy_counts_every_byte_once() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = fresh("copy-count-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), saving: true, ..Default::default() }).unwrap();
        let clip = store.path(1).join("clip.mp4");
        let mut w = mp4::Mp4Writer::new(&clip, 1280, 720);
        w.write_chunk(&[mp4::fake(1_223_000, 7, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
        let whole = fs::read(&clip).unwrap();
        let (size, tmp) = (whole.len() as u64, clip.with_extension("tmp"));
        let mut count = 0;
        let store = Store::open(&dir).unwrap();
        // the last byte was written, but syncing or renaming fails
        crate::files::broken::set(&tmp, true);
        for _ in 0..2 {
            store.recover(u64::MAX);
            count += size;
            assert!(!store.has_clip(1) && !tmp.exists() && fs::read(&clip).unwrap() == whole);
            // as after a power cut right then
            for _ in 0..2 { assert_eq!(Usage::open(&dir.join("usage.log"), now_ms(), Vec::new).recent(now_ms()), count) }
        }
        // that can't be noted, so the copy has to stay
        store.usage.fail_sync_after.store(1, Relaxed);
        fs::create_dir(dir.join("usage.tmp")).unwrap();
        store.recover(u64::MAX);
        count += size;
        assert!(fs::metadata(&tmp).unwrap().len() == size && store.usage.recent(now_ms()) == count);
        // and isn't overwritten by the next try
        store.recover(u64::MAX);
        assert!(fs::metadata(&tmp).unwrap().len() == size && store.usage.recent(now_ms()) == count);
        let log = fs::read(dir.join("usage.log")).unwrap();
        fs::remove_dir(dir.join("usage.tmp")).unwrap();
        assert_eq!(Usage::open(&dir.join("usage.log"), now_ms(), Vec::new).recent(now_ms()), count, "a restart finds it");
        fs::write(dir.join("usage.log"), log).unwrap();
        store.usage.fail_sync_after.store(u64::MAX, Relaxed);
        crate::files::broken::set(&tmp, false);
        assert_eq!(store.recover(u64::MAX), [1]);
        assert!(store.has_clip(1) && !tmp.exists() && plain(&clip) == whole && store.usage.recent(now_ms()) == count + size);
        assert_eq!(Usage::open(&dir.join("usage.log"), now_ms(), Vec::new).recent(now_ms()), count + size);
    }

    #[test]
    fn space_is_only_given_out_once() {
        let free = Arc::new(AtomicU64::new(0));
        let f = free.clone();
        let store = Store::with_free(&fresh("claims-test"), Box::new(move |_| Ok(f.load(Relaxed)))).unwrap();
        store.add(Visit { id: 1, end: Some(1), ..Default::default() }).unwrap();
        let output = 1_223_866;
        let need = store.footprint(output);
        assert!(need > output + ALONG && (need - ALONG).is_multiple_of(PIECE));
        for (bytes, enough) in [(KEEP_FREE + output, false), (KEEP_FREE + need - 1, false), (KEEP_FREE + need, true)] {
            free.store(bytes, Relaxed);
            assert_eq!(store.claim(output).unwrap().is_some(), enough);
        }
        // a repair and a recording at once
        free.store(KEEP_FREE + need + store.footprint(1000), Relaxed);
        let mut repair = store.claim(output).unwrap().unwrap();
        assert!(store.could_hold(1000) && !store.could_hold(8192) && store.claim(8192).unwrap().is_none());
        let recording = store.room_for(1000).unwrap();
        assert!(store.claim(1).unwrap().is_none());
        // what was written is missing from the free space instead
        repair.used(output);
        free.fetch_sub(output, Relaxed);
        assert!(store.claim(1).unwrap().is_none());
        drop(recording);
        assert!(store.claim(1000).unwrap().is_some() && ids(&store) == [1]);
        drop(repair);
        assert_eq!(*store.claims.lock().unwrap(), 0);
    }

    #[test]
    fn makes_room_without_waiting_for_an_email() {
        let free = Arc::new(AtomicU64::new(1 << 40));
        let f = free.clone();
        let store = Store::with_free(&fresh("busy-test"), Box::new(move |_| Ok(f.load(Relaxed)))).unwrap();
        for id in 1..=3 { store.add(Visit { id, end: Some(id), ..Default::default() }).unwrap(); }
        assert!(store.shared.allow(1, |_| true));
        free.store(0, Relaxed);
        assert!(store.room_for(1).is_none());
        assert_eq!(ids(&store), [1], "the one with the email stays for now");
        std::thread::scope(|s| {
            let by_hand = s.spawn(|| store.delete(1).unwrap());
            std::thread::sleep(Duration::from_millis(50));
            assert!(!by_hand.is_finished() && store.list().len() == 1, "nobody else has to wait");
            store.shared.ended();
            assert!(by_hand.join().unwrap());
        });
        assert!(store.list().is_empty() && !store.path(1).exists());
    }

    #[test]
    fn a_start_of_zero_is_a_time() {
        let dir = fresh("zero-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        for (id, start) in [(1000, ""), (2000, r#""start":0,"#), (3000, r#""start":-5,"#), (4000, r#""start":2000,"#), (5000, r#""start":2000,"#)] {
            fs::create_dir(store.path(id)).unwrap();
            fs::write(store.path(id).join("visit.json"), format!(r#"{{"id":{id},{start}"end":9000,"people":1,"clip_seconds":null}}"#)).unwrap();
        }
        let new = store.begin(0, 1).unwrap();
        for _ in 0..2 {
            let s = Store::recovered(&dir, u64::MAX).unwrap();
            assert_eq!(s.list().iter().rev().map(|v| (v.start, v.id)).collect::<Vec<_>>(), [(-5, 3000), (0, 2000), (0, new), (1000, 1000), (2000, 4000), (2000, 5000)]);
            // exact on its way to the website
            let json = serde_json::to_string(&s.list()).unwrap();
            assert!(json.contains(&format!(r#""id":{new},"start":0,"#)) && new < 1 << 53);
        }
    }

    #[test]
    fn old_links_never_lead_to_a_new_visit() {
        let dir = fresh("links-test");
        let mut used = vec![];
        for round in 0..4 {
            let store = Store::recovered(&dir, u64::MAX).unwrap();
            for _ in 0..3 {
                // the clock was set back
                let id = store.begin(1000 - round, 1).unwrap();
                assert!(!used.contains(&id));
                store.update(id, |v| (v.end, v.saving) = (Some(1000), false)).unwrap();
                used.push(id);
            }
            if round % 2 == 0 { store.cleanup(0) } else { for id in &used[used.len() - 3..] { store.delete(*id).unwrap(); } }
            assert!(used.iter().all(|id| store.picture(*id, "snapshot.jpg").unwrap().is_none() && !store.delete(*id).unwrap()));
        }
        // without knowing, no visit starts, but the store works
        for f in ["next-id", "next-id-2"] { fs::write(dir.join(f), b"?").unwrap() }
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        assert!(store.begin(1, 1).is_err() && store.troubled() && store.list().is_empty());
    }

    #[test]
    fn a_large_repair_needs_all_of_its_room() {
        let dir = fresh("large-repair-test");
        let store = Store::recovered(&dir, u64::MAX).unwrap();
        store.add(Visit { id: 1, end: Some(2), saving: true, ..Default::default() }).unwrap();
        let clip = store.path(1).join("clip.mp4");
        let mut w = mp4::Mp4Writer::new(&clip, 1280, 720);
        w.write_chunk(&[mp4::fake(1_223_000, 7, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
        let need = KEEP_FREE + store.footprint(fs::metadata(&clip).unwrap().len());
        for (free, enough) in [(need - 1, false), (need, true)] {
            let store = Store::with_free(&dir, Box::new(move |_| Ok(free))).unwrap();
            store.recover(u64::MAX);
            assert_eq!(store.has_clip(1), enough);
            assert_eq!(store.usage.recent(now_ms()) > 0, enough);
        }
    }
}
