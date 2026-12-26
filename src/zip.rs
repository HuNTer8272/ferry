//! "Download all": a whole folder as one `.zip`, streamed straight from disk
//! and resumable like any single file.
//!
//! A zip is a list of `[local header][file data]` pairs, then a "central
//! directory" (one record per file, pointing back at its local header), then
//! an end record. Files are *stored* (not compressed): photos and videos are
//! compressed already, and storing keeps every byte position predictable.
//!
//! That predictability is the trick. Before sending anything we compute where
//! every header and every file's data sits, so we know the zip's exact size
//! (the phone can show progress) and can produce any byte range on request
//! (an interrupted download continues instead of starting over).
//!
//! Each header needs the file's CRC-32, so a file is read twice: once to
//! checksum it, once to send it. Disks are much faster than Wi-Fi, so this
//! costs little.
//!
//! Files of 4 GB or more, and zips over 4 GB, need "ZIP64" records, because the
//! original format stores sizes and positions in 32 bits.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::util;

/// One file to put in the zip.
pub struct Entry {
    pub path: PathBuf,
    /// Its path inside the zip, with `/` between folders.
    pub name: String,
    pub size: u64,
    /// Modified time, Unix seconds.
    pub mtime: u64,
}

/// Values at or above this don't fit in a 32-bit zip field.
const ZIP64_LIMIT: u64 = 0xFFFF_FFFF;

const LOCAL_HEADER: u64 = 30;
const CENTRAL_HEADER: u64 = 46;
const END_RECORD: u64 = 22;
const ZIP64_END_RECORD: u64 = 56;
const ZIP64_LOCATOR: u64 = 20;
/// The "extended timestamp" extra field: keeps the exact modified time
/// (the classic zip date has 2-second steps and no time zone).
const TIME_EXTRA: u64 = 9;
const FLAG_UTF8_NAMES: u16 = 1 << 11;

struct Placed {
    entry: Entry,
    /// Where its local header starts.
    offset: u64,
    header_len: u64,
    /// The file is too big for 32-bit size fields.
    big: bool,
}

pub struct Zip {
    files: Vec<Placed>,
    central_offset: u64,
    central_len: u64,
    total: u64,
    /// `ZIP64_LIMIT`, or something tiny in tests to exercise ZIP64.
    limit: u64,
}

impl Zip {
    /// Lay out the zip. Entries must come in a stable order (sorted by name)
    /// so a resumed download asks for the same layout as the first one.
    pub fn new(entries: Vec<Entry>) -> Zip {
        Zip::with_limit(entries, ZIP64_LIMIT)
    }

    fn with_limit(entries: Vec<Entry>, limit: u64) -> Zip {
        let mut files = Vec::with_capacity(entries.len());
        let mut pos = 0u64;
        for entry in entries {
            let big = entry.size >= limit;
            let header_len = LOCAL_HEADER + entry.name.len() as u64 + TIME_EXTRA + if big { 20 } else { 0 };
            let next = pos + header_len + entry.size;
            files.push(Placed { entry, offset: pos, header_len, big });
            pos = next;
        }
        let mut zip = Zip { files, central_offset: pos, central_len: 0, total: 0, limit };
        zip.central_len = zip.files.iter().map(|f| zip.central_record_len(f)).sum();
        zip.total = zip.central_offset + zip.central_len + zip.end_len();
        zip
    }

    /// The zip's exact size in bytes.
    pub fn size(&self) -> u64 {
        self.total
    }

    /// Changes whenever any file is added, removed or modified, so a resume
    /// (`If-Range`) only continues the very same zip.
    pub fn etag(&self) -> String {
        let mut key = Vec::new();
        for f in &self.files {
            key.extend_from_slice(f.entry.name.as_bytes());
            key.extend_from_slice(&f.entry.size.to_le_bytes());
            key.extend_from_slice(&f.entry.mtime.to_le_bytes());
            key.push(0);
        }
        format!("\"zip-{:x}-{:x}\"", self.files.len(), util::fnv1a64(&key))
    }

    fn central_extra_len(&self, f: &Placed) -> u64 {
        let words = if f.big { 2 } else { 0 } + u64::from(f.offset >= self.limit);
        TIME_EXTRA + if words > 0 { 4 + 8 * words } else { 0 }
    }

    fn central_record_len(&self, f: &Placed) -> u64 {
        CENTRAL_HEADER + f.entry.name.len() as u64 + self.central_extra_len(f)
    }

    fn needs_zip64_end(&self) -> bool {
        self.files.len() >= 0xFFFF || self.central_offset >= self.limit || self.central_len >= self.limit
    }

    fn end_len(&self) -> u64 {
        END_RECORD + if self.needs_zip64_end() { ZIP64_END_RECORD + ZIP64_LOCATOR } else { 0 }
    }

