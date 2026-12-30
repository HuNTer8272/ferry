//! A deliberately tiny HTTP/1.1 implementation. A connection can carry many
//! requests one after another ("keep-alive"), which saves the phone a new
//! TLS handshake for every 4 MB chunk.
//! Good enough for a LAN tool, and a nice exercise in parsing with std.
//! (Later you can swap this for `axum` or `hyper` on top of `tokio`.)

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};

use crate::tls::Conn;
use crate::util::{parse_query, url_decode};

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// Header names are lower-cased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// The client announced a bigger body than allowed, so it was never read.
    pub body_too_large: bool,
    /// The client asked to close the connection after this request
    /// (`Connection: close`, or an HTTP/1.0 client that doesn't keep-alive).
    pub wants_close: bool,
}

/// A connection with a read buffer that lives as long as the connection.
/// It must outlive single requests: if the buffer were dropped after each
/// one, any bytes it had already read of the next request would be lost.
pub type Reader = BufReader<Conn>;

const MAX_HEADER_BYTES: usize = 16 * 1024;
/// The whole header section must arrive within this time. A per-read timeout
/// alone isn't enough: a client could send one byte every few seconds and
/// hold a connection slot forever ("slowloris").
const HEADER_DEADLINE: Duration = Duration::from_secs(10);
/// Slow phone Wi-Fi can take a while for one 4 MB chunk.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a kept-alive connection may sit quiet before the next request.
/// The phone sends the next chunk right away, so this is plenty.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads one request. Returns Ok(None) if the client closed the connection
/// or sent nothing within `IDLE_TIMEOUT`: the normal end of a connection.
///
/// `body_limit` sees the request line and headers *before* any body is read,
/// and returns how many body bytes to accept. `impl FnOnce(&Request) -> usize`
/// means "any closure that takes a `&Request` and returns a size", so the
/// caller decides (e.g. 0 unless the access key is right) without this module
/// knowing about keys.
pub fn read_request(
    reader: &mut Reader,
    body_limit: impl FnOnce(&Request) -> usize,
) -> Result<Option<Request>, String> {
    // Wait for the first byte of the next request. `fill_buf` returns what's
    // already buffered, or reads more; empty means the client hung up.
    reader.get_ref().tcp().set_read_timeout(Some(IDLE_TIMEOUT)).map_err(|e| e.to_string())?;
    match reader.fill_buf() {
        Ok([]) | Err(_) => return Ok(None),
        Ok(_) => {}
    }
    // From the first byte on, the whole header section has HEADER_DEADLINE.
    reader.get_ref().tcp().set_read_timeout(Some(HEADER_DEADLINE)).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut header_bytes = 0usize;

    let mut read_line = |reader: &mut Reader| -> Result<String, String> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return Err("headers too large".into());
        }
        if started.elapsed() > HEADER_DEADLINE {
            return Err("headers too slow".into());
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };

    let request_line = read_line(reader)?;
    if request_line.is_empty() {
        return Err("empty request line".into());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_string();
    let target = parts.next().ok_or("missing path")?;
    let version = parts.next().unwrap_or("HTTP/1.0");
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = HashMap::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let len: usize = match headers.get("content-length") {
        Some(v) => v.parse().map_err(|_| "bad content-length")?,
        None => 0,
    };
    // HTTP/1.1 keeps connections open unless told otherwise; 1.0 closes
    // them unless told otherwise.
    let connection = headers.get("connection").map(|v| v.to_ascii_lowercase()).unwrap_or_default();
    let wants_close = if version == "HTTP/1.1" { connection.contains("close") } else { !connection.contains("keep-alive") };
    let mut req = Request {
        wants_close,
        method,
        path: url_decode(raw_path),
        query: parse_query(raw_query),
        headers,
        body: Vec::new(),
        body_too_large: false,
    };

    if len > body_limit(&req) {
        // Don't allocate or read anything; the caller answers and closes.
        req.body_too_large = true;
        return Ok(Some(req));
    }
    reader.get_ref().tcp().set_read_timeout(Some(BODY_READ_TIMEOUT)).map_err(|e| e.to_string())?;
    req.body = vec![0u8; len];
    reader.read_exact(&mut req.body).map_err(|e| format!("reading body: {e}"))?;
    Ok(Some(req))
}

/// Whether the connection stays open after a response.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum After {
    KeepAlive,
    Close,
}

/// Answer and announce that the connection closes.
///
/// `impl Write` accepts anything writable: a `Conn`, a `TcpStream`, or a
/// `BufWriter` around either.
pub fn respond(stream: &mut impl Write, status: u16, content_type: &str, body: &[u8]) -> io::Result<()> {
    respond_with(stream, status, content_type, body, &[], After::Close)
}

/// Like `respond`, with extra headers such as `Location`, and a choice of
/// keeping the connection open.
pub fn respond_with(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, String)],
    after: After,
) -> io::Result<()> {
    respond_head(stream, status, content_type, body.len() as u64, extra, after)?;
    stream.write_all(body)?;
    stream.flush()
}

/// Sent with every response. They tell the browser to lock the page down:
/// - `nosniff`: never guess a different type than the one we sent (a
///   downloaded `.html` stays a download, it can't run as a page).
/// - `no-referrer`: never leak the link (with its `?k=` key) to other sites.
/// - `X-Frame-Options` / `frame-ancestors`: no other site may embed the page
///   in a hidden frame and trick you into clicking it.
/// - The CSP allows only ferry's own page, its inline script and style, and
///   requests back to this PC: no outside scripts, no sending data elsewhere.
const SECURITY_HEADERS: &str = "\
X-Content-Type-Options: nosniff\r\n\
Referrer-Policy: no-referrer\r\n\
X-Frame-Options: DENY\r\n\
Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; \
style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n";

/// Send only the status line and headers; the caller writes `len` body
/// bytes afterwards (used to stream big files without loading them).
pub fn respond_head(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    len: u64,
    extra: &[(&str, String)],
    after: After,
) -> io::Result<()> {
    let connection = match after {
        After::KeepAlive => format!("keep-alive\r\nKeep-Alive: timeout={}", IDLE_TIMEOUT.as_secs()),
        After::Close => "close".to_string(),
    };
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Entity",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n\
         Cache-Control: no-store\r\nConnection: {connection}\r\n{SECURITY_HEADERS}"
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())
}
