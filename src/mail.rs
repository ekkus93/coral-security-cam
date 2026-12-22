//! Email alerts through Gmail. Alerts wait in a directory until they are
//! sent, so they survive network failures and restarts.

use crate::{Result, mp4, pipeline::now_ms, settings::write_atomic};
use lettre::{
    Message, SmtpTransport, Transport,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{authentication::Credentials, extension::ClientId, response::{Category, Code, Severity}},
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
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
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: false, from: String::new(), to: vec![], clip: true, more: true, gap: 15, timezone: "UTC".into(), password: String::new() }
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind { Arrival, Clip, /** Number of people. */ More(usize) }

/// A waiting email. It is only ever sent from and to these addresses.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    visit: i64,
    /// The start of the visit, or the time when more people came in.
    at: i64,
    kind: Kind,
    from: String,
    to: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Reported { from: String, to: Vec<String>, /** The clip was queued. */ clip: bool }

#[derive(Debug, Clone, Default, Serialize)]
struct Status { last_sent: Option<i64>, error: Option<String> }

#[derive(Debug, PartialEq)]
enum Failure {
    /// Worth trying again: network, Gmail busy, wrong password.
    Later(String),
    /// Gmail refuses this message.
    Refused(String),
}

type Send = Box<dyn Fn(&Config, &Message) -> std::result::Result<(), Failure> + std::marker::Send + Sync>;

struct State { config: Config, status: Status, retry: bool }

pub struct Mail {
    /// `email.json`, and `outbox/` with one file per waiting email. Pictures
    /// and clips stay in `visits/`.
    data: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
    send: Send,
}

impl Mail {
    pub fn open(data: &Path) -> Result<Self> { Self::with_sender(data, Box::new(gmail)) }

    fn with_sender(data: &Path, send: Send) -> Result<Self> {
        fs::create_dir_all(data.join("outbox"))?;
        let config = match fs::read(data.join("email.json")) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        let mail = Self { data: data.into(), state: Mutex::new(State { config: config.clone(), status: Status::default(), retry: false }), changed: Condvar::new(), send };
        let unknown = mail.tidy(&config)?;
        if unknown > 0 {
            let e = format!("{unknown} waiting emails from before an update weren't sent, because it isn't certain whom they were for");
            eprintln!("email: {e}");
            mail.state.lock().unwrap().status.error = Some(e);
        }
        Ok(mail)
    }

    /// Settings and state for the web interface, without the password.
    pub fn view(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        let mut config = s.config.clone();
        let has_password = !std::mem::take(&mut config.password).is_empty();
        serde_json::json!({ "config": config, "has_password": has_password, "waiting": self.waiting(&s.config).len(), "status": s.status })
    }