    /// Write bytes `start .. start + len` of the zip.
    pub fn write_range(&self, out: &mut impl Write, start: u64, len: u64) -> io::Result<()> {
        let end = start + len;
        // `vec![None; n]`: one "not computed yet" slot per file.
        let mut crcs: Vec<Option<u32>> = vec![None; self.files.len()];
        for (i, f) in self.files.iter().enumerate() {
            let data_start = f.offset + f.header_len;
            let data_end = data_start + f.entry.size;
            if data_end <= start {
                continue; // entirely before the requested range
            }
            if f.offset >= end {
                break; // and everything after this is too
            }
            if data_start > start {
                let crc = file_crc(&f.entry)?;
                crcs[i] = Some(crc);
                write_part(out, &self.local_header(f, crc), f.offset, start, end)?;
            }
            // Saturating: if the range stops inside the header, `to` is 0.
            let from = start.saturating_sub(data_start);
            let to = end.min(data_end).saturating_sub(data_start);
            if from < to {
                send_data(out, &f.entry, from, to, crcs[i])?;
            }
        }
        if end > self.central_offset {
            for (i, f) in self.files.iter().enumerate() {
                if crcs[i].is_none() {
                    crcs[i] = Some(file_crc(&f.entry)?);
                }
            }
            let mut tail = Vec::with_capacity((self.central_len + self.end_len()) as usize);
            for (f, crc) in self.files.iter().zip(&crcs) {
                self.central_record(&mut tail, f, crc.unwrap_or(0));
            }
            self.end_records(&mut tail);
            write_part(out, &tail, self.central_offset, start, end)?;
        }
        Ok(())
    }

    fn local_header(&self, f: &Placed, crc: u32) -> Vec<u8> {
        let e = &f.entry;
        let mut b = Vec::with_capacity(f.header_len as usize);
        let (time, date) = dos_time(e.mtime);
        let size32 = if f.big { 0xFFFF_FFFF } else { e.size as u32 };
        put32(&mut b, 0x0403_4b50);
        put16(&mut b, if f.big { 45 } else { 20 }); // version needed to extract
        put16(&mut b, FLAG_UTF8_NAMES);
        put16(&mut b, 0); // method: stored
        put16(&mut b, time);
        put16(&mut b, date);
        put32(&mut b, crc);
        put32(&mut b, size32); // compressed size (same: stored)
        put32(&mut b, size32);
        put16(&mut b, e.name.len() as u16);
        put16(&mut b, (f.header_len - LOCAL_HEADER - e.name.len() as u64) as u16);
        b.extend_from_slice(e.name.as_bytes());
        time_extra(&mut b, e.mtime);
        if f.big {
            put16(&mut b, 0x0001); // ZIP64 extra field
            put16(&mut b, 16);
            put64(&mut b, e.size);
            put64(&mut b, e.size);
        }
        b
    }

    fn central_record(&self, b: &mut Vec<u8>, f: &Placed, crc: u32) {
        let e = &f.entry;
        let (time, date) = dos_time(e.mtime);
        let size32 = if f.big { 0xFFFF_FFFF } else { e.size as u32 };
        let big_offset = f.offset >= self.limit;
        put32(b, 0x0201_4b50);
        put16(b, 45); // version made by
        put16(b, if f.big || big_offset { 45 } else { 20 });
        put16(b, FLAG_UTF8_NAMES);
        put16(b, 0);
        put16(b, time);
        put16(b, date);
        put32(b, crc);
        put32(b, size32);
        put32(b, size32);
        put16(b, e.name.len() as u16);
        put16(b, self.central_extra_len(f) as u16);
        put16(b, 0); // comment length
        put16(b, 0); // disk number
        put16(b, 0); // internal attributes
        put32(b, 0); // external attributes
        put32(b, if big_offset { 0xFFFF_FFFF } else { f.offset as u32 });
        b.extend_from_slice(e.name.as_bytes());
        time_extra(b, e.mtime);
        if f.big || big_offset {
            // Only the fields that overflowed, in this fixed order.
            let words = if f.big { 2 } else { 0 } + u16::from(big_offset);
            put16(b, 0x0001);
            put16(b, 8 * words);
            if f.big {
                put64(b, e.size);
                put64(b, e.size);
            }
            if big_offset {
                put64(b, f.offset);
            }
        }
    }

