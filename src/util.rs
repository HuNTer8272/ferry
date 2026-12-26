//! Small helpers we'd normally pull from crates (crc32fast, percent-encoding, ...).
//! Writing them by hand is a good way to learn Rust basics.

use std::collections::HashMap;
use std::io;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- CRC32
// The lookup table is computed at *compile time* with a `const fn`.
const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
}

/// Standard CRC-32 (same as zlib / the JS in index.html). Detects corrupted chunks.
pub fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Continue a CRC over more data: `crc32_update(crc32(a), b) == crc32(a ++ b)`.
/// Lets a big file be checksummed piece by piece.
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// FNV-1a 64-bit hash. Deterministic across runs (unlike std's RandomState),
/// so we can use it to name state files that must survive restarts.
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

// ---------------------------------------------------------------- URLs
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode `%XX` escapes and `+` (space) from a URL query component.
pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}

// ---------------------------------------------------------------- Paths
/// Names Windows treats as devices, with or without an extension: writing to
/// `NUL.txt` would silently throw the data away, `CON` prints it.
const WINDOWS_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Turn an untrusted relative path from the phone into a safe one.
/// Drops `..`, `.`, empty parts and absolute prefixes so nobody can write
/// outside the destination folder (path traversal), and replaces characters
/// Windows doesn't allow in file names. Also keeps files out of ferry's own
/// `.ferry/` state folder and away from Windows device names.
pub fn sanitize_rel_path(raw: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in raw.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        let clean: String = part
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        let clean = clean.trim_end_matches(['.', ' ']).to_string();
        if clean.is_empty() {
            continue;
        }
        let stem = clean.split('.').next().unwrap_or("").trim_end();
        let is_device = WINDOWS_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem));
        let is_state_dir = out.as_os_str().is_empty() && clean.eq_ignore_ascii_case(".ferry");
        if is_device || is_state_dir {
            out.push(format!("_{clean}"));
        } else {
            out.push(clean);
        }
    }
    if out.as_os_str().is_empty() {
        out.push("file");
    }
    out
}

/// If `path` exists, return `name (1).ext`, `name (2).ext`, ... instead.
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new(""));
    (1..)
        .map(|n| parent.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("infinite iterator")
}

// ---------------------------------------------------------------- Terminal
/// Make sure the terminal understands ANSI colour codes (the QR code needs
/// black on white). Unix terminals always do.
#[cfg(not(windows))]
pub fn enable_ansi_colors() -> bool {
    true
}