    /// An empty password keeps the old one, but only for the same account.
    pub fn save(&self, mut new: Config) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        new.from = new.from.trim().to_string();
        // Google shows app passwords in groups of four
        new.password.retain(|c| !c.is_whitespace());
        if new.password.is_empty() && new.from == s.config.from { new.password.clone_from(&s.config.password) }
        new.check()?;
        write_atomic(&self.data.join("email.json"), &serde_json::to_vec_pretty(&new)?)?;
        s.config = new;
        self.cancel(&s.config)?;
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
        (self.send)(&config, &message).map_err(|f| match f { Failure::Later(e) | Failure::Refused(e) => e.into() })
    }

    /// Someone came in. Queues the alert unless the last one was too recent;
    /// returns whether it did.
    pub fn arrived(&self, visit: i64) -> Result<bool> {
        let s = self.state.lock().unwrap();
        if !s.config.enabled { return Ok(false) }
        let last_file = self.data.join("last-alert");
        let last: i64 = fs::read_to_string(&last_file).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        // a last alert in the future means that the clock was wrong
        if (0..i64::from(s.config.gap) * 60_000).contains(&(visit - last)) { return Ok(false) }
        write_atomic(&last_file, visit.to_string().as_bytes())?;
        self.write_reported(visit, &Reported { from: s.config.from.clone(), to: s.config.to.clone(), clip: false })?;
        self.queue(&s.config, visit, visit, Kind::Arrival)?;
        Ok(true)
    }

    /// The first seconds of a visit's clip are on disk. Asking again is harmless.
    pub fn clip_ready(&self, visit: i64) -> Result<()> {
        let s = self.state.lock().unwrap();
        // not reported, or already deleted
        let Some(mut r) = fs::read(self.dir(visit).join(REPORTED)).ok().and_then(|b| serde_json::from_slice::<Reported>(&b).ok()) else { return Ok(()) };
        let c = &s.config;
        if r.clip || !c.enabled || !c.clip || (&r.from, &r.to) != (&c.from, &c.to) { return Ok(()) }
        self.queue(c, visit, visit, Kind::Clip)?;
        r.clip = true;
        self.write_reported(visit, &r)
    }

    pub fn wants_more(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.config.enabled && s.config.more
    }

    /// More people came in at `at`. The gap between visits doesn't matter here.
    pub fn more(&self, visit: i64, at: i64, people: usize, jpeg: &[u8]) -> Result<()> {
        let s = self.state.lock().unwrap();
        if !(s.config.enabled && s.config.more) { return Ok(()) }
        // kept with the visit, so that it is deleted with it
        write_atomic(&self.dir(visit).join(more_picture(at)), jpeg)?;
        self.queue(&s.config, visit, at, Kind::More(people))
    }

    fn dir(&self, visit: i64) -> PathBuf { self.data.join("visits").join(visit.to_string()) }

    fn write_reported(&self, visit: i64, r: &Reported) -> Result<()> { write_atomic(&self.dir(visit).join(REPORTED), &serde_json::to_vec(r)?) }

    /// Call with the state locked, so that the job matches the settings.
    fn queue(&self, c: &Config, visit: i64, at: i64, kind: Kind) -> Result<()> {
        let job = Job { visit, at, kind, from: c.from.clone(), to: c.to.clone() };
        write_atomic(&self.job_file(&job), &serde_json::to_vec(&job)?)?;
        self.changed.notify_all();
        Ok(())
    }

    fn job_file(&self, j: &Job) -> PathBuf {
        // a and b sort the arrival before the clip
        let kind = match j.kind { Kind::Arrival => 'a', Kind::Clip => 'b', Kind::More(_) => 'c' };
        self.data.join("outbox").join(format!("{}-{kind}.json", j.at))
    }

    /// Whether the job may be sent: it still goes to the same people, they
    /// still want it, and its visit wasn't deleted.
    fn valid(&self, c: &Config, j: &Job) -> bool {
        let wanted = match j.kind { Kind::Arrival => true, Kind::Clip => c.clip, Kind::More(_) => c.more };
        c.enabled && wanted && (&j.from, &j.to) == (&c.from, &c.to) && self.dir(j.visit).join("visit.json").exists()
    }

    fn jobs(&self) -> Vec<Job> {
        let mut files: Vec<_> = fs::read_dir(self.data.join("outbox")).into_iter().flatten().flatten().map(|e| e.path()).collect();
        files.sort();
        files.iter().filter_map(|f| serde_json::from_slice(&fs::read(f).ok()?).ok()).collect()
    }

    fn waiting(&self, c: &Config) -> Vec<Job> { self.jobs().into_iter().filter(|j| self.valid(c, j)).collect() }

    /// Forgets a job that was sent or won't be.
    fn done(&self, j: &Job) -> Result<()> {
        if let Kind::More(_) = j.kind { remove(&self.dir(j.visit).join(more_picture(j.at)))? }
        remove(&self.job_file(j))
    }

    /// Cancels jobs that may no longer be sent, for good: turning alerts on
    /// again doesn't bring them back. Call with the state locked.
    fn cancel(&self, c: &Config) -> Result<()> {
        for j in self.jobs().iter().filter(|j| !self.valid(c, j)) { self.done(j)? }
        Ok(())
    }

    /// Tidies up after an interruption or an update. Returns how many emails
    /// can't be sent because nobody knows whom they were meant for.
    fn tidy(&self, c: &Config) -> Result<usize> {
        let mut unknown = 0;
        for e in fs::read_dir(self.data.join("outbox"))? {
            let path = e?.path();
            if fs::read(&path).is_ok_and(|b| serde_json::from_slice::<Job>(&b).is_err()) {
                if path.extension().is_none_or(|x| x != "tmp") { unknown += 1 }
                remove(&path)?;
            }
        }
        self.cancel(c)?;
        // pictures whose email was sent or never queued
        let needed: Vec<_> = self.jobs().iter().map(|j| self.dir(j.visit).join(more_picture(j.at))).collect();
        for visit in fs::read_dir(self.data.join("visits")).into_iter().flatten().flatten() {
            for f in fs::read_dir(visit.path()).into_iter().flatten().flatten() {
                if f.file_name().to_string_lossy().starts_with("more-") && !needed.contains(&f.path()) { remove(&f.path())? }
            }
        }
        Ok(unknown)
    }

    /// Sends waiting emails for ever.
    pub fn run(&self) {
        let mut failures = 0u32;
        loop {
            let wait = match self.send_next(now_ms()) {
                Ok(true) => { failures = 0; continue }
                Ok(false) => { failures = 0; Duration::from_secs(1) }
                Err(e) => {
                    eprintln!("email: {e}");
                    failures += 1;
                    retry_after(failures)
                }
            };
            // new settings are tried at once, new visits wait for the retry
            let until = Instant::now() + wait;
            let mut s = self.state.lock().unwrap();
            while !s.retry {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() { break }
                s = self.changed.wait_timeout(s, left).unwrap().0;
            }
            s.retry = false;
        }
    }

    /// Handles one waiting email. False if there is nothing to do yet.
    fn send_next(&self, now: i64) -> Result<bool> {
        let (config, jobs) = {
            let s = self.state.lock().unwrap();
            self.cancel(&s.config)?;
            (s.config.clone(), self.waiting(&s.config))
        };
        let mut problem = None;
        for job in jobs.iter().filter(|j| now - j.at >= SNAPSHOT_MS) {
            if now - job.at > GIVE_UP_MS {
                eprintln!("email: gave up on visit {} after two days", job.visit);
                self.done(job)?;
                return Ok(true);
            }
            let message = match alert(&config, job, &self.dir(job.visit), now - job.at > PICTURE_WAIT_MS) {
                Ok(Some(m)) => m,
                Ok(None) => { self.done(job)?; return Ok(true) }
                // others needn't wait for this one
                Err(e) => { problem = Some(e); continue }
            };
            // the settings may have changed and the visit may be gone by now
            let config = {
                let s = self.state.lock().unwrap();
                if !self.valid(&s.config, job) || !self.job_file(job).exists() { return Ok(true) }
                s.config.clone()
            };
            let result = (self.send)(&config, &message);
            let mut s = self.state.lock().unwrap();
            match result {
                Ok(()) => s.status = Status { last_sent: Some(now_ms()), error: None },
                Err(Failure::Refused(e)) => {
                    eprintln!("email: dropped the {:?} email for visit {}: {e}", job.kind, job.visit);
                    s.status.error = Some(e);
                }
                Err(Failure::Later(e)) => { s.status.error = Some(e.clone()); return Err(e.into()) }
            }
            self.done(job)?;
            return Ok(true);
        }
        let Some(e) = problem else { return Ok(false) };
        self.state.lock().unwrap().status.error = Some(format!("Can't read what belongs to an email: {e}"));
        Err(e)
    }
}

