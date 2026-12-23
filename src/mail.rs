//! Email alerts through Gmail. Alerts wait in a directory until they are
//! sent, so they survive network failures and restarts.

use crate::{Result, files::{FileId, Folder, Mark, Replaced, Stamp, in_place, sync_dir, write_atomic}, ids::NEW_IDS, mp4, pipeline::now_ms, shared::{Clip, Known, Shared}, visits::Visit};
use lettre::{
    Message, SmtpTransport,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{SUBMISSIONS_PORT, authentication::{Credentials, Mechanism}, client::{SmtpConnection, TlsParameters}, extension::ClientId, response::{Category, Code, Severity}},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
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
/// How often to try again what couldn't be written.
const AGAIN: Duration = Duration::from_secs(20);
/// Instead of a visit, for an email that isn't about one.
const NO_VISIT: i64 = -1;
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
    /// Also tell when the camera sees nothing for minutes.
    pub covered: bool,
    /// Minutes between two visits that are both reported, and between two
    /// reports that the camera sees nothing.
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
        Self { enabled: false, from: String::new(), to: vec![], clip: true, more: true, covered: true, gap: 15, timezone: "UTC".into(), password: String::new(), revision: 0, permits: [0; 3] }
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

    fn warns(&self) -> bool { self.enabled && self.covered }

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
    /// Dealt with, but something of it is still to be removed.
    #[serde(default)]
    done: bool,
    /// The picture that was made only for this email. The default if that failed,
    /// `None` from older versions, which didn't note it.
    #[serde(default)]
    picture: Option<Mark>,
}

/// What to do with a waiting email.
#[derive(Debug, PartialEq)]
enum Fate {
    Send,
    /// Was sent, isn't wanted any more, or its visit was deleted.
    Drop,
    /// Its clip isn't safely stored yet, or the store doesn't know the visit yet.
    Later,
    /// Its visit can't be read right now, or isn't the one the email is about.
    Unknown(String),
}

/// The camera sees nothing. Only kept in memory: after a restart that is
/// noticed again.
#[derive(Clone, PartialEq)]
struct Notice { since: i64, /** When it could see again. */ until: Option<i64>, queued: Instant }

#[derive(Clone, Serialize, Deserialize)]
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

/// The last word on an email. Ask right before sending. After a yes, a
/// cancellation waits until the attempt is over, however it ends.
type Turn<'a> = &'a dyn Fn() -> bool;

/// Also if sending panics.
struct Ended<'a>(&'a Shared);
impl Drop for Ended<'_> { fn drop(&mut self) { self.0.ended() } }

/// Returns false without sending the email if that isn't allowed.
type Send = Box<dyn Fn(&Config, &Letter, Turn) -> std::result::Result<bool, Failure> + std::marker::Send + Sync>;

/// The files of waiting emails.
#[derive(Default)]
struct Outbox {
    jobs: Vec<Job>,
    done: Vec<Job>,
    /// Can't be read right now.
    unreadable: Option<String>,
    /// Look like ours, but don't say reliably what to send to whom.
    unverified: Vec<(PathBuf, Name)>,
    /// Left by an interruption; such an email was never queued.
    unfinished: Vec<PathBuf>,
}

/// Something about the files, not the network, keeps an email waiting.
#[derive(Debug)]
struct Stuck(String);
impl std::fmt::Display for Stuck {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "Emails are waiting because of a problem with the storage: {}", self.0) }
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
    /// Emails whose files couldn't be written so far, and when to try again.
    unqueued: (Vec<Job>, Option<Instant>),
    /// What couldn't be noted with the visits.
    reports: HashMap<i64, Reported>,
    /// The last visit that was reported, if its file couldn't be written.
    last: Option<i64>,
    /// The settings are in effect, but the file may not survive a power cut.
    unsynced: bool,
    /// Waits to be sent.
    notice: Option<Notice>,
    /// When the last one was queued.
    noticed: Option<Instant>,
}

struct Done {
    job: Job,
    /// The file says so too, so that this isn't forgotten.
    noted: bool,
}

/// What was read for an email, to see whether it is still the same later.
struct Source { folder: FileId, file: Option<Named>, /** For a finished clip: the version that was checked. */ clip: Option<Stamp> }

impl Source {
    fn unchanged(&self, visits: &Path, visit: i64) -> bool {
        let same = || -> Result<bool> {
            let Some(folder) = Folder::open(visits, visit)? else { return Ok(false) };
            Ok(folder.id()? == self.folder && match &self.file { None => true, Some((name, id)) => {
                let now = Stamp::of(&folder.file(name)?)?;
                now.id == *id && self.clip.is_none_or(|c| c == now)
            } })
        };
        same().unwrap_or(false)
    }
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
    fn with_sender(data: &Path, send: Send) -> Result<Self> { Self::with_shared(data, Shared::trusting().into(), send) }

