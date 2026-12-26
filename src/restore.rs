//! PC -> phone ("restore"): browse a folder on the PC and download files.
//!
//! Downloads support HTTP range requests ("send me bytes 5000000 onwards"),
//! which is what lets the phone's browser resume an interrupted download
//! instead of starting over: the same idea as resumable uploads, with the
//! browser's download manager doing the retrying.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::util::json_escape;
use crate::zip;

/// The folder the phone may browse. Nothing outside it can be reached.
pub struct Share {
    /// Canonical (absolute, symlinks resolved), so `starts_with` checks are sound.
    root: PathBuf,
}

#[derive(Debug)]
pub enum Error {
    /// Missing, outside the shared folder, or hidden: the phone can't tell which.
    NotFound,
    NotAFolder,
    NotAFile,
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => Error::NotFound,
            _ => Error::Io(e),
        }
    }
}

pub struct Download {
    pub file: File,
    pub size: u64,
    pub modified: SystemTime,
    pub name: String,
}

impl Share {
    pub fn open(root: &Path) -> io::Result<Share> {
        Ok(Share { root: fs::canonicalize(root)? })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Map an untrusted, '/'-separated path from the phone to a real path
    /// inside the shared folder.
    fn resolve(&self, rel: &str) -> Result<PathBuf, Error> {
        let mut path = self.root.clone();
        for part in rel.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            // Reject instead of "cleaning up" like uploads do: a download
            // path must name exactly one existing thing.
            if part == ".." || part.contains(['\\', ':', '\0']) {
                return Err(Error::NotFound);
            }
            path.push(part);
        }
        // A symlink (or Windows junction) inside the folder could point
        // anywhere, so check where the path really ends up.
        let real = fs::canonicalize(&path)?;
        let inside = real.strip_prefix(&self.root).map_err(|_| Error::NotFound)?;
        // ferry's own state (and the access key) stays private.
        if inside.components().next().is_some_and(|c| c.as_os_str().eq_ignore_ascii_case(".ferry")) {
            return Err(Error::NotFound);
        }
        Ok(real)
    }

