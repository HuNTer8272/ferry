"""End-to-end test: acts like the phone, kills the PC side midway, restarts it,
and checks the transfer resumes and the final file is byte-identical.

Run:  cargo build --release && python3 tests/resume_test.py
"""
import hashlib, http.client, json, os, subprocess, sys, tempfile, time, urllib.parse, zlib

BIN = os.path.join(os.path.dirname(__file__), "..", "target", "release",
                   "ferry.exe" if os.name == "nt" else "ferry")
PORT = 18787
CHUNK = 4 * 1024 * 1024


def start(dest):
    p = subprocess.Popen([BIN, "--dir", dest, "--port", str(PORT)], stdout=subprocess.PIPE, text=True)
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

    evil = {"path": "../../../tmp/evil.txt", "size": 3, "mtime": 0, "k": key}
    call("GET", "/api/status", evil)
    s, _ = call("PUT", "/api/chunk", {**evil, "chunk": 0}, b"abc", {"X-Crc32": format(zlib.crc32(b"abc"), "x")})
    check(s == 200 and os.path.exists(os.path.join(dest, "tmp", "evil.txt")),
          "path traversal is neutralised (file stays inside the folder)")

    empty = {"path": "empty.txt", "size": 0, "mtime": 0, "k": key}
    s, b = call("GET", "/api/status", empty)
    check(json.loads(b)["complete"] and os.path.exists(os.path.join(dest, "empty.txt")), "empty files work")

    p.kill()
    print(f"\nAll {ok} checks passed.")


if __name__ == "__main__":
    main()
