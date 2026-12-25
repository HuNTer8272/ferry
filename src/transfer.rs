//! The core idea: every file is split into fixed-size chunks. For each file we
//! keep two things on disk inside `<dest>/.ferry/`:
//!
//!   <id>.part  - the file being assembled (chunks written at their offset)
//!   <id>.log   - an append-only list of chunk indices that are safely written
//!
//! Because the log survives crashes/reboots, the phone can always ask
//! "which chunks do you already have?" and send only the missing ones.
//! That is what makes the transfer resumable, BitTorrent-style.
//!
//! Log format, one record per line (only lines ending in '\n' count):
//!
//!   # ferry v1 size=.. mtime=.. path=..   header, ignored when reading
//!   7                                      chunk 7 is on disk (fsynced)
//!   FINAL DCIM/IMG_001.jpg                 about to rename .part to this path
//!   DONE DCIM/IMG_001.jpg                  rename finished, file complete

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use crate::util::{crc32, fnv1a64, json_escape, sanitize_rel_path, unique_path};

pub const CHUNK_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB

/// Identifies one file coming from the phone. If any of these change
/// (file edited, renamed), it counts as a new transfer.
#[derive(Clone, Debug)]
pub struct FileKey {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ms: u64,
}

impl FileKey {
    fn id(&self) -> String {
        let raw = format!("{}\n{}\n{}", self.rel_path, self.size, self.mtime_ms);
        format!("{:016x}", fnv1a64(raw.as_bytes()))
    }
    pub fn total_chunks(&self) -> u64 {
        self.size.div_ceil(CHUNK_SIZE)
    }
    fn chunk_len(&self, idx: u64) -> u64 {
        CHUNK_SIZE.min(self.size - idx * CHUNK_SIZE)
    }
}

#[derive(Debug)]
pub enum Error {
    /// The client sent something wrong (maps to HTTP 400).
    BadRequest(String),
    /// Data arrived corrupted; the client should just retry (HTTP 422).
    Checksum,
    /// The PC's disk is full. Retrying works once space is freed (HTTP 507).
    DiskFull,
    Io(io::Error),
}

impl From<io::Error> for Error {
    // `From` is what the `?` operator uses to convert errors, so every
    // `io::Error` that bubbles up gets sorted here automatically.
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::StorageFull => Error::DiskFull,
            _ => Error::Io(e),
        }
    }
}

/// In-memory state of one file. It holds paths, not open `File`s: keeping a
/// handle per file would hit the OS limit on open files (about 1024 on Linux)
/// during a big backup. Opening the log for each append is cheap by comparison.
struct Entry {
    key: FileKey,
    done: Vec<bool>,
    done_count: u64,
    part_path: PathBuf,
    log_path: PathBuf,
    /// Destination picked by `finalize` and logged *before* the rename
    /// (relative to dest), so a restart can finish an interrupted rename.
    final_target: Option<String>,
    /// Set once the file is complete and moved into place (relative to dest).
    saved_as: Option<String>,
}

impl Entry {
    /// Forget all progress and start this file from zero.
    fn restart(&mut self) -> io::Result<()> {
        // Order matters: reset the log first, then create the .part. A crash
        // in between just leads to another restart on the next start.
        create_log(&self.log_path, &self.key)?;
        // Sparse pre-allocation: reserves the full size without writing zeros.
        File::create(&self.part_path)?.set_len(self.key.size)?;
        self.done.fill(false);
        self.done_count = 0;
        self.final_target = None;
        self.saved_as = None;
        Ok(())
    }
}

pub struct Status {
    pub total: u64,
    pub done: Vec<u64>,
    pub saved_as: Option<String>,
}

impl Status {
    pub fn to_json(&self) -> String {
        let done: Vec<String> = self.done.iter().map(u64::to_string).collect();
        format!(
            r#"{{"chunkSize":{},"total":{},"done":[{}],"complete":{},"savedAs":{}}}"#,
            CHUNK_SIZE,
            self.total,
            done.join(","),
            self.saved_as.is_some(),
            json_opt(&self.saved_as)
        )
    }
}

