//! ferry - resumable phone -> PC bulk transfer.
//!
//! Run it on the PC, open the printed link on your phone (same Wi-Fi),
//! pick files or a whole folder, and send. If the PC sleeps, crashes or the
//! Wi-Fi drops, the phone keeps retrying and continues where it left off.

mod http;
mod net;
mod qr;
mod restore;
mod startup;
mod tls;
mod transfer;
mod tray;
mod util;
mod zip;

use std::io::Write;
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
/// Far bigger than any file a phone has; keeps per-file memory small (the
/// chunk flags for a file this size take 4 MB).
const MAX_FILE_SIZE: u64 = 16 << 40; // 16 TiB
/// The TLS handshake must finish within this time.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
/// After this many requests a connection is closed and the phone opens a new
/// one, so no connection lives forever.
const MAX_REQUESTS_PER_CONN: usize = 1000;

const USAGE: &str = "\
Usage: ferry [--dir <folder>] [--share <folder> | --no-share] [--port <port>] [--no-qr] [--no-tls] [--no-tray]
       ferry install [same options]   start ferry by itself whenever you log in
       ferry uninstall                stop starting it at login
       ferry new-key [--dir <folder>] make a new link; the old one stops working
       ferry --version                show which version this is

  --dir       where received files are saved    (default: ./ferry-received)
  --share     folder the phone can download from (default: the --dir folder)
  --no-share  the phone can only send, not download anything
  --port      port to listen on                  (default: 8787)
  --no-qr     don't print the QR code of the link
  --no-tls    plain http, without encryption (not recommended)
  --no-tray   no icon in the Windows notification area";

enum Mode {
    Run,
    Install,
    Uninstall,
    NewKey,
}

struct Config {
    mode: Mode,
    dir: PathBuf,
    share: Option<PathBuf>,
    no_share: bool,
    port: u16,
    qr: bool,
    tls: bool,
    tray: bool,
}

impl Config {
    fn scheme(&self) -> &'static str {
        if self.tls { "https" } else { "http" }
    }
}