    fn with_shared(data: &Path, shared: Arc<Shared>, send: Send) -> Result<Self> {
        fs::create_dir_all(data.join("outbox"))?;
        let (config, saved) = match fs::read(data.join("email.json")) {
            Ok(b) => (serde_json::from_slice(&b)?, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), false),
            Err(e) => return Err(e.into()),
        };
        let mail = Self { data: data.into(), state: Mutex::new(State { config, saved, status: Status::default(), retry: false, done: HashMap::new(), unqueued: Default::default(), reports: HashMap::new(), last: None, unsynced: false, notice: None, noticed: None }), changed: Condvar::new(), shared, send };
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
        serde_json::json!({ "revision": revision, "saved": s.saved, "config": config, "has_password": has_password, "waiting": self.outbox().map_or(0, |o| o.jobs.iter().chain(&s.unqueued.0).filter(|j| self.fate(&s, j) != Fate::Drop).count()) + usize::from(s.notice.is_some()), "status": s.status })
    }

    /// Saves an edit of the settings with this revision. Returns false, and
    /// changes nothing, if they have changed since. Waits for an email that is
    /// being sent if this cancels it. After an `Unsynced` error the edit is in
    /// effect all the same.
    pub fn edit(&self, revision: u64, new: Config) -> Result<bool> {
        let mut s = self.state.lock().unwrap();
        // what happened to the last change has to be certain first
        self.settle_config(&mut s)?;
        if s.config.revision != revision { return Ok(false) }
        let before = (s.config.permits, s.config.warns());
        let saved = self.replace(&mut s, new);
        if !in_place(&saved) { return saved.map(|_| true) }
        let cancels = (s.config.permits, s.config.warns()) != before;
        drop(s);
        // others needn't wait for this
        if cancels { self.shared.settle(None) }
        if let Err(e) = self.cancel(&mut self.state.lock().unwrap()) { eprintln!("email: can't look for cancelled emails: {e}") }
        saved.map(|_| true)
    }

    #[cfg(test)]
    pub fn save(&self, new: Config) -> Result<()> {
        let revision = self.state.lock().unwrap().config.revision;
        self.edit(revision, new).map(|ok| assert!(ok))
    }

    /// An empty password keeps the old one, but only for the same account.
    fn replace(&self, s: &mut State, mut new: Config) -> Result<()> {
        new.from = new.from.trim().to_string();
        // Google shows app passwords in groups of four
        new.password.retain(|c| !c.is_whitespace());
        if new.password.is_empty() && new.from == s.config.from { new.password.clone_from(&s.config.password) }
        new.check()?;
        new.follow(&s.config);
        // this also cancels what is no longer wanted; the rest is tidying
        let r = self.write_config(&new);
        if !in_place(&r) { return r }
        if !new.warns() || (&new.from, &new.to) != (&s.config.from, &s.config.to) { s.notice = None }
        (s.config, s.saved, s.unsynced) = (new, true, r.is_err());
        s.status.error = None;
        s.retry = true;
        self.changed.notify_all();
        r
    }

    fn write_config(&self, c: &Config) -> Result<()> { write_atomic(&self.data.join("email.json"), &serde_json::to_vec_pretty(c)?) }

    /// Makes sure that the file has what is in effect. Until then, nothing is sent.
    fn settle_config(&self, s: &mut State) -> Result<()> {
        if s.unsynced { self.write_config(&s.config)?; s.unsynced = false }
        Ok(())
    }

    /// Sends a test email right away, if it is certain what the settings are.
    pub fn test(&self) -> Result<()> {
        let config = {
            let mut s = self.state.lock().unwrap();
            self.settle_config(&mut s).map_err(|e| format!("No test was sent, because the settings can't be saved for good yet. Try again later. ({e})"))?;
            s.config.clone()
        };
        if config.from.is_empty() || config.to.is_empty() || config.password.is_empty() {
            return Err("Save a Gmail address, an app password and a recipient first".into());
        }
        let text = "This is a test from your room camera. Email alerts can reach you.";
        let message = compose(&config, "Room camera test", text, None)?;
        let same = || { let s = self.state.lock().unwrap(); !s.unsynced && s.config.revision == config.revision };
        match (self.send)(&config, &message.into(), &same) {
            Ok(true) => Ok(()),
            Ok(false) => Err("No test was sent, because the settings were changed just now. Try again.".into()),
            Err(Failure::Later(e) | Failure::Refused(e)) => Err(e.into()),
        }
    }

    /// The camera has seen nothing since then. Returns false if that isn't
    /// reported now, because nobody wants it or the last report is too recent.
    pub fn covered(&self, since: i64) -> bool {
        let mut s = self.state.lock().unwrap();
        let gap = Duration::from_secs(u64::from(s.config.gap) * 60);
        if !s.config.warns() || s.noticed.is_some_and(|t| t.elapsed() < gap) { return false }
        s.noticed = Some(Instant::now());
        s.notice = Some(Notice { since, until: None, queued: Instant::now() });
        self.changed.notify_all();
        true
    }

    /// Since when the waiting report says that nothing is seen, and until when.
    #[cfg(test)]
    pub fn notice(&self) -> Option<(i64, Option<i64>)> { self.state.lock().unwrap().notice.as_ref().map(|n| (n.since, n.until)) }

    /// It can see again. The report says so if it is still waiting.
    pub fn uncovered(&self, now: i64) {
        if let Some(n) = &mut self.state.lock().unwrap().notice { n.until.get_or_insert(now); }
    }

    /// Someone came in. Queues the alert unless the last one was too recent;
    /// returns whether it did. Storage problems don't stop it, only its waiting
    /// or a clip may get lost in a restart then.
    pub fn arrived(&self, visit: i64) -> Result<bool> {
        let mut s = self.state.lock().unwrap();
        if !s.config.enabled { return Ok(false) }
        let Some((folder, v)) = self.visit(visit)? else { return Ok(false) };
        let last_file = self.data.join("last-alert");
        let last = s.last.or_else(|| fs::read_to_string(&last_file).ok()?.trim().parse().ok());
        // a last alert in the future means that the clock was wrong
        if last.is_some_and(|l| (0..i64::from(s.config.gap) * 60_000).contains(&(v.start - l))) { return Ok(false) }
        s.last = Some(v.start);
        if let Err(e) = write_atomic(&last_file, v.start.to_string().as_bytes()) { eprintln!("email: can't save {}: {e}", last_file.display()) }
        let r = Reported { from: s.config.from.clone(), to: s.config.to.clone(), clip: !s.config.clip, permit: Kind::Clip.permit(&s.config) };
        if let Err(e) = write_reported(&folder, &r) {
            eprintln!("email: can't note that visit {visit} was reported: {e}");
            s.reports.insert(visit, r);
        }
        let job = self.job(&s, &v, v.start, Kind::Arrival);
        self.queue(&mut s, job);
        Ok(true)
    }

    /// The first seconds of a visit's clip are on disk. Asking again is
    /// harmless, and needed after an error.
    ///
    /// The note with the visit says whether this was done. It only says so once
    /// the email surely waits, and before that is removed again it surely says
    /// so (see `clear`). So wherever this is interrupted, the clip is sent, once.
    pub fn clip_ready(&self, visit: i64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        let Some((folder, v)) = self.visit(visit)? else { s.reports.remove(&visit); return Ok(()) };
        let Some(r) = reported(&s, &folder, visit)? else { return Ok(()) };
        let r = r.map_err(|e| format!("{REPORTED} of visit {visit}: {e}"))?;
        let c = &s.config;
        if r.clip || !c.enabled || !c.clip || r.permit != Kind::Clip.permit(c) || (&r.from, &r.to) != (&c.from, &c.to) { return Ok(()) }
        let job = self.job(&s, &v, v.start, Kind::Clip);
        let file = self.job_file(&job);
        // was sent, or isn't wanted any more
        if s.done.contains_key(&file) { return Ok(()) }
        match fs::read(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            // waits already, but it may not have been certain that it lasts
            Ok(b) if serde_json::from_slice::<Job>(&b).is_ok_and(|j| !j.done) => {}
            Ok(_) => return Ok(()),
        }
        self.write_job(&mut s, &job)?;
        write_reported(&folder, &Reported { clip: true, ..r })?;
        s.reports.remove(&visit);
        Ok(())
    }

    /// Queues clips that were ready, or repaired, but not queued so far.
    /// Returns whether nothing is left to try again.
    pub fn resume(&self, visits: &[Visit], now: i64) -> bool {
        let mut all = true;
        for v in visits.iter().filter(|v| v.end.is_some() && !v.saving && v.clip_seconds.is_some() && now - v.start <= GIVE_UP_MS) {
            if let Err(e) = self.clip_ready(v.id) { eprintln!("can't queue the clip of visit {}: {e}", v.id); all = false }
        }
        all
    }

    pub fn wants_more(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.config.enabled && s.config.more
    }

    /// More people came in at `at`. The gap between visits doesn't matter here.
    pub fn more(&self, visit: i64, at: i64, people: usize, jpeg: &[u8]) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        if !(s.config.enabled && s.config.more) { return Ok(()) }
        let Some((folder, v)) = self.visit(visit)? else { return Ok(()) };
        // the clock may have been set back to a time that another email has
        let taken = |at| { let f = self.outbox_file(visit, at, Kind::More(people)); f.exists() || s.unqueued.0.iter().any(|j| self.job_file(j) == f) };
        let at = (at..).find(|at| !taken(*at)).unwrap_or(at);
        // kept with the visit, so that it is deleted with it
        let name = more_picture(at);
        let made = write_atomic(&folder.path().join(&name), jpeg);
        if let Err(e) = &made { eprintln!("email: can't save {name} of visit {visit}: {e}") }
        let picture = if in_place(&made) { folder.file(&name).and_then(|f| Mark::of(&f)).unwrap_or_default() } else { Mark::default() };
        let job = Job { picture: Some(picture), ..self.job(&s, &v, at, Kind::More(people)) };
        self.queue(&mut s, job);
        Ok(())
    }

    fn visits(&self) -> PathBuf { self.data.join("visits") }

    /// A visit, unless something else is in the place of its directory.
    fn visit(&self, id: i64) -> Result<Option<(Folder, Visit)>> { self.visit_as(id, self.shared.known(id).folder) }

    fn visit_as(&self, id: i64, folder: Option<FileId>) -> Result<Option<(Folder, Visit)>> {
        Visit::read(&self.visits(), id)?.map(|(f, v)| Ok((f.bound(folder)?, v))).transpose()
    }

    fn job(&self, s: &State, v: &Visit, at: i64, kind: Kind) -> Job {
        let c = &s.config;
        Job { visit: v.id, at, kind, from: c.from.clone(), to: c.to.clone(), permit: kind.permit(c), key: v.key, done: false, picture: None }
    }

    fn write_job(&self, s: &mut State, job: &Job) -> Result<()> {
        let file = self.job_file(job);
        write_atomic(&file, &serde_json::to_vec(job)?)?;
        s.done.remove(&file);
        self.changed.notify_all();
        Ok(())
    }

    /// Call with the state locked, so that the job matches the settings.
    fn queue(&self, s: &mut State, job: Job) {
        if let Err(e) = self.write_job(s, &job) {
            eprintln!("email: can't queue the {:?} email for visit {}, trying again: {e}", job.kind, job.visit);
            s.unqueued.0.push(job);
            s.unqueued.1 = Some(Instant::now() + AGAIN);
        }
    }

    /// Tries again to queue what couldn't be written.
    fn requeue(&self, s: &mut State) {
        if s.unqueued.1.is_none_or(|t| Instant::now() < t) { return }
        for job in std::mem::take(&mut s.unqueued).0 {
            if self.fate(s, &job) == Fate::Drop { continue }
            if self.write_job(s, &job).is_err() { s.unqueued.0.push(job); s.unqueued.1 = Some(Instant::now() + AGAIN) }
        }
    }

    fn job_file(&self, j: &Job) -> PathBuf { self.outbox_file(j.visit, j.at, j.kind) }

    fn outbox_file(&self, visit: i64, at: i64, kind: Kind) -> PathBuf {
        // a and b sort the arrival before the clip
        let kind = match kind { Kind::Arrival => 'a', Kind::Clip => 'b', Kind::More(_) => 'c' };
        self.data.join("outbox").join(if visit < NEW_IDS { format!("{at}-{kind}.json") } else { format!("{at}-{visit}-{kind}.json") })
    }

    /// A job may be sent if it wasn't sent yet, still goes to the same people,
    /// they wanted it all the time, and its visit wasn't deleted.
    fn fate(&self, s: &State, j: &Job) -> Fate { self.fate_with(s, j, self.shared.known(j.visit)) }

    fn fate_with(&self, s: &State, j: &Job, known: Known) -> Fate {
        let c = &s.config;
        let wanted = match j.kind { Kind::Arrival => true, Kind::Clip => c.clip, Kind::More(_) => c.more };
        if s.done.contains_key(&self.job_file(j)) || !c.enabled || !wanted || j.permit != j.kind.permit(c) || (&j.from, &j.to) != (&c.from, &c.to) { return Fate::Drop }
        let v = match self.visit_as(j.visit, known.folder) {
            Ok(Some((_, v))) => v,
            Ok(None) => return Fate::Drop,
            Err(e) => return Fate::Unknown(e.to_string()),
        };
        if let Err(e) = belongs(j, &v) { return Fate::Unknown(e.to_string()) }
        match known.clip {
            Clip::Unknown => Fate::Later,
            _ if j.kind != Kind::Clip => Fate::Send,
            // the first seconds may be sent while the clip goes on
            Clip::Early(_) => Fate::Send,
            Clip::Pending => Fate::Later,
            _ if v.end.is_some() && v.saving => Fate::Later,
            _ if v.end.is_some() && v.clip_seconds.is_none() => Fate::Drop,
            // the store looks at all of it soon
            Clip::Stored => Fate::Later,
            Clip::Checked(_) => Fate::Send,
        }
    }

    /// Only counts files whose name and visit fit what is in them.
    fn outbox(&self) -> Result<Outbox> {
        let mut paths = fs::read_dir(self.data.join("outbox"))?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        let mut o = Outbox::default();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let Some(name) = Name::read(&name) else { continue };
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) { continue }
            if name.unfinished { o.unfinished.push(path); continue }
            match fs::read(&path) {
                Ok(b) => match serde_json::from_slice::<Job>(&b) {
                    Ok(j) if self.job_file(&j) == path && (matches!(j.kind, Kind::More(_)) || j.visit == j.at || j.visit >= NEW_IDS) => if j.done { o.done.push(j) } else { o.jobs.push(j) },
                    _ => o.unverified.push((path, name)),
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => o.unreadable = Some(format!("{}: {e}", path.display())),
            }
        }
        Ok(o)
    }

    /// Forgets a job that was sent or won't be. It isn't sent again even if its
    /// file can't be removed.
    fn done(&self, s: &mut State, j: &Job) {
        let file = self.job_file(j);
        s.unqueued.0.retain(|j| self.job_file(j) != file);
        s.done.insert(file.clone(), Done { job: j.clone(), noted: j.done });
        if let Err(e) = self.forget(s, &file) { eprintln!("email: can't remove {}: {e}", file.display()) }
    }

    /// Tries to make sure that a restart won't find this job, or finds that it
    /// was dealt with. Until its file is gone, each pass tries again.
    fn forget(&self, s: &mut State, file: &Path) -> Result<()> {
        let Some(job) = s.done.get(file).map(|d| d.job.clone()) else { return Ok(()) };
        // the file comes last, as nothing else tells the next start what is left to do
        let gone = self.clear(s, &job, file).and_then(|_| { remove(file)?; Ok(sync_dir(&self.data.join("outbox"))?) });
        if let Err(e) = gone {
            note(s, file).map_err(|also| format!("{e}; nor change it: {also}"))?;
            return Err(e);
        }
        s.done.remove(file);
        Ok(())
    }

    /// Does what has to be done before a job's file may go.
    fn clear(&self, s: &mut State, j: &Job, file: &Path) -> Result<()> {
        match j.kind {
            Kind::Arrival => Ok(()),
            Kind::Clip => self.settle_report(s, j.visit, Some(j)),
            Kind::More(_) => {
                let Some(folder) = self.owner(j)? else { return Ok(()) };
                // so that an interruption doesn't lead to another email, without the picture
                note(s, file)?;
                folder.remove_own(&more_picture(j.at), |f| is_picture(f, j.picture))
            }
        }
    }

    /// Makes sure that the visit's note can't queue its clip again, now that it
    /// was dealt with. `j` is the email, if that is known.
    fn settle_report(&self, s: &mut State, visit: i64, j: Option<&Job>) -> Result<()> {
        // cancelled for good, whatever the note says
        if j.is_some_and(|j| j.permit != j.kind.permit(&s.config)) { return Ok(()) }
        let Some((folder, v)) = self.visit(visit)? else { s.reports.remove(&visit); return Ok(()) };
        // then the note isn't about this email either
        if j.is_some_and(|j| belongs(j, &v).is_err()) { return Ok(()) }
        let Some(r) = reported(s, &folder, visit)? else { return Ok(()) };
        // if it is damaged, only this still matters. Written in any case, as an earlier try may not last.
        let r = r.unwrap_or(Reported { from: String::new(), to: vec![], clip: true, permit: 0 });
        write_reported(&folder, &Reported { clip: true, ..r })?;
        s.reports.remove(&visit);
        Ok(())
    }

    /// Where the picture is that was made only for this email. `None` if there
    /// is none. Fails unless it certainly belongs to the email.
    fn owner(&self, j: &Job) -> Result<Option<Folder>> {
        let name = more_picture(j.at);
        let Some(folder) = Folder::open(&self.visits(), j.visit)? else { return Ok(None) };
        // may have been put aside to be removed
        let there = |name: &str| match folder.file(name) { Err(e) if e.kind() == ErrorKind::NotFound => Ok(None), f => f.map(Some) };
        let Some(file) = there(&name)?.or(there(&format!("{name}~"))?) else { return Ok(None) };
        let Some((folder, v)) = self.visit(j.visit)? else { return Ok(None) };
        belongs(j, &v)?;
        if !is_picture(&file, j.picture) { return Err(Replaced(format!("{name} of visit {} isn't the picture of the email", j.visit)).into()) }
        Ok(Some(folder))
    }

    /// Older versions didn't note which picture an email has. Until that email is
    /// dealt with, it is the one that is there.
    fn adopt(&self, s: &mut State, j: &mut Job) {
        if !matches!(j.kind, Kind::More(_)) || j.picture.is_some() || s.done.contains_key(&self.job_file(j)) { return }
        let picture = || -> Result<Mark> {
            let Some((folder, v)) = self.visit(j.visit)? else { return Ok(Mark::default()) };
            belongs(j, &v)?;
            match folder.file(&more_picture(j.at)) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(Mark::default()),
                f => Ok(Mark::of(&f?)?),
            }
        };
        let Ok(picture) = picture() else { return };
        j.picture = Some(picture);
        if let Err(e) = self.write_job(s, j) { eprintln!("email: can't note the picture of an email for visit {}: {e}", j.visit) }
    }

    fn forget_all(&self, s: &mut State) {
        for f in s.done.keys().cloned().collect::<Vec<_>>() { let _ = self.forget(s, &f); }
    }

    /// Removes jobs that were sent or may no longer be. Returns the others,
    /// also those whose visit can't be read.
    fn cancel(&self, s: &mut State) -> Result<Outbox> {
        // even if the rest fails
        self.forget_all(s);
        self.requeue(s);
        let mut o = self.outbox()?;
        // from before the last start
        for j in &o.done { if !s.done.contains_key(&self.job_file(j)) { self.done(s, j) } }
        for j in &mut o.jobs { self.adopt(s, j) }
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
        for f in &o.unfinished { remove(f)? }
        // may hold a password
        remove(&self.data.join("email.tmp"))?;
        let left = {
            let mut s = self.state.lock().unwrap();
            let mut left = self.cancel(&mut s)?;
            // their files are still there because of a picture, or can't be removed
            left.jobs.extend(s.done.values().map(|d| d.job.clone()));
            left
        };
        // What a damaged job was about is only known from its name, so a picture
        // that it may have been for stays, and the job as long as that is there.
        let mut kept = vec![];
        for (file, name) in &o.unverified {
            let visits = match name.visit { Some(v) => vec![v], None => self.visit_ids()? };
            let picture = |v| Folder::open(&self.visits(), v).map(|f| f.is_some_and(|f| !f.file(&more_picture(name.at)).is_err_and(|e| e.kind() == ErrorKind::NotFound))).unwrap_or(true);
            if name.kind == 'c' && visits.iter().copied().any(picture) { kept.push(name); continue }
            // it may have been sent, so the visit mustn't queue it again
            if name.kind == 'b' {
                let visit = name.visit.unwrap_or(name.at);
                if let Err(e) = self.settle_report(&mut self.state.lock().unwrap(), visit, None) { eprintln!("email: can't note that the clip of visit {visit} was dealt with: {e}"); continue }
            }
            remove(file)?
        }
        if left.unreadable.is_some() { return Ok(o.unverified.len()) }
        // pictures whose email was sent or never queued
        for id in self.visit_ids()? {
            let Ok(Some((folder, _))) = self.visit(id) else { continue };
            for name in folder.names()? {
                let Some(at) = picture_time(&name) else { continue };
                let needed = left.jobs.iter().any(|j| (j.visit, j.at) == (id, at)) || kept.iter().any(|n| n.at == at && n.visit.is_none_or(|v| v == id));
                if !needed && let Err(e) = folder.remove(&name) { eprintln!("email: can't remove {name} of visit {id}: {e}") }
            }
        }
        Ok(o.unverified.len())
    }

    fn visit_ids(&self) -> Result<Vec<i64>> {
        let entries = match fs::read_dir(self.visits()) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            r => r?,
        };
        let names = entries.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<Result<Vec<_>>>()?;
        Ok(names.iter().filter_map(|n| n.parse::<i64>().ok().filter(|id| id.to_string() == *n)).collect())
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
                    if e.is::<Stuck>() { Duration::from_secs(10) } else { failures += 1; retry_after(failures) }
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

    /// Sends the report that the camera sees nothing. False if none is waiting.
    fn send_notice(&self) -> Result<bool> {
        let (config, notice) = {
            let mut s = self.state.lock().unwrap();
            if s.notice.as_ref().is_some_and(|n| n.queued.elapsed() > Duration::from_millis(GIVE_UP_MS as u64)) {
                eprintln!("email: gave up on telling that the camera sees nothing after two days");
                s.notice = None;
            }
            let Some(n) = s.notice.clone() else { return Ok(false) };
            (s.config.clone(), n)
        };
        let result = {
            let _ended = Ended(&self.shared);
            covered_message(&config, &notice).map_err(|e| Failure::Refused(e.to_string())).and_then(|m| (self.send)(&config, &m.into(), &|| {
                let s = self.state.lock().unwrap();
                self.shared.allow(NO_VISIT, |_| !s.unsynced && s.config.revision == config.revision && s.notice.as_ref() == Some(&notice))
            }))
        };
        let mut s = self.state.lock().unwrap();
        match result {
            // the settings or the notice have changed
            Ok(false) => return Ok(true),
            Ok(true) => s.status = Status { last_sent: Some(now_ms()), error: None },
            Err(Failure::Refused(e)) => {
                eprintln!("email: dropped the report that the camera sees nothing: {e}");
                s.status.error = Some(e);
            }
            Err(Failure::Later(e)) => { s.status.error = Some(e.clone()); return Err(e.into()) }
        }
        s.notice = None;
        Ok(true)
    }

    /// Handles one waiting email. False if there is nothing to do yet.
    fn send_next(&self, now: i64) -> Result<bool> {
        {
            let mut s = self.state.lock().unwrap();
            // a change that got lost in a power cut may have been a cancellation
            if let Err(e) = self.settle_config(&mut s) {
                let e = Stuck(format!("the settings can't be saved for good: {e}"));
                s.status.error = Some(e.to_string());
                return Err(e.into());
            }
        }
        // needs no files, so problems with those don't matter
        if self.send_notice()? { return Ok(true) }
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
            let known = self.shared.known(job.visit);
            match self.fate_with(&self.state.lock().unwrap(), job, known) {
                Fate::Unknown(e) => { problem = Some(e); continue }
                Fate::Later => continue,
                Fate::Send | Fate::Drop => {}
            }
            // Without this, it couldn't be noted that the email was sent.
            if let Err(e) = File::options().write(true).open(self.job_file(job)) {
                if e.kind() != ErrorKind::NotFound { problem = Some(format!("{}: {e}", self.job_file(job).display())) }
                continue;
            }
            let (letter, source): (Letter, _) = match alert(&config, job, &self.visits(), now - job.at > PICTURE_WAIT_MS, known) {
                Ok(Some((m, source))) => (m.into(), source),
                Ok(None) => { self.done(&mut self.state.lock().unwrap(), job); return Ok(true) }
                // the store looks at it again soon
                Err(e) if e.is::<Unchecked>() => continue,
                // others needn't wait for this one
                Err(e) => { problem = Some(e.to_string()); continue }
            };
            // The settings, the visit and its files may change until this is
            // asked, and from then on that waits until the attempt is over.
            let check = || {
                let s = self.state.lock().unwrap();
                self.shared.allow(job.visit, |known| !s.unsynced && self.fate_with(&s, job, known) == Fate::Send && self.job_file(job).exists() && source.unchanged(&self.visits(), job.visit))
            };
            // a corrected password counts, other recipients don't
            let config = self.state.lock().unwrap().config.clone();
            let result = {
                let _ended = Ended(&self.shared);
                (self.send)(&config, &letter, &check)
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

/// The clip isn't the version that the store has looked at.
#[derive(Debug)]
struct Unchecked;
impl std::fmt::Display for Unchecked { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("the clip has changed") } }
impl std::error::Error for Unchecked {}

/// Notes in a job's file that it was dealt with, if that is still there.
fn note(s: &mut State, file: &Path) -> Result<()> {
    let Some(d) = s.done.get_mut(file).filter(|d| !d.noted) else { return Ok(()) };
    if fs::symlink_metadata(file).is_err() { return Ok(()) }
    overwrite(file, &serde_json::to_vec(&Job { done: true, ..d.job.clone() })?)?;
    d.noted = true;
    Ok(())
}

/// Whom a visit was reported to; `None` if it wasn't. The inner error is about
/// what is in the file.
fn reported(s: &State, folder: &Folder, visit: i64) -> Result<Option<serde_json::Result<Reported>>> {
    if let Some(r) = s.reports.get(&visit) { return Ok(Some(Ok(r.clone()))) }
    match folder.read(REPORTED) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_reported(folder: &Folder, r: &Reported) -> Result<()> { write_atomic(&folder.path().join(REPORTED), &serde_json::to_vec(r)?) }

fn is_picture(f: &File, known: Option<Mark>) -> bool { known.is_some_and(|k| Mark::of(f).is_ok_and(|m| m == k)) }

/// Fails if this isn't the visit that the email is about.
fn belongs(j: &Job, v: &Visit) -> Result<()> {
    if v.key == j.key && (matches!(j.kind, Kind::More(_)) || v.start == j.at) { return Ok(()) }
    Err(format!("visit {} isn't the one that an email is about, so that isn't sent", j.visit).into())
}

/// What the name of a file in the outbox says.
#[derive(Debug, PartialEq)]
struct Name { at: i64, visit: Option<i64>, kind: char, /** An interrupted write. */ unfinished: bool }

impl Name {
    /// `None` if it isn't one of ours. Older versions used names without an extension.
    fn read(name: &str) -> Option<Self> {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let (at, rest) = name.split_once('-')?;
        // newer ones also name the visit
        let (visit, rest) = rest.split_once('-').map_or((None, rest), |(v, r)| (Some(v), r));
        let (kind, unfinished) = match rest.split_once('.') {
            Some((kind, "json")) => (kind, false),
            Some((kind, "tmp")) => (kind, true),
            Some(_) => return None,
            None if visit.is_some() => return None,
            None if rest.strip_prefix('c').is_some_and(digits) => ("c", false),
            None => (rest, false),
        };
        if !digits(at) || !visit.is_none_or(digits) || !matches!(kind, "a" | "b" | "c") { return None }
        Some(Self { at: at.parse().ok()?, visit: match visit { Some(v) => Some(v.parse().ok()?), None => None }, kind: kind.chars().next()?, unfinished })
    }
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

/// For which time a picture was made. Also for the name that it has while it is
/// being written.
fn picture_time(name: &str) -> Option<i64> {
    let n = name.strip_prefix("more-")?;
    n.strip_suffix(".jpg").or(n.strip_suffix(".tmp")).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
}

/// A file's name and which one it was then.
type Named = (String, FileId);

/// The first of these pictures that exists, and which one it is. If one can't be
/// read or isn't the right one, that is an error at first, and later the email
/// has to do without.
fn picture(folder: &Folder, names: &[String], late: bool, right: impl Fn(&File) -> bool) -> Result<Option<(Vec<u8>, Named)>> {
    for name in names {
        let read = || -> std::io::Result<_> {
            let mut f = folder.file(name)?;
            if !right(&f) { return Err(std::io::Error::other(format!("{name} isn't the picture of the email"))) }
            let id = Stamp::of(&f)?.id;
            let mut b = vec![];
            f.read_to_end(&mut b)?;
            Ok((b, (name.clone(), id)))
        };
        match read() {
            Ok(p) if !p.0.is_empty() => return Ok(Some(p)),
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
/// `known`: how far the clip can be relied on, and which directory it is in.
fn alert(config: &Config, job: &Job, visits: &Path, late: bool, known: Known) -> Result<Option<(Message, Source)>> {
    let Some((folder, v)) = Visit::read(visits, job.visit)? else { return Ok(None) };
    let folder = folder.bound(known.folder)?;
    belongs(job, &v)?;
    let zone = jiff::tz::TimeZone::get(&config.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let time = jiff::Timestamp::from_millisecond(job.at)?.to_zoned_datetime(zone);
    let day = time.strftime("%A, %B %-d at %-I:%M %p");
    let file = time.strftime("%Y-%m-%d-%H%M%S");
    let with_picture = |subject: String, text: String, names: &[String]| -> Result<_> {
        Ok(match picture(&folder, names, late, |f| !matches!(job.kind, Kind::More(_)) || is_picture(f, job.picture))? {
            Some((jpeg, source)) => (subject, text, Some(Attachment::new(format!("{file}.jpg")).body(jpeg, ContentType::parse("image/jpeg")?)), Some(source)),
            None => (subject, text + " There is no picture of it.", None, None),
        })
    };
    let mut version = None;
    let (subject, text, attachment, source) = match job.kind {
        Kind::More(people) => with_picture(format!("Another person came in, {people} people now"),
            format!("Your room camera saw {people} people on {day}."), &[more_picture(job.at)])?,
        // the copy with boxes, if there is one
        Kind::Arrival => with_picture("Someone is in the room".into(), format!("Your room camera saw someone on {day}."), &["alert.jpg", "snapshot.jpg"].map(String::from))?,
        Kind::Clip => {
            let clip = match folder.file("clip.mp4") {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!("email: no clip for visit {}: {e}", job.visit);
                    return Ok(None);
                }
                f => f?,
            };
            let now = Stamp::of(&clip)?;
            let safe = match known.clip {
                Clip::Early(bytes) => Some(bytes),
                Clip::Checked(c) if c.is_none_or(|c| c == now) => { version = Some(now); None }
                _ => return Err(Unchecked.into()),
            };
            // retried for as long as any email if this fails; it may be readable again
            let Some(clip) = mp4::first_seconds(clip, CLIP_SECONDS, safe)? else { return Ok(None) };
            ("Clip from the room".into(), format!("This clip starts just before someone was seen on {day}. The camera keeps the full recording."),
                Some(Attachment::new(format!("{file}.mp4")).body(clip, ContentType::parse("video/mp4")?)), Some(("clip.mp4".to_string(), now.id)))
        }
    };
    let to = Config { from: job.from.clone(), to: job.to.clone(), ..Config::default() };
    let message = compose(&to, &format!("{subject}, {}", time.strftime("%-I:%M %p")), &text, attachment)?;
    Ok(Some((message, Source { folder: folder.id()?, file: source, clip: version })))
}

fn covered_message(config: &Config, n: &Notice) -> Result<Message> {
    let zone = jiff::tz::TimeZone::get(&config.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let time = |ms| -> Result<_> { Ok(jiff::Timestamp::from_millisecond(ms)?.to_zoned_datetime(zone.clone())) };
    let since = time(n.since)?;
    let day = "%A, %B %-d at %-I:%M %p";
    let causes = "Something may have covered it or be right in front of it, or the room was too dark.";
    let text = match n.until {
        None => format!("Your room camera has seen next to nothing since {}. {causes} It can't notice people until it sees the room again.", since.strftime(day)),
        Some(t) => format!("Your room camera saw next to nothing from {} to {}. {causes} It couldn't notice people during that time, but now it sees the room again.", since.strftime(day), time(t)?.strftime(day)),
    };
    let subject = if n.until.is_none() { "The camera can't see the room" } else { "The camera couldn't see the room" };
    compose(config, &format!("{subject}, {}", since.strftime("%-I:%M %p")), &text, None)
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

fn gmail(config: &Config, letter: &Letter, turn: Turn) -> std::result::Result<bool, Failure> {
    let send = || {
        let tls = TlsParameters::new(HOST.into())?;
        let mut c = SmtpConnection::connect((HOST, SUBMISSIONS_PORT), Some(TIMEOUT), &hello(), Some(&tls), None)?;
        c.auth(&[Mechanism::Plain, Mechanism::Login], &Credentials::new(config.from.clone(), config.password.clone()))?;
        // connecting can take a while
        let go = turn();
        if go { c.send(&letter.envelope, &letter.text)?; }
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
            None if !go() => Ok(false),
            None => { log.lock().unwrap().push(String::from_utf8(m.text.clone()).unwrap()); Ok(true) }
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
    impl Mail { fn dir(&self, visit: i64) -> PathBuf { self.visits().join(visit.to_string()) } }
    /// As `Store::delete` does it.
    fn delete_visit(m: &Mail, id: i64) {
        let gone = m.visits().join(format!("deleted-{id}"));
        fs::rename(m.dir(id), &gone).unwrap();
        fs::remove_dir_all(gone).unwrap();
    }
    /// As the store does after it has looked at all of a clip.
    fn checked(m: &Mail, id: i64) { m.shared.set_checked(id, Some(Stamp::of(&File::open(m.dir(id).join("clip.mp4")).unwrap()).unwrap())) }
    /// Whatever `arrived` or `clip_ready` would say.
    fn force(m: &Mail, id: i64, at: i64, kind: Kind) {
        let v = Visit::read(&m.visits(), id).unwrap().unwrap().1;
        let mut s = m.state.lock().unwrap();
        let job = m.job(&s, &v, at, kind);
        m.queue(&mut s, job);
    }
    fn kinds(m: &Mail) -> Vec<Kind> {
        let s = m.state.lock().unwrap();
        m.outbox().unwrap().jobs.iter().filter(|j| m.fate(&s, j) != Fate::Drop).map(|j| j.kind).collect()
    }
    const T: i64 = 1_797_941_956_209; // 2026-12-22 04:19 in Los Angeles

    #[test]
    fn a_camera_that_sees_nothing_is_reported() {
        // 2026-12-23, 1:52 AM in Los Angeles
        const SINCE: i64 = 1_798_019_520_000;
        let (m, sent, _) = mail("covered-1", vec![Failure::Later("no network".into())]);
        assert!(!m.covered(SINCE));
        m.save(config()).unwrap();
        assert!(m.covered(SINCE));
        assert!(!m.covered(SINCE + 1), "too soon after the last one");
        assert_eq!(m.view()["waiting"], 1);
        // stays until it is sent
        assert!(m.send_next(0).is_err());
        assert_eq!((m.view()["waiting"].clone(), sent.lock().unwrap().len()), (1.into(), 0));
        assert!(m.send_next(0).unwrap() && !m.send_next(0).unwrap());
        let text = sent.lock().unwrap().join("").replace("=\r\n", "").replace("\r\n", " ");
        assert!(text.contains("Subject: The camera can't see the room, 1:52 AM") && text.contains("since Wednesday, December 23 at 1:52 AM."), "{text}");
        assert_eq!((&m.view()["waiting"], &m.view()["status"]["error"]), (&0.into(), &serde_json::Value::Null));
        // too late to say this
        m.uncovered(SINCE + 1);
        assert!(!m.send_next(0).unwrap());
    }

    #[test]
    fn a_late_report_says_that_the_camera_sees_again() {
        let (m, sent, _) = mail("covered-2", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        assert!(m.covered(1_798_019_520_000));
        m.uncovered(1_798_019_520_000 + 3_600_000);
        m.uncovered(1_798_019_520_000 + 9_600_000);
        assert!(m.send_next(0).unwrap());
        let text = sent.lock().unwrap().join("").replace("=\r\n", "").replace("\r\n", " ");
        assert!(text.contains("The camera couldn't see the room") && text.contains("to Wednesday, December 23 at 2:52 AM") && text.contains("sees the room again"), "{text}");
    }

    #[test]
    fn a_report_is_cancelled_like_other_emails() {
        let (m, sent, _) = mail("covered-3", vec![]);
        let c = || Config { gap: 0, ..config() };
        m.save(c()).unwrap();
        for new in [Config { covered: false, ..c() }, Config { enabled: false, ..c() }, Config { to: vec!["bob@example.com".into()], ..c() }] {
            assert!(m.covered(1));
            m.save(new).unwrap();
            m.save(c()).unwrap();
            assert!(!m.send_next(0).unwrap());
        }
        // other changes keep it, also a corrected password
        assert!(m.covered(1));
        m.save(Config { password: "new".into(), more: false, ..c() }).unwrap();
        assert!(m.send_next(0).unwrap());
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_report_that_is_out_of_date_is_written_again() {
        let data = crate::test_dir().join("covered-5");
        let _ = fs::remove_dir_all(&data);
        let mail: Arc<std::sync::OnceLock<Arc<Mail>>> = Arc::default();
        let (m, sent) = (mail.clone(), Sent::default());
        let log = sent.clone();
        // the room comes back while it connects
        let m2 = Arc::new(Mail::with_sender(&data, Box::new(move |_, l, turn| {
            m.get().unwrap().uncovered(3_600_000);
            let yes = turn();
            if yes { log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap()) }
            Ok(yes)
        })).unwrap());
        mail.set(m2.clone()).ok().unwrap();
        m2.save(config()).unwrap();
        assert!(m2.covered(1));
        assert!(m2.send_next(0).unwrap() && sent.lock().unwrap().is_empty());
        assert!(m2.send_next(0).unwrap() && !m2.send_next(0).unwrap());
        let sent = sent.lock().unwrap();
        assert!(sent.len() == 1 && sent[0].contains("The camera couldn't see the room"), "{sent:?}");
    }

    #[test]
    fn a_report_that_is_being_sent_holds_up_its_cancellation() {
        let data = crate::test_dir().join("covered-4");
        let _ = fs::remove_dir_all(&data);
        let (allowed, go_on) = (std::sync::mpsc::channel::<bool>(), std::sync::mpsc::channel::<()>());
        let go_on_rx = Mutex::new(go_on.1);
        let m = Arc::new(Mail::with_sender(&data, Box::new(move |_, _, turn| {
            let yes = turn();
            allowed.0.send(yes).unwrap();
            go_on_rx.lock().unwrap().recv().unwrap();
            Ok(yes)
        })).unwrap());
        m.save(config()).unwrap();
        assert!(m.covered(1));
        let sender = { let m = m.clone(); std::thread::spawn(move || m.send_next(0).unwrap()) };
        assert!(allowed.1.recv().unwrap());
        let editor = { let m = m.clone(); std::thread::spawn(move || m.save(Config { covered: false, ..config() }).unwrap()) };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!editor.is_finished());
        go_on.0.send(()).unwrap();
        editor.join().unwrap();
        assert!(sender.join().unwrap() && !m.send_next(0).unwrap());
    }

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
        delete_visit(&m, T + 15 * 60_000);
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
        w.write_chunk(&[mp4::fake(6, 1, true, 9000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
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
            if delete { delete_visit(&m, T) }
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
        let delete = |m: &Mail| delete_visit(m, T);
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
                        if before { pause(); if !go() { return Ok(false) } } else { assert!(go()); pause() }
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
                        // waits if it comes too late
                        let canceller = t.spawn(|| cancel(&m));
                        if before { canceller.join().unwrap() }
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
            assert!(!m.send_next(last).unwrap(), "only now it is certain whose picture that is");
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
            if delete { delete_visit(&m, T) }
            assert!(!m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().is_empty() && files(&m) == 0);
        }
    }

    #[test]
    fn emails_never_go_to_another_visit() {
        let (m, sent, data) = mail("mail-test-19", vec![]);
        m.save(config()).unwrap();
        three(&m, &data);
        clip(&m.dir(T).join("clip.mp4"));
        // another one with the same start, and a picture of its own
        fs::write(m.dir(T).join("visit.json"), format!(r#"{{"id":{T},"key":7}}"#)).unwrap();
        let picture = m.dir(T).join(more_picture(T + 60_000));
        fs::write(&picture, b"other").unwrap();
        let mut m = m;
        for _ in 0..2 {
            assert!(m.send_next(T + 70_000).unwrap_err().is::<Stuck>(), "it is reported");
            m = Mail::with_sender(&data, m.send).unwrap();
            assert!(files(&m) == 3 && fs::read(&picture).unwrap() == b"other");
        }
        // given up, but the picture still isn't a leftover
        while m.send_next(T + 60_000 + GIVE_UP_MS + 1).unwrap() {}
        for _ in 0..2 {
            assert!(files(&m) == 1 && kinds(&m).is_empty() && fs::read(&picture).unwrap() == b"other");
            m = Mail::with_sender(&data, m.send).unwrap();
            assert!(!m.send_next(T + 70_000).unwrap() && sent.lock().unwrap().is_empty());
        }
        fs::remove_file(&picture).unwrap();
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
        force(&m, T, T, Kind::Clip);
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
            assert!(go());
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
        assert!(files(&m) == 1 && kinds(&m).is_empty() && dir.join(more_picture(T + 60_000)).exists());
        fs::remove_file(&dir).unwrap();
        fs::rename(data.join("moved"), &dir).unwrap();
        assert_eq!(there(&["more-notes.txt", "more-.jpg", "more-x.tmp", "more-7.jpg.bak", "more-8.jpg", "more-9.jpg", &more_picture(T + 60_000)]), 7);
        assert!(!m.send_next(T + 70_000).unwrap() && files(&m) == 0 && there(&[&more_picture(T + 60_000)]) == 0);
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
        delete_visit(&m, ids[0]);
        while m.send_next(T + 70_000).unwrap() {}
        {
            let sent = sent.lock().unwrap();
            assert!(sent.len() == 3 && files(&m) == 0 && sent[0].contains("4:19 AM") && sent[0].contains("2026-12-22-041916.jpg"), "{}", sent[0]);
        }
        // the gap and the time after which nothing is sent go by the start, too
        m.save(config()).unwrap();
        new_visit(&data, NEW_IDS + 1, T + 14 * 60_000);
        new_visit(&data, NEW_IDS, T + 15 * 60_000);
        assert!(!m.arrived(NEW_IDS + 1).unwrap() && m.arrived(NEW_IDS).unwrap());
        assert!(m.send_next(T + 15 * 60_000 + GIVE_UP_MS + 1).unwrap() && files(&m) == 0);
        // the name and the visit fit, but the visit began at another time
        m.save(Config { gap: 0, ..config() }).unwrap();
        force(&m, NEW_IDS, T, Kind::Arrival);
        let count = sent.lock().unwrap().len();
        assert!(m.send_next(T + 70_000).unwrap_err().is::<Stuck>() && files(&m) == 1 && sent.lock().unwrap().len() == count);
        assert!(m.send_next(T + GIVE_UP_MS + 1).unwrap() && files(&m) == 0);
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
                shared.set_pending(T, false);
                let m = Mail::with_shared(&data, shared.clone(), Box::new(move |_, _, turn| {
                    assert!(turn());
                    tell.lock().unwrap().send(()).unwrap();
                    wait.lock().unwrap().recv().unwrap();
                    l.lock().unwrap().push("sending");
                    // the network
                    wait.lock().unwrap().recv().unwrap();
                    l.lock().unwrap().push("failed");
                    Err(Failure::Later("offline".into()))
                })).unwrap();
                m.save(config()).unwrap();
                three(&m, &data);
                clip(&m.dir(T).join("clip.mp4"));
                checked(&m, T);
                for j in m.outbox().unwrap().jobs.iter().enumerate().filter(|(i, _)| *i != skip).map(|(_, j)| j) { m.done(&mut m.state.lock().unwrap(), j) }
                std::thread::scope(|t| {
                    let worker = t.spawn(|| m.send_next(T + 70_000).is_err());
                    allowed.recv().unwrap();
                    let canceller = t.spawn(|| {
                        if delete {
                            // as in `Store::delete`
                            while shared.remove(T, || delete_visit(&m, T)).is_none() { shared.settle(Some(T)) }
                        } else { m.save(Config { enabled: false, ..config() }).unwrap() }
                        log.lock().unwrap().push("cancelled");
                    });
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!canceller.is_finished());
                    // everything else goes on
                    m.view();
                    assert!(shared.remove(T + 1, || ()).is_some());
                    shared.settle(Some(T + 1));
                    go_on.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!canceller.is_finished(), "nobody knows how far it got");
                    go_on.send(()).unwrap();
                    canceller.join().unwrap();
                    assert!(worker.join().unwrap());
                    assert_eq!(*log.lock().unwrap(), ["sending", "failed", "cancelled"]);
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
        let m = Mail::with_shared(&data, m.shared, Box::new(move |_, _, turn| { shared.set_pending(id, true); assert!(!turn()); Ok(false) })).unwrap();
        assert!(!m.send_next(T + 20_000).unwrap() && files(&m) == 1);
        // only the part that is safe, which is less than there is
        let size = fs::metadata(m.dir(id).join("clip.mp4")).unwrap().len();
        fs::OpenOptions::new().append(true).open(m.dir(id).join("clip.mp4")).unwrap().write_all(b"not on the disk yet").unwrap();
        m.shared.set_early(id, Some(size));
        let log = sent.clone();
        let m = Mail::with_shared(&data, m.shared, Box::new(move |_, l, turn| { assert!(turn()); log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap()); Ok(true) })).unwrap();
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
        let j = Job { visit: T, at: T, kind: Kind::Arrival, from: config().from, to: config().to, permit: 1, key: 0, done: false, picture: None };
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
            assert_eq!(Name::read(name).map(|n| n.unfinished), is, "{name}");
        }
        assert_eq!(Name::read("5-77-c.json"), Some(Name { at: 5, visit: Some(77), kind: 'c', unfinished: false }));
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

    #[test]
    fn uncertain_settings_send_nothing() {
        use crate::files::{Unsynced, broken};
        for restart in [false, true] {
            let (m, sent, data) = mail("mail-test-28", vec![]);
            m.save(Config { gap: 0, ..config() }).unwrap();
            three(&m, &data);
            clip(&m.dir(T).join("clip.mp4"));
            let bob = || Config { gap: 0, to: vec!["bob@example.com".into()], ..config() };
            broken::set(&data, true);
            assert!(m.save(bob()).unwrap_err().is::<Unsynced>());
            // in effect everywhere, and the old emails are cancelled
            assert!(m.view()["to"][0] == "bob@example.com" || m.view()["config"]["to"][0] == "bob@example.com");
            assert!(fs::read_to_string(data.join("email.json")).unwrap().contains("bob@") && kinds(&m).is_empty());
            // whoever it would go to after a power cut
            visit(&data, T + 1);
            m.arrived(T + 1).unwrap();
            assert!(m.send_next(T + 70_000).is_err() && sent.lock().unwrap().is_empty());
            // no other change until then
            assert!(m.save(Config { gap: 0, ..config() }).is_err() && m.state.lock().unwrap().config.to == bob().to);
            broken::set(&data, false);
            let m = if restart { Mail::with_sender(&data, m.send).unwrap() } else { m };
            while m.send_next(T + 70_000).unwrap() {}
            let sent = sent.lock().unwrap();
            assert!(sent.len() == 1 && sent[0].contains("bob@") && !sent[0].contains("ann@"));
        }
    }

    #[test]
    fn a_full_or_failing_disk_does_not_lose_alerts() {
        let (m, sent, data) = mail("mail-test-29", vec![]);
        m.save(Config { gap: 5, ..config() }).unwrap();
        visit(&data, T);
        clip(&m.dir(T).join("clip.mp4"));
        let outbox = data.join("outbox");
        let block: Vec<_> = [data.join("last-alert.tmp"), m.dir(T).join("mail.tmp"), outbox.join(format!("{T}-a.tmp")), outbox.join(format!("{T}-b.tmp")), outbox.join(format!("{}-c.tmp", T + 60_000))].into();
        for b in &block { fs::create_dir(b).unwrap() }
        assert!(m.arrived(T).unwrap());
        assert!(m.more(T, T + 60_000, 2, b"second").is_ok());
        assert!(m.clip_ready(T).is_err());
        assert!(!m.resume(&[Visit { id: T, start: T, end: Some(T), clip_seconds: Some(0.1), ..Visit::default() }], T));
        // the gap holds without the file
        visit(&data, T + 60_000);
        assert!(!m.arrived(T + 60_000).unwrap());
        let later = |m: &Mail| if m.state.lock().unwrap().unqueued.1.is_some() { m.state.lock().unwrap().unqueued.1 = Some(Instant::now()) };
        later(&m);
        assert!(!m.send_next(T + 70_000).unwrap() && m.state.lock().unwrap().unqueued.0.len() == 2);
        for b in &block { fs::remove_dir(b).unwrap() }
        assert!(m.resume(&[Visit { id: T, start: T, end: Some(T), clip_seconds: Some(0.1), ..Visit::default() }], T));
        later(&m);
        while m.send_next(T + 70_000).unwrap() { later(&m) }
        assert_eq!((sent.lock().unwrap().len(), files(&m), kinds(&m).len()), (3, 0, 0));
        // cancelled while it only was in memory
        visit(&data, T + 600_000);
        let b = outbox.join(format!("{}-a.tmp", T + 600_000));
        fs::create_dir(&b).unwrap();
        assert!(m.arrived(T + 600_000).unwrap());
        m.save(Config { enabled: false, ..config() }).unwrap();
        m.save(config()).unwrap();
        fs::remove_dir(&b).unwrap();
        later(&m);
        assert!(!m.send_next(T + 610_000).unwrap() && sent.lock().unwrap().len() == 3);
    }

    #[test]
    fn sends_only_files_that_belong_to_the_visit() {
        use std::os::unix::fs::symlink;
        for (kind, name) in [(0, "snapshot.jpg"), (1, "clip.mp4"), (2, &*more_picture(T + 60_000))] {
            for replace_visit in [false, true] {
                let (m, sent, data) = mail("mail-test-30", vec![]);
                m.save(Config { gap: 0, ..config() }).unwrap();
                three(&m, &data);
                clip(&m.dir(T).join("clip.mp4"));
                visit(&data, T + 5);
                clip(&m.dir(T + 5).join("clip.mp4"));
                fs::write(m.dir(T + 5).join(more_picture(T + 60_000)), b"private").unwrap();
                fs::write(m.dir(T + 5).join("snapshot.jpg"), b"private").unwrap();
                for (_, j) in m.outbox().unwrap().jobs.iter().enumerate().filter(|(i, _)| *i != kind) { m.done(&mut m.state.lock().unwrap(), j) }
                assert!(m.dir(T).join(name).exists());
                let (own, aside) = if replace_visit { (m.dir(T), data.join("aside")) } else { (m.dir(T).join(name), m.dir(T).join("aside")) };
                fs::rename(&own, &aside).unwrap();
                symlink(if replace_visit { m.dir(T + 5) } else { m.dir(T + 5).join(name) }, &own).unwrap();
                assert!(m.send_next(T + 20_000 + 60_000).is_err() && sent.lock().unwrap().is_empty(), "{name} {replace_visit}");
                fs::remove_file(&own).unwrap();
                fs::rename(&aside, &own).unwrap();
                // replaced while connecting to Gmail
                let (from, to, asked) = (own.clone(), aside.clone(), Arc::new(Mutex::new(0)));
                let (n, target) = (asked.clone(), if replace_visit { m.dir(T + 5) } else { m.dir(T + 5).join(name) });
                let m = Mail::with_sender(&data, Box::new(move |_, _, turn| {
                    fs::rename(&from, &to).unwrap();
                    symlink(&target, &from).unwrap();
                    *n.lock().unwrap() += 1;
                    assert!(!turn(), "not what was read");
                    Ok(false)
                })).unwrap();
                let _ = m.send_next(T + 80_000);
                assert!(*asked.lock().unwrap() == 1 && files(&m) == 1);
                fs::remove_file(&own).unwrap();
                fs::rename(&aside, &own).unwrap();
                let log = sent.clone();
                let m = Mail::with_sender(&data, Box::new(move |_, l, turn| { assert!(turn()); log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap()); Ok(true) })).unwrap();
                assert!(m.send_next(T + 80_000).unwrap() && sent.lock().unwrap().len() == 1 && files(&m) == 0);
            }
        }
    }

    /// Only the password changes, which cancels nothing.
    #[test]
    fn nothing_is_handed_over_with_uncertain_settings() {
        let (_, sent, data) = mail("mail-test-31", vec![]);
        let (at_check, wait) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel::<()>();
        let (at_check, resumed, log) = (Mutex::new(at_check), Mutex::new(resumed), sent.clone());
        let m = Mail::with_sender(&data, Box::new(move |_, l, go| {
            at_check.lock().unwrap().send(()).unwrap();
            let _ = resumed.lock().unwrap().recv();
            if go() { log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap()); Ok(true) } else { Ok(false) }
        })).unwrap();
        m.save(config()).unwrap();
        visit(&data, T);
        m.arrived(T).unwrap();
        crate::files::broken::set(&data, true);
        std::thread::scope(|s| {
            let worker = s.spawn(|| m.send_next(T + 9000));
            wait.recv().unwrap();
            assert!(m.save(Config { password: "corrected".into(), ..config() }).is_err());
            resume.send(()).unwrap();
            let _ = worker.join().unwrap();
        });
        assert!(sent.lock().unwrap().is_empty() && files(&m) == 1);
        crate::files::broken::set(&data, false);
        drop(resume);
        assert!(m.send_next(T + 9000).unwrap() && sent.lock().unwrap().len() == 1 && files(&m) == 0);
    }

    /// Sends all that is waiting, long enough after `T`.
    fn send_all(m: &Mail) { while m.send_next(T + 100_000).unwrap() {} }

    #[test]
    fn a_clip_is_sent_once_whatever_fails() {
        use crate::files::broken;
        for case in 0..5 {
            let (mut m, sent, data) = mail("mail-test-40", vec![]);
            m.save(config()).unwrap();
            visit(&data, T);
            m.arrived(T).unwrap();
            clip(&m.dir(T).join("clip.mp4"));
            let (note, dir, outbox) = (m.dir(T).join(REPORTED), m.dir(T), data.join("outbox"));
            let visits = || vec![Visit { id: T, start: T, end: Some(T), clip_seconds: Some(2.0), ..Visit::default() }];
            let old = fs::read(&note).unwrap();
            match case {
                // the note says it already, but may not last
                0 => broken::set(&dir, true),
                // the note can't be changed
                1 => fs::create_dir(note.with_extension("tmp")).unwrap(),
                // the email may not last
                2 => broken::set(&outbox, true),
                // no email can be made
                3 => fs::create_dir(outbox.join(format!("{T}-b.tmp"))).unwrap(),
                _ => {}
            }
            assert_eq!(m.clip_ready(T).is_err(), case < 4);
            // the old note comes back, as after a power cut
            if case != 1 { fs::write(&note, &old).unwrap() }
            broken::set(&outbox, false);
            send_all(&m);
            let _ = fs::remove_dir(outbox.join(format!("{T}-b.tmp")));
            for _ in 0..3 {
                m.resume(&visits(), T + 100_000);
                send_all(&m);
                m = Mail::with_sender(&data, m.send).unwrap();
            }
            broken::set(&dir, false);
            let _ = fs::remove_dir(note.with_extension("tmp"));
            for resume_first in [true, false] {
                if resume_first { assert!(m.resume(&visits(), T + 100_000)) }
                send_all(&m);
                assert!(m.resume(&visits(), T + 100_000));
                send_all(&m);
                m = Mail::with_sender(&data, m.send).unwrap();
            }
            assert_eq!((sent.lock().unwrap().len(), files(&m)), (2, 0), "case {case}");
            assert!(serde_json::from_slice::<Reported>(&fs::read(&note).unwrap()).unwrap().clip);
        }
    }

    #[test]
    fn a_damaged_clip_job_is_not_queued_again() {
        let (m, sent, data) = mail("mail-test-41", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        m.arrived(T).unwrap();
        clip(&m.dir(T).join("clip.mp4"));
        // it was sent, and noting that was interrupted; the visit's note is still the old one
        fs::write(data.join(format!("outbox/{T}-b.json")), "").unwrap();
        let mut m = m;
        for _ in 0..2 {
            m.clip_ready(T).unwrap();
            send_all(&m);
            assert_eq!(sent.lock().unwrap().len(), 1, "only the arrival");
            m = Mail::with_sender(&data, m.send).unwrap();
        }
        assert_eq!(files(&m), 0);
    }

    #[test]
    fn a_swapped_picture_outlives_restarts() {
        for case in 0..5 {
            let (m, sent, data) = mail("mail-test-42", vec![]);
            m.save(config()).unwrap();
            visit(&data, T);
            m.more(T, T + 60_000, 2, b"second").unwrap();
            let (picture, job) = (m.dir(T).join(more_picture(T + 60_000)), data.join(format!("outbox/{}-c.json", T + 60_000)));
            let (aside, dir, new) = (data.join("aside"), m.dir(T), data.join("new"));
            fs::write(&new, "other").unwrap();
            let swap = { let (p, a, d, n) = (picture.clone(), aside.clone(), dir.clone(), new.clone()); move || if case == 1 {
                // the whole visit
                fs::rename(&d, &a).unwrap();
                fs::create_dir(&d).unwrap();
                fs::copy(a.join("visit.json"), d.join("visit.json")).unwrap();
                fs::rename(&n, &p).unwrap();
            } else { fs::rename(&p, &a).unwrap(); fs::rename(&n, &p).unwrap() } };
            let mut m = m;
            if case == 2 {
                swap();
                m.save(Config { more: false, ..config() }).unwrap();
            } else {
                if case >= 3 {
                    // queued, or already dealt with, by an older version
                    let mut j: serde_json::Value = serde_json::from_slice(&fs::read(&job).unwrap()).unwrap();
                    j.as_object_mut().unwrap().remove("picture");
                    j["done"] = (case == 4).into();
                    fs::write(&job, j.to_string()).unwrap();
                }
                let log = sent.clone();
                m = Mail::with_sender(&data, Box::new(move |_, l, turn| {
                    assert!(turn());
                    swap();
                    log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap());
                    Ok(true)
                })).unwrap();
                assert_eq!(m.send_next(T + 100_000).unwrap(), case != 4);
            }
            let expected = if case == 4 { "second" } else { "other" };
            for _ in 0..3 {
                m = Mail::with_sender(&data, m.send).unwrap();
                assert!(!m.send_next(T + 100_000).unwrap() && fs::read(&picture).unwrap() == expected.as_bytes(), "case {case}");
            }
            assert_eq!(sent.lock().unwrap().len(), usize::from(case != 2 && case != 4));
            // once the right one is back, it is removed as usual
            if case == 4 { fs::remove_file(&picture).unwrap() }
            else if case == 1 { fs::remove_dir_all(&dir).unwrap(); fs::rename(&aside, &dir).unwrap() }
            else { fs::rename(&aside, &picture).unwrap() }
            assert!(!m.send_next(T + 100_000).unwrap());
            assert!(files(&m) == 0 && !picture.exists() && dir.join("snapshot.jpg").exists(), "case {case}");
        }
    }

    #[test]
    fn only_the_picture_that_was_made_for_it_is_sent() {
        let (m, sent, data) = mail("mail-test-43", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        m.more(T, T + 60_000, 2, b"second").unwrap();
        fs::write(m.dir(T).join(more_picture(T + 60_000)), "private").unwrap();
        assert!(m.send_next(T + 100_000).unwrap_err().is::<Stuck>());
        assert!(m.send_next(T + 60_000 + PICTURE_WAIT_MS + 1).unwrap());
        assert!(sent.lock().unwrap()[0].contains("no picture") && fs::read(m.dir(T).join(more_picture(T + 60_000))).unwrap() == b"private");
    }

    #[test]
    fn no_test_is_sent_with_uncertain_settings() {
        use crate::files::broken;
        let (m, sent, data) = mail("mail-test-44", vec![]);
        m.save(config()).unwrap();
        broken::set(&data, true);
        let new = Config { to: vec!["bob@example.com".into()], ..config() };
        assert!(m.edit(1, new.clone()).is_err());
        for _ in 0..2 { assert!(m.test().unwrap_err().to_string().contains("Try again later")) }
        assert!(sent.lock().unwrap().is_empty());
        broken::set(&data, false);
        m.test().unwrap();
        assert!(sent.lock().unwrap().len() == 1 && sent.lock().unwrap()[0].contains("bob@example.com"));
        // changed while connecting to Gmail
        let link: Arc<std::sync::OnceLock<Arc<Mail>>> = Arc::default();
        let l = link.clone();
        let m = Arc::new(Mail::with_sender(&data, Box::new(move |_, _, turn| {
            let m = l.get().unwrap();
            let revision = m.view()["revision"].as_u64().unwrap();
            assert!(m.edit(revision, config()).unwrap());
            assert!(!turn());
            Ok(false)
        })).unwrap());
        assert!(link.set(m.clone()).is_ok());
        assert!(m.test().unwrap_err().to_string().contains("changed just now"));
    }

    #[test]
    fn a_finished_clip_is_sent_only_after_all_of_it_was_checked() {
        use crate::visits::Store;
        use std::os::unix::fs::PermissionsExt;
        let (m, sent, data) = mail("mail-test-45", vec![]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        let store = Store::open(&data.join("visits")).unwrap();
        let path = |id: i64| data.join(format!("visits/{id}/clip.mp4"));
        for id in [T, T + 1, T + 2] {
            store.add(Visit { id, end: Some(id), clip_seconds: Some(35.0), ..Visit::default() }).unwrap();
            let mut w = mp4::Mp4Writer::new(&path(id), 1280, 720);
            for _ in 0..35 { w.write_chunk(&[mp4::fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
            w.finish().unwrap();
        }
        // after the part that is sent
        let damage = |id| { let mut b = fs::read(path(id)).unwrap(); let n = b.len(); b[n - 2] = 0x41; fs::write(path(id), b).unwrap() };
        damage(T);
        let store = Store::open(&data.join("visits")).unwrap();
        let m = Mail::with_shared(&data, store.shared.clone(), m.send).unwrap();
        for id in [T, T + 1, T + 2] { m.arrived(id).unwrap(); m.clip_ready(id).unwrap() }
        send_all(&m);
        assert_eq!(sent.lock().unwrap().len(), 3, "the arrivals");
        fs::set_permissions(path(T + 1), fs::Permissions::from_mode(0o000)).unwrap();
        store.recover(u64::MAX);
        // damaged after it was checked
        damage(T + 2);
        send_all(&m);
        assert_eq!(sent.lock().unwrap().len(), 3);
        fs::set_permissions(path(T + 1), fs::Permissions::from_mode(0o600)).unwrap();
        for _ in 0..2 { store.recover(u64::MAX); send_all(&m) }
        assert!(sent.lock().unwrap().len() == 4 && sent.lock().unwrap()[3].contains("Clip from the room") && files(&m) == 0);
    }

    #[test]
    fn a_picture_stays_until_its_email_is_noted() {
        let (m, sent, data) = mail("mail-test-46", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        m.more(T, T + 60_000, 2, b"second").unwrap();
        let (picture, job) = (m.dir(T).join(more_picture(T + 60_000)), data.join(format!("outbox/{}-c.json", T + 60_000)));
        let (log, j) = (sent.clone(), job.clone());
        let m = Mail::with_sender(&data, Box::new(move |_, l, turn| {
            assert!(turn());
            mode(&j, 0o400);
            log.lock().unwrap().push(String::from_utf8(l.text.clone()).unwrap());
            Ok(true)
        })).unwrap();
        for _ in 0..2 {
            let _ = m.send_next(T + 100_000);
            assert!(files(&m) == 1 && picture.exists() && sent.lock().unwrap().len() == 1);
        }
        mode(&job, 0o600);
        assert!(!m.send_next(T + 100_000).unwrap() && files(&m) == 0 && !picture.exists());
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_clip_that_changes_while_connecting_is_not_sent() {
        let (m, _, data) = mail("mail-test-47", vec![]);
        m.save(config()).unwrap();
        visit(&data, T);
        let path = m.dir(T).join("clip.mp4");
        clip(&path);
        force(&m, T, T, Kind::Clip);
        let (shared, p) = (Arc::<Shared>::default(), path.clone());
        let m = Mail::with_shared(&data, shared.clone(), Box::new(move |_, _, turn| {
            // the same file, so only its content tells
            let mut b = fs::read(&p).unwrap();
            b.push(0);
            fs::write(&p, b).unwrap();
            assert!(!turn());
            Ok(false)
        })).unwrap();
        shared.set_pending(T, false);
        checked(&m, T);
        let _ = m.send_next(T + 100_000);
        assert_eq!(kinds(&m), [Kind::Clip], "it waits until the clip was checked again");
    }
}