    fn end_records(&self, b: &mut Vec<u8>) {
        let count = self.files.len() as u64;
        if self.needs_zip64_end() {
            let record_offset = self.central_offset + self.central_len;
            put32(b, 0x0606_4b50); // ZIP64 end of central directory
            put64(b, ZIP64_END_RECORD - 12); // size of the rest of this record
            put16(b, 45);
            put16(b, 45);
            put32(b, 0);
            put32(b, 0);
            put64(b, count);
            put64(b, count);
            put64(b, self.central_len);
            put64(b, self.central_offset);
            put32(b, 0x0706_4b50); // ZIP64 locator: where that record is
            put32(b, 0);
            put64(b, record_offset);
            put32(b, 1);
        }
        let fit16 = |v: u64| if v >= 0xFFFF { 0xFFFF } else { v as u16 };
        let fit32 = |v: u64| if v >= self.limit { 0xFFFF_FFFF } else { v as u32 };
        put32(b, 0x0605_4b50); // end of central directory
        put16(b, 0);
        put16(b, 0);
        put16(b, fit16(count));
        put16(b, fit16(count));
        put32(b, fit32(self.central_len));
        put32(b, fit32(self.central_offset));
        put16(b, 0); // comment length
    }
}

// Zip numbers are little-endian. `to_le_bytes` gives exactly that layout.
fn put16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn time_extra(b: &mut Vec<u8>, mtime: u64) {
    put16(b, 0x5455);
    put16(b, 5);
    b.push(1); // flags: only the modified time follows
    put32(b, mtime.min(u32::MAX as u64) as u32);
}

/// The classic MS-DOS date and time (local in theory; we use UTC, and the
/// timestamp extra field carries the exact time anyway).
fn dos_time(mtime: u64) -> (u16, u16) {
    let (year, month, day) = util::civil_from_days((mtime / 86_400) as i64);
    if !(1980..=2107).contains(&year) {
        return (0, (1 << 5) | 1); // 1980-01-01, the earliest a zip can say
    }
    let secs = mtime % 86_400;
    let time = ((secs / 3600) << 11) | ((secs % 3600 / 60) << 5) | ((secs % 60) / 2);
    let date = (((year - 1980) as u64) << 9) | ((month as u64) << 5) | day as u64;
    (time as u16, date as u16)
}

/// Copy the part of `bytes` (which sits at `at` in the zip) that falls
/// inside `start..end`.
fn write_part(out: &mut impl Write, bytes: &[u8], at: u64, start: u64, end: u64) -> io::Result<()> {
    let from = start.saturating_sub(at).min(bytes.len() as u64) as usize;
    let to = end.saturating_sub(at).min(bytes.len() as u64) as usize;
    if from < to {
        out.write_all(&bytes[from..to])?;
    }
    Ok(())
}

fn changed(e: &Entry) -> io::Error {
    io::Error::other(format!("{} changed while it was being zipped", e.name))
}

fn file_crc(e: &Entry) -> io::Result<u32> {
    let mut file = File::open(&e.path)?.take(e.size);
    let mut buf = vec![0u8; 256 * 1024];
    let (mut crc, mut seen) = (0u32, 0u64);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        crc = util::crc32_update(crc, &buf[..n]);
        seen += n as u64;
    }
    if seen != e.size {
        return Err(changed(e));
    }
    Ok(crc)
}

