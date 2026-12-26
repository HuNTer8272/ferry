//! HTTPS: encrypts everything between the phone and the PC.
//!
//! The PC makes its own certificate on first start ("self-signed": no
//! certificate authority vouches for it, because there's no domain name for a
//! PC at home). The phone shows a warning once; after that, nobody else on the
//! Wi-Fi can read the files, the access key, or change what's sent.
//!
//! The certificate is kept in `.ferry/` so it stays the same across restarts:
//! - `tls-cert.der`: the certificate (public)
//! - `tls-key.der`:  its private key (owner-only on Linux/macOS)
//! - `tls-expires`:  the day it expires, as days since 1970-01-01
//!
//! rustls does the actual TLS, rcgen makes the certificate, and aws-lc-rs
//! (the crypto library both use) hashes it for the fingerprint. They are ferry's
//! only dependencies: encryption is the one thing you should never write
//! yourself.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::util;

/// Apple devices refuse certificates valid for more than 825 days.
const VALID_DAYS: i64 = 800;
/// Make a new one when fewer days than this are left.
const RENEW_DAYS: i64 = 30;

/// Every TLS record starts with this byte ("handshake"). A plain-HTTP
/// request starts with a letter (`GET ...`), so one peeked byte tells them apart.
const TLS_HANDSHAKE: u8 = 0x16;

pub struct Tls {
    pub config: Arc<ServerConfig>,
    /// SHA-256 of the certificate, as `AB:CD:...`: what the phone shows in
    /// the certificate details, so you can check it's really your PC.
    pub fingerprint: String,
    /// True if the certificate was just made (the phone will warn again).
    pub is_new: bool,
}

/// Load the saved certificate, or make a new one if it's missing, broken or
/// about to expire. `ip` goes into the certificate as the PC's address.
pub fn load_or_create(state_dir: &Path, ip: Option<&str>) -> io::Result<Tls> {
    let cert_path = state_dir.join("tls-cert.der");
    let key_path = state_dir.join("tls-key.der");
    let expires_path = state_dir.join("tls-expires");
    let today = days_since_epoch();

    let expires = std::fs::read_to_string(&expires_path).ok().and_then(|s| s.trim().parse::<i64>().ok());
    if expires.is_some_and(|day| day - today > RENEW_DAYS) {
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            // A damaged or mismatched pair fails here and is simply replaced.
            if let Ok(config) = server_config(&cert, key) {
                return Ok(Tls { config, fingerprint: fingerprint(&cert), is_new: false });
            }
        }
    }

    let (cert, key, expires) = generate(ip, today)?;
    // Remove the expiry first: if we crash halfway through writing, the next
    // start sees no expiry and makes a fresh pair instead of a mixed one.
    let _ = std::fs::remove_file(&expires_path);
    std::fs::write(&cert_path, &cert)?;
    util::write_private(&key_path, &key)?;
    std::fs::write(&expires_path, expires.to_string())?;
    Ok(Tls { config: server_config(&cert, key)?, fingerprint: fingerprint(&cert), is_new: true })
}

fn days_since_epoch() -> i64 {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    (secs / 86_400) as i64
}

/// Returns (certificate, private key, expiry day), both as DER bytes.
fn generate(ip: Option<&str>, today: i64) -> io::Result<(Vec<u8>, Vec<u8>, i64)> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair, SanType};

    // `io::Error::other` wraps any error type into an io::Error, so `?` works.
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).map_err(io::Error::other)?;
    // The address the phone connects to. If the PC later gets a different IP
    // the phone just warns about the name too; the certificate (and its
    // fingerprint) stay the same on purpose.
    if let Some(addr) = ip.and_then(|ip| ip.parse().ok()) {
        params.subject_alt_names.push(SanType::IpAddress(addr));
    }
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, "ferry");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth]; // required by Apple
    // A closure, so we don't have to name the date type rcgen uses.
    let date = |days: i64| {
        let (y, m, d) = util::civil_from_days(days);
        rcgen::date_time_ymd(y as i32, m as u8, d as u8)
    };
    params.not_before = date(today - 1); // a day of slack for a phone whose clock is behind
    params.not_after = date(today + VALID_DAYS);

    let key = KeyPair::generate().map_err(io::Error::other)?; // ECDSA P-256
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    Ok((cert.der().to_vec(), key.serialize_der(), today + VALID_DAYS))
}

fn server_config(cert: &[u8], key: Vec<u8>) -> io::Result<Arc<ServerConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert.to_vec())], key)
        .map_err(io::Error::other)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn fingerprint(cert: &[u8]) -> String {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, cert);
    hash.as_ref().iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// What arrived on the HTTPS port.
