//! HTTPS server: login, live view, visits, settings and the web interface.

use crate::{Result, mail::Config, pipeline::{App, now_ms}, settings::{Settings, write_atomic}, setup::Setup};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::{Event, KeepAlive}},
    routing::{get, post},
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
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

pub struct Web {
    app: Arc<App>,
    sessions: Mutex<HashMap<String, Instant>>,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}
type Shared = State<Arc<Web>>;

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response { (self.0, Json(json!({ "error": self.1 }))).into_response() }
}
fn internal(e: impl std::fmt::Display) -> ApiError {
    eprintln!("web: {e}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on the camera".into())
}
type Api<T> = std::result::Result<T, ApiError>;

pub fn hash_password(password: &str) -> Result<String> {
    if password.chars().count() < 10 { return Err("the password needs at least 10 characters".into()) }
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| e.to_string())?;
    Ok(Argon2::default().hash_password(password.as_bytes(), &salt).map_err(|e| e.to_string())?.to_string())
}

/// User names and password hashes.
pub type Users = BTreeMap<String, String>;

pub fn load_users(data: &std::path::Path) -> Result<Users> {
    match std::fs::read(data.join("users.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Users::new()),
        Err(e) => Err(e.into()),
    }
}

pub fn save_users(data: &std::path::Path, users: &Users) -> Result<()> {
    write_atomic(&data.join("users.json"), &serde_json::to_vec_pretty(users)?)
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
        .route("/api/session", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/logout", post(logout))
        .route("/api/events", get(events))
        .route("/api/live.mjpg", get(live))
        .route("/api/visits", get(|State(w): Shared| async move { Json(w.app.store.list()) }))
        .route("/api/visits/{id}", axum::routing::delete(delete_visit))
        .route("/api/visits/{id}/{file}", get(visit_file))
        .route("/api/settings", get(|State(w): Shared| async move { Json(w.app.settings.read().unwrap().clone()) }).put(save_settings))
        .route("/api/email", get(|State(w): Shared| async move { Json(w.app.mail.view()) }).put(save_email))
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

async fn require_login(State(web): Shared, req: Request, next: Next) -> Response {
    let ok = session(req.headers()).is_some_and(|s| web.sessions.lock().unwrap().get(s).is_some_and(|end| *end > Instant::now()));
    if ok { next.run(req).await } else { ApiError(StatusCode::UNAUTHORIZED, "Please log in".into()).into_response() }
}

#[derive(Deserialize)]
struct Login { user: String, password: String }

async fn login(State(web): Shared, ConnectInfo(from): ConnectInfo<SocketAddr>, Json(body): Json<Login>) -> Api<Response> {
    let ip = from.ip();
    {
        // count the try before checking it, so parallel requests can't get around the limit
        let mut failures = web.failures.lock().unwrap();
        failures.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(3600));
        let (count, last) = failures.entry(ip).or_insert((0, Instant::now()));
        let wait = wait_after(*count).saturating_sub(last.elapsed());
        if !wait.is_zero() {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, format!("Too many tries. Wait {} seconds.", wait.as_secs() + 1)));
        }
        (*count, *last) = (*count + 1, Instant::now());
    }
    let w = web.clone();
    if !tokio::task::spawn_blocking(move || load_users(&w.app.data).map(|u| login_ok(&u, body.user.trim(), &body.password)).map_err(|e| e.to_string())).await.map_err(internal)?.map_err(internal)? {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "Wrong user name or password".into()));
    }
    web.failures.lock().unwrap().remove(&ip);
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(internal)?;
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let cookie = format!("{COOKIE}={token}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Strict", SESSION.as_secs());
    let mut sessions = web.sessions.lock().unwrap();
    sessions.retain(|_, end| *end > Instant::now());
    sessions.insert(token, Instant::now() + SESSION);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn logout(State(web): Shared, headers: HeaderMap) -> Response {
    if let Some(s) = session(&headers) { web.sessions.lock().unwrap().remove(s); }
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"))]).into_response()
}

