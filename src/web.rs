//! HTTPS server: login, live view, visits, settings and the web interface.

use crate::{Result, files::{Unsynced, in_place, write_atomic}, mail::Config, pipeline::{App, NotSaved, now_ms}, settings::{Edit, Rejected, Settings}, setup::Setup};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::{Event, KeepAlive}},
    routing::{get, post, put},
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fs::File;
use std::net::{IpAddr, SocketAddr};
use std::os::{fd::AsRawFd, unix::fs::{MetadataExt, OpenOptionsExt, lchown}};
use std::str::FromStr;
use std::sync::{Arc, Mutex, atomic::Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio_stream::{StreamExt, wrappers::WatchStream};
use tower::ServiceExt;
use tower_http::services::ServeFile;

#[derive(RustEmbed)]
#[folder = "web/dist"]
struct Assets;

const COOKIE: &str = "coral_session";
const SESSION: Duration = Duration::from_secs(14 * 24 * 3600);
/// Wrong passwords allowed per address before it has to wait.
const FREE_TRIES: u32 = 5;
const MIN_PASSWORD: usize = 10;

pub struct Web {
    app: Arc<App>,
    sessions: Mutex<HashMap<String, Session>>,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}
type Shared = State<Arc<Web>>;

#[derive(Clone)]
struct Session { user: String, end: Instant }

/// The login a request came with.
#[derive(Clone)]
struct Current { token: String, user: String }

impl Web {
    fn session(&self, token: &str) -> Option<Session> {
        self.sessions.lock().unwrap().get(token).filter(|s| s.end > Instant::now()).cloned()
    }

    /// Counts a password try before it is checked, so parallel requests can't get around the limit.
    fn count_try(&self, ip: IpAddr) -> Api<()> {
        let mut failures = self.failures.lock().unwrap();
        failures.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(3600));
        let (count, last) = failures.entry(ip).or_insert((0, Instant::now()));
        let wait = wait_after(*count).saturating_sub(last.elapsed());
        if !wait.is_zero() {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, format!("Too many tries. Wait {} seconds.", wait.as_secs() + 1)));
        }
        (*count, *last) = (*count + 1, Instant::now());
        Ok(())
    }
}

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response { (self.0, Json(json!({ "error": self.1 }))).into_response() }
}
fn internal(e: impl std::fmt::Display) -> ApiError {
    eprintln!("web: {e}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on the camera".into())
}
type Api<T> = std::result::Result<T, ApiError>;

/// A change that is in effect, but not certain to last. `while_unsure` is what
/// doesn't work until then.
fn unsure(e: &crate::Error, while_unsure: &str) -> ApiError {
    eprintln!("web: {e}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The change is in effect, but the storage has a problem, so a power cut could undo it. {while_unsure} until the camera has saved it for good. Reload this page to see how things are now."))
}

pub fn hash_password(password: &str) -> Result<String> {
    if password.chars().count() < MIN_PASSWORD { return Err(format!("the password needs at least {MIN_PASSWORD} characters").into()) }
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| e.to_string())?;
    Ok(Argon2::default().hash_password(password.as_bytes(), &salt).map_err(|e| e.to_string())?.to_string())
}

/// User names and password hashes.
pub type Users = BTreeMap<String, String>;

