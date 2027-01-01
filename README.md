<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img alt="ferry" src="assets/logo-light.svg" width="320">
  </picture>
</p>

Resumable bulk file transfer from your **phone to your PC** over Wi-Fi, written in Rust.

Unlike Quick Share and similar apps, a transfer **doesn't fail if the PC sleeps, crashes or the
Wi-Fi drops**. Every file is split into 4 MB chunks, the PC records each chunk it has safely
written, and the phone only ever sends the chunks that are missing, similar to how BitTorrent works.

- Nothing to install on the phone: it uses the phone's browser
- One small Rust binary on the PC. Everything is hand-written on the standard library (HTTP,
  transfers, QR codes) except the encryption, which uses `rustls`
- **Encrypted (HTTPS)**: nobody else on the Wi-Fi can see your files or the access key
- Survives the PC being killed or rebooted mid-transfer; the phone link keeps working
- CRC-32 checksum on every chunk; corrupted chunks are rejected and re-sent
- Sends whole folders, keeps folder structure and original modified dates
- Skips files already on the PC, so re-running a backup only sends new files
- An access key in the link stops others on the same Wi-Fi from sending to your PC
  (12 characters from the OS's secure random generator; wrong guesses are slowed down)
- Blocks path traversal (`../../`), so files can never land outside the chosen folder
- Crash-safe at every step, including the final rename; a torn log line after a power cut is
  ignored, never misread
- Resists other devices on the network: no data is read before the key is checked, and
  connections are capped
- Browser lock-down headers on every response (CSP, no framing, no referrer, `nosniff`)

## Run it

1. Download the binary for your PC from the
   [Releases](https://github.com/HuNTer8272/ferry/releases) page, or build it yourself:
   install Rust from https://rustup.rs, then
2. On the PC:
   ```sh
   cargo run --release -- --dir "D:\PhoneBackup"
   ```
   (or `./target/release/ferry --dir ~/PhoneBackup --port 8787`)
3. It prints a link like `https://192.168.1.5:8787/?k=abc23xyz2mnp` and a QR code of it.
   Scan the QR code with your phone's camera (or type the link; same Wi-Fi), tap
   **＋ Files** or **＋ Folder**, then **Send**. Use `--no-qr` to hide the QR code.
4. The first time, the phone warns **"Your connection is not private"**. That's expected: ferry
   makes its own certificate, because no certificate authority can vouch for a PC at home.
   Tap **Advanced → Proceed**. The connection is still fully encrypted. To be sure it's your
   PC, compare the certificate's SHA-256 fingerprint (tap the address bar's lock/warning icon →
   certificate details) with the one ferry printed. The certificate is saved in `.ferry/`, so
   it stays the same after restarts.

**Windows:** allow `ferry.exe` through the firewall on *Private networks* the first time.

### Get files back (PC → phone)
Tap **Get from PC** on the phone to browse the folder and download files. By default that's the
folder ferry saves into; pick another with `--share "D:\Music"`. Downloads resume after an
interruption (HTTP range requests), and nothing outside the shared folder can be reached.
**Download this folder (.zip)** gets a whole folder (subfolders included) as one zip. It's
built on the fly without temporary files, has a known size so the phone shows progress, and
resumes after an interruption like a single file. Start with `--no-share` if the phone should
only be able to send.

### New link
The key in the link is saved in `.ferry/key` so the link keeps working after restarts. If the
link leaked (a screenshot, a shared chat), run `ferry new-key --dir "D:\PhoneBackup"`: it
prints the new link, and within a second the old one stops working, even in a ferry that is
already running. On Linux and macOS the key file is readable only by your user.

### Start with the PC
`ferry install --dir "D:\PhoneBackup"` makes ferry start by itself whenever you log in (a Run
entry on Windows, a systemd user service on Linux, a LaunchAgent on macOS; no admin rights).
`ferry uninstall` undoes it.

On Windows ferry also puts an icon in the notification area (it may be under the `^`). Hover
it to see how many files have arrived; right-click it to copy the phone link, open the received
folder, show the ferry window (with the QR code), or quit. `--no-tray` turns it off.

### If something interrupts it
- **PC turns off or Wi-Fi drops:** leave the page open. It shows "waiting to reconnect" and
  continues on its own once ferry is running again.
- **Phone tab was closed:** open the link again, pick the same files, and press Send. Finished
  files are skipped and half-done ones continue from the last chunk.

## How it works

Each file is sent as 4 MB chunks. The phone first asks the PC which chunks it already has, then
sends only the missing ones:

```mermaid
sequenceDiagram
    autonumber
    participant P as 📱 Phone (browser)
    participant F as 💻 PC (ferry, Rust)
    participant D as 💾 PC disk

    P->>F: GET /api/status?path&size&mtime
    F->>D: read #lt;id#gt;.log
    F-->>P: {"total":50, "done":[0,1,2,7]}

    loop every missing chunk (3 in parallel)
        P->>F: PUT /api/chunk?…&chunk=3<br/>X-Crc32: 9a3f… + 4 MB body
        alt CRC matches
            F->>D: write at offset 3 × 4 MB, then fsync
            F->>D: append "3" to #lt;id#gt;.log
            F-->>P: 200 OK
        else CRC mismatch / network error
            F-->>P: 422 (or no answer)
            Note over P: retry with backoff<br/>0.5 s → 1 s → … → 8 s, forever
        end
    end

    F->>D: log FINAL, rename .part → DCIM/Camera/IMG_001.jpg, log DONE
```

If the PC crashes or the Wi-Fi drops halfway, nothing is lost. When ferry is back, the phone
asks for the status again and carries on from the chunks the log says are safely on disk:

```mermaid
flowchart LR
    A["Phone sends chunks"] --> B{PC goes away?}
    B -- no --> C["All chunks done → rename to real name ✅"]
    B -- yes --> D["Phone shows 'waiting to reconnect'<br/>and keeps retrying"]
    D --> E["ferry starts again<br/>replays .ferry/#lt;id#gt;.log"]
    E --> F["GET /api/status → only missing chunks"]
    F --> A
```

- **File identity** = path + size + modified time, hashed (FNV-1a) into the state file name.
- **Crash safety:** a chunk is added to the log only *after* its data is `fsync`ed. After a
  crash, the log can only ever under-report, never claim data that isn't on disk.
- **Concurrency:** one thread per connection, a lock per file. Disk writes happen outside the
  lock, so chunks of the same file are written in parallel.
- **Keep-alive:** the phone sends chunk after chunk over the same connection instead of opening
  a new one (with a new TLS handshake) each time. On one PC over localhost that took a 4 MB chunk
  from 60 ms to 46 ms (66 → 87 MB/s). Only requests with the right key keep a connection open,
  and a quiet one is closed after 10 s.
- **Finding the PC's address:** ferry lists the network adapters and picks the home Wi-Fi or
  Ethernet one, skipping VPNs, Docker, WSL and Hyper-V. If the PC has several, the others are
  printed too, so you can try them if the link doesn't open on the phone.
- **Encryption:** every connection is TLS (1.3, or 1.2 for old browsers) with a certificate the
  PC made for itself. Someone who types `http://` is redirected to `https://`.

## Code map (good reading order for learning Rust)

| File | What it teaches |
|---|---|
| `src/util.rs` | `const fn` (CRC table built at compile time), iterators, byte handling, unit tests |
| `src/http.rs` | Parsing a protocol with `BufRead`, error handling with `Result` and `?`, keep-alive |
| `src/net.rs` | Listing network adapters through the OS C APIs (`unsafe`, raw pointers, linked lists) |
| `src/transfer.rs` | Structs/enums, `Arc<Mutex<_>>` shared state, file I/O, `From` for errors |
| `src/main.rs` | CLI args, `TcpListener`, threads, routing with `match` |
| `src/restore.rs` | PC → phone downloads: safe path checks, HTTP ranges, dates by hand |
| `src/startup.rs` | `#[cfg]` per operating system, running other programs with `Command` |
| `src/qr.rs` | A QR code encoder from scratch: bit packing, Reed–Solomon over GF(256), masks |
| `src/zip.rs` | A streaming zip writer: byte layout computed up front, ZIP64, any byte range on request |
| `src/tray.rs` | The Windows tray icon through the raw C API: `#[repr(C)]` structs, callbacks, a message loop |
| `src/tls.rs` | HTTPS with `rustls`: a self-signed certificate, an enum that implements `Read`/`Write` |
| `static/index.html` | Phone UI: chunking with `Blob.slice`, parallel workers, retry/backoff |

## Tests

```sh
cargo test                                         # unit tests
cargo build --release && python3 tests/resume_test.py   # end-to-end, kills the server midway
```

The end-to-end test checks: wrong key rejected, bad checksum rejected, chunks out of order,
**kill -9 of the server then resume**, duplicate chunks harmless, byte-identical output
(SHA-256), modified time kept, re-send skipped, path traversal blocked, empty files, no body
read before the key check, `.ferry/` protected, connection limit, downloads (ranges, escapes),
security headers, `new-key` invalidating the old link in a running ferry, a rejected 4 MB upload
still getting its 403, an absurd file size refused without harm, `--no-share`, the saved certificate being
served and kept across restarts, plain `http://` redirected to `https://`, `--no-tls`, a
folder downloaded as a zip (valid, resumable from the middle, without `.ferry`), several requests
over one kept-alive connection (but not without the key), and `--version`.

The unit tests recreate each crash state on disk (mid-rename, lost `.part`, torn log line).
CI runs everything on Windows, Linux and macOS for every push. Pushing a tag like `v0.2.0`
builds release binaries for all three.

## Current limits
- The phone tab has to stay open in the foreground. Browsers pause background tabs; fixing
  this needs a native app (see roadmap). While sending, the page keeps the screen on by itself
  (Screen Wake Lock, on most current phone browsers), so the phone doesn't sleep mid-transfer.
- Folder picking on Android depends on the browser version. Selecting many files with
  **＋ Files** always works.
- The certificate is self-signed, so the phone shows a warning once (and again after the browser
  forgets your choice). A native app could pin the certificate from the QR code instead.

## Roadmap
1. **Native Android app** (Flutter + this Rust core via `flutter_rust_bridge`) → background
   transfers, whole-storage backup, no certificate warning
2. Auto-discover the PC with mDNS, so no link to type
3. Switch to `tokio` + `quinn` (QUIC); `blake3` hashes
4. **Google Drive relay:** the phone uploads chunks to Drive when the PC is offline, and the PC
   pulls them later
