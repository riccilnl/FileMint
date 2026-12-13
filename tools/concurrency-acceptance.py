#!/usr/bin/env python3
"""Linux isolated old/new binary regression. No production data or configuration."""
import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import statistics
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

def request(port, path, method="GET", data=None, cookie=None):
    origin = f"http://127.0.0.1:{port}"
    headers = {"Origin": origin}
    if data is not None:
        data = json.dumps(data).encode()
        headers["Content-Type"] = "application/json"
    if cookie:
        headers["Cookie"] = cookie
    req = urllib.request.Request(origin + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read()

def run(binary, base, extra, password, exercise):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    config = base / "config"
    root = base / "data"
    root.mkdir(exist_ok=True)
    config.mkdir(exist_ok=True)
    with (base / "server.log").open("wb") as log:
        process = subprocess.Popen(
            [str(binary), "--root", str(root), str(config / "admin.hash"), str(port)],
            env={**os.environ, "TOKIO_WORKER_THREADS": "1"}, stdout=log, stderr=log,
        )
        try:
            for _ in range(100):
                if process.poll() is not None:
                    raise AssertionError("server exited")
                try:
                    if request(port, "/health")[0] == 200:
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise AssertionError("health unavailable")
            if not (config / "admin.hash").exists():
                assert request(port, "/api/setup", "POST", {"password":password})[0] == 204
            status, headers, _ = request(port, "/api/login", "POST", {"password":password})
            assert status == 204, status
            cookie = headers["Set-Cookie"].split(";",1)[0]
            version = request(port, "/version")[2].decode()
            return exercise(port, cookie, root, config / "filemint.db", version, process.pid, extra)
        finally:
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()

def latency(port, cookie, db):
    # SQLite busy timeout is 5 s. Hold an external writer transaction and wait
    # until the request is in flight. Check that unrelated health remains responsive.
    connection = sqlite3.connect(db)
    connection.execute("BEGIN IMMEDIATE")
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            post = pool.submit(request, port, "/api/favorites", "POST",
                               {"root":"local","path":"","on":True}, cookie)
            time.sleep(0.2)
            assert not post.done(), "write must be waiting for SQLite"
            def health():
                before = time.monotonic()
                assert request(port, "/health")[0] == 200
                return (time.monotonic()-before)*1000
            probe = pool.submit(health)
            time.sleep(0.7)
            before_release = probe.done()
            connection.rollback()
            assert post.result(timeout=6)[0] == 204
            return before_release, round(probe.result(timeout=6), 2)
    finally:
        connection.close()

def copies(port, cookie, root):
    source = root / "copy-source.bin"
    if not source.exists():
        with source.open("wb") as file:
            for _ in range(32):
                file.write(os.urandom(1024 * 1024))
    expected = hashlib.sha256(source.read_bytes()).digest()
    times = []
    for index in range(3):
        name = f"copy-{index}.bin"
        target = root / name
        target.unlink(missing_ok=True)
        before = time.monotonic()
        status, _, data = request(port, "/api/batch", "POST", {
            "root":"local","operation":"copy","items":[{"path":source.name,"target":name}]
        },cookie)
        times.append((time.monotonic()-before)*1000)
        assert status == 200 and json.loads(data)[0]["status"] == 200
        assert hashlib.sha256(target.read_bytes()).digest() == expected
        target.unlink()
    return round(statistics.median(times),2)

def metrics(pid):
    fields = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(("VmRSS:","Threads:")):
            name, value = line.split(":",1)
            fields[name] = value.strip()
    return fields

def baseline_test(port, cookie, root, db, version, pid, extra):
    available, elapsed = latency(port,cookie,db)
    copy_ms = copies(port,cookie,root)
    with sqlite3.connect(db) as c:
        c.execute("INSERT INTO shares VALUES('expired','admin','local','/fixture','a','id',1)")
        c.execute("INSERT INTO resumable(id,owner,root,root_path,path,total,tag,identity,done) VALUES('legacy-complete','admin','local','/fixture','a',1,'tag','identity',1)")
        c.execute("INSERT INTO resumable(id,owner,root,root_path,path,total,tag,identity,done) VALUES('legacy-active','admin','local','/fixture','b',1,'tag','identity',0)")
    print(json.dumps({"version":version,"health_while_db_locked":available,
                      "health_ms":elapsed,"copy_32_mib_median_ms":copy_ms,**metrics(pid)}),flush=True)
    return available,elapsed

def candidate_test(port, cookie, root, db, version, pid, extra):
    available, elapsed = latency(port,cookie,db)
    assert available, "health request was blocked by unrelated SQLite write"
    copy_ms = copies(port,cookie,root)
    with sqlite3.connect(db) as c:
        assert c.execute("PRAGMA user_version").fetchone()[0] == 2
        rows = dict(c.execute("SELECT id,completed_at FROM resumable"))
        assert rows["legacy-complete"] is not None and rows["legacy-active"] is None
        assert c.execute("SELECT count(*) FROM shares WHERE id='expired'").fetchone()[0] == 0
    # Same fixture file system permissions and actual EXDEV path.
    assert root.stat().st_dev != extra.stat().st_dev
    status,_,_ = request(port,"/api/settings/roots","POST",
        {"id":"cross","label":"Cross","path":str(extra),"read_only":False},cookie)
    assert status == 204,status
    content = os.urandom(1024*1024)
    (root/"move.bin").write_bytes(content)
    status,_,body = request(port,"/api/batch","POST",
        {"root":"local","target_root":"cross","operation":"move","items":[{"path":"move.bin","target":"move.bin"}]},cookie)
    assert status == 200 and json.loads(body)[0]["status"] == 200,body
    assert not (root/"move.bin").exists() and (extra/"move.bin").read_bytes() == content
    status,_,body = request(port,"/api/settings/recovery",cookie=cookie)
    assert status == 200 and json.loads(body) == []
    # A destination collision must keep both existing source and destination intact.
    (root/"move.bin").write_bytes(b"source fixture")
    status,_,body = request(port,"/api/batch","POST",
        {"root":"local","target_root":"cross","operation":"move","items":[{"path":"move.bin","target":"move.bin"}]},cookie)
    assert status==200 and json.loads(body)[0]["status"] != 200
    assert (root/"move.bin").read_bytes()==b"source fixture"
    assert (extra/"move.bin").read_bytes()==content
    print(json.dumps({"version":version,"health_while_db_locked":available,
        "health_ms":elapsed,"copy_32_mib_median_ms":copy_ms,
        "migration":"passed","cross_fs_move_and_collision":"passed",**metrics(pid)}),flush=True)
    return available,elapsed

def rollback_test(port, cookie, root, db, version, pid, extra):
    assert request(port,"/api/files?root=local",cookie=cookie)[0] == 200
    with sqlite3.connect(db) as c:
        # Previous binary uses explicit insert fields; additive migration remains readable.
        rows = dict(c.execute("SELECT id,done FROM resumable"))
        assert rows["legacy-complete"] == 1 and rows["legacy-active"] == 0
    print("rollback executable reads migrated database:",version,flush=True)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline",type=Path)
    parser.add_argument("candidate",type=Path)
    parser.add_argument("--other-fs",type=Path,default=Path("/dev/shm"))
    args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="filemint-concurrency-") as temp, \
         tempfile.TemporaryDirectory(prefix="filemint-cross-",dir=args.other_fs) as second:
        base,extra = Path(temp),Path(second)
        password = secrets.token_hex(16)
        run(args.baseline.resolve(),base,extra,password,baseline_test)
        run(args.candidate.resolve(),base,extra,password,candidate_test)
        run(args.baseline.resolve(),base,extra,password,rollback_test)
        def verify(port,cookie,root,db,version,pid,extra):
            with sqlite3.connect(db) as c:
                assert c.execute("PRAGMA user_version").fetchone()[0]==2
            print("migration repeated after rollback:",version,flush=True)
        run(args.candidate.resolve(),base,extra,password,verify)
    print("PASS: SQLite contention, byte-identical copy, schema migration/rollback, cross-filesystem move and collision",flush=True)

if __name__ == "__main__":
    main()
