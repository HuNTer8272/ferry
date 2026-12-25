//! ferry - resumable phone -> PC bulk transfer.
//!
//! Run it on the PC, open the printed link on your phone (same Wi-Fi),
//! pick files or a whole folder, and send. If the PC sleeps, crashes or the
//! Wi-Fi drops, the phone keeps retrying and continues where it left off.

mod http;
mod qr;
mod startup;
mod transfer;
mod util;

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use transfer::{FileKey, Store};

const PAGE: &str = include_str!("../static/index.html");
const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";

/// The phone uses at most 6 connections at once (2 files x 3 chunks), so this
/// leaves plenty of room while capping memory (each may hold a 4 MB chunk)
/// and threads if someone else on the network floods the port.
const MAX_CONNECTIONS: usize = 32;
/// Every wrong key costs the sender this long, which makes guessing the key
/// hopeless (at most MAX_CONNECTIONS guesses per second).
const WRONG_KEY_DELAY: Duration = Duration::from_secs(1);
/// Unfinished transfers untouched this long are deleted at startup.
const STALE_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);

const USAGE: &str = "\
Usage: ferry [--dir <folder>] [--port <port>] [--no-qr]
       ferry install [same options]   start ferry by itself whenever you log in
       ferry uninstall                stop starting it at login

  --dir    where received files are saved   (default: ./ferry-received)
  --port   port to listen on                 (default: 8787)
  --no-qr  don't print the QR code of the link";

enum Mode {
    Run,
    Install,
    Uninstall,
}

struct Config {
    mode: Mode,
    dir: PathBuf,
    port: u16,
    qr: bool,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config { mode: Mode::Run, dir: PathBuf::from("ferry-received"), port: 8787, qr: true };
    // `peekable` lets us look at the first argument without consuming it.
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("install") => cfg.mode = Mode::Install,
        Some("uninstall") => cfg.mode = Mode::Uninstall,
        _ => {}
    }
    if !matches!(cfg.mode, Mode::Run) {
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" | "-d" => cfg.dir = args.next().ok_or("--dir needs a value")?.into(),
            "--port" | "-p" => {
                cfg.port = args.next().ok_or("--port needs a value")?.parse().map_err(|_| "bad port")?
            }
            "--no-qr" => cfg.qr = false,
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn main() {
    let cfg = parse_args().unwrap_or_else(|e| {
        eprintln!("error: {e}\n\n{USAGE}");
        std::process::exit(2);
    });

    if let Mode::Uninstall = cfg.mode {
        match startup::uninstall() {
            Ok(true) => println!("ferry will no longer start at login. (A copy that's running now keeps running.)"),
            Ok(false) => println!("ferry wasn't set to start at login."),
            Err(e) => {
                eprintln!("error: couldn't remove the login entry: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let store = match std::fs::create_dir_all(&cfg.dir).and_then(|_| Store::open(cfg.dir.clone())) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("error: can't use folder {}: {e}", cfg.dir.display());
            std::process::exit(1);
        }
    };
    match store.cleanup(STALE_AFTER) {
        Ok((0, _)) => {}
        Ok((n, freed)) => println!("Cleaned up {n} old transfer record(s), freed {}.", util::human_bytes(freed)),
        Err(e) => eprintln!("warning: cleanup of .ferry failed: {e}"),
    }
    // Key is kept in .ferry/key so the phone's link still works after a restart.
    let token: Arc<str> = match load_or_create_token(&cfg.dir) {
        Ok(t) => t.into(),
        Err(e) => {
            eprintln!("error: can't create the access key: {e}");
            std::process::exit(1);
        }
    };

    let dir = absolute_display(&cfg.dir);
    let ip = util::lan_ip();
    let link = format!("http://{}:{}/?k={token}", ip.as_deref().unwrap_or("<your-pc-ip>"), cfg.port);

    if let Mode::Install = cfg.mode {
        install_at_login(&cfg, &dir);
        print_link(&link, cfg.qr && ip.is_some());
        return;
    }

    let listener = TcpListener::bind(("0.0.0.0", cfg.port)).unwrap_or_else(|e| {
        eprintln!("error: can't listen on port {}: {e}", cfg.port);
        std::process::exit(1);
    });

    println!("ferry is running.");
    println!("  Saving to : {dir}");
    // Only with a real IP: a QR code of "<your-pc-ip>" would be useless.
    print_link(&link, cfg.qr && ip.is_some());
    println!("Press Ctrl+C to stop. Unfinished transfers resume next time.");

    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept failed: {e}");
                continue;
            }
        };
        // `let ... else`: bind the value if the pattern matches, otherwise run
        // the else block, which must leave the loop iteration (`continue`).
        let Some(guard) = ConnGuard::acquire(&active) else {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = http::respond(&stream, 503, TEXT, b"busy, try again");
            continue;
        };
        let store = Arc::clone(&store);
        let token = Arc::clone(&token);
        // One thread per connection: simple, and fine for one phone.
        thread::spawn(move || {
            let _guard = guard; // released when this thread finishes
            handle(stream, &store, &token)
        });
    }
}

/// Counts one open connection for as long as it lives.
///
/// `Drop` is Rust's destructor: it runs automatically when the guard goes out
/// of scope, even if the thread panics, so the count can never leak.
struct ConnGuard(Arc<AtomicUsize>);

impl ConnGuard {
    fn acquire(active: &Arc<AtomicUsize>) -> Option<ConnGuard> {
        // fetch_add returns the value *before* adding: an atomic
        // "check and reserve" without a Mutex.
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnGuard(Arc::clone(active)))
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The folder as a full path, for showing and for the login entry. On Windows
/// `canonicalize` returns the long-path form `\\?\C:\...`; use the normal one.
fn absolute_display(dir: &Path) -> String {
    let full = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()).display().to_string();
    full.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(full)
}