pub fn json_opt(s: &Option<String>) -> String {
    match s {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".into(),
    }
}

pub struct Store {
    dest: PathBuf,
    state_dir: PathBuf,
    // Outer lock: the map. Inner lock: one file. So different files never
    // block each other, only chunks of the same file briefly.
    entries: Mutex<HashMap<String, Arc<Mutex<Entry>>>>,
    /// Held while a finished file picks its final name and is renamed there.
    /// Without it, two files finishing at once could both see `photo.jpg` as
    /// free, and the second rename would silently replace the first file.
    /// `Mutex<()>` guards no data, just a stretch of code.
    naming: Mutex<()>,
}

impl Store {
    pub fn open(dest: PathBuf) -> io::Result<Self> {
        let state_dir = dest.join(".ferry");
        fs::create_dir_all(&state_dir)?;
        Ok(Store { dest, state_dir, entries: Mutex::new(HashMap::new()), naming: Mutex::new(()) })
    }

    fn entry(&self, key: &FileKey) -> Result<Arc<Mutex<Entry>>, Error> {
        let id = key.id();
        let mut map = self.entries.lock().unwrap();
        if let Some(e) = map.get(&id) {
            return Ok(Arc::clone(e));
        }
        let entry = Arc::new(Mutex::new(self.load_entry(key, &id)?));
        map.insert(id, Arc::clone(&entry));
        Ok(entry)
    }

