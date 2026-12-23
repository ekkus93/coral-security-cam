//! Email alerts through Gmail. Alerts wait in a directory until they are
//! sent, so they survive network failures and restarts.

use crate::{Result, mp4, pipeline::now_ms, settings::write_atomic, shared::{Clip, Shared}, visits::{NEW_IDS, Visit}};
use lettre::{
    Message, SmtpTransport,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{SUBMISSIONS_PORT, authentication::{Credentials, Mechanism}, client::{SmtpConnection, TlsParameters}, extension::ClientId, response::{Category, Code, Severity}},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const HOST: &str = "smtp.gmail.com";
/// Clip seconds in an email: about 7.5 MB, or 10 MB as an attachment.
/// Gmail's limit is 25 MB.
pub const CLIP_SECONDS: f64 = 30.0;
/// Wait for a clear snapshot before telling anyone.
const SNAPSHOT_MS: i64 = 3000;
const GIVE_UP_MS: i64 = 48 * 3600 * 1000;
/// An email goes out without its picture if that can't be read for this long.
const PICTURE_WAIT_MS: i64 = 10 * 60_000;
/// In a visit's directory: that it was reported, and to whom.
const REPORTED: &str = "mail.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    /// Gmail address the camera sends from.
    pub from: String,
    pub to: Vec<String>,
    /// Also send the first seconds of the clip.
    pub clip: bool,
    /// Also tell when more people come in during a visit.
    pub more: bool,
    /// Minutes between two visits that are both reported.
    pub gap: u32,
    /// Time zone for times in emails, such as America/Los_Angeles.
    pub timezone: String,
    /// Gmail app password. Never leaves the camera again; see `Mail::view`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// Grows with every change, to notice edits of an old copy. This and
    /// `permits` are only set in here.
    pub(crate) revision: u64,
    /// For arrivals, clips and more people. An email may only be sent with the
    /// number that it was queued with, so changing the number cancels all
    /// waiting ones for good, whatever happens to their files.
    pub(crate) permits: [u64; 3],
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: false, from: String::new(), to: vec![], clip: true, more: true, gap: 15, timezone: "UTC".into(), password: String::new(), revision: 0, permits: [0; 3] }
    }
}

impl Config {
    fn check(&self) -> Result<()> {
        if jiff::tz::TimeZone::get(&self.timezone).is_err() { return Err("Unknown time zone".into()) }
        if self.gap > 24 * 60 { return Err("The gap can be at most a day".into()) }
        if self.to.len() > 10 { return Err("At most 10 recipients".into()) }
        for a in self.to.iter().chain((!self.from.is_empty()).then_some(&self.from)) {
            if a.parse::<lettre::Address>().is_err() { return Err(format!("\"{a}\" isn't an email address").into()) }
        }
        if self.enabled && (self.from.is_empty() || self.to.is_empty() || self.password.is_empty()) {
            return Err("Alerts need a Gmail address, an app password and a recipient".into());
        }
        Ok(())
    }

    /// Takes over the numbers from the settings that this replaces.
    fn follow(&mut self, old: &Config) {
        (self.revision, self.permits) = (old.revision + 1, old.permits);
        let elsewhere = (&self.from, &self.to) != (&old.from, &old.to);
        let ends = [!self.enabled, !self.enabled || !self.clip, !self.enabled || !self.more];
        for (permit, ends) in self.permits.iter_mut().zip(ends) { *permit += u64::from(ends || elsewhere) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind { Arrival, Clip, /** Number of people. */ More(usize) }

impl Kind {
    fn permit(self, c: &Config) -> u64 { c.permits[match self { Kind::Arrival => 0, Kind::Clip => 1, Kind::More(_) => 2 }] }
}

/// A waiting email. It is only ever sent from and to these addresses.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    visit: i64,
    /// The start of the visit, or the time when more people came in.
    at: i64,
    kind: Kind,
    from: String,
    to: Vec<String>,
    /// See `Config::permits`.
    #[serde(default)]
    permit: u64,
    /// The visit's key, see `Visit`.
    #[serde(default)]
    key: u32,
    /// Dealt with, but the file couldn't be removed.
    #[serde(default)]
    done: bool,
}

/// What emails need to know about their visit.
#[derive(Deserialize)]
struct Parent {
    /// Must fit the directory, see `parent`.
    id: i64,
    #[serde(default)]
    start: i64,
    #[serde(default)]
    key: u32,
    end: Option<i64>,
    #[serde(default)]
    saving: bool,
    clip_seconds: Option<f64>,
}

/// What to do with a waiting email.
#[derive(Debug, PartialEq)]
enum Fate {
    Send,
    /// Was sent, isn't wanted any more, or its visit was deleted.
    Drop,
    /// Its clip isn't safely stored yet.
    Later,
    /// Its visit can't be read right now.
    Unknown(String),
}

#[derive(Serialize, Deserialize)]
struct Reported { from: String, to: Vec<String>, /** The clip was queued or isn't wanted. */ clip: bool, /** For the clip. */ #[serde(default)] permit: u64 }

#[derive(Debug, Clone, Default, Serialize)]
struct Status { last_sent: Option<i64>, error: Option<String> }

#[derive(Debug, PartialEq)]
enum Failure {
    /// Worth trying again: network, Gmail busy, wrong password.
    Later(String),
    /// Gmail refuses this message.
    Refused(String),
}

/// An email as it goes over the network, so that nothing is left to do between
/// the last check and sending it.
struct Letter { envelope: lettre::address::Envelope, text: Vec<u8> }

impl From<Message> for Letter {
    fn from(m: Message) -> Self { Self { envelope: m.envelope().clone(), text: m.formatted() } }
}

/// The last word on an email. A cancellation comes either before `allowed`,
/// which then says no, or after `enter`.
struct Turn<'a> { check: &'a dyn Fn() -> bool, shared: Option<&'a Shared> }

impl Turn<'_> {
    /// Ask right before sending. After a yes, call `enter` at once.
    fn allowed(&self) -> bool { (self.check)() }
    fn enter(&self) { if let Some(s) = self.shared { s.started() } }
}

/// Also if sending panics.
struct Ended<'a>(&'a Shared);
impl Drop for Ended<'_> { fn drop(&mut self) { self.0.ended() } }

/// Returns false without sending the email if that isn't allowed.
type Send = Box<dyn Fn(&Config, &Letter, &Turn) -> std::result::Result<bool, Failure> + std::marker::Send + Sync>;

/// The files of waiting emails.
#[derive(Default)]
struct Outbox {
    jobs: Vec<Job>,
    done: Vec<Job>,
    /// Can't be read right now.
    unreadable: Option<String>,
    /// Look like ours, but don't say reliably what to send to whom.
    unverified: Vec<PathBuf>,
    /// Left by an interruption; such an email was never queued.
    unfinished: Vec<PathBuf>,
}

/// Something about the files, not the network, keeps an email waiting.
#[derive(Debug)]
struct Stuck(String);
impl std::fmt::Display for Stuck {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "Can't read what belongs to an email: {}", self.0) }
}
impl std::error::Error for Stuck {}

struct State {
    config: Config,
    /// There are saved settings.
    saved: bool,
    status: Status,
    retry: bool,
    /// Files of jobs that were dealt with, until they are surely gone.
    done: HashMap<PathBuf, Done>,
}

struct Done {
    job: Job,
    /// The file says so too, so that this isn't forgotten.
    noted: bool,
}

pub struct Mail {
    /// `email.json`, and `outbox/` with one file per waiting email. Pictures
    /// and clips stay in `visits/`.
    data: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
    shared: Arc<Shared>,
    send: Send,
}

impl Mail {
    /// `shared` comes from the visits, which have to be read first.
    pub fn open(data: &Path, shared: Arc<Shared>) -> Result<Self> { Self::with_shared(data, shared, Box::new(gmail)) }

    #[cfg(test)]
    fn with_sender(data: &Path, send: Send) -> Result<Self> { Self::with_shared(data, Arc::default(), send) }

