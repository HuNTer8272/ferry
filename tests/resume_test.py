"""End-to-end test: acts like the phone, kills the PC side midway, restarts it,
and checks the transfer resumes and the final file is byte-identical.

Run:  cargo build --release && python3 tests/resume_test.py
"""
import atexit, hashlib, http.client, json, os, socket, subprocess, sys, tempfile, time, urllib.parse, zlib

BIN = os.path.join(os.path.dirname(__file__), "..", "target", "release",
                   "ferry.exe" if os.name == "nt" else "ferry")
PORT = 18787
CHUNK = 4 * 1024 * 1024


def start(dest, *extra):
    p = subprocess.Popen([BIN, "--dir", dest, "--port", str(PORT), *extra], stdout=subprocess.PIPE, text=True)
    atexit.register(p.kill)  # never leave a server holding the port, even if the test crashes
    for _ in range(50):
        try:
            http.client.HTTPConnection("127.0.0.1", PORT, timeout=1).request("GET", "/")
            break
        except OSError:
            time.sleep(0.1)
    key = open(os.path.join(dest, ".ferry", "key")).read().strip()
    return p, key


def call(method, path, params, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
    c.request(method, path + "?" + urllib.parse.urlencode(params), body=body, headers=headers or {})
    r = c.getresponse()
    return r.status, r.read()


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
    with socket.create_connection(("127.0.0.1", PORT), timeout=5) as sock:
        sock.sendall(f"PUT /api/chunk?{q} HTTP/1.1\r\nHost: x\r\nX-Crc32: 0\r\n"
                     f"Content-Length: {CHUNK}\r\n\r\n".encode())
        try:
            first = sock.recv(64).decode(errors="replace")
        except socket.timeout:
            first = "(timed out)"
    check(first.startswith("HTTP/1.1 403"), f"body isn't read before the key is checked: {first[:20]!r}")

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
        c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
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
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
    c.request("GET", "/api/download?" + urllib.parse.urlencode({"k": "wrong", "path": "restore/data.bin"}))
    check(c.getresponse().status == 403, "downloads need the key")

    # Fill every connection slot with idle sockets: the next one gets 503.
    idle = [socket.create_connection(("127.0.0.1", PORT)) for _ in range(32)]
    time.sleep(0.3)
    try:
        s, _ = call("GET", "/api/status", {**meta, "k": key})
    except OSError:
        # The server answers 503 and closes without reading the request, so the
        # OS may reset the connection first. The phone retries either way.
        s = 503
    for c in idle:
        c.close()
    time.sleep(0.5)
    s2, _ = call("GET", "/api/status", {**meta, "k": key})
    check(s == 503 and s2 == 200, f"connection limit: busy -> {s}, after closing -> {s2}")

    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
    c.request("GET", "/")
    h = c.getresponse().headers
    check(h.get("X-Content-Type-Options") == "nosniff" and h.get("Referrer-Policy") == "no-referrer"
          and "frame-ancestors 'none'" in (h.get("Content-Security-Policy") or ""),
          "page is sent with security headers")
    if os.name != "nt":
        mode = os.stat(os.path.join(dest, ".ferry", "key")).st_mode & 0o777
        check(mode == 0o600, f"key file is readable only by its owner: {oct(mode)}")

    # `ferry new-key`: the old link stops working after a restart.
    p.kill(); p.wait()
    subprocess.run([BIN, "new-key", "--dir", dest, "--no-qr"], check=True, stdout=subprocess.DEVNULL)
    p, key3 = start(dest)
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

    p.kill()
    print(f"\nAll {ok} checks passed.")


if __name__ == "__main__":
    main()
