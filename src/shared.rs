//! What the visit store and the emails have to agree on: which clips are safely
//! stored, and which visit an email is being sent for right now.

use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, MutexGuard};

/// How far a visit's clip can be relied on. Files alone don't tell: what looks
/// complete may not have reached the disk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Clip {
    /// Nothing is in doubt; the visit says whether there is a clip.
    Stored,
    /// So many bytes from its start have reached the disk, while it grows.
    Early(u64),
    Pending,
}

#[derive(Clone, Copy, PartialEq)]
enum Step { /** May begin at any moment. */ Allowed, Started }

#[derive(Default)]
struct Inner { sending: Option<(i64, Step)>, pending: HashSet<i64>, early: HashMap<i64, u64> }

impl Inner {
    fn clip(&self, visit: i64) -> Clip {
        if let Some(bytes) = self.early.get(&visit) { return Clip::Early(*bytes) }
        if self.pending.contains(&visit) { Clip::Pending } else { Clip::Stored }
    }
}

/// Its lock is always the last one taken, and never held while the network is used.
#[derive(Default)]
pub struct Shared { inner: Mutex<Inner>, changed: Condvar }

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> { self.inner.lock().unwrap() }

    pub fn clip(&self, visit: i64) -> Clip { self.lock().clip(visit) }

    pub fn set_pending(&self, visit: i64, pending: bool) {
        let mut s = self.lock();
        if pending { s.pending.insert(visit); } else { s.pending.remove(&visit); }
    }

    pub fn set_early(&self, visit: i64, bytes: Option<u64>) {
        let mut s = self.lock();
        match bytes { Some(b) => s.early.insert(visit, b), None => s.early.remove(&visit) };
    }

    /// Lets an email for this visit go if `check` agrees. Nothing can be
    /// cancelled in between.
    pub fn allow(&self, visit: i64, check: impl FnOnce(Clip) -> bool) -> bool {
        let mut s = self.lock();
        let yes = check(s.clip(visit));
        if yes { s.sending = Some((visit, Step::Allowed)) }
        yes
    }

    /// The email's text is on its way, so it can't be held back any more.
    pub fn started(&self) {
        if let Some((_, step)) = &mut self.lock().sending { *step = Step::Started }
        self.changed.notify_all();
    }

    /// Sent, failed or not allowed.
    pub fn ended(&self) {
        self.lock().sending = None;
        self.changed.notify_all();
    }

    /// After a cancellation: returns once no email that was allowed before it
    /// can still begin.
    pub fn settle(&self) {
        let _s = self.changed.wait_while(self.lock(), |s| matches!(s.sending, Some((_, Step::Allowed)))).unwrap();
    }

    /// Runs `remove`, which makes the visit unknown to emails, unless one was
    /// just allowed for it and could still begin. Returns `None` then.
    pub fn remove<T>(&self, visit: i64, remove: impl FnOnce() -> T) -> Option<T> {
        let s = self.lock();
        if s.sending == Some((visit, Step::Allowed)) { return None }
        Some(remove())
    }
}