    fn with_shared(data: &Path, shared: Arc<Shared>, send: Send) -> Result<Self> {
        fs::create_dir_all(data.join("outbox"))?;
        let (config, saved) = match fs::read(data.join("email.json")) {
            Ok(b) => (serde_json::from_slice(&b)?, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), false),
            Err(e) => return Err(e.into()),
        };
        let mail = Self { data: data.into(), state: Mutex::new(State { config, saved, status: Status::default(), retry: false, done: HashMap::new() }), changed: Condvar::new(), shared, send };
        // on a full or read-only disk the rest still works, and `cancel` runs
        // again before each email
        let unknown = mail.tidy().unwrap_or_else(|e| { eprintln!("email: can't tidy up: {e}"); 0 });
        if unknown > 0 {
            let e = format!("{unknown} waiting emails weren't sent, because it isn't certain whom they were for");
            eprintln!("email: {e}");
            mail.state.lock().unwrap().status.error = Some(e);
        }
        Ok(mail)
    }

    /// Settings and state for the web interface, without the password. The
    /// revision has to come back with an edit.
    pub fn view(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        let mut config = s.config.clone();
        let has_password = !std::mem::take(&mut config.password).is_empty();
        let revision = config.revision;
        let mut config = serde_json::json!(config);
        for private in ["revision", "permits"] { config.as_object_mut().map(|c| c.remove(private)); }
        serde_json::json!({ "revision": revision, "saved": s.saved, "config": config, "has_password": has_password, "waiting": self.outbox().map_or(0, |o| o.jobs.iter().filter(|j| self.fate(&s, j) != Fate::Drop).count()), "status": s.status })
    }

    /// Saves an edit of the settings with this revision. Returns false, and
    /// changes nothing, if they have changed since.
    pub fn edit(&self, revision: u64, new: Config) -> Result<bool> {
        let mut s = self.state.lock().unwrap();
        if s.config.revision != revision { return Ok(false) }
        self.replace(&mut s, new)?;
        Ok(true)
    }

    #[cfg(test)]
    pub fn save(&self, new: Config) -> Result<()> { self.replace(&mut self.state.lock().unwrap(), new) }

    /// An empty password keeps the old one, but only for the same account.
    fn replace(&self, s: &mut State, mut new: Config) -> Result<()> {
        new.from = new.from.trim().to_string();
        // Google shows app passwords in groups of four
        new.password.retain(|c| !c.is_whitespace());
        if new.password.is_empty() && new.from == s.config.from { new.password.clone_from(&s.config.password) }
        new.check()?;
        new.follow(&s.config);
        // this also cancels what is no longer wanted; the rest is tidying
        write_atomic(&self.data.join("email.json"), &serde_json::to_vec_pretty(&new)?)?;
        (s.config, s.saved) = (new, true);
        // from here on, nothing begins that was allowed by the old settings
        self.shared.settle();
        if let Err(e) = self.cancel(s) { eprintln!("email: can't look for cancelled emails: {e}") }
        s.status.error = None;
        s.retry = true;
        self.changed.notify_all();
        Ok(())
    }

    /// Sends a test email right away.
    pub fn test(&self) -> Result<()> {
        let config = self.state.lock().unwrap().config.clone();
        if config.from.is_empty() || config.to.is_empty() || config.password.is_empty() {
            return Err("Save a Gmail address, an app password and a recipient first".into());
        }
        let text = "This is a test from your room camera. Email alerts can reach you.";
        let message = compose(&config, "Room camera test", text, None)?;
        (self.send)(&config, &message.into(), &Turn { check: &|| true, shared: None }).map(drop).map_err(|f| match f { Failure::Later(e) | Failure::Refused(e) => e.into() })
    }

    /// Someone came in. Queues the alert unless the last one was too recent;
    /// returns whether it did.
    pub fn arrived(&self, visit: i64) -> Result<bool> {
        let mut s = self.state.lock().unwrap();
        if !s.config.enabled { return Ok(false) }
        let Some(at) = self.parent(visit)?.map(|p| p.start) else { return Ok(false) };
        let last_file = self.data.join("last-alert");
        let last: i64 = fs::read_to_string(&last_file).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        // a last alert in the future means that the clock was wrong
        if (0..i64::from(s.config.gap) * 60_000).contains(&(at - last)) { return Ok(false) }
        write_atomic(&last_file, at.to_string().as_bytes())?;
        self.write_reported(visit, &Reported { from: s.config.from.clone(), to: s.config.to.clone(), clip: !s.config.clip, permit: Kind::Clip.permit(&s.config) })?;
        self.queue(&mut s, visit, at, Kind::Arrival)?;
        Ok(true)
    }

    /// The first seconds of a visit's clip are on disk. Asking again is harmless.
    pub fn clip_ready(&self, visit: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        // not reported, or already deleted
        let Some(mut r) = fs::read(self.dir(visit).join(REPORTED)).ok().and_then(|b| serde_json::from_slice::<Reported>(&b).ok()) else { return Ok(()) };
        let c = &s.config;
        if r.clip || !c.enabled || !c.clip || r.permit != Kind::Clip.permit(c) || (&r.from, &r.to) != (&c.from, &c.to) { return Ok(()) }
        let Some(at) = self.parent(visit)?.map(|p| p.start) else { return Ok(()) };
        // done again after an interruption in between, this gives the same file
        let job = self.queue(&mut s, visit, at, Kind::Clip)?;
        r.clip = true;
        // without the note, a later start would queue it again
        self.write_reported(visit, &r).inspect_err(|_| self.done(&mut s, &job))
    }

    /// Queues clips that were ready, or repaired, but not queued before the
    /// last stop.
    pub fn resume(&self, visits: &[Visit], now: i64) {
        for v in visits.iter().filter(|v| v.end.is_some() && !v.saving && v.clip_seconds.is_some() && now - v.start <= GIVE_UP_MS) {
            if let Err(e) = self.clip_ready(v.id) { eprintln!("can't queue the clip of visit {}: {e}", v.id) }
        }
    }

    pub fn wants_more(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.config.enabled && s.config.more
    }

    /// More people came in at `at`. The gap between visits doesn't matter here.
    pub fn more(&self, visit: i64, at: i64, people: usize, jpeg: &[u8]) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !(s.config.enabled && s.config.more) { return Ok(()) }
        // the clock may have been set back to a time that another email has
        let at = (at..).find(|at| !self.outbox_file(visit, *at, Kind::More(people)).exists()).unwrap_or(at);
        // kept with the visit, so that it is deleted with it
        write_atomic(&self.dir(visit).join(more_picture(at)), jpeg)?;
        self.queue(&mut s, visit, at, Kind::More(people)).map(drop)
    }

    fn dir(&self, visit: i64) -> PathBuf { self.data.join("visits").join(visit.to_string()) }

    fn write_reported(&self, visit: i64, r: &Reported) -> Result<()> { write_atomic(&self.dir(visit).join(REPORTED), &serde_json::to_vec(r)?) }

    /// Call with the state locked, so that the job matches the settings.
    fn queue(&self, s: &mut State, visit: i64, at: i64, kind: Kind) -> Result<Job> {
        let c = &s.config;
        let key = self.parent(visit)?.map_or(0, |p| p.key);
        let job = Job { visit, at, kind, from: c.from.clone(), to: c.to.clone(), permit: kind.permit(c), key, done: false };
        write_atomic(&self.job_file(&job), &serde_json::to_vec(&job)?)?;
        s.done.remove(&self.job_file(&job));
        self.changed.notify_all();
        Ok(job)
    }

    fn job_file(&self, j: &Job) -> PathBuf { self.outbox_file(j.visit, j.at, j.kind) }

    fn outbox_file(&self, visit: i64, at: i64, kind: Kind) -> PathBuf {
        // a and b sort the arrival before the clip
        let kind = match kind { Kind::Arrival => 'a', Kind::Clip => 'b', Kind::More(_) => 'c' };
        self.data.join("outbox").join(if visit < NEW_IDS { format!("{at}-{kind}.json") } else { format!("{at}-{visit}-{kind}.json") })
    }

    /// `None` if the visit was deleted. Only a missing file means that.
    fn parent(&self, visit: i64) -> Result<Option<Parent>> {
        let file = self.dir(visit).join("visit.json");
        match fs::read(&file) {
            Ok(b) => {
                let mut p: Parent = serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", file.display()))?;
                if p.id != visit { return Err(format!("{} is about visit {}", file.display(), p.id).into()) }
                if p.start == 0 { p.start = p.id }
                Ok(Some(p))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", file.display()).into()),
        }
    }

    /// Whether this is the directory of a visit, or what is left of a deleted
    /// one, and not a link to another place.
    fn is_visit(&self, visit: i64) -> bool {
        fs::symlink_metadata(self.dir(visit)).is_ok_and(|m| m.is_dir()) && self.parent(visit).is_ok()
    }

    /// A job may be sent if it wasn't sent yet, still goes to the same people,
    /// they wanted it all the time, and its visit wasn't deleted.
    fn fate(&self, s: &State, j: &Job) -> Fate { self.fate_with(s, j, self.shared.clip(j.visit)) }

    fn fate_with(&self, s: &State, j: &Job, clip: Clip) -> Fate {
        let c = &s.config;
        let wanted = match j.kind { Kind::Arrival => true, Kind::Clip => c.clip, Kind::More(_) => c.more };
        if s.done.contains_key(&self.job_file(j)) || !c.enabled || !wanted || j.permit != j.kind.permit(c) || (&j.from, &j.to) != (&c.from, &c.to) { return Fate::Drop }
        match self.parent(j.visit) {
            Ok(Some(p)) if p.key != j.key => Fate::Drop,
            Ok(Some(p)) if !matches!(j.kind, Kind::More(_)) && p.start != j.at => Fate::Drop,
            Ok(Some(_)) if j.kind == Kind::Clip && clip == Clip::Pending => Fate::Later,
            // the first seconds may be sent while the clip goes on
            Ok(Some(_)) if matches!(clip, Clip::Early(_)) => Fate::Send,
            Ok(Some(p)) if j.kind == Kind::Clip && p.end.is_some() && p.saving => Fate::Later,
            Ok(Some(p)) if j.kind == Kind::Clip && p.end.is_some() && p.clip_seconds.is_none() => Fate::Drop,
            Ok(Some(_)) => Fate::Send,
            Ok(None) => Fate::Drop,
            Err(e) => Fate::Unknown(e.to_string()),
        }
    }

    /// Only counts files whose name and visit fit what is in them.
    fn outbox(&self) -> Result<Outbox> {
        let mut paths = fs::read_dir(self.data.join("outbox"))?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        let mut o = Outbox::default();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let Some(unfinished) = queue_file(&name) else { continue };
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) { continue }
            if unfinished { o.unfinished.push(path); continue }
            match fs::read(&path) {
                Ok(b) => match serde_json::from_slice::<Job>(&b) {
                    Ok(j) if self.job_file(&j) == path && (matches!(j.kind, Kind::More(_)) || j.visit == j.at || j.visit >= NEW_IDS) => if j.done { o.done.push(j) } else { o.jobs.push(j) },
                    _ => o.unverified.push(path),
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => o.unreadable = Some(format!("{}: {e}", path.display())),
            }
        }
        Ok(o)
    }

    /// Forgets a job that was sent or won't be. It isn't sent again even if
    /// its file can't be removed.
    fn done(&self, s: &mut State, j: &Job) {
        let file = self.job_file(j);
        s.done.insert(file.clone(), Done { job: j.clone(), noted: false });
        if let Err(e) = self.forget(s, &file) { eprintln!("email: can't remove {}: {e}", file.display()) }
    }

    /// Tries to make sure that a restart won't find this job, or finds that it
    /// was dealt with. Until its file is gone, each pass tries again.
    fn forget(&self, s: &mut State, file: &Path) -> Result<()> {
        let Some(d) = s.done.get_mut(file) else { return Ok(()) };
        if let Err(e) = remove(file).and_then(|_| Ok(mp4::sync_dir(&self.data.join("outbox"))?)) {
            // may be possible all the same, and once is enough
            if !d.noted {
                let marked = serde_json::to_vec(&Job { done: true, ..d.job.clone() })?;
                overwrite(file, &marked).map_err(|also| format!("{e}; nor change it: {also}"))?;
                d.noted = true;
            }
            return Err(e);
        }
        let Some(Done { job: j, .. }) = s.done.remove(file) else { return Ok(()) };
        // the next start removes it otherwise
        if let Kind::More(_) = j.kind && self.is_visit(j.visit) { let _ = remove(&self.dir(j.visit).join(more_picture(j.at))); }
        Ok(())
    }

    fn forget_all(&self, s: &mut State) {
        for f in s.done.keys().cloned().collect::<Vec<_>>() { let _ = self.forget(s, &f); }
    }

    /// Removes jobs that were sent or may no longer be. Returns the others,
    /// also those whose visit can't be read.
    fn cancel(&self, s: &mut State) -> Result<Outbox> {
        // even if the rest fails
        self.forget_all(s);
        let mut o = self.outbox()?;
        // from before the last start
        for j in &o.done { if !s.done.contains_key(&self.job_file(j)) { self.done(s, j) } }
        o.jobs.retain(|j| {
            let fate = self.fate(s, j);
            if fate == Fate::Drop { self.done(s, j) }
            fate != Fate::Drop
        });
        Ok(o)
    }

    /// Tidies up after an interruption or an update. Returns how many emails
    /// can't be sent because nobody knows whom they were meant for.
    fn tidy(&self) -> Result<usize> {
        let o = self.outbox()?;
        for f in o.unfinished.iter().chain(&o.unverified) { remove(f)? }
        // may hold a password
        remove(&self.data.join("email.tmp"))?;
        let left = self.cancel(&mut self.state.lock().unwrap())?;
        // pictures whose email was sent or never queued
        let needed: Vec<_> = left.jobs.iter().map(|j| self.dir(j.visit).join(more_picture(j.at))).collect();
        for visit in fs::read_dir(self.data.join("visits")).into_iter().flatten().flatten().filter(|_| left.unreadable.is_none()) {
            let name = visit.file_name().to_string_lossy().into_owned();
            if !name.parse().is_ok_and(|id: i64| id.to_string() == name && self.is_visit(id)) { continue }
            for f in fs::read_dir(visit.path()).into_iter().flatten().flatten() {
                let ours = is_more_picture(&f.file_name().to_string_lossy()) && f.file_type().is_ok_and(|t| t.is_file());
                if ours && !needed.contains(&f.path()) && let Err(e) = remove(&f.path()) { eprintln!("email: can't remove {}: {e}", f.path().display()) }
            }
        }
        Ok(o.unverified.len())
    }

    /// Sends waiting emails for ever.
    pub fn run(&self) {
        let mut failures = 0u32;
        // the same problem isn't logged every minute
        let mut logged = String::new();
        loop {
            let wait = match self.send_next(now_ms()) {
                Ok(true) => { failures = 0; logged.clear(); continue }
                Ok(false) => { failures = 0; Duration::from_secs(1) }
                Err(e) => {
                    let text = e.to_string();
                    if text != logged { eprintln!("email: {text}"); logged = text }
                    // others may come that aren't affected
                    if e.is::<Stuck>() { Duration::from_secs(60) } else { failures += 1; retry_after(failures) }
                }
            };
            // new settings are tried at once, new visits wait for the retry
            let until = Instant::now() + wait;
            let mut s = self.state.lock().unwrap();
            while !s.retry {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() { break }
                // however long the next email has to wait
                let wait = if s.done.is_empty() { left } else { left.min(Duration::from_secs(60)) };
                s = self.changed.wait_timeout(s, wait).unwrap().0;
                self.forget_all(&mut s);
            }
            s.retry = false;
        }
    }

    /// Handles one waiting email. False if there is nothing to do yet.
    fn send_next(&self, now: i64) -> Result<bool> {
        let (config, outbox) = {
            let mut s = self.state.lock().unwrap();
            let outbox = self.cancel(&mut s).map_err(|e| Stuck(e.to_string()))?;
            (s.config.clone(), outbox)
        };
        let mut problem = outbox.unreadable;
        for job in outbox.jobs.iter().filter(|j| now - j.at >= SNAPSHOT_MS) {
            if now - job.at > GIVE_UP_MS {
                eprintln!("email: gave up on visit {} after two days", job.visit);
                self.done(&mut self.state.lock().unwrap(), job);
                return Ok(true);
            }
            let clip = self.shared.clip(job.visit);
            match self.fate_with(&self.state.lock().unwrap(), job, clip) {
                Fate::Unknown(e) => { problem = Some(e); continue }
                Fate::Later => continue,
                Fate::Send | Fate::Drop => {}
            }
            // Without this, it couldn't be noted that the email was sent.
            if let Err(e) = File::options().write(true).open(self.job_file(job)) {
                if e.kind() != ErrorKind::NotFound { problem = Some(format!("{}: {e}", self.job_file(job).display())) }
                continue;
            }
            let safe = if let Clip::Early(bytes) = clip { Some(bytes) } else { None };
            let letter: Letter = match alert(&config, job, &self.dir(job.visit), now - job.at > PICTURE_WAIT_MS, safe) {
                Ok(Some(m)) => m.into(),
                Ok(None) => { self.done(&mut self.state.lock().unwrap(), job); return Ok(true) }
                // others needn't wait for this one
                Err(e) => { problem = Some(e.to_string()); continue }
            };
            // The settings may change and the visit may be deleted until the
            // very moment when Gmail gets the message.
            let check = || {
                let s = self.state.lock().unwrap();
                self.shared.allow(job.visit, |clip| self.fate_with(&s, job, clip) == Fate::Send && self.job_file(job).exists())
            };
            // a corrected password counts, other recipients don't
            let config = self.state.lock().unwrap().config.clone();
            let result = {
                let _ended = Ended(&self.shared);
                (self.send)(&config, &letter, &Turn { check: &check, shared: Some(&self.shared) })
            };
            let mut s = self.state.lock().unwrap();
            match result {
                // the next pass forgets it
                Ok(false) => continue,
                Ok(true) => s.status = Status { last_sent: Some(now_ms()), error: None },
                Err(Failure::Refused(e)) => {
                    eprintln!("email: dropped the {:?} email for visit {}: {e}", job.kind, job.visit);
                    s.status.error = Some(e);
                }
                Err(Failure::Later(e)) => { s.status.error = Some(e.clone()); return Err(e.into()) }
            }
            self.done(&mut s, job);
            return Ok(true);
        }
        let Some(e) = problem else { return Ok(false) };
        let e = Stuck(e);
        self.state.lock().unwrap().status.error = Some(e.to_string());
        Err(e.into())
    }
}