    /// Rebuild a file's state from its log (or start fresh).
    fn load_entry(&self, key: &FileKey, id: &str) -> Result<Entry, Error> {
        let log_path = self.state_dir.join(format!("{id}.log"));
        let part_path = self.state_dir.join(format!("{id}.part"));
        let total = key.total_chunks() as usize;
        let mut done = vec![false; total];
        let mut done_count = 0;
        let mut final_target = None;
        let mut saved_as = None;

        let raw = match fs::read(&log_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        // `from_utf8_lossy` instead of `String::from_utf8`: a crash can cut a
        // multi-byte character in half, and that must not make the log unreadable.
        let text = String::from_utf8_lossy(&raw);
        for line in complete_lines(&text) {
            if let Some(path) = line.strip_prefix("DONE ") {
                saved_as = Some(path.to_string());
            } else if let Some(path) = line.strip_prefix("FINAL ") {
                final_target = Some(path.to_string());
            } else if let Ok(i) = line.parse::<usize>() {
                if i < total && !done[i] {
                    done[i] = true;
                    done_count += 1;
                }
            }
            // Anything else (e.g. the "#" header) is ignored.
        }

        // Saved earlier, but deleted or moved off the PC since: send it again.
        if saved_as.as_ref().is_some_and(|s| !self.dest.join(s).exists()) {
            saved_as = None;
            final_target = None;
        }

        // No .part file and no rename in progress means either a brand-new
        // transfer or a .part that was lost (deleted by hand, or an older
        // version of ferry crashed mid-rename). Any logged chunks would then
        // point at data that isn't there, so this file starts over.
        let fresh = saved_as.is_none() && final_target.is_none() && !part_path.exists();
        let mut entry = Entry { key: key.clone(), done, done_count, part_path, log_path, final_target, saved_as };
        if fresh {
            entry.restart()?;
        } else if raw.is_empty() {
            create_log(&entry.log_path, key)?;
        } else if !raw.ends_with(b"\n") {
            // End the torn line, so the next record starts on a line of its
            // own instead of being glued onto it ("1" + "3" would read as 13).
            append_log(&entry.log_path, "")?;
        }
        Ok(entry)
    }

    /// Remove state that's no longer useful: logs of saved files that are
    /// gone from the PC, and unfinished transfers untouched for `max_age`
    /// (their sparse .part files can hold gigabytes). Call it at startup,
    /// before any transfer runs. Returns (entries removed, bytes freed).
    pub fn cleanup(&self, max_age: Duration) -> io::Result<(usize, u64)> {
        let (mut removed, mut freed) = (0, 0);
        for item in fs::read_dir(&self.state_dir)? {
            let log = item?.path();
            // `is_none_or`: true when there's no extension, or it isn't "log".
            if log.extension().is_none_or(|ext| ext != "log") {
                continue;
            }
            let text = String::from_utf8_lossy(&fs::read(&log)?).into_owned();
            // `next_back` reads from the end, so we don't walk the whole log.
            let saved = complete_lines(&text).filter_map(|l| l.strip_prefix("DONE ")).next_back();
            let stale = match saved {
                Some(saved) => !self.dest.join(saved).exists(),
                None => fs::metadata(&log)?.modified()?.elapsed().unwrap_or_default() > max_age,
            };
            if stale {
                let part = log.with_extension("part");
                if let Ok(meta) = fs::metadata(&part) {
                    freed += meta.len();
                    fs::remove_file(&part)?;
                }
                fs::remove_file(&log)?;
                removed += 1;
            }
        }
        Ok((removed, freed))
    }

    pub fn status(&self, key: &FileKey) -> Result<Status, Error> {
        let entry = self.entry(key)?;
        let mut e = entry.lock().unwrap();
        // Deleted from the PC while ferry was running: send it again.
        if e.saved_as.as_ref().is_some_and(|s| !self.dest.join(s).exists()) {
            e.restart()?;
        }
        // Empty files have zero chunks, so they're complete immediately. This
        // also finishes a rename that a crash interrupted.
        if e.saved_as.is_none() && e.done_count == e.key.total_chunks() {
            self.finalize(&mut e)?;
        }
        Ok(Status {
            total: e.key.total_chunks(),
            done: (0..e.done.len() as u64).filter(|&i| e.done[i as usize]).collect(),
            saved_as: e.saved_as.clone(),
        })
    }

    /// Write one chunk. Returns `Some(saved_as)` once the whole file is done.
    pub fn write_chunk(&self, key: &FileKey, idx: u64, data: &[u8], crc: u32) -> Result<Option<String>, Error> {
        if idx >= key.total_chunks() {
            return Err(Error::BadRequest(format!("chunk {idx} out of range")));
        }
        if data.len() as u64 != key.chunk_len(idx) {
            return Err(Error::BadRequest(format!(
                "chunk {idx} should be {} bytes, got {}",
                key.chunk_len(idx),
                data.len()
            )));
        }
        if crc32(data) != crc {
            return Err(Error::Checksum);
        }

        let entry = self.entry(key)?;

        // Check under the lock, then do the slow disk write *without* holding it,
        // so several chunks of one file can be written in parallel.
        let part_path = {
            let e = entry.lock().unwrap();
            if e.saved_as.is_some() || e.done[idx as usize] {
                return Ok(e.saved_as.clone()); // duplicate (e.g. a retry): fine
            }
            e.part_path.clone()
        };

        let mut f = OpenOptions::new().write(true).open(&part_path)?;
        f.seek(SeekFrom::Start(idx * CHUNK_SIZE))?;
        f.write_all(data)?;
        f.sync_data()?; // data must be on disk BEFORE we log it as done

        let mut e = entry.lock().unwrap();
        if !e.done[idx as usize] {
            // Log first, then update memory: if logging fails, memory doesn't
            // claim a chunk that a restart wouldn't know about.
            append_log(&e.log_path, &idx.to_string())?;
            e.done[idx as usize] = true;
            e.done_count += 1;
        }
        if e.saved_as.is_none() && e.done_count == e.key.total_chunks() {
            self.finalize(&mut e)?;
        }
        Ok(e.saved_as.clone())
    }

    /// All chunks are in: move the .part file to its real name.
    ///
    /// Crash-safe in three steps: log `FINAL <target>`, rename, log `DONE`.
    /// Whichever step a crash interrupts, the next call can tell from the
    /// disk what already happened and finish the job.
    fn finalize(&self, e: &mut Entry) -> Result<(), Error> {
        // Lock order is always "entry, then naming", never the reverse, so two
        // threads can't each wait for the lock the other one holds (deadlock).
        // The guard unlocks automatically when it goes out of scope.
        let _naming = self.naming.lock().unwrap();
        let rel = if e.part_path.exists() {
            // The rename hasn't happened yet. Reuse the logged target, unless
            // something else took that name in the meantime.
            let target_taken = match &e.final_target {
                Some(rel) => self.dest.join(rel).exists(),
                None => true,
            };
            if target_taken {
                let target = unique_path(&self.dest.join(sanitize_rel_path(&e.key.rel_path)));
                let rel = rel_string(&self.dest, &target);
                append_log(&e.log_path, &format!("FINAL {rel}"))?;
                e.final_target = Some(rel);
            }
            let rel = e.final_target.clone().expect("set above");
            let target = self.dest.join(&rel);
            let parent = target.parent().unwrap_or(&self.dest).to_path_buf();
            fs::create_dir_all(&parent)?;
            // Keep the phone's "last modified" time (nice for photos). Best effort.
            if let Ok(f) = OpenOptions::new().write(true).open(&e.part_path) {
                let _ = f.set_modified(UNIX_EPOCH + Duration::from_millis(e.key.mtime_ms));
            }
            fs::rename(&e.part_path, &target)?;
            sync_dir(&parent)?;
            rel
        } else {
            // No .part: a previous run renamed it and crashed before logging DONE.
            match &e.final_target {
                Some(rel) if self.dest.join(rel).exists() => rel.clone(),
                _ => {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("lost the data for {}: .part file is missing", e.key.rel_path),
                    )))
                }
            }
        };

        append_log(&e.log_path, &format!("DONE {rel}"))?;
        e.saved_as = Some(rel);
        Ok(())
    }
}

