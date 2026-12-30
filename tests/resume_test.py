"""End-to-end test: acts like the phone, kills the PC side midway, restarts it,
and checks the transfer resumes and the final file is byte-identical.

Run:  cargo build --release && python3 tests/resume_test.py
"""
import atexit, hashlib, http.client, io, json, os, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, zipfile, zlib

BIN = os.path.join(os.path.dirname(__file__), "..", "target", "release",
                   "ferry.exe" if os.name == "nt" else "ferry")
PORT = 18787
CHUNK = 4 * 1024 * 1024

# Like the phone after tapping "continue": accept ferry's self-signed
# certificate. The test checks separately that it's the one saved on the PC.
CTX = ssl.create_default_context()
CTX.check_hostname = False
CTX.verify_mode = ssl.CERT_NONE


def connect(tls=True, timeout=10):
    if tls:
        return http.client.HTTPSConnection("127.0.0.1", PORT, timeout=timeout, context=CTX)
    return http.client.HTTPConnection("127.0.0.1", PORT, timeout=timeout)


def start(dest, *extra):
    # --no-tray: a killed test server would leave a dead icon behind.
    p = subprocess.Popen([BIN, "--dir", dest, "--port", str(PORT), "--no-tray", *extra], stdout=subprocess.PIPE, text=True)
    atexit.register(p.kill)  # never leave a server holding the port, even if the test crashes
    for _ in range(100):
        try:
            c = connect("--no-tls" not in extra, timeout=1)
            c.request("GET", "/")
            c.getresponse().read()
            break
        except OSError:
            time.sleep(0.1)
    key = open(os.path.join(dest, ".ferry", "key")).read().strip()
    return p, key


def call(method, path, params, body=None, headers=None, tls=True):
    c = connect(tls)
    c.request(method, path + "?" + urllib.parse.urlencode(params), body=body, headers=headers or {})
    r = c.getresponse()
    body = r.read()
    c.close()  # ferry keeps connections open; don't leave idle ones behind
    return r.status, body


def put_chunk(key, meta, data, i):
    piece = data[i * CHUNK:(i + 1) * CHUNK]
    return call("PUT", "/api/chunk", {**meta, "k": key, "chunk": i}, piece,
                {"X-Crc32": format(zlib.crc32(piece), "x")})