/// Everything the connection threads share, behind one `Arc`.
struct App {
    store: Store,
    /// `None` when started with `--no-share`: downloads are turned off.
    share: Option<restore::Share>,
    key: AccessKey,
    /// `None` with `--no-tls`.
    tls: Option<Arc<rustls::ServerConfig>>,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config {
        mode: Mode::Run,
        dir: PathBuf::from("ferry-received"),
        share: None,
        no_share: false,
        port: 8787,
        qr: true,
        tls: true,
        tray: true,
    };
    // `peekable` lets us look at the first argument without consuming it.
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("install") => cfg.mode = Mode::Install,
        Some("uninstall") => cfg.mode = Mode::Uninstall,
        Some("new-key") => cfg.mode = Mode::NewKey,
        _ => {}
    }
    if !matches!(cfg.mode, Mode::Run) {
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" | "-d" => cfg.dir = args.next().ok_or("--dir needs a value")?.into(),
            "--share" | "-s" => cfg.share = Some(args.next().ok_or("--share needs a value")?.into()),
            "--port" | "-p" => {
                cfg.port = args.next().ok_or("--port needs a value")?.parse().map_err(|_| "bad port")?
            }
            "--no-share" => cfg.no_share = true,
            "--no-qr" => cfg.qr = false,
            "--no-tls" => cfg.tls = false,
            "--no-tray" => cfg.tray = false,
            "--version" | "-V" => {
                // `env!` reads the version from Cargo.toml when compiling.
                println!("ferry {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if cfg.no_share && cfg.share.is_some() {
        return Err("--share and --no-share can't be used together".into());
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

    if let Mode::NewKey = cfg.mode {
        let made = std::fs::create_dir_all(cfg.dir.join(".ferry")).and_then(|_| new_token(&cfg.dir));
        let token = made.unwrap_or_else(|e| {
            eprintln!("error: can't make a new access key: {e}");
            std::process::exit(1);
        });
        let ip = lan_ip();
        println!("Made a new access key. The old link no longer works.");
        print_link(&make_link(&cfg, ip.as_deref(), &token), cfg.qr && ip.is_some());
        println!("A ferry that is running now switches to the new key within a second.");
        return;
    }

    let store = match std::fs::create_dir_all(&cfg.dir).and_then(|_| Store::open(cfg.dir.clone())) {
        Ok(s) => s,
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
    let token = match load_or_create_token(&cfg.dir) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: can't create the access key: {e}");
            std::process::exit(1);
        }
    };
    let share = if cfg.no_share {
        None
    } else {
        let share_dir = cfg.share.as_deref().unwrap_or(&cfg.dir);
        match restore::Share::open(share_dir) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("error: can't share folder {}: {e}", share_dir.display());
                std::process::exit(1);
            }
        }
    };

    let dir = absolute_display(&cfg.dir);
    let shared = share.as_ref().map(|s| absolute_display(s.root()));
    let ips = net::lan_ips();
    let ip = ips.first().map(|ip| ip.to_string());
    let link = make_link(&cfg, ip.as_deref(), &token);

    if let Mode::Install = cfg.mode {
        // Only pass --share on if it was given; otherwise it follows --dir.
        install_at_login(&cfg, &dir, cfg.share.as_ref().and(shared.as_deref()));
        print_link(&link, cfg.qr && ip.is_some());
        return;
    }

    let tls = match cfg.tls {
        false => None,
        true => match tls::load_or_create(&cfg.dir.join(".ferry"), ip.as_deref()) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("error: can't set up HTTPS: {e}\n(start with --no-tls to run without encryption)");
                std::process::exit(1);
            }
        },
    };

    let listener = TcpListener::bind(("0.0.0.0", cfg.port)).unwrap_or_else(|e| {
        eprintln!("error: can't listen on port {}: {e}", cfg.port);
        std::process::exit(1);
    });

    println!("ferry {} is running.", env!("CARGO_PKG_VERSION"));
    println!("  Saving to : {dir}");
    match &shared {
        Some(shared) => println!("  Sharing   : {shared}  (the phone can download from here)"),
        None => println!("  Sharing   : off  (--no-share: the phone can only send)"),
    }
    // Only with a real IP: a QR code of "<your-pc-ip>" would be useless.
    print_link(&link, cfg.qr && ip.is_some());
    if ips.len() > 1 {
        let others: Vec<String> = ips[1..].iter().map(|ip| ip.to_string()).collect();
        println!(
            "  If the phone can't open it, this PC also has these addresses; use one instead of {}:\n      {}\n",
            ips[0],
            others.join(", ")
        );
    }
    match &tls {
        Some(t) => {
            if t.is_new {
                println!("  Made a new HTTPS certificate for this PC.");
            }
            println!(
                "  The phone warns that the connection isn't private the first time: that's expected,\n  \
                 ferry made its own certificate. Tap \"Advanced\" and continue to the page.\n  \
                 To be sure it's this PC, the certificate's SHA-256 fingerprint is\n      {}\n",
                t.fingerprint
            );
        }
        None => println!("  Warning: --no-tls, so files and the key travel unencrypted over the Wi-Fi.\n"),
    }
    println!("Press Ctrl+C to stop. Unfinished transfers resume next time.");
    if cfg.tray {
        // The tray re-reads the key when copying, so `ferry new-key` shows up there too.
        tray::start(make_link(&cfg, ip.as_deref(), ""), cfg.dir.join(".ferry").join("key"), dir.clone());
    }

    let key = AccessKey::new(cfg.dir.join(".ferry").join("key"), token);
    let app = Arc::new(App { store, share, key, tls: tls.map(|t| t.config) });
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
            // Over https, even "busy" would need a whole handshake first, on
            // this one accepting thread; just close, and the phone retries.
            if app.tls.is_none() {
                let mut stream = stream;
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = http::respond(&mut stream, 503, TEXT, b"busy, try again");
            }
            continue;
        };
        let app = Arc::clone(&app);
        // One thread per connection: simple, and fine for one phone.
        thread::spawn(move || {
            let _guard = guard; // released when this thread finishes
            handle(stream, &app)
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

/// The best address of this PC for the phone, if it has any network.
fn lan_ip() -> Option<String> {
    net::lan_ips().first().map(|ip| ip.to_string())
}

fn make_link(cfg: &Config, ip: Option<&str>, token: &str) -> String {
    format!("{}://{}:{}/?k={token}", cfg.scheme(), ip.unwrap_or("<your-pc-ip>"), cfg.port)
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
fn install_at_login(cfg: &Config, dir: &str, share: Option<&str>) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: can't find ferry's own program file: {e}");
            std::process::exit(1);
        }
    };
    let mut args = vec!["--dir".to_string(), dir.to_string(), "--port".to_string(), cfg.port.to_string()];
    if let Some(share) = share {
        args.extend(["--share".to_string(), share.to_string()]);
    }
    if cfg.no_share {
        args.push("--no-share".into());
    }
    if !cfg.tls {
        args.push("--no-tls".into());
    }
    if !cfg.tray {
        args.push("--no-tray".into());
    }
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
            // Older versions left the key readable by every user on the PC.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            return Ok(t.to_string());
        }
        // Keys from older versions were shorter and not cryptographically random.
        println!("note: replaced the old access key with a stronger one; use the new link below.");
    }
    new_token(dir)
}

