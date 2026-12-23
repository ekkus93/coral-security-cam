//! Room camera for the Coral Dev Board Mini.
//!   coral-security-cam set-password --data DIR --user NAME   (adds a user or changes a password, read from stdin)
//!   coral-security-cam remove-user --data DIR --user NAME   (never the last one)
//!   coral-security-cam count-users --data DIR   (for the installer; fails if the accounts file is damaged)
//!   coral-security-cam check-gmail     (whether Gmail can be reached; sends nothing)
//!   coral-security-cam run --data DIR --tflite LIB --model FILE [--listen 0.0.0.0:8443] [--camera /dev/video1]

use coral_security_cam::{Result, files::Unsynced, mail, pipeline::{self, App}, web};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs, io::{self, Write}, process, thread};

fn main() {
    if let Err(e) = start() {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

fn start() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (command, options) = args.split_first().ok_or("usage: coral-security-cam run|set-password|remove-user|count-users --data DIR ...")?;
    if options.len() % 2 != 0 { return Err("every option needs a value".into()) }
    let options: HashMap<&str, &str> = options.chunks(2).map(|c| (c[0].as_str(), c[1].as_str())).collect();
    if let Some(o) = options.keys().find(|o| !["--data", "--user", "--tflite", "--model", "--listen", "--camera"].contains(o)) {
        return Err(format!("unknown option {o}").into());
    }
    if command == "check-gmail" {
        println!("{}", if mail::check_connection()? { "Gmail answers" } else { "Gmail doesn't answer properly" });
        return Ok(());
    }
    let need = |o: &str| options.get(o).map(|s| s.to_string()).ok_or(format!("{o} is missing"));
    let data = PathBuf::from(need("--data")?);
    // recordings, password hash and TLS key: for this user only
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&data)?;
    match command.as_str() {
        "set-password" => {
            let user = need("--user")?;
            if user.is_empty() || user.len() > 64 || !user.chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c)) {
                return Err("user names can have letters, digits and . _ - @".into());
            }
            let mut p = String::new();
            io::stdin().read_line(&mut p)?;
            let hash = web::hash_password(p.trim_end_matches(['\r', '\n']))?;
            in_effect(web::update_users(&data, |users| { users.insert(user, hash); Ok(true) }))?;
            println!("saved; if the camera is running, restart it to end older logins");
            Ok(())
        }
        "remove-user" => {
            let user = need("--user")?;
            in_effect(web::update_users(&data, |users| {
                users.remove(&user).ok_or("no such user")?;
                if users.is_empty() { return Err("that is the only login; add another one before removing it".into()) }
                Ok(true)
            }))?;
            println!("removed; if the camera is running, restart it to end older logins");
            Ok(())
        }
        "count-users" => {
            println!("{}", web::load_users(&data)?.len());
            Ok(())
        }
        "run" => {
            if web::load_users(&data)?.is_empty() { return Err("no users yet: run set-password first".into()) }
            let listen = options.get("--listen").unwrap_or(&"0.0.0.0:8443").parse()?;
            let camera = options.get("--camera").unwrap_or(&"/dev/video1").to_string();
            run(data, need("--tflite")?, need("--model")?, listen, camera)
        }
        _ => Err(format!("unknown command {command}").into()),
    }
}

/// A change that may not survive a power cut is still one, so the service has to
/// be restarted for it like for any other.
fn in_effect(r: Result<bool>) -> Result<()> {
    match r {
        Err(e) if e.is::<Unsynced>() => { eprintln!("warning: {e}. Run this again to make sure."); Ok(()) }
        r => r.map(|_| ()),
    }
}

/// Gives the memory of pictures back at once. Otherwise the C library soon
/// keeps it, and small blocks in between stop it from ever shrinking.
fn return_memory() {
    // SAFETY: only changes a setting, before other threads exist.
    if unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 256 << 10) } != 1 { eprintln!("warning: can't set how memory is returned") }
}

fn run(data: PathBuf, tflite: String, model: String, listen: SocketAddr, camera: String) -> Result<()> {
    return_memory();
    wait_for_clock();
    let tls = tls(&data)?;
    let app = Arc::new(App::open(data)?);
    let router = web::router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    // if any part fails, stop everything; the service manager starts it again
    let repair_app = app.clone();
    // large clips take a while, and the website needn't wait for that
    thread::spawn(move || loop { repair_app.recover(); thread::sleep(std::time::Duration::from_secs(60)) });
    let mail_app = app.clone();
    thread::spawn(move || mail_app.mail.run());
    let pipeline_app = app.clone();
    thread::spawn(move || match pipeline::run(pipeline_app, tflite, model, camera) {
        // println! would panic, and never exit, if the terminal is gone
        Ok(()) => { let _ = writeln!(io::stdout(), "stopped"); process::exit(0) }
        Err(e) => { let _ = writeln!(io::stderr(), "error: {e}"); process::exit(1) }
    });
    println!("listening on https://{listen}");
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    runtime.spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else { return };
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        app.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    runtime.block_on(axum_server::bind_rustls(listen, tls).serve(router))?;
    Ok(())
}

/// The board has no clock battery; visits are named by time, so give NTP up to two minutes.
fn wait_for_clock() {
    let start = Instant::now();
    while !Path::new("/run/systemd/timesync/synchronized").exists() {
        if start.elapsed() > Duration::from_secs(120) {
            eprintln!("warning: the clock isn't synchronised; times may be wrong");
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Self-signed certificate, made on the first start and then kept.
fn tls(data: &Path) -> Result<axum_server::tls_rustls::RustlsConfig> {
    let (cert_file, key_file) = (data.join("tls-cert.pem"), data.join("tls-key.pem"));
    if !cert_file.exists() || !key_file.exists() {
        let host = fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_string();
        let mut names = vec!["localhost".to_string(), "192.168.100.2".into()];
        if !host.is_empty() { names.extend([format!("{host}.local"), host]) }
        // the address used for outgoing traffic, usually Wi-Fi (nothing is sent)
        if let Ok(ip) = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| { s.connect("192.0.2.1:9")?; s.local_addr() }) && ip.ip() != IpAddr::from([0, 0, 0, 0]) {
            names.push(ip.ip().to_string());
        }
        let made = rcgen::generate_simple_self_signed(names)?;
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&key_file)?;
        f.write_all(made.signing_key.serialize_pem().as_bytes())?;
        fs::write(&cert_file, made.cert.pem())?;
    }
    // ring has no post-quantum key exchange, but it cross-compiles without extra tools
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    let certs = CertificateDer::pem_file_iter(&cert_file)?.collect::<std::result::Result<Vec<_>, _>>()?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_no_client_auth().with_single_cert(certs, PrivateKeyDer::from_pem_file(&key_file)?)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config)))
}
