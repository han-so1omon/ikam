#!/usr/bin/env python3
"""E784: which health checks see a database that stops working, and how fast.

Starts `ikam db serve --live` as an unprivileged user (so a permission change
can stop it), a toy collector that appends a row every few seconds and exits
non-zero when an append fails, and `ikam watch` over both, with a file outbox.
Then it breaks things one at a time and reads when each check fired and
recovered:

  quiet   the collector keeps running and exits 0, but writes nothing
  perms   the store's files and folders lose every permission (on Linux a
          running server keeps the files it has open, so this may change
          nothing)
  eperm   every file read, write, sync and open the server makes fails with
          EPERM, "Operation not permitted", injected by strace: what macOS
          gives a server that the system stopped reading its disk
  killed  the server is killed (and reaped, as launchd would)

The `port` check is what the earlier watcher did: GET /db/ with no password,
200 or 401 counting as up.

    python3 -I detect.py IKAM_BIN WORK [--as USER]

Needs root (for setpriv and strace) on Linux. Synthetic data only; 127.0.0.1 only.
Prints one JSON line per phase and a table.
"""
import base64, json, os, shutil, signal, socket, struct, subprocess, sys, time
import urllib.error, urllib.request

PASSWORD = "e784-test"
EVERY, JOB_EVERY, STALE, JOB_STALE = 2, 5, 15, 30


def port_free():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def pack(*parts):
    return b"".join(struct.pack(">I", len(p)) + p for p in parts)


COLLECTOR = r'''
import base64, os, struct, sys, time, urllib.request
port, work = sys.argv[1], sys.argv[2]
if os.path.exists(os.path.join(work, "quiet")):
    sys.exit(0)  # found nothing due: writes nothing, exits 0
pack = lambda *p: b"".join(struct.pack(">I", len(x)) + x for x in p)
n = str(time.time_ns()).encode()
body = b"\x00" + pack(b"t/collection_runs/" + n, b"run-" + n, b'{"rows": 3}')
r = urllib.request.Request("http://127.0.0.1:%s/db/app/append" % port, data=body, method="POST")
r.add_header("Content-Type", "application/x-ikam-events")
r.add_header("Authorization", "Basic " + base64.b64encode(os.environ["APP_AUTH"].encode()).decode())
try:
    urllib.request.urlopen(r, timeout=8).read()
    print("saved 1 run")
except urllib.error.HTTPError as e:
    print("append failed: http %d %s" % (e.code, e.read()[:120]))
    sys.exit(2)
except Exception as e:
    print("append failed: %s" % e)
    sys.exit(2)
'''


def spec(port, work):
    q = lambda s: json.dumps(s)
    return f"""apiVersion: ikam/v1
kind: Build
metadata:
  name: e784
spec:
  watch:
    every: {EVERY}
    check:
      port:
        kind: http
        url: http://127.0.0.1:{port}/db/
        expect: [200, 401]
      reads:
        kind: http
        url: http://127.0.0.1:{port}/db/app/scan?prefix=t/&limit=1
        auth_env: APP_AUTH
      writes:
        kind: db-write
        url: http://127.0.0.1:{port}
        db: health
        auth_env: APP_AUTH
      progress:
        kind: db-progress
        url: http://127.0.0.1:{port}
        db: app
        prefix: t/collection_runs/
        stale_after: {STALE}
        auth_env: APP_AUTH
      alive:
        kind: pid
        path: {q(os.path.join(work, "db.pid"))}
      collect:
        kind: job
        job: collect
        stale_after: {JOB_STALE}
        fail_after: 1
    job:
      collect:
        run: [{q(sys.executable)}, "-I", {q(os.path.join(work, "collector.py"))}, "{port}", {q(work)}]
        every: {JOB_EVERY}
        timeout: 10
    notify:
      outbox:
        kind: file
        path: {q(os.path.join(work, "alerts.jsonl"))}
"""