fn print_link(link: &str, with_qr: bool) {
    println!("  On your phone (same Wi-Fi), open:\n\n      {link}\n");
    if with_qr && util::enable_ansi_colors() {
        if let Some(code) = qr::QrCode::encode(link.as_bytes()) {
            println!("  or scan this with your phone's camera:\n\n{}", code.to_terminal());
        }
    }
}

/// `ferry install`: start at login with the same folder and port.
fn install_at_login(cfg: &Config, dir: &str) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: can't find ferry's own program file: {e}");
            std::process::exit(1);
        }
    };
    let mut args = vec!["--dir".to_string(), dir.to_string(), "--port".to_string(), cfg.port.to_string()];
    // On Linux/macOS the output goes to a log, where a QR code is just noise.
    // On Windows it's a (minimised) console window you can open to scan it.
    if !cfg.qr || !cfg!(windows) {
        args.push("--no-qr".into());
    }
    match startup::install(&exe, &args) {
        Ok(msg) => println!("{msg}\n  Saving to : {dir}"),
        Err(e) => {
            eprintln!("error: couldn't set up starting at login: {e}");
            std::process::exit(1);
        }
    }
}

fn load_or_create_token(dir: &Path) -> std::io::Result<String> {
    let path = dir.join(".ferry").join("key");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim();
        if util::is_strong_token(t) {
            return Ok(t.to_string());
        }
        // Keys from older versions were shorter and not cryptographically random.
        println!("note: replaced the old access key with a stronger one; use the new link below.");
    }
    let t = util::random_token()?;
    // If this failed silently, every restart would make a new key and break
    // the phone's link, so it's an error.
    std::fs::write(&path, &t)?;
    Ok(t)
}

fn key_ok(req: &http::Request, token: &str) -> bool {
    req.query.get("k").is_some_and(|k| util::ct_eq(k.as_bytes(), token.as_bytes()))
}

fn handle(stream: TcpStream, store: &Store, token: &str) {
    // If the phone vanishes mid-response, don't keep this thread forever.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

    // Only an authorised chunk upload may send a body. Checking this before
    // reading means a stranger on the Wi-Fi can't make us allocate 4 MB per
    // connection without knowing the key.
    let body_limit = |req: &http::Request| {
        if req.method == "PUT" && req.path == "/api/chunk" && key_ok(req, token) {
            transfer::CHUNK_SIZE as usize
        } else {
            0
        }
    };
    let (status, ctype, body) = match http::read_request(&stream, body_limit) {
        Ok(Some(req)) => route(&req, store, token),
        Ok(None) => return,
        Err(e) => (400, TEXT, e.into_bytes()),
    };
    let _ = http::respond(&stream, status, ctype, &body);
}

fn route(req: &http::Request, store: &Store, token: &str) -> (u16, &'static str, Vec<u8>) {
    if req.method == "GET" && req.path == "/" {
        return (200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec());
    }
    if !req.path.starts_with("/api/") {
        return (404, TEXT, b"not found".to_vec());
    }
    if !key_ok(req, token) {
        thread::sleep(WRONG_KEY_DELAY);
        return (403, TEXT, b"wrong or missing key - open the exact link ferry printed".to_vec());
    }
    if req.body_too_large {
        return (413, TEXT, b"request body too large".to_vec());
    }
    let key = match file_key(req) {
        Ok(k) => k,
        Err(e) => return (400, TEXT, e.into_bytes()),
    };

    let result = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => store.status(&key).map(|s| s.to_json()),
        ("PUT", "/api/chunk") => {
            let idx = req.query.get("chunk").and_then(|v| v.parse::<u64>().ok());
            let crc = req.headers.get("x-crc32").and_then(|v| u32::from_str_radix(v, 16).ok());
            match (idx, crc) {
                (Some(idx), Some(crc)) => store.write_chunk(&key, idx, &req.body, crc).map(|saved| {
                    if let Some(path) = &saved {
                        println!("  received  {path}  ({})", util::human_bytes(key.size));
                    }
                    format!(r#"{{"complete":{},"savedAs":{}}}"#, saved.is_some(), transfer::json_opt(&saved))
                }),
                _ => Err(transfer::Error::BadRequest("need ?chunk= and X-Crc32 header".into())),
            }
        }
        _ => return (404, TEXT, b"not found".to_vec()),
    };

    match result {
        Ok(json) => (200, JSON, json.into_bytes()),
        Err(transfer::Error::BadRequest(m)) => (400, TEXT, m.into_bytes()),
        Err(transfer::Error::Checksum) => (422, TEXT, b"checksum mismatch, resend".to_vec()),
        Err(transfer::Error::DiskFull) => {
            eprintln!("disk full: free up space in the destination folder, the phone will continue");
            (507, TEXT, b"PC disk is full".to_vec())
        }
        Err(transfer::Error::Io(e)) => {
            eprintln!("disk error: {e}");
            (500, TEXT, format!("disk error: {e}").into_bytes())
        }
    }
}

fn file_key(req: &http::Request) -> Result<FileKey, String> {
    let q = &req.query;
    let rel_path = q.get("path").filter(|p| !p.is_empty()).ok_or("missing path")?.clone();
    let size = q.get("size").and_then(|v| v.parse().ok()).ok_or("missing/bad size")?;
    let mtime_ms = q.get("mtime").and_then(|v| v.parse().ok()).unwrap_or(0);
    Ok(FileKey { rel_path, size, mtime_ms })
}