/// Make a fresh key and save it, replacing any old one.
fn new_token(dir: &Path) -> std::io::Result<String> {
    let t = util::random_token()?;
    // If this failed silently, every restart would make a new key and break
    // the phone's link, so it's an error.
    util::write_private(&dir.join(".ferry").join("key"), t.as_bytes())?;
    Ok(t)
}

/// The access key, as saved in `.ferry/key`. It's re-read from the file at
/// most once a second, so `ferry new-key` takes effect in a ferry that is
/// already running: the leaked link stops working without a restart.
struct AccessKey {
    path: PathBuf,
    /// The key and when the file was last read. A `Mutex` because every
    /// connection thread reads it and the occasional refresh changes it.
    cached: std::sync::Mutex<(String, std::time::Instant)>,
}

impl AccessKey {
    fn new(path: PathBuf, key: String) -> AccessKey {
        AccessKey { path, cached: std::sync::Mutex::new((key, std::time::Instant::now())) }
    }

    fn current(&self) -> String {
        let mut cached = self.cached.lock().unwrap();
        if cached.1.elapsed() >= Duration::from_secs(1) {
            cached.1 = std::time::Instant::now();
            // A missing or damaged file keeps the key we have.
            if let Ok(text) = std::fs::read_to_string(&self.path) {
                if util::is_strong_token(text.trim()) {
                    cached.0 = text.trim().to_string();
                }
            }
        }
        cached.0.clone()
    }
}

fn key_ok(req: &http::Request, token: &str) -> bool {
    req.query.get("k").is_some_and(|k| util::ct_eq(k.as_bytes(), token.as_bytes()))
}