/// Whether a file in the outbox is an interrupted write, or `None` if it isn't
/// one of ours. Older versions used names without an extension.
fn queue_file(name: &str) -> Option<bool> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (at, rest) = name.split_once('-')?;
    // newer ones also name the visit
    let (visit, rest) = rest.split_once('-').map_or((None, rest), |(v, r)| (Some(v), r));
    let (kind, unfinished) = match rest.split_once('.') {
        Some((kind, "json")) => (kind, false),
        Some((kind, "tmp")) => (kind, true),
        Some(_) => return None,
        None if visit.is_some() => return None,
        None if rest.strip_prefix('c').is_some_and(digits) => return digits(at).then_some(false),
        None => (rest, false),
    };
    (digits(at) && visit.is_none_or(digits) && matches!(kind, "a" | "b" | "c")).then_some(unfinished)
}

/// For when no other file can be made. An interruption leaves a damaged job,
/// which isn't sent either.
fn overwrite(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = File::options().write(true).truncate(true).open(path)?;
    f.write_all(data)?;
    Ok(f.sync_all()?)
}

/// Does nothing if the file is already gone.
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn more_picture(at: i64) -> String { format!("more-{at}.jpg") }

/// Also for the name that it has while it is being written.
fn is_more_picture(name: &str) -> bool {
    name.strip_prefix("more-").and_then(|n| n.strip_suffix(".jpg").or(n.strip_suffix(".tmp"))).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The first of these pictures that exists. If one can't be read, that is an
/// error at first, and later the email has to do without.
fn picture(paths: &[PathBuf], late: bool) -> Result<Option<Vec<u8>>> {
    for p in paths {
        match fs::read(p) {
            Ok(b) if !b.is_empty() => return Ok(Some(b)),
            Err(e) if e.kind() != ErrorKind::NotFound && !late => return Err(e.into()),
            _ => {}
        }
    }
    Ok(None)
}

/// 1, 2, 4 ... minutes, at most 30.
fn retry_after(failures: u32) -> Duration {
    Duration::from_secs(60 * (1 << failures.saturating_sub(1).min(5)).min(30))
}

/// `None` if there is nothing to send. `late`: don't wait any longer for a picture.
/// `safe`: how much of the clip can be relied on, if not all.
fn alert(config: &Config, job: &Job, dir: &Path, late: bool, safe: Option<u64>) -> Result<Option<Message>> {
    let zone = jiff::tz::TimeZone::get(&config.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let time = jiff::Timestamp::from_millisecond(job.at)?.to_zoned_datetime(zone);
    let day = time.strftime("%A, %B %-d at %-I:%M %p");
    let file = time.strftime("%Y-%m-%d-%H%M%S");
    let with_picture = |subject: String, text: String, paths: &[PathBuf]| -> Result<_> {
        Ok(match picture(paths, late)? {
            Some(jpeg) => (subject, text, Some(Attachment::new(format!("{file}.jpg")).body(jpeg, ContentType::parse("image/jpeg")?))),
            None => (subject, text + " There is no picture of it.", None),
        })
    };
    let (subject, text, attachment) = match job.kind {
        Kind::More(people) => with_picture(format!("Another person came in, {people} people now"),
            format!("Your room camera saw {people} people on {day}."), &[dir.join(more_picture(job.at))])?,
        // the copy with boxes, if there is one
        Kind::Arrival => with_picture("Someone is in the room".into(), format!("Your room camera saw someone on {day}."), &["alert.jpg", "snapshot.jpg"].map(|f| dir.join(f)))?,
        Kind::Clip => {
            let clip = match mp4::first_seconds(&dir.join("clip.mp4"), CLIP_SECONDS, safe) {
                Ok(Some(clip)) => clip,
                Ok(None) => return Ok(None),
                // retried for as long as any email; it may be readable again
                Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => {
                    eprintln!("email: no clip for visit {}: {e}", job.visit);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            ("Clip from the room".into(), format!("This clip starts just before someone was seen on {day}. The camera keeps the full recording."),
                Some(Attachment::new(format!("{file}.mp4")).body(clip, ContentType::parse("video/mp4")?)))
        }
    };
    let to = Config { from: job.from.clone(), to: job.to.clone(), ..Config::default() };
    Ok(Some(compose(&to, &format!("{subject}, {}", time.strftime("%-I:%M %p")), &text, attachment)?))
}

fn compose(config: &Config, subject: &str, text: &str, attachment: Option<SinglePart>) -> Result<Message> {
    let mut m = Message::builder().from(Mailbox::new(Some("Room camera".into()), config.from.parse()?)).subject(subject);
    for to in &config.to { m = m.to(Mailbox::new(None, to.parse()?)) }
    let text = SinglePart::plain(text.to_string());
    Ok(match attachment {
        Some(a) => m.multipart(MultiPart::mixed().singlepart(text).singlepart(a))?,
        None => m.singlepart(text)?,
    })
}

const TIMEOUT: Duration = Duration::from_secs(60);
/// The default name would tell Google the board's host name.
fn hello() -> ClientId { ClientId::Domain("localhost".into()) }

/// Whether Gmail can be reached over TLS. Doesn't log in.
pub fn check_connection() -> Result<bool> { Ok(SmtpTransport::relay(HOST)?.hello_name(hello()).timeout(Some(TIMEOUT)).build().test_connection()?) }

fn gmail(config: &Config, letter: &Letter, turn: &Turn) -> std::result::Result<bool, Failure> {
    let send = || {
        let tls = TlsParameters::new(HOST.into())?;
        let mut c = SmtpConnection::connect((HOST, SUBMISSIONS_PORT), Some(TIMEOUT), &hello(), Some(&tls), None)?;
        c.auth(&[Mechanism::Plain, Mechanism::Login], &Credentials::new(config.from.clone(), config.password.clone()))?;
        // connecting can take a while
        let go = turn.allowed();
        if go {
            turn.enter();
            c.send(&letter.envelope, &letter.text)?;
        }
        let _ = c.quit();
        Ok(go)
    };
    send().map_err(|e: lettre::transport::smtp::Error| failure(e.status(), &e.to_string()))
}

fn failure(code: Option<Code>, text: &str) -> Failure {
    match code {
        // 53x: login refused
        Some(Code { severity: Severity::PermanentNegativeCompletion, category: Category::Unspecified3, .. }) =>
            Failure::Later("Gmail didn't accept the address and app password".into()),
        Some(Code { severity: Severity::PermanentNegativeCompletion, .. }) => Failure::Refused(format!("Gmail refused the email: {text}")),
        Some(_) => Failure::Later(format!("Gmail can't take the email right now: {text}")),
        None => Failure::Later(format!("Can't reach Gmail: {text}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Sent = Arc<Mutex<Vec<String>>>;
    /// A mailbox that fails with the queued errors first.
    fn mail(name: &str, errors: Vec<Failure>) -> (Mail, Sent, PathBuf) {
        let data = crate::test_dir().join(name);
        let _ = fs::remove_dir_all(&data);
        let (sent, errors) = (Sent::default(), Mutex::new(errors));
        let log = sent.clone();
        let m = Mail::with_sender(&data, Box::new(move |_, m, go| match errors.lock().unwrap().pop() {
            Some(e) => Err(e),
            None if !go.allowed() => Ok(false),
            None => { go.enter(); log.lock().unwrap().push(String::from_utf8(m.text.clone()).unwrap()); Ok(true) }
        })).unwrap();
        (m, sent, data)
    }
    fn config() -> Config {
        Config { enabled: true, from: "cam@gmail.com".into(), to: vec!["ann@example.com".into()], password: "abcd efgh".into(), timezone: "America/Los_Angeles".into(), ..Config::default() }
    }
    fn visit(data: &Path, id: i64) {
        let dir = data.join("visits").join(id.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("snapshot.jpg"), b"jpeg").unwrap();
        fs::write(dir.join("visit.json"), format!(r#"{{"id":{id},"end":null,"people":1,"clip_seconds":null}}"#)).unwrap();
    }
    fn kinds(m: &Mail) -> Vec<Kind> {
        let s = m.state.lock().unwrap();
        m.outbox().unwrap().jobs.iter().filter(|j| m.fate(&s, j) != Fate::Drop).map(|j| j.kind).collect()
    }
    const T: i64 = 1_797_941_956_209; // 2026-12-22 04:19 in Los Angeles

    #[test]
    fn keeps_the_password_to_itself() {
        let (m, _, data) = mail("mail-test-1", vec![]);
        assert!(m.save(Config { password: String::new(), ..config() }).is_err());
        m.save(config()).unwrap();
        assert!(!m.view().to_string().contains("abcd") && m.view()["has_password"] == true);
        m.save(Config { password: String::new(), gap: 5, ..config() }).unwrap();
        assert_eq!(m.state.lock().unwrap().config.password, "abcdefgh");
        assert!(m.save(Config { password: String::new(), from: "other@gmail.com".into(), ..config() }).is_err());
        assert!(m.save(Config { to: vec!["x\r\nBcc: y@z.com".into()], ..config() }).is_err());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(data.join("email.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn sends_retries_and_keeps_the_gap() {
        let (m, sent, data) = mail("mail-test-2", vec![Failure::Later("offline".into())]);
        visit(&data, T);
        m.arrived(T).unwrap();
        assert!(kinds(&m).is_empty(), "alerts are off");
        m.save(config()).unwrap();
        m.arrived(T).unwrap();
        assert!(!m.send_next(T + 1000).unwrap(), "too early for a snapshot");
        assert!(m.send_next(T + 4000).is_err());
        assert_eq!(m.view()["status"]["error"], "offline");
        // the alert is still there after a restart
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(m.send_next(T + 5000).unwrap());
        assert!(!m.send_next(T + 5000).unwrap());
        let text = sent.lock().unwrap()[0].clone();
        assert!(text.contains("Someone is in the room, 4:19 AM") && text.contains("Tuesday, December 22 at 4:19 AM") && text.contains("2026-12-22-041916.jpg"), "{text}");
        for minutes in [14, 15] { visit(&data, T + minutes * 60_000) }
        m.arrived(T + 14 * 60_000).unwrap();
        assert!(kinds(&m).is_empty(), "within the gap");
        m.clip_ready(T + 14 * 60_000).unwrap();
        assert!(kinds(&m).is_empty(), "no clip for a visit that wasn't reported");
        m.arrived(T + 15 * 60_000).unwrap();
        m.clip_ready(T + 15 * 60_000).unwrap();
        assert_eq!(kinds(&m), [Kind::Arrival, Kind::Clip]);
        // that visit was deleted before it could be sent
        fs::remove_file(m.dir(T + 15 * 60_000).join("visit.json")).unwrap();
        assert!(!m.send_next(T + 16 * 60_000).unwrap());
        assert!(kinds(&m).is_empty() && sent.lock().unwrap().len() == 1);
    }

    #[test]
    fn a_refused_email_does_not_block_others() {
        let (m, sent, data) = mail("mail-test-3", vec![Failure::Refused("too big".into())]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1] { visit(&data, id); m.arrived(id).unwrap(); }
        while m.send_next(T + 9000).unwrap() {}
        assert_eq!(sent.lock().unwrap().len(), 1);
        m.arrived(T).unwrap();
        assert!(m.send_next(T + GIVE_UP_MS + 1).unwrap() && kinds(&m).is_empty());
    }

    #[test]
    fn tells_about_more_people() {
        let (m, sent, data) = mail("mail-test-4", vec![Failure::Later("offline".into())]);
        assert!(!m.wants_more());
        m.save(config()).unwrap();
        assert!(m.wants_more());
        visit(&data, T);
        m.arrived(T).unwrap();
        m.more(T, T + 60_000, 2, b"second").unwrap();
        assert_eq!(kinds(&m), [Kind::Arrival, Kind::More(2)]);
        assert!(m.send_next(T + 70_000).is_err());
        // both are still there after a restart
        let m = Mail::with_sender(&data, m.send).unwrap();
        while m.send_next(T + 70_000).unwrap() {}
        let sent = sent.lock().unwrap();
        assert!(sent.len() == 2 && kinds(&m).is_empty());
        assert!(sent[0].contains("Someone is in the room") && sent[1].contains("Another person came in, 2 people now, 4:20 AM"), "{}", sent[1]);
        m.save(Config { more: false, ..config() }).unwrap();
        assert!(!m.wants_more());
    }

    /// All three kinds of email for one visit, waiting.
    fn three(m: &Mail, data: &Path) {
        visit(data, T);
        fs::write(m.dir(T).join("clip.mp4"), b"").unwrap();
        m.arrived(T).unwrap();
        m.clip_ready(T).unwrap();
        m.more(T, T + 60_000, 2, b"second").unwrap();
        assert_eq!(kinds(m), [Kind::Arrival, Kind::Clip, Kind::More(2)]);
    }
    /// Writes a clip of a tenth of a second.
    fn clip(path: &Path) {
        let mut w = mp4::Mp4Writer::new(path, 1280, 720);
        w.write_chunk(&[mp4::Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 9000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
    }
    fn files(m: &Mail) -> usize { fs::read_dir(m.data.join("outbox")).unwrap().count() }

    #[test]
    fn never_redirects_a_waiting_email() {
        let elsewhere = Config { to: vec!["bob@example.com".into()], ..config() };
        for (change, left) in [
            (elsewhere.clone(), vec![]),
            (Config { from: "other@gmail.com".into(), ..config() }, vec![]),
            (Config { enabled: false, ..config() }, vec![]),
            (Config { clip: false, ..config() }, vec![Kind::Arrival, Kind::More(2)]),
            (Config { more: false, ..config() }, vec![Kind::Arrival, Kind::Clip]),
            (Config { password: "corrected".into(), gap: 5, ..config() }, vec![Kind::Arrival, Kind::Clip, Kind::More(2)]),
        ] {
            let (m, sent, data) = mail("mail-test-5", vec![Failure::Later("offline".into())]);
            m.save(config()).unwrap();
            three(&m, &data);
            assert!(m.send_next(T + 70_000).is_err());
            m.save(change).unwrap();
            // back to the first settings, and after a restart
            m.save(config()).unwrap();
            let m = Mail::with_sender(&data, m.send).unwrap();
            assert_eq!((kinds(&m), files(&m)), (left.clone(), left.len()));
            assert_eq!(m.dir(T).join(more_picture(T + 60_000)).exists(), left.contains(&Kind::More(2)));
            while m.send_next(T + 70_000).unwrap() {}
            assert!(sent.lock().unwrap().iter().all(|t| t.contains("ann@example.com") && !t.contains("bob@")));
        }
        // the settings change between queueing the arrival and the clip
        let (m, _, data) = mail("mail-test-5", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        m.arrived(T).unwrap();
        m.save(elsewhere).unwrap();
        m.clip_ready(T).unwrap();
        assert!(kinds(&m).is_empty());
    }

    #[test]
    fn completes_an_interrupted_cancellation() {
        for delete in [true, false] {
            let (m, sent, data) = mail("mail-test-6", vec![Failure::Later("offline".into())]);
            m.save(config()).unwrap();
            three(&m, &data);
            assert!(m.send_next(T + 70_000).is_err());
            // as if interrupted right after the first step
            if delete { fs::remove_file(m.dir(T).join("visit.json")).unwrap() }
            else { fs::write(data.join("email.json"), serde_json::to_vec(&Config { to: vec!["bob@example.com".into()], ..config() }).unwrap()).unwrap() }
            let m = Mail::with_sender(&data, m.send).unwrap();
            assert!(!m.send_next(T + 70_000).unwrap());
            assert!(files(&m) == 0 && sent.lock().unwrap().is_empty() && !m.dir(T).join(more_picture(T + 60_000)).exists());
        }
    }

    #[test]
    fn old_waiting_emails_are_withheld() {
        let (m, sent, data) = mail("mail-test-7", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        for (name, content) in [(format!("{T}-a"), "".as_bytes()), (format!("{T}-b"), b""), (format!("{}-c2", T + 9), b"\xff\xd8picture")] {
            fs::write(data.join("outbox").join(name), content).unwrap();
        }
        fs::write(m.dir(T).join("more-5.jpg"), b"left over").unwrap();
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(m.view()["status"]["error"].as_str().unwrap().starts_with("3 waiting emails"));
        assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0 && sent.lock().unwrap().is_empty());
        assert!(!m.dir(T).join("more-5.jpg").exists() && m.dir(T).join("snapshot.jpg").exists());
        // only once
        assert!(Mail::with_sender(&data, m.send).unwrap().view()["status"]["error"].is_null());
    }

    #[test]
    fn each_visit_keeps_its_own_decision() {
        let (m, _, data) = mail("mail-test-8", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1000] { visit(&data, id); assert!(m.arrived(id).unwrap()) }
        let m = Mail::with_sender(&data, m.send).unwrap();
        // the clips are ready in the other order, and more than once
        for id in [T + 1000, T, T, T + 1000] { m.clip_ready(id).unwrap() }
        assert_eq!(kinds(&m), [Kind::Arrival, Kind::Clip, Kind::Arrival, Kind::Clip]);
        while m.send_next(T + 70_000).unwrap() {}
        m.clip_ready(T).unwrap();
        assert!(kinds(&m).is_empty(), "already sent");
        // a visit within the gap stays unreported
        m.save(config()).unwrap();
        visit(&data, T + 60_000);
        assert!(!m.arrived(T + 60_000).unwrap());
        m.clip_ready(T + 60_000).unwrap();
        assert!(kinds(&m).is_empty());
    }

    #[test]
    fn an_unreadable_picture_does_not_lose_the_alert() {
        let (m, sent, data) = mail("mail-test-9", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1000] { visit(&data, id); m.arrived(id).unwrap(); }
        // reading a directory fails, although it exists
        fs::remove_file(m.dir(T).join("snapshot.jpg")).unwrap();
        fs::create_dir(m.dir(T).join("snapshot.jpg")).unwrap();
        assert!(m.send_next(T + 9000).unwrap(), "the other email isn't held up");
        assert!(m.send_next(T + 9000).is_err() && kinds(&m) == [Kind::Arrival] && !m.view()["status"]["error"].is_null());
        assert!(m.send_next(T + PICTURE_WAIT_MS + 1).unwrap() && kinds(&m).is_empty());
        let sent = sent.lock().unwrap();
        assert!(sent.len() == 2 && sent[0].contains(".jpg") && sent[1].contains("Someone is in the room") && !sent[1].contains(".jpg"));
    }

    #[test]
    fn cancelling_wins_until_the_message_is_handed_over() {
        let delete = |m: &Mail| fs::remove_file(m.dir(T).join("visit.json")).unwrap();
        let elsewhere = |m: &Mail| m.save(Config { to: vec!["bob@example.com".into()], ..config() }).unwrap();
        let off_and_on = |m: &Mail| { m.save(Config { enabled: false, ..config() }).unwrap(); m.save(config()).unwrap() };
        let cancels: [&(dyn Fn(&Mail) + Sync); 3] = [&delete, &elsewhere, &off_and_on];
        for cancel in cancels {
            for before in [true, false] {
                for skip in 0..3 {
                    // stops where the real sender is connected and logged in
                    let (at_check, wait) = std::sync::mpsc::channel();
                    let (resume, resumed) = std::sync::mpsc::channel();
                    let (at_check, resumed, sent) = (Mutex::new(at_check), Mutex::new(resumed), Arc::new(Mutex::new(0)));
                    let (_, _, data) = mail("mail-test-11", vec![]);
                    let count = sent.clone();
                    let pause = move || { at_check.lock().unwrap().send(()).unwrap(); resumed.lock().unwrap().recv().unwrap() };
                    let m = Mail::with_sender(&data, Box::new(move |_, _, go| {
                        if before { pause(); if !go.allowed() { return Ok(false) } } else { assert!(go.allowed()); go.enter(); pause() }
                        *count.lock().unwrap() += 1;
                        // this one was on its way, but isn't tried again
                        Err(Failure::Later("offline".into()))
                    })).unwrap();
                    m.save(config()).unwrap();
                    three(&m, &data);
                    clip(&m.dir(T).join("clip.mp4"));
                    for j in m.outbox().unwrap().jobs.iter().enumerate().filter(|(i, _)| *i != skip).map(|(_, j)| j) { m.done(&mut m.state.lock().unwrap(), j) }
                    std::thread::scope(|t| {
                        let worker = t.spawn(|| m.send_next(T + 70_000).is_ok());
                        wait.recv().unwrap();
                        cancel(&m);
                        resume.send(()).unwrap();
                        assert_eq!(worker.join().unwrap(), before);
                    });
                    assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0);
                    let m = Mail::with_sender(&data, m.send).unwrap();
                    assert!(!m.send_next(T + 70_000).unwrap());
                    assert_eq!(*sent.lock().unwrap(), usize::from(!before));
                }
            }
        }
    }

    #[test]
    fn only_sends_what_was_really_queued() {
        let (m, sent, data) = mail("mail-test-12", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1000] { visit(&data, id); m.arrived(id).unwrap() ; }
        let out = |name: String| data.join("outbox").join(name);
        // interrupted between writing and renaming, with a complete content
        fs::rename(out(format!("{T}-a.json")), out(format!("{T}-a.tmp"))).unwrap();
        // the content of one email under the name of another
        fs::copy(out(format!("{}-a.json", T + 1000)), out(format!("{}-b.json", T + 1000))).unwrap();
        fs::write(out("notes.txt".into()), "mine").unwrap();
        fs::create_dir(out(format!("{}-a.json", T + 5))).unwrap();
        // while running
        assert!(m.send_next(T + 9000).unwrap());
        assert!(!m.send_next(T + 9000).unwrap(), "waits instead of trying for ever");
        assert_eq!(sent.lock().unwrap().len(), 1);
        // after a restart
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(m.view()["status"]["error"].as_str().unwrap().starts_with("1 waiting"));
        assert!(!m.send_next(T + 9000).unwrap() && sent.lock().unwrap().len() == 1);
        assert!(files(&m) == 2 && out("notes.txt".into()).exists());

        // one that can't be read doesn't hold up others, nor lose its picture
        for id in [T + 2000, T + 3000] { visit(&data, id); m.arrived(id).unwrap(); }
        m.more(T + 2000, T + 2500, 2, b"second").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let locked = |mode| fs::set_permissions(out(format!("{}-c.json", T + 2500)), fs::Permissions::from_mode(mode)).unwrap();
        locked(0);
        for _ in 0..2 { assert!(m.send_next(T + 9000).unwrap()) }
        assert!(m.send_next(T + 9000).unwrap_err().is::<Stuck>());
        let m = Mail::with_sender(&data, m.send).unwrap();
        locked(0o600);
        assert!(m.send_next(T + 9000).unwrap() && sent.lock().unwrap().last().unwrap().contains("Another person came in") && kinds(&m).is_empty());
        assert!(sent.lock().unwrap().last().unwrap().contains(".jpg"));
    }

    #[test]
    fn clips_not_wanted_at_some_point_stay_so() {
        let (m, _, data) = mail("mail-test-13", vec![]);
        for change in [Config { enabled: false, ..config() }, Config { clip: false, ..config() }, Config { to: vec!["bob@example.com".into()], ..config() }] {
            m.save(Config { gap: 0, ..config() }).unwrap();
            visit(&data, T);
            m.arrived(T).unwrap();
            m.save(change).unwrap();
            m.save(Config { gap: 0, ..config() }).unwrap();
            m.clip_ready(T).unwrap();
            assert!(!kinds(&m).contains(&Kind::Clip));
        }
        m.save(Config { gap: 0, clip: false, ..config() }).unwrap();
        m.arrived(T).unwrap();
        m.save(Config { gap: 0, ..config() }).unwrap();
        m.clip_ready(T).unwrap();
        assert!(!kinds(&m).contains(&Kind::Clip));
    }

    fn mode(path: &Path, mode: u32) { use std::os::unix::fs::PermissionsExt; fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap() }

    #[test]
    fn cancelling_does_not_need_the_files() {
        let changes = [Config { enabled: false, ..config() }, Config { to: vec!["bob@example.com".into()], ..config() }, Config { from: "other@gmail.com".into(), ..config() },
            Config { clip: false, ..config() }, Config { more: false, ..config() }, Config { password: "corrected".into(), ..config() }];
        for (change, left) in changes.into_iter().zip([0, 0, 0, 2, 2, 3]) {
            let (m, sent, data) = mail("mail-test-14", vec![]);
            m.save(config()).unwrap();
            three(&m, &data);
            clip(&m.dir(T).join("clip.mp4"));
            let jobs: Vec<_> = m.outbox().unwrap().jobs.iter().map(|j| m.job_file(j)).collect();
            for j in &jobs { mode(j, 0) }
            mode(&data.join("outbox"), 0o500);
            m.save(change).unwrap();
            m.save(config()).unwrap();
            mode(&data.join("outbox"), 0o700);
            for j in &jobs { mode(j, 0o600) }
            let m = Mail::with_sender(&data, m.send).unwrap();
            while m.send_next(T + 70_000).unwrap() {}
            assert!(sent.lock().unwrap().len() == left && files(&m) == 0);
        }
        // a clip that isn't ready yet, with an unreadable note
        let (m, _, data) = mail("mail-test-14", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        m.arrived(T).unwrap();
        mode(&m.dir(T).join(REPORTED), 0);
        m.save(Config { clip: false, ..config() }).unwrap();
        m.save(config()).unwrap();
        mode(&m.dir(T).join(REPORTED), 0o600);
        m.clip_ready(T).unwrap();
        assert_eq!(kinds(&m), [Kind::Arrival]);
        // can't be saved: says so, and nothing changes
        mode(&data, 0o500);
        assert!(m.save(Config { enabled: false, ..config() }).is_err());
        mode(&data, 0o700);
        assert_eq!(kinds(&m), [Kind::Arrival]);
    }

    #[test]
    fn an_old_copy_of_the_settings_changes_nothing() {
        let (m, _, _) = mail("mail-test-15", vec![]);
        let revision = || m.view()["revision"].as_u64().unwrap();
        assert!(m.edit(revision(), Config { to: vec!["ann@example.com".into(), "bob@example.com".into()], ..config() }).unwrap());
        let (first, second) = (revision(), revision());
        assert!(m.edit(first, config()).unwrap(), "without bob");
        assert!(!m.edit(second, Config { gap: 5, to: vec!["ann@example.com".into(), "bob@example.com".into()], password: "old".into(), ..config() }).unwrap());
        let s = m.state.lock().unwrap();
        assert!(s.config.to == ["ann@example.com"] && s.config.gap == 15 && s.config.password == "abcdefgh");
    }

    #[test]
    fn sends_only_once_although_the_file_stays() {
        let (m, sent, data) = mail("mail-test-16", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        three(&m, &data);
        clip(&m.dir(T).join("clip.mp4"));
        let outbox = data.join("outbox");
        // files can be changed, but not removed
        mode(&outbox, 0o500);
        while m.send_next(T + 70_000).unwrap() {}
        assert_eq!((sent.lock().unwrap().len(), files(&m), kinds(&m).len()), (3, 3, 0));
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(!m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().len() == 3);
        mode(&outbox, 0o700);
        assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0);
        // not even that: better not sent than sent again and again
        for id in [T + 1000, T + 2000] { visit(&data, id); m.arrived(id).unwrap(); }
        let first = outbox.join(format!("{}-a.json", T + 1000));
        mode(&first, 0o400);
        assert!(m.send_next(T + 70_000).unwrap(), "the other one");
        for _ in 0..3 { assert!(m.send_next(T + 70_000).is_err()) }
        assert_eq!(sent.lock().unwrap().len(), 4);
        mode(&first, 0o600);
        assert!(m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().len() == 5 && files(&m) == 0);
    }

    #[test]
    fn an_unreadable_clip_is_tried_for_two_days() {
        for (later, count) in [(GIVE_UP_MS, 2), (GIVE_UP_MS + 1, 1)] {
            let (m, sent, data) = mail("mail-test-17", vec![]);
            m.save(config()).unwrap();
            visit(&data, T);
            let file = m.dir(T).join("clip.mp4");
            clip(&file);
            m.arrived(T).unwrap();
            m.clip_ready(T).unwrap();
            mode(&file, 0);
            assert!(m.send_next(T + 15 * 60_000).unwrap(), "the arrival");
            for _ in 0..2 { assert!(m.send_next(T + 15 * 60_000).is_err()) }
            let m = Mail::with_sender(&data, m.send).unwrap();
            assert!(m.send_next(T + 15 * 60_000).is_err());
            mode(&file, 0o600);
            while m.send_next(T + later).unwrap() {}
            assert!(sent.lock().unwrap().len() == count && files(&m) == 0);
            // really gone
            m.save(Config { gap: 0, ..config() }).unwrap();
            visit(&data, T + 1);
            m.arrived(T + 1).unwrap();
            m.clip_ready(T + 1).unwrap();
            while m.send_next(T + 9000).unwrap() {}
            assert!(kinds(&m).is_empty());
        }
    }

    #[test]
    fn a_visit_that_cannot_be_read_keeps_its_emails() {
        for (later, count) in [(GIVE_UP_MS, 3), (GIVE_UP_MS + 1, 0)] {
            let (m, sent, data) = mail("mail-test-18", vec![]);
            m.save(Config { gap: 0, ..config() }).unwrap();
            three(&m, &data);
            clip(&m.dir(T).join("clip.mp4"));
            visit(&data, T + 1);
            m.arrived(T + 1).unwrap();
            mode(&m.dir(T), 0);
            assert!(m.send_next(T + 70_000).unwrap(), "the other visit");
            assert!(m.send_next(T + 70_000).is_err() && sent.lock().unwrap().len() == 1);
            let m = Mail::with_sender(&data, m.send).unwrap();
            assert!(m.send_next(T + 70_000).is_err() && files(&m) == 3 && m.view()["waiting"] == 3);
            mode(&m.dir(T), 0o700);
            assert!(m.dir(T).join(more_picture(T + 60_000)).exists());
            if count == 0 { mode(&m.dir(T), 0) }
            let last = if count == 0 { T + 60_000 + later } else { T + later };
            while m.send_next(last).unwrap() {}
            mode(&m.dir(T), 0o700);
            assert!(sent.lock().unwrap().len() == 1 + count && files(&m) == 0);
        }
        // cancelled or deleted meanwhile
        for delete in [false, true] {
            let (m, sent, data) = mail("mail-test-18", vec![]);
            m.save(config()).unwrap();
            three(&m, &data);
            mode(&m.dir(T), 0);
            assert!(m.send_next(T + 70_000).is_err());
            if !delete { for enabled in [false, true] { m.save(Config { enabled, ..config() }).unwrap() } }
            mode(&m.dir(T), 0o700);
            if delete { fs::remove_file(m.dir(T).join("visit.json")).unwrap() }
            assert!(!m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().is_empty() && files(&m) == 0);
        }
    }

    #[test]
    fn emails_never_go_to_another_visit() {
        let (m, sent, data) = mail("mail-test-19", vec![]);
        m.save(config()).unwrap();
        three(&m, &data);
        clip(&m.dir(T).join("clip.mp4"));
        // deleted and forgotten, then another one with the same start
        fs::write(m.dir(T).join("visit.json"), format!(r#"{{"id":{T},"key":7}}"#)).unwrap();
        assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0);
        m.more(T, T + 60_000, 2, b"second").unwrap();
        assert!(m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().len() == 1);
        // the name fits, but not the visit
        visit(&data, T + 1);
        for (kind, name) in [("arrival", 'a'), ("clip", 'b')] {
            let job = serde_json::json!({ "visit": T + 1, "at": T, "kind": kind, "from": "cam@gmail.com", "to": ["ann@example.com"] });
            fs::write(data.join(format!("outbox/{T}-{name}.json")), serde_json::to_vec(&job).unwrap()).unwrap();
        }
        assert!(!m.send_next(T + 70_000).unwrap());
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(m.view()["status"]["error"].as_str().unwrap().starts_with("2 waiting"));
        assert!(!m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().len() == 1 && m.dir(T).join("clip.mp4").exists() && m.dir(T + 1).join("snapshot.jpg").exists());
    }

    #[test]
    fn a_clip_waits_until_it_is_safely_stored() {
        let (m, sent, data) = mail("mail-test-20", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        clip(&m.dir(T).join("clip.mp4"));
        m.arrived(T).unwrap();
        m.clip_ready(T).unwrap();
        assert!(m.send_next(T + 20_000).unwrap());
        let state = |s: &str| fs::write(m.dir(T).join("visit.json"), s.replace("{", &format!(r#"{{"id":{T},"#))).unwrap();
        state(r#"{"end":9,"saving":true}"#);
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 1);
        state(r#"{"end":9,"saving":false,"clip_seconds":0.1}"#);
        assert!(m.send_next(T + 20_000).unwrap() && !m.send_next(T + 20_000).unwrap() && sent.lock().unwrap().len() == 2);
        // nothing in it can be played
        state(r#"{"end":9,"saving":false}"#);
        m.queue(&mut m.state.lock().unwrap(), T, T, Kind::Clip).unwrap();
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 0);
    }

    #[test]
    fn notes_later_that_an_email_was_sent() {
        let data = crate::test_dir().join("mail-test-21");
        let _ = fs::remove_dir_all(&data);
        let count = Arc::new(Mutex::new(0));
        let (d, c) = (data.clone(), count.clone());
        // everything breaks while Gmail takes the first one
        let send: Send = Box::new(move |_, _, go| {
            assert!(go.allowed());
            go.enter();
            *c.lock().unwrap() += 1;
            if *c.lock().unwrap() == 1 { mode(&d.join(format!("outbox/{T}-a.json")), 0o400); mode(&d.join("outbox"), 0o500) }
            Ok(true)
        });
        let m = Mail::with_sender(&data, send).unwrap();
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1] { visit(&data, id); m.arrived(id).unwrap(); }
        assert!(m.send_next(T + 20_000).unwrap() && m.send_next(T + 20_000).unwrap() && !m.send_next(T + 20_000).unwrap());
        assert_eq!(*count.lock().unwrap(), 2, "the other one isn't held up");
        let file = data.join(format!("outbox/{T}-a.json"));
        let noted = || serde_json::from_slice::<Job>(&fs::read(&file).unwrap()).unwrap().done;
        assert!(!noted());
        // the file can be written again, but still not removed
        mode(&file, 0o600);
        assert!(!m.send_next(T + 20_000).unwrap() && noted());
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(!m.send_next(T + 20_000).unwrap() && *count.lock().unwrap() == 2);
        mode(&data.join("outbox"), 0o700);
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 0);
    }

    #[test]
    fn a_visit_in_the_wrong_place_gets_no_emails() {
        let (m, sent, data) = mail("mail-test-23", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        three(&m, &data);
        let file = m.dir(T).join("visit.json");
        let good = fs::read_to_string(&file).unwrap();
        for bad in [good.replace(&T.to_string(), &(T + 1).to_string()), good.replace("\"id\"", "\"was\"")] {
            assert!(bad != good);
            fs::write(&file, &bad).unwrap();
            assert!(m.send_next(T + 70_000).is_err(), "it is reported");
            let m = Mail::with_sender(&data, Box::new(|_, _, _| panic!("sent"))).unwrap();
            assert!(m.send_next(T + 70_000).is_err() && files(&m) == 3 && m.dir(T).join(more_picture(T + 60_000)).exists());
        }
        fs::write(&file, &good).unwrap();
        while m.send_next(T + 70_000).unwrap() {}
        assert!(!sent.lock().unwrap().is_empty() && files(&m) == 0);
    }

    #[test]
    fn only_tidies_its_own_pictures() {
        let (m, _, data) = mail("mail-test-22", vec![]);
        m.save(config()).unwrap();
        three(&m, &data);
        let dir = m.dir(T);
        for f in ["more-5.jpg", "more-6.tmp", "more-notes.txt", "more-.jpg", "more-x.tmp", "more-7.jpg.bak"] { fs::write(dir.join(f), b"x").unwrap() }
        fs::create_dir(dir.join("more-8.jpg")).unwrap();
        std::os::unix::fs::symlink("snapshot.jpg", dir.join("more-9.jpg")).unwrap();
        let there = |names: &[&str]| names.iter().filter(|n| fs::symlink_metadata(dir.join(n)).is_ok()).count();
        let job = data.join(format!("outbox/{T}-a.json"));
        mode(&job, 0);
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert_eq!(there(&["more-5.jpg", "more-6.tmp"]), 2, "may belong to the email that can't be read");
        mode(&job, 0o600);
        // places that aren't visits, or can't be told to be
        let (visits, other) = (data.join("visits"), data.join("other"));
        fs::create_dir(&other).unwrap();
        fs::write(other.join("visit.json"), r#"{"id":5}"#).unwrap();
        for (name, json) in [("notes", Some(r#"{"id":5}"#)), ("007", Some(r#"{"id":7}"#)), ("8", Some(r#"{"id":9}"#)), ("10", Some("damaged")), ("11", Some(r#"{"key":1}"#))] {
            fs::create_dir(visits.join(name)).unwrap();
            if let Some(json) = json { fs::write(visits.join(name).join("visit.json"), json).unwrap() }
            fs::write(visits.join(name).join("more-5.jpg"), b"x").unwrap();
        }
        fs::write(other.join("more-5.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(&other, visits.join("5")).unwrap();
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert_eq!(there(&["more-5.jpg", "more-6.tmp"]), 0);
        for name in ["notes", "007", "8", "10", "11", "5"] { assert!(visits.join(name).join("more-5.jpg").exists(), "{name}") }
        // the visit's directory is replaced by a link before its email is dropped
        fs::rename(&dir, data.join("moved")).unwrap();
        std::os::unix::fs::symlink(data.join("moved"), &dir).unwrap();
        m.save(Config { enabled: false, ..config() }).unwrap();
        assert!(files(&m) == 0 && dir.join(more_picture(T + 60_000)).exists());
        fs::remove_file(&dir).unwrap();
        fs::rename(data.join("moved"), &dir).unwrap();
        assert_eq!(there(&["more-notes.txt", "more-.jpg", "more-x.tmp", "more-7.jpg.bak", "more-8.jpg", "more-9.jpg", &more_picture(T + 60_000)]), 7);
    }

    /// A visit from this version, as stored by `Store`.
    fn new_visit(data: &Path, id: i64, start: i64) {
        visit(data, id);
        fs::write(data.join("visits").join(id.to_string()).join("visit.json"), format!(r#"{{"id":{id},"start":{start},"end":null,"people":1,"clip_seconds":null}}"#)).unwrap();
    }

    #[test]
    fn visits_with_the_same_start_have_their_own_emails() {
        let (m, sent, data) = mail("mail-test-24", vec![Failure::Later("offline".into())]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        let ids = [NEW_IDS + 7, NEW_IDS + 8];
        for id in ids {
            new_visit(&data, id, T);
            clip(&m.dir(id).join("clip.mp4"));
            assert!(m.arrived(id).unwrap());
            m.clip_ready(id).unwrap();
            m.more(id, T + 60_000, 2, b"second").unwrap();
        }
        assert!(files(&m) == 6 && m.send_next(T + 70_000).is_err());
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(kinds(&m).len() == 6 && fs::read_to_string(data.join("last-alert")).unwrap() == T.to_string());
        // deleting one leaves the other's
        fs::remove_file(m.dir(ids[0]).join("visit.json")).unwrap();
        while m.send_next(T + 70_000).unwrap() {}
        let sent = sent.lock().unwrap();
        assert!(sent.len() == 3 && files(&m) == 0 && sent[0].contains("4:19 AM") && sent[0].contains("2026-12-22-041916.jpg"), "{}", sent[0]);
        // the gap and the time after which nothing is sent go by the start, too
        drop(sent);
        m.save(config()).unwrap();
        new_visit(&data, NEW_IDS + 1, T + 14 * 60_000);
        new_visit(&data, NEW_IDS, T + 15 * 60_000);
        assert!(!m.arrived(NEW_IDS + 1).unwrap() && m.arrived(NEW_IDS).unwrap());
        assert!(m.send_next(T + 15 * 60_000 + GIVE_UP_MS + 1).unwrap() && files(&m) == 0);
        // the name and the visit fit, but the visit began at another time
        m.save(Config { gap: 0, ..config() }).unwrap();
        m.queue(&mut m.state.lock().unwrap(), NEW_IDS, T, Kind::Arrival).unwrap();
        assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0);
    }

    #[test]
    fn a_cancellation_waits_for_an_email_that_was_allowed() {
        use std::sync::mpsc::channel;
        let data = crate::test_dir().join("mail-test-25");
        for delete in [true, false] {
            for skip in 0..3 {
                let _ = fs::remove_dir_all(&data);
                let (tell, allowed) = channel();
                let (go_on, wait) = channel::<()>();
                let (tell, wait, log) = (Mutex::new(tell), Mutex::new(wait), Arc::new(Mutex::new(vec![])));
                let (l, shared) = (log.clone(), Arc::<Shared>::default());
                let m = Mail::with_shared(&data, shared.clone(), Box::new(move |_, _, turn| {
                    assert!(turn.allowed());
                    tell.lock().unwrap().send(()).unwrap();
                    wait.lock().unwrap().recv().unwrap();
                    l.lock().unwrap().push("sending");
                    turn.enter();
                    // the network, which nobody has to wait for
                    wait.lock().unwrap().recv().unwrap();
                    Err(Failure::Later("offline".into()))
                })).unwrap();
                m.save(config()).unwrap();
                three(&m, &data);
                clip(&m.dir(T).join("clip.mp4"));
                for j in m.outbox().unwrap().jobs.iter().enumerate().filter(|(i, _)| *i != skip).map(|(_, j)| j) { m.done(&mut m.state.lock().unwrap(), j) }
                std::thread::scope(|t| {
                    let worker = t.spawn(|| m.send_next(T + 70_000).is_err());
                    allowed.recv().unwrap();
                    let canceller = t.spawn(|| {
                        if delete {
                            // as in `Store::delete`
                            while shared.remove(T, || fs::remove_file(m.dir(T).join("visit.json")).unwrap()).is_none() { shared.settle() }
                        } else { m.save(Config { enabled: false, ..config() }).unwrap() }
                        log.lock().unwrap().push("cancelled");
                    });
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!canceller.is_finished());
                    go_on.send(()).unwrap();
                    canceller.join().unwrap();
                    assert_eq!(*log.lock().unwrap(), ["sending", "cancelled"]);
                    go_on.send(()).unwrap();
                    assert!(worker.join().unwrap());
                });
                assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0, "not tried again");
            }
        }
    }

    #[test]
    fn a_clip_in_doubt_is_not_sent() {
        let (m, sent, data) = mail("mail-test-26", vec![]);
        m.save(config()).unwrap();
        let id = NEW_IDS + 3;
        new_visit(&data, id, T);
        clip(&m.dir(id).join("clip.mp4"));
        m.arrived(id).unwrap();
        assert!(m.send_next(T + 20_000).unwrap());
        // whatever visit.json says
        for json in [r#""end":null"#, r#""end":9,"saving":true"#, r#""end":9,"saving":false,"clip_seconds":0.1"#] {
            fs::write(m.dir(id).join("visit.json"), format!(r#"{{"id":{id},"start":{T},{json}}}"#)).unwrap();
            m.shared.set_pending(id, true);
            m.clip_ready(id).unwrap();
            assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 1);
        }
        // it gets into doubt while the camera connects to Gmail
        m.shared.set_pending(id, false);
        let shared = m.shared.clone();
        let m = Mail::with_shared(&data, m.shared, Box::new(move |_, _, turn| { shared.set_pending(id, true); assert!(!turn.allowed()); Ok(false) })).unwrap();
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 1);
        // only the part that is safe, which is less than there is
        let size = fs::metadata(m.dir(id).join("clip.mp4")).unwrap().len();
        fs::OpenOptions::new().append(true).open(m.dir(id).join("clip.mp4")).unwrap().write_all(b"not on the disk yet").unwrap();
        m.shared.set_early(id, Some(size));
        let log = sent.clone();
        let m = Mail::with_shared(&data, m.shared, Box::new(move |_, l, turn| { assert!(turn.allowed()); turn.enter(); log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap()); Ok(true) })).unwrap();
        assert!(m.send_next(T + 20_000).unwrap() && files(&m) == 0 && sent.lock().unwrap()[1].contains("Clip from the room"));
    }

    #[test]
    fn notes_what_was_sent_until_it_is_certain() {
        let (m, sent, data) = mail("mail-test-27", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1] { visit(&data, id); m.arrived(id).unwrap(); }
        let outbox = data.join("outbox");
        let file = |id: i64| outbox.join(format!("{id}-a.json"));
        // the name can be removed, but nobody can tell whether that reached the disk
        mode(&outbox, 0o300);
        let first = m.outbox();
        assert!(first.is_err());
        let j = Job { visit: T, at: T, kind: Kind::Arrival, from: config().from, to: config().to, permit: 1, key: 0, done: false };
        m.done(&mut m.state.lock().unwrap(), &j);
        assert!(!file(T).exists() && m.state.lock().unwrap().done.len() == 1);
        // the directory still can't be listed, so nothing is sent, but this goes on
        assert!(m.send_next(T + 20_000).is_err() && m.state.lock().unwrap().done.len() == 1);
        mode(&outbox, 0o700);
        m.forget_all(&mut m.state.lock().unwrap());
        assert!(m.state.lock().unwrap().done.is_empty());
        // a restart with a note that may not have reached the disk
        fs::write(file(T + 1), serde_json::to_vec(&Job { visit: T + 1, at: T + 1, done: true, ..j }).unwrap()).unwrap();
        mode(&outbox, 0o500);
        let m = Mail::with_sender(&data, m.send).unwrap();
        assert!(m.state.lock().unwrap().done.values().all(|d| d.noted) && m.state.lock().unwrap().done.len() == 1);
        assert!(!m.send_next(T + 20_000).unwrap() && sent.lock().unwrap().is_empty());
        mode(&outbox, 0o700);
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 0 && sent.lock().unwrap().is_empty());
    }

    #[test]
    fn knows_its_own_files() {
        for (name, is) in [("5-a.json", Some(false)), ("5-c.tmp", Some(true)), ("5-b", Some(false)), ("5-c12", Some(false)), ("5-77-a.json", Some(false)), ("5-77-c.tmp", Some(true)), ("5-77-b", None), ("5-x-a.json", None), ("5--a.json", None), ("2026-notes.txt", None), ("2026-notes", None),
            ("5-d.json", None), ("5-a.json.bak", None), ("5-a.txt", None), ("-a.json", None), ("+5-a.json", None), ("5-c12.json", None), ("other.tmp", None), ("5-", None)] {
            assert_eq!(queue_file(name), is, "{name}");
        }
    }

    #[test]
    fn sorts_out_failures() {
        let code = |s: &str| { let (code, _) = (s, ()); lettre::transport::smtp::response::Response::new(
            Code::new(match &code[..1] { "4" => Severity::TransientNegativeCompletion, _ => Severity::PermanentNegativeCompletion },
                match &code[1..2] { "3" => Category::Unspecified3, "5" => Category::MailSystem, _ => Category::Connections }, lettre::transport::smtp::response::Detail::Five), vec![]).code() };
        assert!(matches!(failure(Some(code("535")), ""), Failure::Later(e) if e.contains("app password")));
        assert!(matches!(failure(Some(code("555")), ""), Failure::Refused(_)));
        assert!(matches!(failure(Some(code("425")), ""), Failure::Later(_)));
        assert!(matches!(failure(None, ""), Failure::Later(_)));
        assert_eq!([1, 2, 5, 6, 99].map(|n| retry_after(n).as_secs() / 60), [1, 2, 16, 30, 30]);
    }
}