def main():
    binary, work = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    user = sys.argv[sys.argv.index("--as") + 1] if "--as" in sys.argv else "nobody"
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    store, wstore = os.path.join(work, "db"), os.path.join(work, "watch-store")
    os.makedirs(store)
    import pwd
    pw = pwd.getpwnam(user)
    os.chown(store, pw.pw_uid, pw.pw_gid)
    os.chmod(work, 0o755)
    line = subprocess.run([binary, "passwd", "u"], input=PASSWORD + "\n", capture_output=True,
                          text=True, check=True).stdout.strip()
    port = port_free()
    env = dict(os.environ, IKAM_AUTH=line.split("=", 1)[1], APP_AUTH="u:" + PASSWORD)
    log = open(os.path.join(work, "db.log"), "ab")
    db = subprocess.Popen(["setpriv", "--reuid=%d" % pw.pw_uid, "--regid=%d" % pw.pw_gid,
                           "--clear-groups", binary, "--store", store, "db", "serve", "--live",
                           "--keep-on-hangup", "--log-requests", str(port)],
                          env=env, stdout=log, stderr=log)
    with open(os.path.join(work, "db.pid"), "w") as f:
        f.write(str(db.pid))
    with open(os.path.join(work, "collector.py"), "w") as f:
        f.write(COLLECTOR)
    auth = "Basic " + base64.b64encode(("u:" + PASSWORD).encode()).decode()
    for _ in range(300):
        try:
            r = urllib.request.Request("http://127.0.0.1:%d/db/" % port)
            r.add_header("Authorization", auth)
            urllib.request.urlopen(r, timeout=2).read()
            break
        except Exception:
            time.sleep(0.1)
    # A first row in each database, so a read has something to find.
    for name in ("app", "health"):
        body = b"\x00" + pack(b"t/seed/0", b"seed-" + name.encode(), b"{}")
        r = urllib.request.Request("http://127.0.0.1:%d/db/%s/append" % (port, name), data=body,
                                   method="POST")
        r.add_header("Authorization", auth)
        r.add_header("Content-Type", "application/x-ikam-events")
        urllib.request.urlopen(r, timeout=10).read()
    sp = os.path.join(work, "watch.yaml")
    with open(sp, "w") as f:
        f.write(spec(port, work))
    wlog = open(os.path.join(work, "watch.log"), "ab")
    watch = subprocess.Popen([binary, "--store", wstore, "watch", sp], env=env,
                             stdout=wlog, stderr=wlog)
    marks = []

    def phase(name, seconds, start=None, end=None):
        if start:
            start()
        t0 = time.time()
        marks.append((name, "start", t0))
        time.sleep(seconds)
        if end:
            end()
        marks.append((name, "end", time.time()))

    quiet = os.path.join(work, "quiet")

    def perms(mode):
        for root, dirs, files in os.walk(store, topdown=(mode != 0)):
            for p in dirs + files:
                os.chmod(os.path.join(root, p), mode if mode else 0)
        os.chmod(store, mode if mode else 0)

    def unperm():
        os.chmod(store, 0o755)
        for root, dirs, files in os.walk(store):
            for d in dirs:
                os.chmod(os.path.join(root, d), 0o755)
            for f in files:
                os.chmod(os.path.join(root, f), 0o644)

    phase("healthy", 30)
    phase("quiet", 45, lambda: open(quiet, "w").close(), lambda: os.remove(quiet))
    phase("recover1", 25)
    phase("perms", 45, lambda: perms(0), unperm)
    phase("recover2", 30)
    tracer = []

    def inject():
        # The server reads its packs with pread64 and writes them with
        # pwrite64 and fdatasync (seen with strace); its HTTP uses recvfrom
        # and sendto, which are left alone.
        tracer.append(subprocess.Popen(
            ["strace", "-f", "-qq", "-p", str(db.pid), "-o", "/dev/null",
             "-e", "trace=pread64,pwrite64,fsync,fdatasync,openat",
             "-e", "inject=pread64,pwrite64,fsync,fdatasync,openat:error=EPERM"]))
        time.sleep(0.5)

    def uninject():
        tracer[0].send_signal(signal.SIGINT)
        tracer[0].wait(10)

    phase("eperm", 45, inject, uninject)
    phase("recover3", 30)
    phase("killed", 20, lambda: (db.send_signal(signal.SIGKILL), db.wait(10)))
    watch.send_signal(signal.SIGTERM)
    watch.wait(10)
    db.wait(10)
    alerts = [json.loads(l) for l in open(os.path.join(work, "alerts.jsonl"))] \
        if os.path.exists(os.path.join(work, "alerts.jsonl")) else []
    hist = subprocess.run([binary, "--store", wstore, "watch", sp, "history"], env=env,
                          capture_output=True, text=True)
    report(marks, alerts, hist.stdout.count("\n"))
    files = [os.path.join(r, f) for r, _, fs in os.walk(wstore) for f in fs]
    print(json.dumps({"watch_store_files": len(files),
                      "watch_store_bytes": sum(os.path.getsize(f) for f in files),
                      "seconds": round(marks[-1][2] - marks[0][2])}))


def report(marks, alerts, firings):
    starts = {n: t for n, k, t in marks if k == "start"}
    ends = {n: t for n, k, t in marks if k == "end"}
    checks = ["port", "reads", "writes", "progress", "alive", "collect", "watch-state"]
    rows = {}
    for ph in ["healthy", "quiet", "perms", "eperm", "killed"]:
        t0, t1 = starts[ph], ends[ph]
        nxt = {"quiet": "recover1", "perms": "recover2", "eperm": "recover3"}.get(ph)
        t2 = ends[nxt] if nxt else t1
        out = {}
        for c in checks:
            fired = [a["at"] for a in alerts if a["check"] == c and a["state"] == "firing"
                     and t0 - 1 <= a["at"] <= t1 + 1]
            rec = [a["at"] for a in alerts if a["check"] == c and a["state"] == "recovered"
                   and t1 - 1 <= a["at"] <= t2 + 1]
            out[c] = {"fired_after": round(fired[0] - t0) if fired else None,
                      "recovered_after": round(rec[0] - t1) if rec else None}
        rows[ph] = out
        print(json.dumps({"phase": ph, "seconds": round(t1 - t0), **out}))
    print(json.dumps({"alerts": len(alerts), "firings_on_record": firings}))
    print("| check | " + " | ".join(rows) + " |")
    print("|---|" + "---|" * len(rows))
    for c in checks:
        cell = lambda r: "-" if r["fired_after"] is None else (
            "%d s" % r["fired_after"] + ("" if r["recovered_after"] is None
                                         else ", ok %d s after" % r["recovered_after"]))
        print("| %s | %s |" % (c, " | ".join(cell(rows[p][c]) for p in rows)))


if __name__ == "__main__":
    main()
