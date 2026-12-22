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
    /// `email.json`, and `outbox/` with one file per waiting email: empty,
    /// or the picture if more people came in.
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
        Ok(Self { data: data.into(), state: Mutex::new(State { config, status: Status::default(), retry: false }), changed: Condvar::new(), send })
    }

    /// Settings and state for the web interface, without the password.
    pub fn view(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        let mut config = s.config.clone();
        let has_password = !std::mem::take(&mut config.password).is_empty();
        serde_json::json!({ "config": config, "has_password": has_password, "waiting": self.waiting().len(), "status": s.status })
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
        self.queue(visit, Kind::Arrival, b"")?;
        Ok(true)
    }

    /// The first seconds of a visit's clip are on disk.
    pub fn clip_ready(&self, visit: i64) -> Result<()> {
        let s = self.state.lock().unwrap();
        let reported = fs::read_to_string(self.data.join("last-alert")).is_ok_and(|t| t.trim() == visit.to_string());
        if s.config.enabled && s.config.clip && reported { self.queue(visit, Kind::Clip, b"")? }
        Ok(())
    }

    pub fn wants_more(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.config.enabled && s.config.more
    }

    /// More people came in at `at`. The gap between visits doesn't matter here.
    pub fn more(&self, at: i64, people: usize, jpeg: &[u8]) -> Result<()> { self.queue(at, Kind::More(people), jpeg) }

    /// `at` is the start of the visit, or the time when more people came in.
    fn queue(&self, at: i64, kind: Kind, content: &[u8]) -> Result<()> {
        // a and b sort the arrival before the clip
        let name = match kind { Kind::Arrival => format!("{at}-a"), Kind::Clip => format!("{at}-b"), Kind::More(n) => format!("{at}-c{n}") };
        write_atomic(&self.data.join("outbox").join(name), content)?;
        self.changed.notify_all();
        Ok(())
    }

    fn waiting(&self) -> Vec<(i64, Kind, PathBuf)> {
        let mut all: Vec<_> = fs::read_dir(self.data.join("outbox")).into_iter().flatten().flatten().filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (visit, kind) = name.split_once('-')?;
            let kind = match kind { "a" => Kind::Arrival, "b" => Kind::Clip, k => Kind::More(k.strip_prefix('c')?.parse().ok()?) };
            Some((visit.parse().ok()?, kind, e.path()))
        }).collect();
        all.sort_by(|a, b| a.2.cmp(&b.2));
        all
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
        let config = self.state.lock().unwrap().config.clone();
        if !config.enabled { return Ok(false) }
        let Some((visit, kind, file)) = self.waiting().into_iter().find(|(v, ..)| now - v >= SNAPSHOT_MS) else { return Ok(false) };
        if now - visit > GIVE_UP_MS {
            eprintln!("email: gave up on visit {visit} after two days");
            fs::remove_file(file)?;
            return Ok(true);
        }
        let dir = self.data.join("visits").join(visit.to_string());
        // the visit may have been deleted meanwhile
        let message = match alert(&config, visit, kind, &dir, &file)? {
            Some(m) => m,
            None => { fs::remove_file(file)?; return Ok(true) }
        };
        let result = (self.send)(&config, &message);
        let mut s = self.state.lock().unwrap();
        match result {
            Ok(()) => {
                s.status = Status { last_sent: Some(now_ms()), error: None };
                fs::remove_file(file)?;
                Ok(true)
            }
            Err(Failure::Refused(e)) => {
                s.status.error = Some(e.clone());
                eprintln!("email: dropped the {kind:?} email for visit {visit}: {e}");
                fs::remove_file(file)?;
                Ok(true)
            }
            Err(Failure::Later(e)) => { s.status.error = Some(e.clone()); Err(e.into()) }
        }
    }
}

/// 1, 2, 4 ... minutes, at most 30.
fn retry_after(failures: u32) -> Duration {
    Duration::from_secs(60 * (1 << failures.saturating_sub(1).min(5)).min(30))
}