/// The log's lines that were written completely (ended with '\n'). A crash
/// can leave a torn last line (e.g. "1" from "12"); it must be ignored.
fn complete_lines(text: &str) -> std::str::Lines<'_> {
    match text.rfind('\n') {
        Some(i) => text[..=i].lines(),
        None => "".lines(),
    }
}

/// `target` relative to `dest`, with '/' separators (what the phone shows).
fn rel_string(dest: &Path, target: &Path) -> String {
    target.strip_prefix(dest).unwrap_or(target).to_string_lossy().replace('\\', "/")
}

/// Start (or reset) a log with just its header line.
fn create_log(path: &Path, key: &FileKey) -> io::Result<()> {
    let mut f = File::create(path)?; // truncates an existing log
    let header = format!("# ferry v1 size={} mtime={} path={}\n", key.size, key.mtime_ms, key.rel_path);
    f.write_all(header.as_bytes())?;
    f.sync_data()
}

/// Append one record and make sure it's on disk before returning.
///
/// The line and its '\n' go out in a single `write_all`. `writeln!` may issue
/// two writes (text, then newline), and a crash between them leaves a torn line.
fn append_log(path: &Path, line: &str) -> io::Result<()> {
    let mut f = OpenOptions::new().append(true).open(path)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    f.sync_data()
}

