//! ferry - resumable phone -> PC bulk transfer.
//!
//! Run it on the PC, open the printed link on your phone (same Wi-Fi),
//! pick files or a whole folder, and send. If the PC sleeps, crashes or the
//! Wi-Fi drops, the phone keeps retrying and continues where it left off.

mod http;
mod transfer;
mod util;

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use transfer::{FileKey, Store};

const PAGE: &str = include_str!("../static/index.html");
const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";

const USAGE: &str = "\
Usage: ferry [--dir <folder>] [--port <port>]

  --dir   where received files are saved   (default: ./ferry-received)
  --port  port to listen on                 (default: 8787)";

struct Config {
    dir: PathBuf,
    port: u16,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config { dir: PathBuf::from("ferry-received"), port: 8787 };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" | "-d" => cfg.dir = args.next().ok_or("--dir needs a value")?.into(),
            "--port" | "-p" => {
                cfg.port = args.next().ok_or("--port needs a value")?.parse().map_err(|_| "bad port")?
            }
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

    let store = match std::fs::create_dir_all(&cfg.dir).and_then(|_| Store::open(cfg.dir.clone())) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("error: can't use folder {}: {e}", cfg.dir.display());
            std::process::exit(1);
        }
    };
    // Key is kept in .ferry/key so the phone's link still works after a restart.
    let token: Arc<str> = load_or_create_token(&cfg.dir).into();

    let listener = TcpListener::bind(("0.0.0.0", cfg.port)).unwrap_or_else(|e| {
        eprintln!("error: can't listen on port {}: {e}", cfg.port);
        std::process::exit(1);
    });

    let ip = util::lan_ip().unwrap_or_else(|| "<your-pc-ip>".into());
    let dir = std::fs::canonicalize(&cfg.dir).unwrap_or(cfg.dir.clone());
    println!("ferry is running.");
    println!("  Saving to : {}", dir.display());
    println!("  On your phone (same Wi-Fi), open:\n\n      http://{ip}:{}/?k={token}\n", cfg.port);
    println!("Press Ctrl+C to stop. Unfinished transfers resume next time.");

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let store = Arc::clone(&store);
                let token = Arc::clone(&token);
                // One thread per connection: simple, and fine for one phone.
                thread::spawn(move || handle(stream, &store, &token));
            }
            Err(e) => eprintln!("accept failed: {e}"),
        }
    }
}

fn load_or_create_token(dir: &std::path::Path) -> String {
    let path = dir.join(".ferry").join("key");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let t = util::random_token();
    let _ = std::fs::write(&path, &t);
    t
}

fn handle(stream: TcpStream, store: &Store, token: &str) {
    // If the phone vanishes mid-request, don't keep this thread forever.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

    let max_body = transfer::CHUNK_SIZE as usize + 1024;
    let (status, ctype, body) = match http::read_request(&stream, max_body) {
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
    if req.query.get("k").map(String::as_str) != Some(token) {
        return (403, TEXT, b"wrong or missing key - open the exact link ferry printed".to_vec());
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