pub enum Accepted {
    /// A finished TLS handshake, ready for the HTTP request.
    Tls(Conn),
    /// Someone typed `http://`: the caller redirects them to `https://`.
    PlainHttp(TcpStream),
}

/// Do the TLS handshake, but give up after `deadline` in total. A per-read
/// timeout alone would let a client send one byte every few seconds and hold
/// a connection slot forever.
pub fn accept(config: &Arc<ServerConfig>, mut tcp: TcpStream, deadline: Duration) -> io::Result<Accepted> {
    let started = Instant::now();
    tcp.set_read_timeout(Some(deadline))?;
    let mut first = [0u8; 1];
    // `peek` looks at the next byte without taking it off the socket.
    if tcp.peek(&mut first)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if first[0] != TLS_HANDSHAKE {
        return Ok(Accepted::PlainHttp(tcp));
    }

    let mut conn = ServerConnection::new(Arc::clone(config)).map_err(io::Error::other)?;
    while conn.is_handshaking() {
        let left = deadline.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "TLS handshake too slow"));
        }
        tcp.set_read_timeout(Some(left))?;
        while conn.wants_write() {
            conn.write_tls(&mut tcp)?;
        }
        if !conn.is_handshaking() {
            break;
        }
        if conn.read_tls(&mut tcp)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if let Err(e) = conn.process_new_packets() {
            // Send the alert, so the browser can show what went wrong.
            let _ = conn.write_tls(&mut tcp);
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
    }
    while conn.wants_write() {
        conn.write_tls(&mut tcp)?;
    }
    Ok(Accepted::Tls(Conn::Tls(Box::new(StreamOwned::new(conn, tcp)))))
}

/// One client connection, encrypted or not. The rest of ferry reads and
/// writes it through the `Read`/`Write` traits and doesn't care which.
///
/// The TLS variant is `Box`ed because it's large (buffers and keys); boxing
/// keeps the enum itself small, as both variants then are about pointer size.
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Conn {
    /// The socket underneath, for setting timeouts.
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Conn::Plain(s) => s,
            Conn::Tls(s) => &s.sock,
        }
    }

    /// Say goodbye properly. TLS has an explicit "close_notify" message, so
    /// the phone can tell a complete response from a cut-off one.
    pub fn finish(&mut self) {
        if let Conn::Tls(s) = self {
            s.conn.send_close_notify();
            let _ = s.flush();
        }
    }

    /// Close after answering *without* reading the request body (a rejected
    /// upload). Closing a socket that still has unread data makes the OS
    /// send a "reset", and the phone then loses our answer and only sees a
    /// broken connection. So: tell the phone we're done sending, then read and
    /// throw away what it is still sending (at most `limit` bytes, for at most
    /// `time`), and only then close. A "lingering close", as web servers do.
    pub fn close_unread(&self, limit: u64, time: Duration) {
        use std::net::Shutdown;
        let tcp = self.tcp();
        let _ = tcp.shutdown(Shutdown::Write);
        let started = Instant::now();
        let mut buf = [0u8; 64 * 1024];
        let mut seen = 0u64;
        // Raw socket reads: over TLS these bytes are still encrypted, which
        // is fine, they're thrown away anyway.
        let mut raw = tcp;
        while seen < limit {
            let left = time.saturating_sub(started.elapsed());
            if left.is_zero() || tcp.set_read_timeout(Some(left)).is_err() {
                break;
            }
            match raw.read(&mut buf) {
                Ok(0) | Err(_) => break, // the phone hung up, or time's up
                Ok(n) => seen += n as u64,
            }
        }
    }
}

// Implementing a trait for our own type: now `Conn` works anywhere std
// expects something readable/writable (`BufReader`, `io::copy`, ...).
impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("ferry-test-tls-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn certificate_is_kept_and_renewed() {
        let dir = temp_dir("keep");
        let first = load_or_create(&dir, Some("192.168.1.5")).unwrap();
        assert!(first.is_new);
        assert_eq!(first.fingerprint.len(), 32 * 3 - 1, "32 bytes as AB:CD:...");

        let again = load_or_create(&dir, Some("10.0.0.2")).unwrap();
        assert!(!again.is_new && again.fingerprint == first.fingerprint, "same certificate after a restart");

        // Close to expiry: replaced by a new one.
        std::fs::write(dir.join("tls-expires"), (days_since_epoch() + 5).to_string()).unwrap();
        let renewed = load_or_create(&dir, None).unwrap();
        assert!(renewed.is_new && renewed.fingerprint != first.fingerprint);

        // A damaged key file: replaced, not a startup failure.
        std::fs::write(dir.join("tls-key.der"), b"garbage").unwrap();
        assert!(load_or_create(&dir, None).unwrap().is_new);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