    /// `{"entries":[{"name":..,"dir":..,"size":..,"mtime":..}]}`, folders first.
    pub fn list_json(&self, rel: &str) -> Result<String, Error> {
        let dir = self.resolve(rel)?;
        if !dir.is_dir() {
            return Err(Error::NotAFolder);
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            if dir == self.root && name.eq_ignore_ascii_case(".ferry") {
                continue;
            }
            // `fs::metadata` follows symlinks; skip broken ones.
            let Ok(meta) = fs::metadata(item.path()) else { continue };
            entries.push((meta.is_dir(), name, meta.len(), millis(meta.modified().ok())));
        }
        // `b.0.cmp(&a.0)`: true sorts before false, so folders come first.
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        let items: Vec<String> = entries
            .iter()
            .map(|(is_dir, name, size, mtime)| {
                format!(r#"{{"name":"{}","dir":{is_dir},"size":{size},"mtime":{mtime}}}"#, json_escape(name))
            })
            .collect();
        Ok(format!(r#"{{"entries":[{}]}}"#, items.join(",")))
    }

    pub fn download(&self, rel: &str) -> Result<Download, Error> {
        let path = self.resolve(rel)?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(Error::NotAFile);
        }
        let name = path.file_name().map_or("file".into(), |n| n.to_string_lossy().into_owned());
        Ok(Download { file: File::open(&path)?, size: meta.len(), modified: meta.modified()?, name })
    }
}

impl Share {
    /// Every file under a folder, for "download all". Returns the files,
    /// sorted by path, and a name for the zip.
    ///
    /// Symlinks (and Windows junctions) are skipped rather than followed: one
    /// could point outside the shared folder, or back at its own parent and
    /// loop forever.
    pub fn zip_entries(&self, rel: &str) -> Result<(Vec<zip::Entry>, String), Error> {
        let dir = self.resolve(rel)?;
        if !dir.is_dir() {
            return Err(Error::NotAFolder);
        }
        let mut files = Vec::new();
        // A stack of folders still to look into, instead of recursion.
        let mut todo = vec![(dir.clone(), String::new())];
        while let Some((folder, prefix)) = todo.pop() {
            // A subfolder we may not read (a system or other user's folder)
            // is left out instead of failing the whole zip. Only the folder
            // the phone asked for has to be readable.
            let items = match fs::read_dir(&folder) {
                Ok(items) => items,
                Err(e) if folder == dir => return Err(e.into()),
                Err(_) => continue,
            };
            // `flatten` skips entries that failed to read (`Err`) and
            // unwraps the rest.
            for item in items.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                if folder == self.root && name.eq_ignore_ascii_case(".ferry") {
                    continue;
                }
                let Ok(kind) = item.file_type() else { continue }; // doesn't follow symlinks
                let path = format!("{prefix}{name}");
                if kind.is_dir() {
                    todo.push((item.path(), format!("{path}/")));
                } else if kind.is_file() {
                    let Ok(meta) = item.metadata() else { continue };
                    // A file another program has locked, or we may not read,
                    // would break the download halfway, on every retry. Leave
                    // it out now instead. (Zip names are limited to 64 KB.)
                    if File::open(item.path()).is_err() || path.len() > u16::MAX as usize {
                        continue;
                    }
                    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
                    files.push(zip::Entry {
                        path: item.path(),
                        name: path,
                        size: meta.len(),
                        mtime: mtime.map_or(0, |d| d.as_secs()),
                    });
                }
            }
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let base = dir.file_name().map_or("ferry".into(), |n| n.to_string_lossy().into_owned());
        Ok((files, format!("{base}.zip")))
    }
}

fn millis(t: Option<SystemTime>) -> u128 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis())
}

// ---------------------------------------------------------------- HTTP bits
#[derive(Debug, PartialEq)]
pub enum Range {
    /// No (usable) range asked for: send the whole file.
    Full,
    /// Bytes `start..=end`.
    Part(u64, u64),
    /// Starts past the end of the file (HTTP 416).
    Unsatisfiable,
}

/// Parse a `Range: bytes=...` header for a file of `size` bytes. Forms:
/// `bytes=500-999`, `bytes=500-` (to the end), `bytes=-500` (the last 500).
/// Anything unusual (several ranges, bad syntax) is ignored, which the HTTP
/// spec allows: the client then simply gets the whole file.
pub fn parse_range(header: Option<&str>, size: u64) -> Range {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else { return Range::Full };
    let Some((a, b)) = spec.split_once('-') else { return Range::Full };
    if spec.contains(',') {
        return Range::Full;
    }
    let (a, b) = (a.trim(), b.trim());
    match (a.parse::<u64>(), b.parse::<u64>()) {
        // "-500": the last 500 bytes
        (Err(_), Ok(n)) if a.is_empty() => {
            if n == 0 || size == 0 {
                Range::Unsatisfiable
            } else {
                Range::Part(size.saturating_sub(n), size - 1)
            }
        }
        // "500-" or "500-999"
        (Ok(start), end) if end.is_ok() || b.is_empty() => {
            if start >= size {
                return Range::Unsatisfiable;
            }
            match end {
                Ok(end) if end < start => Range::Full,
                Ok(end) => Range::Part(start, end.min(size - 1)),
                Err(_) => Range::Part(start, size - 1),
            }
        }
        _ => Range::Full,
    }
}

/// A tag that changes whenever the file does, so a resumed download only
/// continues if it's still the same file (the browser sends it in `If-Range`).
pub fn etag(size: u64, modified: SystemTime) -> String {
    format!("\"{size:x}-{:x}\"", millis(Some(modified)))
}

