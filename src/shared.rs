//! What the visit store and the emails have to agree on: which clips are safely
//! stored, and which visit an email is being sent for right now.

use std::collections::HashMap;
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
    /// The store hasn't been able to look at this visit.
    Unknown,
}

#[derive(Default)]
struct Inner {
    /// The visit, and a number for each attempt.
    sending: Option<(i64, u64)>,
    attempts: u64,
    /// Whether the clip is pending, for every visit in the store.
    visits: HashMap<i64, bool>,
    early: HashMap<i64, u64>,
    /// For tests without a store.
    #[cfg(test)]
    trusting: bool,
}

impl Inner {
    fn clip(&self, visit: i64) -> Clip {
        if let Some(bytes) = self.early.get(&visit) { return Clip::Early(*bytes) }
        #[cfg(test)]
        if self.trusting && !self.visits.contains_key(&visit) { return Clip::Stored }
        match self.visits.get(&visit) {
            None => Clip::Unknown,
            Some(true) => Clip::Pending,
            Some(false) => Clip::Stored,
        }
    }
}

/// Its lock is always the last one taken, and never held while the network is used.
#[derive(Default)]
pub struct Shared { inner: Mutex<Inner>, changed: Condvar }

impl Shared {
    #[cfg(test)]
    pub fn trusting() -> Self { Self { inner: Mutex::new(Inner { trusting: true, ..Inner::default() }), changed: Condvar::new() } }

    fn lock(&self) -> MutexGuard<'_, Inner> { self.inner.lock().unwrap() }

    pub fn clip(&self, visit: i64) -> Clip { self.lock().clip(visit) }

    pub fn set_pending(&self, visit: i64, pending: bool) { self.lock().visits.insert(visit, pending); }

    pub fn set_early(&self, visit: i64, bytes: Option<u64>) {
        let mut s = self.lock();
        match bytes { Some(b) => s.early.insert(visit, b), None => s.early.remove(&visit) };
    }

    /// The visit was deleted.
    pub fn forget(&self, visit: i64) {
        let mut s = self.lock();
        s.visits.remove(&visit);
        s.early.remove(&visit);
    }

    /// Lets an email for this visit go if `check` agrees. From then on until
    /// `ended`, it counts as being sent: nothing can tell exactly when Gmail
    /// gets it, so a cancellation has to wait until the attempt is over.
    pub fn allow(&self, visit: i64, check: impl FnOnce(Clip) -> bool) -> bool {
        let mut s = self.lock();
        let yes = check(s.clip(visit));
        if yes {
            s.attempts += 1;
            s.sending = Some((visit, s.attempts));
        }
        yes
    }

    /// Sent, failed or not allowed.
    pub fn ended(&self) {
        self.lock().sending = None;
        self.changed.notify_all();
    }

    /// After a cancellation: returns once an attempt that was allowed before it
    /// is over. Only one for this visit, if given. Don't hold any lock, as that
    /// can take as long as the network does.
    pub fn settle(&self, visit: Option<i64>) {
        let s = self.lock();
        let Some(now) = s.sending.filter(|(v, _)| visit.is_none_or(|w| w == *v)) else { return };
        let _s = self.changed.wait_while(s, |s| s.sending == Some(now)).unwrap();
    }

    /// Runs `remove`, which makes the visit unknown to emails, unless one is
    /// being sent for it. Returns `None` then.
    pub fn remove<T>(&self, visit: i64, remove: impl FnOnce() -> T) -> Option<T> {
        let s = self.lock();
        if s.sending.is_some_and(|(v, _)| v == visit) { return None }
        Some(remove())
    }
}