def main():
    dest = tempfile.mkdtemp()
    data = os.urandom(CHUNK * 5 + 12345)  # 6 chunks, last one partial
    meta = {"path": "DCIM/Camera/VID_001.mp4", "size": len(data), "mtime": 1700000000000}

    p, key = start(dest)
    ok = 0

    def check(cond, msg):
        nonlocal ok
        print(("PASS " if cond else "FAIL ") + msg)
        if not cond:
            p.kill(); sys.exit(1)
        ok += 1

    s, _ = call("GET", "/api/status", {**meta, "k": "wrong"})
    check(s == 403, "wrong key is rejected")

    def served_cert():
        with CTX.wrap_socket(socket.create_connection(("127.0.0.1", PORT), timeout=5)) as sock:
            return sock.getpeercert(binary_form=True), sock.version()
    cert_file = os.path.join(dest, ".ferry", "tls-cert.der")
    cert, version = served_cert()
    check(cert == open(cert_file, "rb").read() and version in ("TLSv1.2", "TLSv1.3"),
          f"https: the PC serves its saved certificate ({version})")

    c = connect(tls=False)
    c.request("GET", "/?k=" + key)
    r = c.getresponse()
    check(r.status == 307 and r.getheader("Location") == f"https://127.0.0.1:{PORT}/?k={key}",
          f"plain http is sent to https: {r.status} -> {r.getheader('Location')}")

    s, b = call("GET", "/api/status", {**meta, "k": key})
    st = json.loads(b)
    check(s == 200 and st["total"] == 6 and st["done"] == [], "fresh status: 6 chunks, none done")

    bad = data[:CHUNK]
    s, _ = call("PUT", "/api/chunk", {**meta, "k": key, "chunk": 0}, bad, {"X-Crc32": "deadbeef"})
    check(s == 422, "corrupted chunk (bad checksum) is rejected")

    for i in (0, 1, 3):  # out of order on purpose
        s, _ = put_chunk(key, meta, data, i)
        check(s == 200, f"chunk {i} accepted")

    # --- simulate the PC dying (no graceful shutdown) ---
    p.kill(); p.wait()
    print("     ...server killed, restarting...")
    p, key2 = start(dest)
    check(key2 == key, "access key survives restart (phone link still works)")
    check(served_cert()[0] == cert, "certificate survives restart (no new phone warning)")

    s, b = call("GET", "/api/status", {**meta, "k": key})
    st = json.loads(b)
    check(st["done"] == [0, 1, 3] and not st["complete"], f"after restart PC still has chunks {st['done']}")

    s, b = put_chunk(key, meta, data, 1)
    check(s == 200 and not json.loads(b)["complete"], "re-sending a chunk it already has is harmless")

    last = None
    for i in (2, 4, 5):
        s, last = put_chunk(key, meta, data, i)
        check(s == 200, f"missing chunk {i} accepted")
    res = json.loads(last)
    check(res["complete"] and res["savedAs"] == "DCIM/Camera/VID_001.mp4", f"file complete, saved as {res['savedAs']}")

    out = os.path.join(dest, "DCIM", "Camera", "VID_001.mp4")
    same = hashlib.sha256(open(out, "rb").read()).hexdigest() == hashlib.sha256(data).hexdigest()
    check(same, "received file is byte-identical (SHA-256 matches)")
    check(int(os.path.getmtime(out)) == 1700000000, "original modified time preserved")

    s, b = call("GET", "/api/status", {**meta, "k": key})
    check(json.loads(b)["complete"], "sending the same file again is skipped (already on PC)")

    os.remove(out)
    s, b = call("GET", "/api/status", {**meta, "k": key})
    st = json.loads(b)
    check(not st["complete"] and st["done"] == [], "file deleted on the PC is sent again")

    evil = {"path": "../../../tmp/evil.txt", "size": 3, "mtime": 0, "k": key}
    call("GET", "/api/status", evil)
    s, _ = call("PUT", "/api/chunk", {**evil, "chunk": 0}, b"abc", {"X-Crc32": format(zlib.crc32(b"abc"), "x")})
    check(s == 200 and os.path.exists(os.path.join(dest, "tmp", "evil.txt")),
          "path traversal is neutralised (file stays inside the folder)")

    empty = {"path": "empty.txt", "size": 0, "mtime": 0, "k": key}
    s, b = call("GET", "/api/status", empty)
    check(json.loads(b)["complete"] and os.path.exists(os.path.join(dest, "empty.txt")), "empty files work")

    check(len(key) == 12, "access key is 12 characters")

    # Announce a 4 MB body with a wrong key but send none: the server must
    # answer 403 right away instead of waiting to read (and allocate) it.
    q = urllib.parse.urlencode({**meta, "k": "wrong", "chunk": 0})
    with CTX.wrap_socket(socket.create_connection(("127.0.0.1", PORT), timeout=5)) as sock:
        sock.sendall(f"PUT /api/chunk?{q} HTTP/1.1\r\nHost: x\r\nX-Crc32: 0\r\n"
                     f"Content-Length: {CHUNK}\r\n\r\n".encode())
        try:
            first = sock.recv(64).decode(errors="replace")
        except socket.timeout:
            first = "(timed out)"
    check(first.startswith("HTTP/1.1 403"), f"body isn't read before the key is checked: {first[:20]!r}")

    # ...but the phone, which does send the whole 4 MB, must still get that
    # 403 (not a reset connection), or it would retry forever.
    try:
        s, _ = call("PUT", "/api/chunk", {**meta, "k": "wrong", "chunk": 0}, data[:CHUNK], {"X-Crc32": "0"})
    except OSError as e:
        s = type(e).__name__
    check(s == 403, f"a rejected 4 MB upload still gets its answer: {s}")

    s, _ = call("GET", "/api/status", {"path": "huge.bin", "size": 2**63, "mtime": 0, "k": key})
    s2, _ = call("GET", "/api/status", {**meta, "k": key})
    check(s == 400 and s2 == 200, f"an absurd file size is refused and the PC keeps running: {s}, then {s2}")

    s, _ = call("GET", "/api/status", {"path": ".ferry/key", "size": 3, "mtime": 0, "k": key})
    s, _ = call("PUT", "/api/chunk", {"path": ".ferry/key", "size": 3, "mtime": 0, "k": key, "chunk": 0},
                b"abc", {"X-Crc32": format(zlib.crc32(b"abc"), "x")})
    check(s == 200 and open(os.path.join(dest, ".ferry", "key")).read().strip() == key
          and os.path.exists(os.path.join(dest, "_.ferry", "key")), "files can't land in .ferry/")

    # --- restore: PC -> phone ---
    blob = os.urandom(300_000)
    os.makedirs(os.path.join(dest, "restore"))
    with open(os.path.join(dest, "restore", "data.bin"), "wb") as f:
        f.write(blob)

    s, b = call("GET", "/api/files", {"k": key, "path": ""})
    names = [e["name"] for e in json.loads(b)["entries"]]
    check(s == 200 and "restore" in names and ".ferry" not in names, f"phone can list the PC folder: {names}")
    s, b = call("GET", "/api/files", {"k": key, "path": "restore"})
    entry = json.loads(b)["entries"][0]
    check(entry["name"] == "data.bin" and entry["size"] == len(blob) and not entry["dir"], "folder listing has sizes")

    def download(path, headers=None):
        c = connect()
        c.request("GET", "/api/download?" + urllib.parse.urlencode({"k": key, "path": path}), headers=headers or {})
        r = c.getresponse()
        return r.status, dict(r.getheaders()), r.read()

    s, h, body = download("restore/data.bin")
    check(s == 200 and body == blob and h.get("Accept-Ranges") == "bytes", "full download is byte-identical")
    s, h2, body = download("restore/data.bin", {"Range": "bytes=100000-"})
    check(s == 206 and body == blob[100000:] and h2.get("Content-Range") == f"bytes 100000-{len(blob) - 1}/{len(blob)}",
          "interrupted download resumes from the middle (206)")
    s, _, body = download("restore/data.bin", {"Range": "bytes=100000-", "If-Range": h["ETag"]})
    check(s == 206 and body == blob[100000:], "resume with matching If-Range")
    s, _, body = download("restore/data.bin", {"Range": "bytes=100000-", "If-Range": '"changed"'})
    check(s == 200 and body == blob, "file changed since: whole file is sent again")
    s, _, _ = download("restore/data.bin", {"Range": f"bytes={len(blob)}-"})
    check(s == 416, "range past the end is rejected (416)")
    bad = [download(p)[0] for p in ("../outside.txt", ".ferry/key", "restore/../../x", "restore")]
    check(bad == [404, 404, 404, 400], f"downloads can't escape the folder or read .ferry: {bad}")
    c = connect()
    c.request("GET", "/api/download?" + urllib.parse.urlencode({"k": "wrong", "path": "restore/data.bin"}))
    check(c.getresponse().status == 403, "downloads need the key")

    # --- download all: a folder as one zip ---
    os.makedirs(os.path.join(dest, "restore", "sub"))
    with open(os.path.join(dest, "restore", "sub", "note.txt"), "wb") as f:
        f.write(b"hi")

    def zip_download(path, headers=None):
        c = connect()
        c.request("GET", "/api/zip?" + urllib.parse.urlencode({"k": key, "path": path}), headers=headers or {})
        r = c.getresponse()
        return r.status, dict(r.getheaders()), r.read()
    s, h, z = zip_download("restore")
    zf = zipfile.ZipFile(io.BytesIO(z))
    check(s == 200 and int(h["Content-Length"]) == len(z) and zf.testzip() is None
          and sorted(zf.namelist()) == ["data.bin", "sub/note.txt"] and zf.read("data.bin") == blob,
          f"download all: the folder as a valid zip {sorted(zf.namelist())}")
    half = len(z) // 2
    s, _, part = zip_download("restore", {"Range": f"bytes={half}-", "If-Range": h["ETag"]})
    check(s == 206 and part == z[half:], "an interrupted zip download resumes from the middle")
    s, _, z = zip_download("")
    names = zipfile.ZipFile(io.BytesIO(z)).namelist()
    check(s == 200 and "restore/data.bin" in names and not any(n.lower().startswith(".ferry/") for n in names),
          "zip of everything leaves out .ferry (the key stays private)")

    # Fill every connection slot with idle sockets: the next one gets 503.
    idle = [socket.create_connection(("127.0.0.1", PORT)) for _ in range(32)]
    time.sleep(0.3)
    try:
        s, _ = call("GET", "/api/status", {**meta, "k": key})
    except OSError:
        # Over https a busy PC just closes the connection (a "busy" answer
        # would need a whole handshake first). The phone retries either way.
        s = "closed"
    for c in idle:
        c.close()
    time.sleep(0.5)
    s2, _ = call("GET", "/api/status", {**meta, "k": key})
    check(s == "closed" and s2 == 200, f"connection limit: busy -> {s}, after closing -> {s2}")

    c = connect()
    c.request("GET", "/")
    h = c.getresponse().headers
    check(h.get("X-Content-Type-Options") == "nosniff" and h.get("Referrer-Policy") == "no-referrer"
          and "frame-ancestors 'none'" in (h.get("Content-Security-Policy") or ""),
          "page is sent with security headers")
    if os.name != "nt":
        modes = [os.stat(os.path.join(dest, ".ferry", f)).st_mode & 0o777 for f in ("key", "tls-key.der")]
        check(modes == [0o600, 0o600], f"key files are readable only by their owner: {list(map(oct, modes))}")
    s, _ = download(".ferry/tls-key.der")[:2]
    check(s == 404, "the certificate's private key can't be downloaded")

    # Keep-alive: one connection carries many requests (status, a chunk, a
    # download...), so the phone doesn't pay for a TLS handshake each time.
    small = os.urandom(1000)
    m2 = {"path": "keepalive.bin", "size": len(small), "mtime": 1700000000000}
    steps = [
        ("GET", "/api/status", {**m2, "k": key}, None, {}),
        ("PUT", "/api/chunk", {**m2, "k": key, "chunk": 0}, small, {"X-Crc32": format(zlib.crc32(small), "x")}),
        ("GET", "/api/download", {"k": key, "path": "restore/data.bin"}, None, {}),
        ("GET", "/api/status", {**m2, "k": key}, None, {}),
    ]
    c = connect()
    answers, socks = [], set()
    for method, path, params, body, hdrs in steps:
        c.request(method, path + "?" + urllib.parse.urlencode(params), body=body, headers=hdrs)
        r = c.getresponse()
        answers.append((r.status, r.getheader("Connection"), r.read()))
        socks.add(id(c.sock))  # http.client opens a new socket if ferry closed the old one
    c.close()
    check(len(socks) == 1 and all(a[:2] == (200, "keep-alive") for a in answers)
          and answers[2][2] == blob and json.loads(answers[3][2])["complete"],
          f"keep-alive: {len(steps)} requests over one connection {[a[:2] for a in answers]}")
    c = connect()
    c.request("GET", "/api/status?" + urllib.parse.urlencode({**m2, "k": "wrong"}))
    r = c.getresponse()
    r.read()
    c.close()
    check(r.status == 403 and r.getheader("Connection") == "close",
          "without the key the connection isn't kept open")
    out = subprocess.run([BIN, "--version"], capture_output=True, text=True).stdout.strip()
    check(out.startswith("ferry 0."), f"--version: {out}")

    # `ferry new-key` while ferry is running: the old link stops working and
    # the new one works, without a restart.
    subprocess.run([BIN, "new-key", "--dir", dest, "--no-qr"], check=True, stdout=subprocess.DEVNULL)
    key3 = open(os.path.join(dest, ".ferry", "key")).read().strip()
    time.sleep(1.2)  # the running ferry re-reads the key at most once a second
    s_old, _ = call("GET", "/api/status", {**meta, "k": key})
    s_new, _ = call("GET", "/api/status", {**meta, "k": key3})
    check(key3 != key and s_old == 403 and s_new == 200, f"new-key: old key -> {s_old}, new key -> {s_new}")

    # --no-share: the phone can still send, but can't browse or download.
    p.kill(); p.wait()
    p, _ = start(dest, "--no-share")
    s1, b1 = call("GET", "/api/files", {"k": key3, "path": ""})
    s2, _ = call("GET", "/api/download", {"k": key3, "path": "restore/data.bin"})
    s3, _ = call("GET", "/api/status", {**meta, "k": key3})
    check(s1 == 403 and s2 == 403 and b"--no-share" in b1 and s3 == 200,
          f"--no-share: list -> {s1}, download -> {s2}, sending still works -> {s3}")

    # --no-tls: plain http still works, for anyone who really wants it.
    p.kill(); p.wait()
    p, _ = start(dest, "--no-tls")
    s, _ = call("GET", "/api/status", {**meta, "k": key3}, tls=False)
    check(s == 200, f"--no-tls serves plain http: {s}")

    p.kill()
    print(f"\nAll {ok} checks passed.")


if __name__ == "__main__":
    main()