/// HTTP date, e.g. "Tue, 14 Nov 2023 22:13:20 GMT", computed by hand from
/// the Unix time (std has no calendar).
pub fn http_date(t: SystemTime) -> String {
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]; // 1970-01-01 was a Thursday
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = crate::util::civil_from_days(days as i64);
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days % 7) as usize],
        MONTHS[(month - 1) as usize],
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `attachment; filename="..."; filename*=UTF-8''...`: the plain version for
/// old clients (non-ASCII replaced), the encoded one keeps the real name.
pub fn content_disposition(name: &str) -> String {
    let plain: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ranges() {
        let r = |h: &str| parse_range(Some(h), 1000);
        assert_eq!(parse_range(None, 1000), Range::Full);
        assert_eq!(r("bytes=0-99"), Range::Part(0, 99));
        assert_eq!(r("bytes=500-"), Range::Part(500, 999));
        assert_eq!(r("bytes=900-5000"), Range::Part(900, 999), "end is clamped");
        assert_eq!(r("bytes=-100"), Range::Part(900, 999));
        assert_eq!(r("bytes=-5000"), Range::Part(0, 999));
        assert_eq!(r("bytes=1000-"), Range::Unsatisfiable);
        assert_eq!(r("bytes=-0"), Range::Unsatisfiable);
        assert_eq!(r("bytes=5-1"), Range::Full, "backwards: ignored");
        assert_eq!(r("bytes=0-1,5-9"), Range::Full, "several ranges: ignored");
        assert_eq!(r("items=0-1"), Range::Full);
        assert_eq!(parse_range(Some("bytes=0-"), 0), Range::Unsatisfiable);
    }

    #[test]
    fn dates() {
        assert_eq!(http_date(UNIX_EPOCH), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(UNIX_EPOCH + Duration::from_secs(1_700_000_000)), "Tue, 14 Nov 2023 22:13:20 GMT");
        assert_eq!(http_date(UNIX_EPOCH + Duration::from_secs(951_782_400)), "Tue, 29 Feb 2000 00:00:00 GMT");
    }

    #[test]
    fn disposition() {
        assert_eq!(content_disposition("a b.jpg"), "attachment; filename=\"a b.jpg\"; filename*=UTF-8''a%20b.jpg");
        assert_eq!(content_disposition("é\".txt"), "attachment; filename=\"__.txt\"; filename*=UTF-8''%C3%A9%22.txt");
    }

    #[test]
    fn share_stays_inside_its_folder() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("ferry-test-share-{}-{nanos}", std::process::id()));
        let root = base.join("shared");
        fs::create_dir_all(root.join("DCIM")).unwrap();
        fs::create_dir_all(root.join(".ferry")).unwrap();
        fs::write(root.join("DCIM/a.jpg"), b"photo").unwrap();
        fs::write(root.join(".ferry/key"), b"secret").unwrap();
        fs::write(base.join("outside.txt"), b"private").unwrap();

        let share = Share::open(&root).unwrap();
        let list = share.list_json("").unwrap();
        assert!(list.contains(r#""name":"DCIM","dir":true"#), "{list}");
        assert!(!list.contains(".ferry"), "state folder is hidden: {list}");
        assert!(share.list_json("DCIM").unwrap().contains(r#""name":"a.jpg","dir":false,"size":5"#));

        assert_eq!(share.download("DCIM/a.jpg").unwrap().size, 5);
        assert!(matches!(share.download("../outside.txt"), Err(Error::NotFound)));
        assert!(matches!(share.download("DCIM/../../outside.txt"), Err(Error::NotFound)));
        assert!(matches!(share.download(".ferry/key"), Err(Error::NotFound)));
        assert!(matches!(share.download(".FERRY/key"), Err(Error::NotFound)));
        assert!(matches!(share.download("DCIM"), Err(Error::NotAFile)));
        assert!(matches!(share.list_json("DCIM/a.jpg"), Err(Error::NotAFolder)));
        assert!(matches!(share.download("C:/Windows/win.ini"), Err(Error::NotFound)));
    }
}