/// Windows consoles only process ANSI codes once a program switches it on
/// with `SetConsoleMode` (Windows Terminal does it by default, the classic
/// console doesn't). More FFI into kernel32, like `os_random` above.
#[cfg(windows)]
pub fn enable_ansi_colors() -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(console: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: *mut c_void, mode: u32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    // SAFETY: plain Win32 calls with a handle Windows gave us and a pointer
    // to a local variable; each failure is reported through the return value.
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        if out.is_null() || GetConsoleMode(out, &mut mode) == 0 {
            return true; // not a console (e.g. redirected to a file): print as is
        }
        SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

// ---------------------------------------------------------------- Misc
/// Find this PC's LAN IP. Connecting a UDP socket sends no packets; it just
/// makes the OS pick the outgoing interface, whose address we then read.
pub fn lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

// ---------------------------------------------------------------- Access key
/// No look-alike characters (0/o, 1/l/i), so the key is easy to type on a phone.
const TOKEN_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
/// 12 characters from 31 = about 59 bits of randomness.
pub const TOKEN_LEN: usize = 12;

/// Fill `buf` with cryptographically secure random bytes from the OS.
///
/// std has no public CSPRNG, so we ask the OS directly. On Unix that is just
/// reading the `/dev/urandom` file.
#[cfg(unix)]
pub fn os_random(buf: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

/// Windows version: calls `BCryptGenRandom` from the system's bcrypt.dll.
///
/// This is FFI (foreign function interface): the `extern` block declares a C
/// function so Rust can link to it. Rust can't check what foreign code does,
/// so calling it is `unsafe`: we promise the pointer and length are valid.
#[cfg(windows)]
pub fn os_random(buf: &mut [u8]) -> io::Result<()> {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
    for part in buf.chunks_mut(u32::MAX as usize) {
        // SAFETY: `part` is a valid, writable slice of exactly `part.len()`
        // bytes, and a null algorithm handle is allowed with this flag.
        let status = unsafe {
            BCryptGenRandom(std::ptr::null_mut(), part.as_mut_ptr(), part.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
        };
        if status != 0 {
            return Err(io::Error::other(format!("BCryptGenRandom failed: {status:#x}")));
        }
    }
    Ok(())
}

/// Random access key, so other people on the same Wi-Fi can't push files to
/// your PC.
pub fn random_token() -> io::Result<String> {
    let n = TOKEN_ALPHABET.len();
    // `byte % 31` alone would make some characters more likely (256 isn't a
    // multiple of 31). Throwing away bytes >= 248 (= 8 * 31) keeps it uniform.
    let limit = (256 / n * n) as u8;
    let mut out = String::with_capacity(TOKEN_LEN);
    let mut buf = [0u8; 32];
    while out.len() < TOKEN_LEN {
        os_random(&mut buf)?;
        for &b in buf.iter().filter(|&&b| b < limit) {
            if out.len() < TOKEN_LEN {
                out.push(TOKEN_ALPHABET[b as usize % n] as char);
            }
        }
    }
    Ok(out)
}

/// True for a key made by the current `random_token`.
pub fn is_strong_token(t: &str) -> bool {
    t.len() >= TOKEN_LEN && t.bytes().all(|b| TOKEN_ALPHABET.contains(&b))
}

/// Days since 1970-01-01 -> (year, month 1-12, day 1-31). Howard Hinnant's
/// `civil_from_days` algorithm: it shifts the year to start in March, so the
/// leap day is the last day of the year and the month lengths become regular.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Write a secret (like the access key) so only your user account can read it.
///
/// On Linux/macOS a new file is normally readable by everyone on the machine
/// (mode 0644); `mode(0o600)` makes it owner-only. `set_permissions` also
/// fixes a file an older ferry created with the wide mode. On Windows, files
/// in your user folder are already private to you by default.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        // `OpenOptionsExt` is a trait that adds the Unix-only `.mode()`
        // method to `OpenOptions`; it's only in scope inside this block.
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(data)?;
        f.sync_all()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

/// Compare two byte strings in a time that doesn't depend on where they first
/// differ. A normal `==` stops at the first wrong byte, so an attacker could
/// in theory measure response times to guess the key one character at a time.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    // `black_box` stops the optimizer from turning this back into an early exit.
    std::hint::black_box(diff) == 0
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub fn human_bytes(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", units[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32_update(crc32(b"1234"), b"56789"), 0xCBF4_3926, "piece by piece");
    }

    #[test]
    fn url_decoding() {
        assert_eq!(url_decode("a%20b+c"), "a b c");
        assert_eq!(url_decode("DCIM%2Fphoto.jpg"), "DCIM/photo.jpg");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(url_decode("%E0%A4%B9"), "ह");
    }

    #[test]
    fn sanitizing_blocks_traversal() {
        assert_eq!(sanitize_rel_path("../../etc/passwd"), PathBuf::from("etc/passwd"));
        assert_eq!(sanitize_rel_path("/abs/x.txt"), PathBuf::from("abs/x.txt"));
        assert_eq!(sanitize_rel_path("C:\\a\\b.txt"), PathBuf::from("C_/a/b.txt"));
        assert_eq!(sanitize_rel_path(".."), PathBuf::from("file"));
        assert_eq!(sanitize_rel_path("DCIM/Camera/IMG 1.jpg"), PathBuf::from("DCIM/Camera/IMG 1.jpg"));
    }

    #[test]
    fn sanitizing_protects_state_dir_and_device_names() {
        assert_eq!(sanitize_rel_path(".ferry/key"), PathBuf::from("_.ferry/key"));
        assert_eq!(sanitize_rel_path("../.FERRY/x.log"), PathBuf::from("_.FERRY/x.log"));
        // Only the top level is ferry's; a nested ".ferry" folder is fine.
        assert_eq!(sanitize_rel_path("a/.ferry/x"), PathBuf::from("a/.ferry/x"));
        assert_eq!(sanitize_rel_path("NUL.txt"), PathBuf::from("_NUL.txt"));
        assert_eq!(sanitize_rel_path("docs/com1"), PathBuf::from("docs/_com1"));
        assert_eq!(sanitize_rel_path("CONSOLE.txt"), PathBuf::from("CONSOLE.txt"));
    }

    #[test]
    fn tokens_are_random_and_well_formed() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert_eq!(a.len(), TOKEN_LEN);
        assert!(is_strong_token(&a) && is_strong_token(&b));
        assert_ne!(a, b);
        assert!(!is_strong_token("abc23xyz"), "old 8-char keys get replaced");
    }

    #[test]
    fn constant_time_eq() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secrets"));
        assert!(!ct_eq(b"", b"x"));
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("ferry-test-key-{}", std::process::id()));
        std::fs::write(&path, "old").unwrap(); // created with the default, wider mode
        write_private(&path, b"secret").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn fnv_is_stable() {
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