/// Send bytes `from..to` of a file. When it's the whole file, check it still
/// has the checksum its header promised, or the zip would be corrupt.
fn send_data(out: &mut impl Write, e: &Entry, from: u64, to: u64, expect: Option<u32>) -> io::Result<()> {
    let mut file = File::open(&e.path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut file = file.take(to - from);
    let mut buf = vec![0u8; 64 * 1024];
    let (mut crc, mut sent) = (0u32, 0u64);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        crc = util::crc32_update(crc, &buf[..n]);
        out.write_all(&buf[..n])?;
        sent += n as u64;
    }
    let whole = from == 0 && to == e.size;
    if sent != to - from || (whole && expect.is_some_and(|c| c != crc)) {
        // Stop here: the phone sees a failed download instead of a broken zip.
        return Err(changed(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &std::path::Path, files: &[(&str, &[u8])]) -> Vec<Entry> {
        files
            .iter()
            .map(|(name, data)| {
                let path = dir.join(name.replace('/', "_"));
                std::fs::write(&path, data).unwrap();
                Entry { path, name: name.to_string(), size: data.len() as u64, mtime: 1_700_000_000 }
            })
            .collect()
    }

    fn render(zip: &Zip) -> Vec<u8> {
        let mut out = Vec::new();
        zip.write_range(&mut out, 0, zip.size()).unwrap();
        out
    }

    fn u16_at(b: &[u8], i: usize) -> u16 {
        u16::from_le_bytes([b[i], b[i + 1]])
    }
    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
    }
    fn u64_at(b: &[u8], i: usize) -> u64 {
        u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
    }

    /// Read a zip back the way unzip tools do: from the end record to the
    /// central directory to each file. Returns (name, data) pairs.
    fn read_back(b: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = b.len() - 22;
        assert_eq!(u32_at(b, eocd), 0x0605_4b50);
        let (mut count, mut cd) = (u16_at(b, eocd + 10) as u64, u32_at(b, eocd + 16) as u64);
        if u32_at(b, eocd) == 0x0605_4b50 && eocd >= 20 && u32_at(b, eocd - 20) == 0x0706_4b50 {
            let rec = u64_at(b, eocd - 20 + 8) as usize;
            assert_eq!(u32_at(b, rec), 0x0606_4b50);
            count = u64_at(b, rec + 32);
            cd = u64_at(b, rec + 48);
        }
        let mut out = Vec::new();
        let mut p = cd as usize;
        for _ in 0..count {
            assert_eq!(u32_at(b, p), 0x0201_4b50);
            let crc = u32_at(b, p + 16);
            let mut size = u32_at(b, p + 24) as u64;
            let mut offset = u32_at(b, p + 42) as u64;
            let (nlen, xlen) = (u16_at(b, p + 28) as usize, u16_at(b, p + 30) as usize);
            let name = String::from_utf8(b[p + 46..p + 46 + nlen].to_vec()).unwrap();
            // Walk the extra fields for ZIP64 values.
            let mut x = p + 46 + nlen;
            while x < p + 46 + nlen + xlen {
                let (id, len) = (u16_at(b, x), u16_at(b, x + 2) as usize);
                if id == 0x0001 {
                    let mut v = x + 4;
                    if size == 0xFFFF_FFFF {
                        size = u64_at(b, v);
                        v += 16;
                    }
                    if offset == 0xFFFF_FFFF {
                        offset = u64_at(b, v);
                    }
                }
                x += 4 + len;
            }
            let o = offset as usize;
            assert_eq!(u32_at(b, o), 0x0403_4b50, "{name}: central directory points at its local header");
            let data_at = o + 30 + u16_at(b, o + 26) as usize + u16_at(b, o + 28) as usize;
            let data = b[data_at..data_at + size as usize].to_vec();
            assert_eq!(util::crc32(&data), crc, "{name}: checksum");
            out.push((name, data));
            p += 46 + nlen + xlen + u16_at(b, p + 32) as usize;
        }
        out
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferry-test-zip-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn zip_round_trip_and_ranges() {
        let dir = temp_dir("plain");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello"), ("DCIM/Camera/b.jpg", &[7u8; 5000]), ("empty", b"")];
        let zip = Zip::new(entries(&dir, files));
        let bytes = render(&zip);
        assert_eq!(bytes.len() as u64, zip.size(), "the size promised up front is exact");
        let back = read_back(&bytes);
        assert_eq!(back.len(), 3);
        for ((name, data), (want_name, want)) in back.iter().zip(files) {
            assert_eq!((name.as_str(), data.as_slice()), (*want_name, *want));
        }
        // Any slice of the zip matches the same bytes of the whole thing.
        for (start, end) in [(0, 10), (31, 40), (40, 5100), (5100, bytes.len()), (bytes.len() - 1, bytes.len())] {
            let mut part = Vec::new();
            zip.write_range(&mut part, start as u64, (end - start) as u64).unwrap();
            assert_eq!(part, bytes[start..end], "range {start}..{end}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zip64_records_are_used_when_needed() {
        // Pretend 32-bit fields overflow at 100 bytes, so ZIP64 kicks in
        // without writing 4 GB to disk.
        let dir = temp_dir("zip64");
        let big = vec![1u8; 300];
        let files: &[(&str, &[u8])] = &[("small", b"abc"), ("big.mp4", &big), ("later", b"xyz")];
        let zip = Zip::with_limit(entries(&dir, files), 100);
        let bytes = render(&zip);
        assert_eq!(bytes.len() as u64, zip.size());
        assert!(zip.needs_zip64_end());
        let back = read_back(&bytes);
        assert_eq!(back.iter().map(|(n, d)| (n.as_str(), d.len())).collect::<Vec<_>>(),
                   [("small", 3), ("big.mp4", 300), ("later", 3)]);
        if let Ok(path) = std::env::var("FERRY_DUMP_ZIP64") {
            std::fs::write(path, &bytes).unwrap(); // for checking with other unzip tools
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_changes_is_an_error_not_a_broken_zip() {
        let dir = temp_dir("changed");
        let zip = Zip::new(entries(&dir, &[("f", b"12345")]));
        std::fs::write(dir.join("f"), b"123").unwrap();
        assert!(zip.write_range(&mut Vec::new(), 0, zip.size()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dos_dates() {
        // 2023-11-14 22:13:20 UTC
        let (time, date) = dos_time(1_700_000_000);
        assert_eq!((date >> 9) + 1980, 2023);
        assert_eq!(((date >> 5) & 15, date & 31), (11, 14));
        assert_eq!((time >> 11, (time >> 5) & 63, (time & 31) * 2), (22, 13, 20));
        assert_eq!(dos_time(0), (0, 33), "before 1980 becomes 1980-01-01");
    }
}