/// Does nothing if the file is already gone.
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn more_picture(at: i64) -> String { format!("more-{at}.jpg") }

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

/// `None` if there is nothing to send. `late`: don't wait any longer for files.
fn alert(config: &Config, job: &Job, dir: &Path, late: bool) -> Result<Option<Message>> {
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
            let clip = match mp4::first_seconds(&dir.join("clip.mp4"), CLIP_SECONDS) {
                Ok(Some(clip)) => clip,
                Ok(None) => return Ok(None),
                Err(e) if late || e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => {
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

fn connect() -> std::result::Result<lettre::transport::smtp::SmtpTransportBuilder, lettre::transport::smtp::Error> {
    // the default name would tell Google the board's host name
    Ok(SmtpTransport::relay(HOST)?.hello_name(ClientId::Domain("localhost".into())).timeout(Some(Duration::from_secs(60))))
}

/// Whether Gmail can be reached over TLS. Doesn't log in.
pub fn check_connection() -> Result<bool> { Ok(connect()?.build().test_connection()?) }

fn gmail(config: &Config, message: &Message) -> std::result::Result<(), Failure> {
    let result = connect().and_then(|c| c.credentials(Credentials::new(config.from.clone(), config.password.clone())).build().send(message));
    result.map(drop).map_err(|e| failure(e.status(), &e.to_string()))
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
        let m = Mail::with_sender(&data, Box::new(move |_, m| match errors.lock().unwrap().pop() {
            Some(e) => Err(e),
            None => { log.lock().unwrap().push(String::from_utf8(m.formatted()).unwrap()); Ok(()) }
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
        fs::write(dir.join("visit.json"), b"{}").unwrap();
    }
    fn kinds(m: &Mail) -> Vec<Kind> { m.waiting(&m.state.lock().unwrap().config).iter().map(|j| j.kind).collect() }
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