/// Make a rename survive a power cut.
///
/// On Unix a file's name lives in its directory, so the directory itself must
/// be fsynced. `#[cfg(...)]` compiles a block only on matching platforms. On
/// Windows, NTFS journals renames and std can't fsync a directory, so this is
/// a no-op there.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty folder under the system temp dir for one test.
    fn temp_dest(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("ferry-test-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn key(path: &str, size: u64) -> FileKey {
        FileKey { rel_path: path.into(), size, mtime_ms: 1_700_000_000_000 }
    }

    /// Send a one-chunk file and return where it was saved.
    fn send_small(store: &Store, k: &FileKey, data: &[u8]) -> Option<String> {
        store.status(k).unwrap();
        store.write_chunk(k, 0, data, crc32(data)).unwrap()
    }

    fn log_path(dest: &Path, k: &FileKey) -> PathBuf {
        dest.join(".ferry").join(format!("{}.log", k.id()))
    }

    fn part_path(dest: &Path, k: &FileKey) -> PathBuf {
        dest.join(".ferry").join(format!("{}.part", k.id()))
    }

    /// Remove the last line of a log, as if the process died before writing it.
    fn drop_last_log_line(dest: &Path, k: &FileKey) {
        let path = log_path(dest, k);
        let text = fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.pop();
        fs::write(&path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn small_file_round_trip() {
        let dest = temp_dest("round-trip");
        let store = Store::open(dest.clone()).unwrap();
        let k = key("DCIM/a.txt", 5);
        assert_eq!(send_small(&store, &k, b"hello").as_deref(), Some("DCIM/a.txt"));
        assert_eq!(fs::read(dest.join("DCIM/a.txt")).unwrap(), b"hello");
    }

    #[test]
    fn crash_after_rename_before_done_is_recovered() {
        let dest = temp_dest("after-rename");
        let k = key("photo.jpg", 5);
        send_small(&Store::open(dest.clone()).unwrap(), &k, b"hello");
        // Disk state of a crash right after the rename: "DONE" never written.
        drop_last_log_line(&dest, &k);

        let store = Store::open(dest.clone()).unwrap(); // restart
        let st = store.status(&k).unwrap();
        assert_eq!(st.saved_as.as_deref(), Some("photo.jpg"));
        assert_eq!(fs::read(dest.join("photo.jpg")).unwrap(), b"hello");
        // The old bug: a zero-filled "photo (1).jpg" reported as success.
        assert!(!dest.join("photo (1).jpg").exists());
    }

    #[test]
    fn crash_before_rename_is_recovered() {
        let dest = temp_dest("before-rename");
        let k = key("photo.jpg", 5);
        send_small(&Store::open(dest.clone()).unwrap(), &k, b"hello");
        // Disk state of a crash after logging FINAL but before the rename.
        drop_last_log_line(&dest, &k);
        fs::rename(dest.join("photo.jpg"), part_path(&dest, &k)).unwrap();

        let store = Store::open(dest.clone()).unwrap();
        assert_eq!(store.status(&k).unwrap().saved_as.as_deref(), Some("photo.jpg"));
        assert_eq!(fs::read(dest.join("photo.jpg")).unwrap(), b"hello");
    }

    #[test]
    fn lost_part_file_restarts_instead_of_saving_zeros() {
        let dest = temp_dest("lost-part");
        let k = key("photo.jpg", 5);
        // A log that says chunk 0 is done, but no .part file to back it up.
        fs::create_dir_all(dest.join(".ferry")).unwrap();
        fs::write(log_path(&dest, &k), "# header\n0\n").unwrap();

        let store = Store::open(dest.clone()).unwrap();
        let st = store.status(&k).unwrap();
        assert!(st.saved_as.is_none(), "must not claim a file it doesn't have");
        assert!(st.done.is_empty(), "chunk 0 has to be sent again");
        assert!(!dest.join("photo.jpg").exists());
    }

    #[test]
    fn torn_log_line_is_ignored_and_not_glued_to_the_next() {
        let dest = temp_dest("torn-line");
        let k = key("photo.jpg", 5);
        fs::create_dir_all(dest.join(".ferry")).unwrap();
        File::create(part_path(&dest, &k)).unwrap().set_len(5).unwrap();
        // "0" without its newline: the crash hit mid-write.
        fs::write(log_path(&dest, &k), "# header\n0").unwrap();

        let store = Store::open(dest.clone()).unwrap();
        assert!(store.status(&k).unwrap().done.is_empty());
        assert_eq!(store.write_chunk(&k, 0, b"hello", crc32(b"hello")).unwrap().as_deref(), Some("photo.jpg"));
        let log = fs::read_to_string(log_path(&dest, &k)).unwrap();
        assert!(log.lines().any(|l| l == "0"), "chunk record on its own line, got:\n{log}");
    }

    #[test]
    fn deleted_file_is_sent_again() {
        let dest = temp_dest("deleted");
        let k = key("photo.jpg", 5);
        let store = Store::open(dest.clone()).unwrap();
        send_small(&store, &k, b"hello");

        // Deleted while ferry keeps running (state cached in memory).
        fs::remove_file(dest.join("photo.jpg")).unwrap();
        let st = store.status(&k).unwrap();
        assert!(st.saved_as.is_none() && st.done.is_empty(), "must not say 'already on PC'");
        assert_eq!(store.write_chunk(&k, 0, b"hello", crc32(b"hello")).unwrap().as_deref(), Some("photo.jpg"));

        // Deleted while ferry was off (state read back from the log).
        fs::remove_file(dest.join("photo.jpg")).unwrap();
        let st = Store::open(dest.clone()).unwrap().status(&k).unwrap();
        assert!(st.saved_as.is_none() && st.done.is_empty());
    }

    #[test]
    fn files_finishing_together_never_overwrite_each_other() {
        // Two different files that get the same name, finishing at the same
        // moment (the phone sends 2 files in parallel). Repeated, because a
        // race only shows up some of the time.
        for round in 0..30 {
            let dest = temp_dest(&format!("race-{round}"));
            let store = Arc::new(Store::open(dest.clone()).unwrap());
            // A Barrier makes both threads wait until both are ready, then
            // releases them together: the best way to provoke a race.
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let threads: Vec<_> = [b"aaaa", b"bbbb"]
                .into_iter()
                .enumerate()
                .map(|(i, data)| {
                    let (store, barrier) = (Arc::clone(&store), Arc::clone(&barrier));
                    std::thread::spawn(move || {
                        let k = FileKey { rel_path: "same.txt".into(), size: 4, mtime_ms: i as u64 };
                        store.status(&k).unwrap();
                        barrier.wait();
                        store.write_chunk(&k, 0, data, crc32(data)).unwrap().unwrap()
                    })
                })
                .collect();
            let mut saved: Vec<String> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            saved.sort();
            assert_eq!(saved, ["same (1).txt", "same.txt"], "round {round}: both need their own name");
            let mut contents: Vec<Vec<u8>> = saved.iter().map(|s| fs::read(dest.join(s)).unwrap()).collect();
            contents.sort();
            assert_eq!(contents, [b"aaaa".to_vec(), b"bbbb".to_vec()], "round {round}: a file was overwritten");
        }
    }

    #[test]
    fn disk_full_is_its_own_error() {
        let e = Error::from(io::Error::from(io::ErrorKind::StorageFull));
        assert!(matches!(e, Error::DiskFull));
        assert!(matches!(Error::from(io::Error::from(io::ErrorKind::NotFound)), Error::Io(_)));
    }

    #[test]
    fn cleanup_removes_only_stale_state() {
        let dest = temp_dest("cleanup");
        let store = Store::open(dest.clone()).unwrap();
        let kept = key("kept.txt", 1);
        let gone = key("gone.txt", 1);
        let unfinished = key("big.bin", 3);
        send_small(&store, &kept, b"k");
        send_small(&store, &gone, b"g");
        fs::remove_file(dest.join("gone.txt")).unwrap();
        store.status(&unfinished).unwrap(); // started, never finished

        let day = Duration::from_secs(24 * 3600);
        assert_eq!(store.cleanup(day).unwrap().0, 1, "only the deleted file's log goes");
        assert!(!log_path(&dest, &gone).exists());
        assert!(log_path(&dest, &kept).exists(), "still needed to skip re-sends");
        assert!(part_path(&dest, &unfinished).exists(), "recent, may still resume");

        let (removed, freed) = store.cleanup(Duration::ZERO).unwrap(); // "old" now
        assert_eq!((removed, freed), (1, 3));
        assert!(!part_path(&dest, &unfinished).exists());
        assert!(log_path(&dest, &kept).exists());
    }

    #[test]
    #[ignore = "slow on Windows (lots of fsyncs); CI runs it with a low open-file limit"]
    fn many_files_do_not_exhaust_file_handles() {
        // The old code kept every log open; Linux allows ~1024 by default.
        let dest = temp_dest("many-files");
        let store = Store::open(dest.clone()).unwrap();
        for i in 0..1100 {
            let k = key(&format!("f/{i}.txt"), 1);
            assert!(send_small(&store, &k, b"x").is_some(), "file {i}");
        }
    }
}