pub fn load_users(data: &std::path::Path) -> Result<Users> {
    let file = data.join("users.json");
    match std::fs::read(&file) {
        Ok(b) => Ok(serde_json::from_slice(&b).map_err(|e| format!("{} is damaged and was left as it is: {e}", file.display()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Users::new()),
        Err(e) => Err(e.into()),
    }
}

/// Changes the accounts, one writer at a time: the command line and the running website are separate processes,
/// so they share a lock file. `change` gets the accounts as they are now; they are saved only if it returns true.
/// After an `Unsynced` error, the change is in effect all the same.
pub fn update_users(data: &std::path::Path, change: impl FnOnce(&mut Users) -> Result<bool>) -> Result<bool> {
    let lock_file = data.join("users.lock");
    let lock = File::options().read(true).append(true).create(true).mode(0o600).open(&lock_file)?;
    give_to_owner(data, &lock_file)?;
    lock.lock()?; // released when the file is closed
    let mut users = load_users(data)?;
    if !change(&mut users)? { return Ok(false) }
    let file = data.join("users.json");
    let saved = write_atomic(&file, &serde_json::to_vec_pretty(&users)?);
    if in_place(&saved) { give_to_owner(data, &file)? }
    saved.map(|_| true)
}

/// Files made by root would lock out the service's user, so they get the data directory's owner.
/// lchown, so that a link put there can't redirect this to another file.
fn give_to_owner(data: &std::path::Path, file: &std::path::Path) -> Result<()> {
    let (dir, now) = (std::fs::metadata(data)?, std::fs::symlink_metadata(file)?);
    if (now.uid(), now.gid()) != (dir.uid(), dir.gid()) { lchown(file, Some(dir.uid()), Some(dir.gid()))? }
    Ok(())
}

/// Takes equally long for unknown users, so that names can't be guessed.
fn login_ok(users: &Users, user: &str, password: &str) -> bool {
    match users.get(user) {
        Some(hash) => password_ok(hash, password),
        None => {
            if let Some(hash) = users.values().next() { password_ok(hash, password); }
            false
        }
    }
}

fn password_ok(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// How long an address has to wait after `failures` wrong passwords.
fn wait_after(failures: u32) -> Duration {
    match failures.checked_sub(FREE_TRIES) {
        None => Duration::ZERO,
        Some(n) => Duration::from_secs((5 << n.min(8)).min(900)),
    }
}

pub fn router(app: Arc<App>) -> Router {
    let web = Arc::new(Web { app, sessions: Mutex::default(), failures: Mutex::default() });
    let private = Router::new()
        .route("/api/session", get(|Extension(c): Extension<Current>| async move { Json(json!({ "user": c.user })) }))
        .route("/api/password", put(change_password))
        .route("/api/logout", post(logout))
        .route("/api/events", get(events))
        .route("/api/live.mjpg", get(live))
        .route("/api/visits", get(|w: Shared| apart(w, |app| app.store.list())))
        .route("/api/visits/{id}", axum::routing::delete(delete_visit))
        .route("/api/visits/{id}/{file}", get(visit_file))
        .route("/api/settings", get(|w: Shared| apart(w, |app| app.settings.read().unwrap().clone())).put(save_settings))
        .route("/api/email", get(|w: Shared| apart(w, |app| app.mail.view())).put(save_email))
        .route("/api/setup", get(|State(w): Shared| async move { Json(w.app.setup.lock().unwrap().clone()) }).post(change_setup))
        .route("/api/email/test", post(test_email))
        .route_layer(middleware::from_fn_with_state(web.clone(), require_login));
    Router::new()
        .route("/api/login", post(login))
        .merge(private)
        .fallback(asset)
        .layer(middleware::from_fn(protect))
        .layer(DefaultBodyLimit::max(64 << 10))
        .with_state(web)
}

/// Answers with what may have to wait for the disk. Meanwhile live pictures
/// and events go on.
async fn apart<T: Send + 'static>(State(web): Shared, f: fn(&App) -> T) -> Api<Json<T>> {
    tokio::task::spawn_blocking(move || Json(f(&web.app))).await.map_err(internal)
}

/// Security headers, and no changes on behalf of other websites.
async fn protect(req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) && !same_origin(req.headers(), req.uri()) {
        return ApiError(StatusCode::FORBIDDEN, "Request from another site".into()).into_response();
    }
    let api = req.uri().path().starts_with("/api/");
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
    if api { h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store")); }
    res
}

fn same_origin(h: &HeaderMap, uri: &Uri) -> bool {
    // HTTP/2 sends the host as part of the URI
    let host = uri.authority().map(|a| a.as_str()).or_else(|| h.get(header::HOST)?.to_str().ok());
    match (h.get(header::ORIGIN).and_then(|o| o.to_str().ok()), host) {
        (Some(origin), Some(host)) => origin.split_once("://").is_some_and(|(_, o)| o.eq_ignore_ascii_case(host)),
        _ => false,
    }
}

fn session(h: &HeaderMap) -> Option<&str> {
    h.get_all(header::COOKIE).iter().filter_map(|c| c.to_str().ok()).flat_map(|c| c.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

async fn require_login(State(web): Shared, mut req: Request, next: Next) -> Response {
    let current = session(req.headers()).and_then(|t| Some(Current { token: t.into(), user: web.session(t)?.user }));
    let Some(current) = current else { return ApiError(StatusCode::UNAUTHORIZED, "Please log in".into()).into_response() };
    req.extensions_mut().insert(current);
    next.run(req).await
}

#[derive(Deserialize)]
struct Login { user: String, password: String }

async fn login(State(web): Shared, ConnectInfo(from): ConnectInfo<SocketAddr>, Json(body): Json<Login>) -> Api<Response> {
    let ip = from.ip();
    web.count_try(ip)?;
    let w = web.clone();
    let user = body.user.trim().to_string();
    let name = user.clone();
    if !tokio::task::spawn_blocking(move || load_users(&w.app.data).map(|u| login_ok(&u, &name, &body.password)).map_err(|e| e.to_string())).await.map_err(internal)?.map_err(internal)? {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "Wrong user name or password".into()));
    }
    web.failures.lock().unwrap().remove(&ip);
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(internal)?;
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let cookie = format!("{COOKIE}={token}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Strict", SESSION.as_secs());
    let mut sessions = web.sessions.lock().unwrap();
    sessions.retain(|_, s| s.end > Instant::now());
    sessions.insert(token, Session { user, end: Instant::now() + SESSION });
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn logout(State(web): Shared, headers: HeaderMap) -> Response {
    if let Some(s) = session(&headers) { web.sessions.lock().unwrap().remove(s); }
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"))]).into_response()
}

#[derive(Deserialize)]
struct NewPassword { current: String, new: String }

/// Changes the password of whoever is logged in, and ends that user's other logins.
async fn change_password(State(web): Shared, ConnectInfo(from): ConnectInfo<SocketAddr>, Extension(me): Extension<Current>, Json(body): Json<NewPassword>) -> Api<StatusCode> {
    if body.new.chars().count() < MIN_PASSWORD {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("The new password needs at least {MIN_PASSWORD} characters")));
    }
    web.count_try(from.ip())?;
    let (w, user) = (web.clone(), me.user.clone());
    let changed = tokio::task::spawn_blocking(move || {
        // what happened to the last change has to be certain first
        w.app.settle_users()?;
        let r = update_users(&w.app.data, |users| {
            if !login_ok(users, &user, &body.current) { return Ok(false) }
            users.insert(user, hash_password(&body.new)?);
            Ok(true)
        });
        // still a change, so other logins have to end
        if r.as_ref().is_err_and(|e| e.is::<Unsynced>()) { w.app.unsynced_users.store(true, Relaxed); return Ok((true, r.err())) }
        r.map(|changed| (changed, None))
    }).await.map_err(internal)?;
    let (changed, problem) = changed.map_err(|e: crate::Error| internal(e))?;
    // not 401, which would mean that the login has ended
    if !changed { return Err(ApiError(StatusCode::FORBIDDEN, "The current password is wrong".into())) }
    web.failures.lock().unwrap().remove(&from.ip());
    web.sessions.lock().unwrap().retain(|token, s| s.user != me.user || *token == me.token);
    if let Some(e) = problem { return Err(unsure(&e, "Use the new password; it can't be changed again")) }
    Ok(StatusCode::NO_CONTENT)
}

async fn events(State(web): Shared, Extension(me): Extension<Current>) -> impl IntoResponse {
    let stream = WatchStream::new(web.app.status.subscribe())
        .take_while(move |_| web.session(&me.token).is_some())
        .map(|s| Ok::<_, Infallible>(Event::default().json_data(s).unwrap_or_default()));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn live(State(web): Shared, Extension(me): Extension<Current>) -> impl IntoResponse {
    // a slow viewer skips pictures instead of falling behind
    let stream = WatchStream::from_changes(web.app.live.subscribe()).take_while(move |_| web.session(&me.token).is_some()).map(|jpeg| {
        let mut part = format!("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len()).into_bytes();
        part.extend(jpeg.iter());
        part.extend(b"\r\n");
        Ok::<_, Infallible>(Bytes::from(part))
    });
    ([(header::CONTENT_TYPE, "multipart/x-mixed-replace; boundary=frame")], Body::from_stream(stream))
}

async fn visit_file(State(web): Shared, Path((id, file)): Path<(i64, String)>, req: Request) -> Api<Response> {
    if !matches!(file.as_str(), "snapshot.jpg" | "clip.mp4") {
        return Err(ApiError(StatusCode::NOT_FOUND, "No such file".into()));
    }
    let clip = file == "clip.mp4";
    // a clip is looked at closely when it is asked for the first time
    let found = tokio::task::spawn_blocking(move || if clip { web.app.store.clip(id) } else { web.app.store.picture(id, &file) }.map_err(|e| e.to_string())).await.map_err(internal)?.map_err(internal)?;
    let Some(found) = found else { return Err(ApiError(StatusCode::NOT_FOUND, if clip { "This visit has no complete clip" } else { "This visit has no picture" }.into())) };
    // ServeFile answers range requests, which video seeking needs. It gets the
    // file that was checked, not whatever has its name by now.
    let kind = if clip { mime_guess::mime::Mime::from_str("video/mp4") } else { Ok(mime_guess::mime::IMAGE_JPEG) }.map_err(internal)?;
    let res = ServeFile::new_with_mime(format!("/proc/self/fd/{}", found.as_raw_fd()), &kind).oneshot(req).await.map_err(internal)?.map(Body::new);
    drop(found); // it has its own by now
    Ok(res)
}

async fn delete_visit(State(web): Shared, Path(id): Path<i64>) -> Api<StatusCode> {
    let found = tokio::task::spawn_blocking(move || web.app.store.delete(id).map_err(|e| e.to_string())).await.map_err(internal)?.map_err(internal)?;
    if found { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError(StatusCode::NOT_FOUND, "No finished visit with this id".into())) }
}

async fn save_settings(State(web): Shared, Json(body): Json<serde_json::Value>) -> Api<Json<Settings>> {
    // older pages send all settings, which can't be told apart from a stale copy
    if body.get("changes").is_none() {
        return Err(ApiError(StatusCode::CONFLICT, "This page is out of date. Reload it, then save again.".into()));
    }
    let edit: Edit = serde_json::from_value(body).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    let saved = tokio::task::spawn_blocking(move || web.app.save_settings(&edit)).await.map_err(internal)?;
    saved.map(Json).map_err(|e| match e {
        NotSaved::Rejected(Rejected::Stale) => ApiError(StatusCode::CONFLICT, "These settings were changed somewhere else".into()),
        NotSaved::Rejected(Rejected::Invalid(why)) => ApiError(StatusCode::BAD_REQUEST, why),
        NotSaved::Failed(e) if e.is::<Unsynced>() => unsure(&e, "Nothing is recorded"),
        NotSaved::Failed(e) => internal(e),
    })
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum SetupAction { Learn { minutes: u32, keep: bool }, Walk, Stop }

async fn change_setup(State(web): Shared, Json(action): Json<SetupAction>) -> Api<Json<Setup>> {
    // these may be locked while a change is being saved
    let ignored = if matches!(action, SetupAction::Learn { keep: true, .. }) { apart(State(web.clone()), |app| app.settings.read().unwrap().ignore.clone()).await?.0 } else { vec![] };
    let new = match action {
        SetupAction::Learn { minutes, .. } => {
            if !(1..=30).contains(&minutes) { return Err(ApiError(StatusCode::BAD_REQUEST, "Choose 1 to 30 minutes".into())) }
            Setup::learn(now_ms(), minutes, ignored)
        }
        SetupAction::Walk => Setup::walk(now_ms()),
        SetupAction::Stop => Setup::Idle,
    };
    let mut setup = web.app.setup.lock().unwrap();
    *setup = new.clone();
    web.app.gate.set_setup(new.pausing(), now_ms());
    Ok(Json(new))
}

#[derive(Deserialize)]
struct EmailEdit { revision: u64, config: Config }

async fn save_email(State(web): Shared, Json(body): Json<serde_json::Value>) -> Api<Json<serde_json::Value>> {
    // older pages can't tell which settings they started from
    if body.get("revision").is_none() {
        return Err(ApiError(StatusCode::CONFLICT, "This page is out of date. Reload it, then save again.".into()));
    }
    let edit: EmailEdit = serde_json::from_value(body).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    // can wait for an email that is being sent
    let w = web.clone();
    let saved = tokio::task::spawn_blocking(move || w.app.mail.edit(edit.revision, edit.config)).await.map_err(internal)?;
    let saved = saved.map_err(|e| if e.is::<Unsynced>() { unsure(&e, "No emails are sent") } else if e.is::<std::io::Error>() { internal(e) } else { ApiError(StatusCode::BAD_REQUEST, e.to_string()) })?;
    if !saved {
        return Err(ApiError(StatusCode::CONFLICT, "Not saved: the email settings were changed elsewhere, such as in another tab. Reload the page to see them, then make your change again.".into()));
    }
    apart(State(web), |app| app.mail.view()).await
}

async fn test_email(State(web): Shared) -> Api<StatusCode> {
    tokio::task::spawn_blocking(move || web.app.mail.test().map_err(|e| e.to_string())).await.map_err(internal)?
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, e))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") { return ApiError(StatusCode::NOT_FOUND, "Not found".into()).into_response() }
    // unknown paths are pages of the web interface
    let (name, file) = match Assets::get(path) {
        Some(f) if !path.is_empty() => (path, f),
        _ => match Assets::get("index.html") {
            Some(f) => ("index.html", f),
            None => return (StatusCode::NOT_FOUND, "web interface not built").into_response(),
        },
    };
    let cache = if name.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let kind = mime_guess::from_path(name).first_or_octet_stream();
    ([(header::CONTENT_TYPE, kind.as_ref()), (header::CACHE_CONTROL, cache)], file.data).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mail::Mail, pipeline::Status, visits::{Store, Visit}};
    use tokio::sync::watch;

    fn server(name: &str) -> Router { router(server_app(name)) }

    fn server_app(name: &str) -> Arc<App> {
        let data = crate::test_dir().join(name);
        let _ = std::fs::remove_dir_all(&data);
        let store = Store::open(&data.join("visits")).unwrap();
        store.add(Visit { id: 5, end: Some(9), people: 1, clip_seconds: Some(1.0), saving: false, key: 0, start: 0 }).unwrap();
        let mut w = crate::mp4::Mp4Writer::new(&store.path(5).join("clip.mp4"), 1280, 720);
        w.write_chunk(&[crate::mp4::fake(500, 7, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.finish().unwrap();
        std::fs::write(store.path(5).join("snapshot.jpg"), b"0123456789").unwrap();
        add_user(&data, "ann", "correct horse");
        let app = App { gate: crate::gate::Gate::new(&Settings::default()), settings: Default::default(), mail: Mail::open(&data, store.shared.clone()).unwrap(), store, setup: Default::default(), data, status: watch::channel(Status::default()).0, live: watch::channel(Default::default()).0, capture: Default::default(), stop: Default::default(), unsynced: Default::default(), unsynced_users: Default::default(), requeue: Default::default() };
        Arc::new(app)
    }

    fn add_user(data: &std::path::Path, name: &str, password: &str) {
        let hash = hash_password(password).unwrap();
        update_users(data, |users| { users.insert(name.into(), hash); Ok(true) }).unwrap();
    }

    async fn send(r: &Router, method: &str, path: &str, cookie: &str, origin: Option<&str>, body: &str) -> Response {
        let mut b = Request::builder().method(method).uri(path).header("host", "cam:8443").header("content-type", "application/json").header("cookie", cookie);
        if let Some(o) = origin { b = b.header("origin", o) }
        if method == "GET" { b = b.header("range", "bytes=2-4") }
        let mut req = b.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 1))));
        r.clone().oneshot(req).await.unwrap()
    }
    const HERE: Option<&str> = Some("https://cam:8443");

    #[tokio::test]
    async fn everything_private_needs_a_login() {
        let r = server("web-test-1");
        for (m, p) in [("GET", "/api/session"), ("GET", "/api/events"), ("GET", "/api/live.mjpg"), ("GET", "/api/visits"), ("GET", "/api/visits/5/clip.mp4"),
            ("DELETE", "/api/visits/5"), ("GET", "/api/settings"), ("PUT", "/api/settings"), ("GET", "/api/email"), ("PUT", "/api/email"), ("GET", "/api/setup"), ("POST", "/api/setup"), ("POST", "/api/email/test"), ("PUT", "/api/password"), ("POST", "/api/logout")] {
            assert_eq!(send(&r, m, p, "coral_session=00", HERE, "{}").await.status(), 401, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn events_go_on_while_others_wait_for_the_disk() {
        let app = server_app("web-test-20");
        let r = router(app.clone());
        let res = send(&r, "POST", "/api/login", "", HERE, r#"{"user":"ann","password":"correct horse"}"#).await;
        let cookie = res.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();
        // a change is being saved
        let (locked, saved) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let a = app.clone();
        let saver = std::thread::spawn(move || { let _s = a.settings.write().unwrap(); locked.0.send(()).unwrap(); let _ = saved.1.recv(); });
        locked.1.recv().unwrap();
        let (r2, c2) = (r.clone(), cookie.clone());
        let waiting = tokio::spawn(async move { send(&r2, "GET", "/api/settings", &c2, None, "").await.status() });
        let setup = { let (r, c) = (r.clone(), cookie.clone()); tokio::spawn(async move { send(&r, "POST", "/api/setup", &c, HERE, r#"{"action":"learn","minutes":1,"keep":true}"#).await.status() }) };
        tokio::time::sleep(Duration::from_millis(50)).await;
        // all of this runs on a single thread
        let events = tokio::time::timeout(Duration::from_secs(5), send(&r, "GET", "/api/events", &cookie, None, "")).await.unwrap();
        assert_eq!((events.status(), waiting.is_finished(), setup.is_finished()), (StatusCode::OK, false, false));
        saved.0.send(()).unwrap();
        assert_eq!((waiting.await.unwrap(), setup.await.unwrap()), (StatusCode::OK, StatusCode::OK));
        saver.join().unwrap();
    }

    #[tokio::test]
    async fn a_visit_in_the_wrong_place_is_neither_shown_nor_deleted() {
        let app = server_app("web-test-21");
        let r = router(app.clone());
        let res = send(&r, "POST", "/api/login", "", HERE, r#"{"user":"ann","password":"correct horse"}"#).await;
        let cookie = res.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();
        app.store.add(Visit { id: 7, end: Some(9), people: 1, ..Visit::default() }).unwrap();
        let (five, seven, aside) = (app.store.path(5), app.store.path(7), app.data.join("aside"));
        std::fs::copy(five.join("clip.mp4"), seven.join("clip.mp4")).unwrap();
        assert_eq!(send(&r, "GET", "/api/visits/5/clip.mp4", &cookie, None, "").await.status(), StatusCode::PARTIAL_CONTENT);
        std::fs::rename(&five, &aside).unwrap();
        std::fs::rename(&seven, &five).unwrap();
        for (method, file) in [("GET", "/clip.mp4"), ("GET", "/snapshot.jpg"), ("DELETE", "")] {
            assert!(!send(&r, method, &format!("/api/visits/5{file}"), &cookie, HERE, "").await.status().is_success(), "{method} {file}");
        }
        assert!(five.join("clip.mp4").exists() && aside.join("clip.mp4").exists());
        std::fs::rename(&five, &seven).unwrap();
        std::fs::rename(&aside, &five).unwrap();
        assert_eq!(send(&r, "DELETE", "/api/visits/5", &cookie, HERE, "").await.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn login_then_use() {
        let r = server("web-test-2");
        assert_eq!(send(&r, "POST", "/api/login", "", HERE, r#"{"user":"bob","password":"correct horse"}"#).await.status(), 401);
        assert_eq!(send(&r, "POST", "/api/login", "", Some("https://evil"), r#"{"user":"ann","password":"correct horse"}"#).await.status(), 403);
        assert_eq!(send(&r, "POST", "/api/login", "", None, r#"{"user":"ann","password":"correct horse"}"#).await.status(), 403);
        let res = send(&r, "POST", "/api/login", "", HERE, r#"{"user":"ann","password":"correct horse"}"#).await;
        assert_eq!(res.status(), 204);
        let set = res.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(set.contains("HttpOnly") && set.contains("Secure") && set.contains("SameSite=Strict"));
        let c = set.split(';').next().unwrap();
        assert_eq!(send(&r, "GET", "/api/visits", c, None, "").await.status(), 200);
        let part = send(&r, "GET", "/api/visits/5/clip.mp4", c, None, "").await;
        assert_eq!(part.status(), 206);
        assert_eq!(part.headers()["content-type"], "video/mp4");
        // bytes 2 to 4 of the size and the name of the first box
        assert_eq!(axum::body::to_bytes(part.into_body(), 100).await.unwrap()[2..], b"f"[..]);
        let picture = send(&r, "GET", "/api/visits/5/snapshot.jpg", c, None, "").await;
        assert!(picture.status() == 206 && picture.headers()["content-type"] == "image/jpeg");
        assert_eq!(axum::body::to_bytes(picture.into_body(), 100).await.unwrap(), "234");
        assert_eq!(send(&r, "GET", "/api/visits/5/visit.json", c, None, "").await.status(), 404);
        assert_eq!(send(&r, "GET", "/api/visits/5/..%2f..%2fsettings.json", c, None, "").await.status(), 404);
        assert_eq!(send(&r, "PUT", "/api/settings", c, HERE, r#"{"base":{"threshold":0.5},"changes":{"threshold":7}}"#).await.status(), 400);
        assert_eq!(send(&r, "PUT", "/api/settings", c, HERE, r#"{"base":{"threshold":0.5},"changes":{"threshold":0.5}}"#).await.status(), 200);
        assert_eq!(send(&r, "POST", "/api/setup", c, HERE, r#"{"action":"learn","minutes":99,"keep":true}"#).await.status(), 400);
        for (action, phase) in [(r#"{"action":"learn","minutes":5,"keep":true}"#, "learning"), (r#"{"action":"walk"}"#, "walk"), (r#"{"action":"stop"}"#, "idle")] {
            let state = send(&r, "POST", "/api/setup", c, HERE, action).await;
            let state = axum::body::to_bytes(state.into_body(), 10_000).await.unwrap();
            assert!(String::from_utf8_lossy(&state).contains(&format!(r#""phase":"{phase}""#)));
        }
        let config = r#"{"enabled":true,"from":"a@gmail.com","to":["b@example.com"],"password":"topsecret"}"#;
        assert_eq!(send(&r, "PUT", "/api/email", c, HERE, config).await.status(), 409);
        let email = &format!(r#"{{"revision":0,"config":{config}}}"#);
        let saved = async || String::from_utf8(axum::body::to_bytes(send(&r, "GET", "/api/email", c, None, "").await.into_body(), 5000).await.unwrap().to_vec()).unwrap().contains(r#""saved":true"#);
        assert!(!saved().await);
        let saved = send(&r, "PUT", "/api/email", c, HERE, email).await;
        assert_eq!(saved.status(), 200);
        let shown = axum::body::to_bytes(saved.into_body(), 10_000).await.unwrap();
        assert!(!String::from_utf8_lossy(&shown).contains("topsecret"));
        assert_eq!(send(&r, "PUT", "/api/email", c, HERE, r#"{"revision":1,"config":{"to":["nobody"]}}"#).await.status(), 400);
        assert_eq!(send(&r, "PUT", "/api/email", c, HERE, email).await.status(), 409);
        assert_eq!(send(&r, "DELETE", "/api/visits/5", c, HERE, "").await.status(), 204);
        assert_eq!(send(&r, "POST", "/api/logout", c, HERE, "").await.status(), 204);
        assert_eq!(send(&r, "GET", "/api/visits", c, None, "").await.status(), 401);
    }

    async fn log_in(r: &Router, password: &str) -> Option<String> {
        let res = send(r, "POST", "/api/login", "", HERE, &json!({ "user": "ann", "password": password }).to_string()).await;
        Some(res.headers().get("set-cookie")?.to_str().unwrap().split(';').next()?.to_string())
    }

    #[tokio::test]
    async fn switches_interrupt_recording() {
        let app = server_app("web-test-6");
        let r = router(app.clone());
        let c = log_in(&r, "correct horse").await.unwrap();
        let mut period = app.gate.check(now_ms());
        // each change counts, even if no picture is taken in between
        for (method, path, off, on) in [("PUT", "/api/settings", r#"{"base":{"armed":true},"changes":{"armed":false}}"#, r#"{"base":{"armed":false},"changes":{"armed":true}}"#),
            ("POST", "/api/setup", r#"{"action":"walk"}"#, r#"{"action":"stop"}"#), ("POST", "/api/setup", r#"{"action":"learn","minutes":5,"keep":true}"#, r#"{"action":"stop"}"#)] {
            for body in [off, on] { assert_eq!(send(&r, method, path, &c, HERE, body).await.status(), 200) }
            assert_eq!(app.gate.check(now_ms()), period + 2, "{off}");
            period += 2;
        }
    }

    #[tokio::test]
    async fn saves_edits_without_overwriting_newer_settings() {
        let app = server_app("web-test-7");
        let r = router(app.clone());
        let c = log_in(&r, "correct horse").await.unwrap();
        let file = app.data.join("settings.json");
        let put = async |body: &str| send(&r, "PUT", "/api/settings", &c, HERE, body).await.status();
        assert_eq!(put(r#"{"base":{"max_clip":60},"changes":{"max_clip":90}}"#).await, 200);
        // a second page that loaded before that change
        assert_eq!(put(r#"{"base":{"empty_after":30},"changes":{"empty_after":45}}"#).await, 200);
        let saved = Settings::load(&file).unwrap();
        assert_eq!((saved.max_clip, saved.empty_after), (90, 45));
        // refused requests change neither the file nor what is in use
        for (body, status) in [
            (r#"{"base":{"max_clip":60},"changes":{"max_clip":120}}"#, 409),
            (r#"{"base":{"max_clip":90},"changes":{"max_clip":1}}"#, 400),
            (r#"{"changes":{"max_clip":120}}"#, 400),
            // whole documents, as older pages send them
            (r#"{"max_clip":60}"#, 409),
            (&serde_json::to_string(&Settings::default()).unwrap(), 409),
        ] {
            assert_eq!(put(body).await, status, "{body}");
            assert_eq!(Settings::load(&file).unwrap(), saved, "{body}");
            assert_eq!(*app.settings.read().unwrap(), saved, "{body}");
        }
    }

    #[tokio::test]
    async fn changes_the_password() {
        let r = server("web-test-4");
        let (mine, other) = (log_in(&r, "correct horse").await.unwrap(), log_in(&r, "correct horse").await.unwrap());
        let open = send(&r, "GET", "/api/events", &other, None, "").await;
        let change = |current: &str, new: &str| json!({ "current": current, "new": new }).to_string();
        assert_eq!(send(&r, "PUT", "/api/password", &mine, HERE, &change("wrong", "battery staple")).await.status(), 403);
        assert_eq!(send(&r, "PUT", "/api/password", &mine, HERE, &change("correct horse", "short")).await.status(), 400);
        assert_eq!(send(&r, "PUT", "/api/password", &mine, Some("https://evil"), &change("correct horse", "battery staple")).await.status(), 403);
        assert_eq!(send(&r, "GET", "/api/session", &other, None, "").await.status(), 200);
        assert_eq!(send(&r, "PUT", "/api/password", &mine, HERE, &change("correct horse", "battery staple")).await.status(), 204);
        assert_eq!(send(&r, "GET", "/api/session", &mine, None, "").await.status(), 200);
        assert_eq!(send(&r, "GET", "/api/session", &other, None, "").await.status(), 401);
        // what the other device already had open ends too
        let rest = tokio::time::timeout(Duration::from_secs(5), axum::body::to_bytes(open.into_body(), 10_000)).await;
        assert!(rest.expect("the stream should end").unwrap().is_empty());
        assert!(log_in(&r, "correct horse").await.is_none());
        assert!(log_in(&r, "battery staple").await.is_some());
    }

    /// The command line adds a user while the website is changing a password.
    #[tokio::test]
    async fn password_change_waits_for_other_writers() {
        let app = server_app("web-test-10");
        let r = router(app.clone());
        let c = log_in(&r, "correct horse").await.unwrap();
        let (locked, ready) = std::sync::mpsc::channel();
        let data = app.data.clone();
        let other = std::thread::spawn(move || update_users(&data, |users| {
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(1));
            users.insert("bob".into(), "hash".into());
            Ok(true)
        }).unwrap());
        ready.recv().unwrap();
        assert_eq!(send(&r, "PUT", "/api/password", &c, HERE, r#"{"current":"correct horse","new":"battery staple"}"#).await.status(), 204);
        other.join().unwrap();
        let users = load_users(&app.data).unwrap();
        assert_eq!(users["bob"], "hash");
        assert!(password_ok(&users["ann"], "battery staple"));
    }

    #[test]
    fn concurrent_account_changes_are_all_kept() {
        let data = crate::test_dir().join("web-test-8");
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::thread::scope(|s| for i in 0..20 {
            let data = &data;
            s.spawn(move || update_users(data, |users| { users.insert(format!("user{i}"), "hash".into()); Ok(true) }).unwrap());
        });
        assert_eq!(load_users(&data).unwrap().len(), 20);
    }

    #[test]
    fn damaged_accounts_are_reported_and_left_alone() {
        let data = crate::test_dir().join("web-test-9");
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("users.json"), "{broken").unwrap();
        let e = update_users(&data, |_| Ok(true)).unwrap_err();
        assert!(e.to_string().contains("users.json is damaged"), "{e}");
        assert_eq!(std::fs::read(data.join("users.json")).unwrap(), b"{broken");
    }

    #[tokio::test]
    async fn slows_down_guessing_the_current_password() {
        let r = server("web-test-5");
        let c = log_in(&r, "correct horse").await.unwrap();
        for _ in 0..FREE_TRIES {
            assert_eq!(send(&r, "PUT", "/api/password", &c, HERE, r#"{"current":"wrong","new":"battery staple"}"#).await.status(), 403);
        }
        assert_eq!(send(&r, "PUT", "/api/password", &c, HERE, r#"{"current":"correct horse","new":"battery staple"}"#).await.status(), 429);
    }

    #[tokio::test]
    async fn slows_down_guessing() {
        let r = server("web-test-3");
        for _ in 0..FREE_TRIES {
            assert_eq!(send(&r, "POST", "/api/login", "", HERE, r#"{"user":"ann","password":"wrong"}"#).await.status(), 401);
        }
        assert_eq!(send(&r, "POST", "/api/login", "", HERE, r#"{"user":"ann","password":"correct horse"}"#).await.status(), 429);
        assert!(wait_after(4).is_zero() && wait_after(6) == Duration::from_secs(10) && wait_after(1000) == Duration::from_secs(900));
    }

    #[tokio::test]
    async fn an_uncertain_password_change_is_one() {
        let app = server_app("web-test-11");
        let r = router(app.clone());
        let (mine, other) = (log_in(&r, "correct horse").await.unwrap(), log_in(&r, "correct horse").await.unwrap());
        let change = |current: &str, new: &str| json!({ "current": current, "new": new }).to_string();
        crate::files::broken::set(&app.data, true);
        let res = send(&r, "PUT", "/api/password", &mine, HERE, &change("correct horse", "battery staple")).await;
        assert_eq!(res.status(), 500);
        assert!(String::from_utf8_lossy(&axum::body::to_bytes(res.into_body(), 5000).await.unwrap()).contains("Use the new password"));
        assert_eq!(send(&r, "GET", "/api/session", &other, None, "").await.status(), 401, "signed out all the same");
        assert_eq!(send(&r, "GET", "/api/session", &mine, None, "").await.status(), 200);
        assert!(log_in(&r, "correct horse").await.is_none() && log_in(&r, "battery staple").await.is_some());
        // not again until that is certain
        assert_eq!(send(&r, "PUT", "/api/password", &mine, HERE, &change("battery staple", "third password")).await.status(), 500);
        assert!(log_in(&r, "battery staple").await.is_some());
        crate::files::broken::set(&app.data, false);
        app.recover();
        assert!(!app.unsynced_users.load(Relaxed));
        assert_eq!(send(&r, "PUT", "/api/password", &mine, HERE, &change("battery staple", "third password")).await.status(), 204);
        assert!(log_in(&r, "third password").await.is_some());
    }

    #[tokio::test]
    async fn says_when_a_change_may_not_last() {
        let app = server_app("web-test-12");
        let r = router(app.clone());
        let c = log_in(&r, "correct horse").await.unwrap();
        crate::files::broken::set(&app.data, true);
        let text = async |path: &str, body: &str| {
            let res = send(&r, "PUT", path, &c, HERE, body).await;
            assert_eq!(res.status(), 500);
            String::from_utf8_lossy(&axum::body::to_bytes(res.into_body(), 5000).await.unwrap()).into_owned()
        };
        assert!(text("/api/settings", r#"{"base":{"max_clip":60},"changes":{"max_clip":77}}"#).await.contains("Nothing is recorded"));
        assert_eq!(app.settings.read().unwrap().max_clip, 77);
        let email = r#"{"revision":0,"config":{"enabled":true,"from":"a@gmail.com","to":["b@example.com"],"password":"topsecret"}}"#;
        assert!(text("/api/email", email).await.contains("No emails are sent"));
        crate::files::broken::set(&app.data, false);
    }
}