type Headers = Vec<(&'static str, String)>;

/// What a request gets back: a small in-memory body, or something streamed
/// straight from disk (downloads can be gigabytes).
enum Reply {
    Data(u16, &'static str, Vec<u8>),
    File { status: u16, headers: Headers, file: std::fs::File, start: u64, len: u64 },
    /// A whole folder as a zip, bytes `start..start + len` of it.
    Zip { status: u16, headers: Headers, zip: zip::Zip, start: u64, len: u64 },
}

/// `From` lets the many `(status, type, body)` returns turn into a `Reply`
/// with `.into()`, or automatically where a `Reply` is expected.
impl From<(u16, &'static str, Vec<u8>)> for Reply {
    fn from((status, ctype, body): (u16, &'static str, Vec<u8>)) -> Self {
        Reply::Data(status, ctype, body)
    }
}

fn handle(stream: TcpStream, app: &App) {
    // If the phone vanishes mid-response, don't keep this thread forever.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let conn = match &app.tls {
        None => tls::Conn::Plain(stream),
        Some(config) => match tls::accept(config, stream, HANDSHAKE_DEADLINE) {
            Ok(tls::Accepted::Tls(conn)) => conn,
            Ok(tls::Accepted::PlainHttp(stream)) => return redirect_to_https(stream),
            // Most often the phone hasn't accepted the certificate yet and
            // hung up; it tries again once you tap "continue".
            Err(_) => return,
        },
    };
    // The reader owns the connection for its whole life; `get_mut` lends it
    // out for writing answers, `into_inner` gives it back at the end.
    let mut reader = http::Reader::new(conn);

    // Only an authorised chunk upload may send a body. Checking this before
    // reading means a stranger on the Wi-Fi can't make us allocate 4 MB per
    // connection without knowing the key.
    let body_limit = |req: &http::Request| {
        if req.method == "PUT" && req.path == "/api/chunk" && key_ok(req, &app.key.current()) {
            transfer::CHUNK_SIZE as usize
        } else {
            0
        }
    };

    // Keep-alive: answer requests one after another on the same connection,
    // so the phone doesn't pay for a new TLS handshake per chunk.
    for served in 1.. {
        // `body_limit` only borrows, so it is `Copy` and can be passed every time.
        // `unread`: the request may still have a body we didn't read.
        let (reply, after, unread) = match http::read_request(&mut reader, body_limit) {
            Ok(Some(req)) => {
                // Only someone with the key may keep a connection open;
                // otherwise a stranger could hold all MAX_CONNECTIONS slots.
                let keep = !req.body_too_large
                    && !req.wants_close
                    && served < MAX_REQUESTS_PER_CONN
                    && key_ok(&req, &app.key.current());
                let after = if keep { http::After::KeepAlive } else { http::After::Close };
                (route(&req, app), after, req.body_too_large)
            }
            // The phone closed the connection, or kept it quiet too long.
            Ok(None) => break,
            Err(e) => ((400, TEXT, e.into_bytes()).into(), http::After::Close, true),
        };
        let conn = reader.get_mut();
        let sent = match reply {
            Reply::Data(status, ctype, body) => http::respond_with(conn, status, ctype, &body, &[], after),
            Reply::File { status, headers, mut file, start, len } => {
                send_stream(conn, status, "application/octet-stream", &headers, len, after, |out| {
                    use std::io::{Read, Seek, SeekFrom};
                    file.seek(SeekFrom::Start(start))?;
                    // `take` limits the reader to `len` bytes; `io::copy` streams
                    // them through the buffer, so even a 10 GB video never sits
                    // in memory.
                    std::io::copy(&mut file.take(len), out).map(|_| ())
                })
            }
            Reply::Zip { status, headers, zip, start, len } => {
                send_stream(conn, status, "application/zip", &headers, len, after, |out| {
                    zip.write_range(out, start, len)
                })
            }
        };
        if after == http::After::Close || sent.is_err() {
            if sent.is_ok() {
                conn.finish();
            }
            if unread {
                // A whole chunk, plus room for headers; a slow phone gets 15 s.
                reader.into_inner().close_unread(transfer::CHUNK_SIZE + 64 * 1024, Duration::from_secs(15));
            }
            return;
        }
    }
    reader.get_mut().finish();
}

/// Send the headers, then let `body` write `len` bytes.
///
/// `body` is a closure (`impl FnOnce(...)`): the caller passes in the code
/// that produces the bytes, and this function wraps it with what every
/// streamed reply needs.
fn send_stream(
    conn: &mut tls::Conn,
    status: u16,
    ctype: &str,
    headers: &[(&'static str, String)],
    len: u64,
    after: http::After,
    body: impl FnOnce(&mut std::io::BufWriter<&mut tls::Conn>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Collect the output in 64 KB pieces: far fewer system calls, and over
    // TLS full-size encrypted records instead of many small ones.
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, conn);
    http::respond_head(&mut out, status, ctype, len, headers, after)?;
    body(&mut out)?;
    out.flush()
}

/// Someone opened `http://` on the https port (typed it, or an old link):
/// send them to the same place over `https://`.
fn redirect_to_https(stream: TcpStream) {
    let mut reader = http::Reader::new(tls::Conn::Plain(stream));
    let Ok(Some(req)) = http::read_request(&mut reader, |_| 0) else { return };
    let conn = reader.get_mut();
    // Only characters a host name or IP and port can have; anything else
    // could be an attempt to inject text into our response headers.
    let host = req.headers.get("host").filter(|h| {
        !h.is_empty() && h.len() <= 255 && h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    });
    let Some(host) = host else {
        let _ = http::respond(conn, 400, TEXT, b"ferry uses https: open the https:// link it printed");
        return;
    };
    let mut location = format!("https://{host}/");
    // Keep the key from the link so the page opens ready to use. It already
    // crossed the network unencrypted in this request; repeating it changes nothing.
    if let Some(k) = req.query.get("k").filter(|k| k.bytes().all(|b| b.is_ascii_alphanumeric())) {
        location.push_str(&format!("?k={k}"));
    }
    let body = format!("ferry uses https: {location}");
    // 307 (temporary), not 301: browsers remember a 301 forever, which would
    // break the link if you ever start ferry with --no-tls.
    let _ = http::respond_with(conn, 307, TEXT, body.as_bytes(), &[("Location", location)], http::After::Close);
}

fn route(req: &http::Request, app: &App) -> Reply {
    if req.method == "GET" && req.path == "/" {
        return (200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec()).into();
    }
    if !req.path.starts_with("/api/") {
        return (404, TEXT, b"not found".to_vec()).into();
    }
    if !key_ok(req, &app.key.current()) {
        thread::sleep(WRONG_KEY_DELAY);
        return (403, TEXT, b"wrong or missing key - open the exact link ferry printed".to_vec()).into();
    }
    if req.body_too_large {
        return (413, TEXT, b"request body too large".to_vec()).into();
    }
    let path = req.query.get("path").map_or("", String::as_str);
    match (req.method.as_str(), req.path.as_str()) {
        // `"a" | "b"` inside a pattern matches either string.
        ("GET", "/api/files" | "/api/download" | "/api/zip") => match &app.share {
            Some(share) => share_route(req, share, path),
            None => (403, TEXT, b"downloads are turned off on this PC (ferry was started with --no-share)".to_vec())
                .into(),
        },
        _ => transfer_route(req, &app.store).into(),
    }
}

/// PC -> phone: folder listings and downloads.
fn share_route(req: &http::Request, share: &restore::Share, path: &str) -> Reply {
    match req.path.as_str() {
        "/api/download" => return download(req, share, path),
        "/api/zip" => return download_zip(req, share, path),
        _ => {}
    }
    match share.list_json(path) {
        Ok(json) => (200, JSON, json.into_bytes()).into(),
        Err(e) => share_error(e).into(),
    }
}

fn share_error(e: restore::Error) -> (u16, &'static str, Vec<u8>) {
    match e {
        restore::Error::NotFound => (404, TEXT, b"not found".to_vec()),
        restore::Error::NotAFolder => (400, TEXT, b"not a folder".to_vec()),
        restore::Error::NotAFile => (400, TEXT, b"not a file".to_vec()),
        restore::Error::Io(e) => (500, TEXT, format!("can't read it: {e}").into_bytes()),
    }
}

/// Send a file, or the part of it the browser asks for when resuming.
fn download(req: &http::Request, share: &restore::Share, path: &str) -> Reply {
    let d = match share.download(path) {
        Ok(d) => d,
        Err(e) => return share_error(e).into(),
    };
    let etag = restore::etag(d.size, d.modified);
    let last_modified = restore::http_date(d.modified);
    let mut headers = vec![
        ("ETag", etag.clone()),
        ("Last-Modified", last_modified.clone()),
        ("Content-Disposition", restore::content_disposition(&d.name)),
    ];
    let (status, start, len) = pick_range(req, d.size, &[&etag, &last_modified], &mut headers);
    Reply::File { status, headers, file: d.file, start, len }
}

/// "Download all": the folder and everything in it as one zip.
fn download_zip(req: &http::Request, share: &restore::Share, path: &str) -> Reply {
    let (entries, name) = match share.zip_entries(path) {
        Ok(found) => found,
        Err(e) => return share_error(e).into(),
    };
    let zip = zip::Zip::new(entries);
    let etag = zip.etag();
    let mut headers = vec![("ETag", etag.clone()), ("Content-Disposition", restore::content_disposition(&name))];
    let (status, start, len) = pick_range(req, zip.size(), &[&etag], &mut headers);
    Reply::Zip { status, headers, zip, start, len }
}

/// Which bytes to send of something `size` bytes long: all of it, or the part
/// a resuming browser asks for in `Range`. `If-Range` carries what the browser
/// saw last time; if it isn't one of `validators`, the thing changed, so it
/// gets everything again. Returns (status, start, length).
fn pick_range(req: &http::Request, size: u64, validators: &[&str], headers: &mut Headers) -> (u16, u64, u64) {
    headers.push(("Accept-Ranges", "bytes".to_string()));
    let unchanged = req.headers.get("if-range").is_none_or(|v| validators.contains(&v.as_str()));
    let range = match unchanged {
        true => restore::parse_range(req.headers.get("range").map(String::as_str), size),
        false => restore::Range::Full,
    };
    match range {
        restore::Range::Full => (200, 0, size),
        restore::Range::Part(a, b) => {
            headers.push(("Content-Range", format!("bytes {a}-{b}/{size}")));
            (206, a, b - a + 1)
        }
        restore::Range::Unsatisfiable => {
            headers.push(("Content-Range", format!("bytes */{size}")));
            (416, 0, 0) // headers only
        }
    }
}

/// Phone -> PC: status checks and chunk uploads.
fn transfer_route(req: &http::Request, store: &Store) -> (u16, &'static str, Vec<u8>) {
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
                        tray::file_received();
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
    let size: u64 = q.get("size").and_then(|v| v.parse().ok()).ok_or("missing/bad size")?;
    // The PC keeps one "have it" flag per chunk in memory. Without a limit, a
    // made-up size of exabytes would try to allocate terabytes for them, and
    // Rust stops the whole program when memory can't be had.
    if size > MAX_FILE_SIZE {
        return Err(format!("file too large (the limit is {})", util::human_bytes(MAX_FILE_SIZE)));
    }
    let mtime_ms = q.get("mtime").and_then(|v| v.parse().ok()).unwrap_or(0);
    Ok(FileKey { rel_path, size, mtime_ms })
}