async fn events(State(web): Shared) -> impl IntoResponse {
    let stream = WatchStream::new(web.app.status.subscribe())
        .map(|s| Ok::<_, Infallible>(Event::default().json_data(s).unwrap_or_default()));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn live(State(web): Shared) -> impl IntoResponse {
    // a slow viewer skips pictures instead of falling behind
    let stream = WatchStream::from_changes(web.app.live.subscribe()).map(|jpeg| {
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
    // ServeFile answers range requests, which video seeking needs
    Ok(ServeFile::new(web.app.store.path(id).join(file)).oneshot(req).await.map_err(internal)?.map(Body::new))
}

async fn delete_visit(State(web): Shared, Path(id): Path<i64>) -> Api<StatusCode> {
    let found = tokio::task::spawn_blocking(move || web.app.store.delete(id).map_err(|e| e.to_string())).await.map_err(internal)?.map_err(internal)?;
    if found { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError(StatusCode::NOT_FOUND, "No finished visit with this id".into())) }
}

async fn save_settings(State(web): Shared, Json(new): Json<Settings>) -> Api<Json<Settings>> {
    new.check().map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    // hold the lock so that file and memory agree
    let mut current = web.app.settings.write().unwrap();
    let data = serde_json::to_vec_pretty(&new).map_err(internal)?;
    write_atomic(&web.app.data.join("settings.json"), &data).map_err(internal)?;
    *current = new.clone();
    Ok(Json(new))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum SetupAction { Learn { minutes: u32, keep: bool }, Walk, Stop }

async fn change_setup(State(web): Shared, Json(action): Json<SetupAction>) -> Api<Json<Setup>> {
    let new = match action {
        SetupAction::Learn { minutes, keep } => {
            if !(1..=30).contains(&minutes) { return Err(ApiError(StatusCode::BAD_REQUEST, "Choose 1 to 30 minutes".into())) }
            Setup::learn(now_ms(), minutes, if keep { web.app.settings.read().unwrap().ignore.clone() } else { vec![] })
        }
        SetupAction::Walk => Setup::walk(now_ms()),
        SetupAction::Stop => Setup::Idle,
    };
    *web.app.setup.lock().unwrap() = new.clone();
    Ok(Json(new))
}

async fn save_email(State(web): Shared, Json(new): Json<Config>) -> Api<Json<serde_json::Value>> {
    web.app.mail.save(new).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(web.app.mail.view()))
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

    fn server(name: &str) -> Router {
        let data = crate::test_dir().join(name);
        let _ = std::fs::remove_dir_all(&data);
        let store = Store::open(&data.join("visits")).unwrap();
        store.add(Visit { id: 5, end: Some(9), people: 1, clip_seconds: Some(1.0) }).unwrap();
        std::fs::write(store.path(5).join("clip.mp4"), b"0123456789").unwrap();
        save_users(&data, &Users::from([("ann".into(), hash_password("correct horse").unwrap())])).unwrap();
        let app = App { settings: Default::default(), store, mail: Mail::open(&data).unwrap(), setup: Default::default(), data, status: watch::channel(Status::default()).0, live: watch::channel(Default::default()).0, stop: Default::default() };
        router(Arc::new(app))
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
            ("DELETE", "/api/visits/5"), ("GET", "/api/settings"), ("PUT", "/api/settings"), ("GET", "/api/email"), ("PUT", "/api/email"), ("GET", "/api/setup"), ("POST", "/api/setup"), ("POST", "/api/email/test"), ("POST", "/api/logout")] {
            assert_eq!(send(&r, m, p, "coral_session=00", HERE, "{}").await.status(), 401, "{m} {p}");
        }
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
        assert_eq!(axum::body::to_bytes(part.into_body(), 100).await.unwrap(), "234");
        assert_eq!(send(&r, "GET", "/api/visits/5/visit.json", c, None, "").await.status(), 404);
        assert_eq!(send(&r, "GET", "/api/visits/5/..%2f..%2fsettings.json", c, None, "").await.status(), 404);
        assert_eq!(send(&r, "PUT", "/api/settings", c, HERE, r#"{"threshold":7}"#).await.status(), 400);
        assert_eq!(send(&r, "PUT", "/api/settings", c, HERE, r#"{"threshold":0.5}"#).await.status(), 200);
        assert_eq!(send(&r, "POST", "/api/setup", c, HERE, r#"{"action":"learn","minutes":99,"keep":true}"#).await.status(), 400);
        for (action, phase) in [(r#"{"action":"learn","minutes":5,"keep":true}"#, "learning"), (r#"{"action":"walk"}"#, "walk"), (r#"{"action":"stop"}"#, "idle")] {
            let state = send(&r, "POST", "/api/setup", c, HERE, action).await;
            let state = axum::body::to_bytes(state.into_body(), 10_000).await.unwrap();
            assert!(String::from_utf8_lossy(&state).contains(&format!(r#""phase":"{phase}""#)));
        }
        let email = r#"{"enabled":true,"from":"a@gmail.com","to":["b@example.com"],"password":"topsecret"}"#;
        let saved = send(&r, "PUT", "/api/email", c, HERE, email).await;
        assert_eq!(saved.status(), 200);
        let shown = axum::body::to_bytes(saved.into_body(), 10_000).await.unwrap();
        assert!(!String::from_utf8_lossy(&shown).contains("topsecret"));
        assert_eq!(send(&r, "PUT", "/api/email", c, HERE, r#"{"to":["nobody"]}"#).await.status(), 400);
        assert_eq!(send(&r, "DELETE", "/api/visits/5", c, HERE, "").await.status(), 204);
        assert_eq!(send(&r, "POST", "/api/logout", c, HERE, "").await.status(), 204);
        assert_eq!(send(&r, "GET", "/api/visits", c, None, "").await.status(), 401);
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
}