fn alert(config: &Config, visit: i64, kind: Kind, dir: &Path, queued: &Path) -> Result<Option<Message>> {
    let zone = jiff::tz::TimeZone::get(&config.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let time = jiff::Timestamp::from_millisecond(visit)?.to_zoned_datetime(zone);
    let day = time.strftime("%A, %B %-d at %-I:%M %p");
    let file = time.strftime("%Y-%m-%d-%H%M%S");
    let (subject, text, attachment) = match kind {
        Kind::More(people) => {
            let jpeg = fs::read(queued)?;
            (&*format!("Another person came in, {people} people now"), format!("Your room camera saw {people} people on {day}."), Attachment::new(format!("{file}.jpg")).body(jpeg, ContentType::parse("image/jpeg")?))
        }
        Kind::Arrival => {
            // the copy with boxes, if there is one
            let Ok(jpeg) = fs::read(dir.join("alert.jpg")).or_else(|_| fs::read(dir.join("snapshot.jpg"))) else { return Ok(None) };
            ("Someone is in the room", format!("Your room camera saw someone on {day}."), Attachment::new(format!("{file}.jpg")).body(jpeg, ContentType::parse("image/jpeg")?))
        }
        Kind::Clip => {
            let Ok(Some(clip)) = mp4::first_seconds(&dir.join("clip.mp4"), CLIP_SECONDS) else { return Ok(None) };
            ("Clip from the room", format!("This clip starts just before someone was seen on {day}. The camera keeps the full recording."),
                Attachment::new(format!("{file}.mp4")).body(clip, ContentType::parse("video/mp4")?))
        }
    };
    Ok(Some(compose(config, &format!("{subject}, {}", time.strftime("%-I:%M %p")), &text, Some(attachment))?))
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
        assert!(m.waiting().is_empty(), "alerts are off");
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
        m.arrived(T + 14 * 60_000).unwrap();
        assert!(m.waiting().is_empty(), "within the gap");
        m.clip_ready(T + 14 * 60_000).unwrap();
        assert!(m.waiting().is_empty(), "no clip for a visit that wasn't reported");
        m.arrived(T + 15 * 60_000).unwrap();
        m.clip_ready(T + 15 * 60_000).unwrap();
        assert_eq!(m.waiting().iter().map(|w| w.1).collect::<Vec<_>>(), [Kind::Arrival, Kind::Clip]);
        // that visit was deleted before it could be sent
        assert!(m.send_next(T + 16 * 60_000).unwrap() && m.send_next(T + 16 * 60_000).unwrap());
        assert!(m.waiting().is_empty() && sent.lock().unwrap().len() == 1);
    }

    #[test]
    fn a_refused_email_does_not_block_others() {
        let (m, sent, data) = mail("mail-test-3", vec![Failure::Refused("too big".into())]);
        m.save(Config { gap: 0, ..config() }).unwrap();
        for id in [T, T + 1] { visit(&data, id); m.arrived(id).unwrap(); }
        while m.send_next(T + 9000).unwrap() {}
        assert_eq!(sent.lock().unwrap().len(), 1);
        m.queue(T, Kind::Arrival, b"").unwrap();
        assert!(m.send_next(T + GIVE_UP_MS + 1).unwrap() && m.waiting().is_empty());
    }

    #[test]
    fn tells_about_more_people() {
        let (m, sent, data) = mail("mail-test-4", vec![Failure::Later("offline".into())]);
        assert!(!m.wants_more());
        m.save(config()).unwrap();
        assert!(m.wants_more());
        visit(&data, T);
        m.arrived(T).unwrap();
        m.more(T + 60_000, 2, b"second").unwrap();
        assert_eq!(m.waiting().iter().map(|w| w.1).collect::<Vec<_>>(), [Kind::Arrival, Kind::More(2)]);
        assert!(m.send_next(T + 70_000).is_err());
        // both are still there after a restart
        let m = Mail::with_sender(&data, m.send).unwrap();
        while m.send_next(T + 70_000).unwrap() {}
        let sent = sent.lock().unwrap();
        assert!(sent.len() == 2 && m.waiting().is_empty());
        assert!(sent[0].contains("Someone is in the room") && sent[1].contains("Another person came in, 2 people now, 4:20 AM"), "{}", sent[1]);
        m.save(Config { more: false, ..config() }).unwrap();
        assert!(!m.wants_more());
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
