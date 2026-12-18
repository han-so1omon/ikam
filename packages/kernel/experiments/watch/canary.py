#!/usr/bin/env python3
"""E782: what a write check costs the database it watches.

Starts `ikam db serve --live` on a fresh store, then runs `ikam watch SPEC
--once` N times with one `db-write` check: each run appends one canary event
to the `health` database and reads it back, as the running watcher does once
a tick. Reports the probe's time, and the served store's growth per canary
and per day at one canary a minute, before and after `ikam db squash` (run
with the server stopped).

    python3 -I canary.py IKAM_BIN WORK [N]

Synthetic data only; 127.0.0.1 only.
"""
import json, os, shutil, signal, socket, subprocess, sys, time

PASSWORD = "e782-test"


def port_free():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def du(path):
    return sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(path) for f in fs)


def main():
    binary, work = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    n = int(sys.argv[3]) if len(sys.argv) > 3 else 500
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    store = os.path.join(work, "db")
    line = subprocess.run([binary, "passwd", "u"], input=PASSWORD + "\n", capture_output=True,
                          text=True, check=True).stdout.strip()
    port = port_free()
    env = dict(os.environ, IKAM_AUTH=line.split("=", 1)[1], APP_AUTH="u:" + PASSWORD)
    log = open(os.path.join(work, "db.log"), "ab")
    db = subprocess.Popen([binary, "--store", store, "db", "serve", "--live", "--keep-on-hangup",
                           str(port)], env=env, stdout=log, stderr=log)
    spec = os.path.join(work, "watch.yaml")
    with open(spec, "w") as f:
        f.write(f"""apiVersion: ikam/v1
kind: Build
metadata:
  name: e782
spec:
  watch:
    check:
      writes:
        kind: db-write
        url: http://127.0.0.1:{port}
        db: health
        auth_env: APP_AUTH
        fail_after: 1
""")
    wstore = os.path.join(work, "watch-store")
    once = [binary, "--store", wstore, "watch", spec, "--once"]
    for _ in range(100):
        if subprocess.run(once, env=env, capture_output=True).returncode == 0:
            break
        time.sleep(0.1)
    before = du(store)
    times = []
    for _ in range(n):
        t0 = time.perf_counter()
        r = subprocess.run(once, env=env, capture_output=True, text=True)
        times.append(time.perf_counter() - t0)
        if r.returncode != 0:
            raise SystemExit("canary failed: " + r.stderr[-300:])
    grown = du(store) - before
    db.send_signal(signal.SIGTERM)
    db.wait(60)
    sq = subprocess.run([binary, "--store", store, "db", "squash"], capture_output=True, text=True)
    after_squash = du(store)
    times.sort()
    print(json.dumps({
        "canaries": n,
        "once_ms_median": round(times[len(times) // 2] * 1000, 1),
        "once_ms_p95": round(times[int(len(times) * 0.95)] * 1000, 1),
        "store_bytes_before": before,
        "bytes_per_canary": round(grown / n),
        "mb_per_day_at_1_per_min": round(grown / n * 1440 / 1e6, 2),
        "store_bytes_after_squash": after_squash,
        "squash_ok": sq.returncode == 0,
    }))


if __name__ == "__main__":
    main()
