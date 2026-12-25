//! A deliberately tiny HTTP/1.1 implementation: one request per connection.
//! Good enough for a LAN tool, and a nice exercise in parsing with std.
//! (Later you can swap this for `axum` or `hyper` on top of `tokio`.)

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use crate::util::{parse_query, url_decode};

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// Header names are lower-cased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Returns Ok(None) if the client connected and closed without sending anything.
pub fn read_request(stream: &TcpStream, max_body: usize) -> Result<Option<Request>, String> {
    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0usize;

    let mut read_line = |reader: &mut BufReader<&TcpStream>| -> Result<String, String> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return Err("headers too large".into());
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };

    let request_line = read_line(&mut reader)?;
    if request_line.is_empty() {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_string();
    let target = parts.next().ok_or("missing path")?;
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = HashMap::new();
    loop {
        let line = read_line(&mut reader)?;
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
    if len > max_body {
        return Err(format!("body too large ({len} bytes)"));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| format!("reading body: {e}"))?;

    Ok(Some(Request {
        method,
        path: url_decode(raw_path),
        query: parse_query(raw_query),
        headers,
        body,
    }))
}

pub fn respond(mut stream: &TcpStream, status: u16, content_type: &str, body: &[u8]) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}
