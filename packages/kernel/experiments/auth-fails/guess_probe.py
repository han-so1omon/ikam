"""E570: how fast a password can be guessed on `ikam live --public` and
`ikam db serve`, with and without a limit on failed sign-ins. For each
server: 4 clients send one user's name with wrong passwords for SECS
seconds (keep-alive connections, as fast as the server answers); then the
right password, a guest read (live) or the read-only password (db serve),
and the median time of 50 right-password requests. EXTRA flags are added
to every server (such as `--auth-fails 10/m`); `spec` instead writes a
YAML build spec with auth.fails.per 10 and passes `--spec FILE`. A server
that refuses its flags at start is reported as not started (a build
without them). 127.0.0.1 only; synthetic data.
  python3 -I guess_probe.py IKAM_BIN WORK [SECS] [EXTRA...|spec]"""
import base64, http.client, os, shutil, socket, statistics, subprocess, sys, threading, time

binary, work = sys.argv[1], sys.argv[2]
secs = float(sys.argv[3]) if len(sys.argv) > 3 else 3.0
extra = sys.argv[4:]
RIGHT, READ = "e570-right-password", "e570-read-password"


def line(user, pw):
    out = subprocess.run([binary, "passwd", user], input=pw + "\n", capture_output=True,
                         text=True, check=True).stdout.strip()
    return out.split("=", 1)[1]


def basic(user, pw):
    return "Basic " + base64.b64encode(("%s:%s" % (user, pw)).encode()).decode()


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def ask(conn, path, auth, method="GET"):
    headers = {"Host": "127.0.0.1:%d" % conn.port}
    if auth:
        headers["Authorization"] = auth
    conn.request(method, path, headers=headers)
    r = conn.getresponse(); r.read()
    return r.status


def once(port, path, auth, method="GET"):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        return ask(c, path, auth, method)
    finally:
        c.close()


def start(name, cmd, env):
    d = os.path.join(work, name); shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    store, port = os.path.join(d, "store"), free_port()
    flags = list(extra)
    if flags == ["spec"]:
        spec = os.path.join(d, "serve.yaml")
        open(spec, "w").write("apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: probe\n"
                              "spec:\n  auth:\n    fails:\n      per: 10\n      every: minute\n")
        flags = ["--spec", spec]
    log = open(store + ".log", "wb")
    p = subprocess.Popen([binary, "--store", store] + cmd + flags + [str(port)],
                         env=dict(os.environ, **env), stdout=subprocess.DEVNULL, stderr=log)
    for _ in range(300):
        if p.poll() is not None:
            return None, port, store
        try:
            once(port, "/robots.txt" if cmd[0] == "live" else "/db/", None)
            return p, port, store
        except OSError:
            time.sleep(0.05)
    p.kill(); return None, port, store


def guess(port, path, user, n_clients=4):
    counts, lock, stop = {}, threading.Lock(), time.time() + secs

    def client(i):
        c, mine, k = http.client.HTTPConnection("127.0.0.1", port, timeout=5), {}, 0
        while time.time() < stop:
            k += 1
            try:
                s = ask(c, path, basic(user, "guess-%d-%d" % (i, k)))
            except (OSError, http.client.HTTPException):
                c.close(); c = http.client.HTTPConnection("127.0.0.1", port, timeout=5); s = "error"
            mine[s] = mine.get(s, 0) + 1
        c.close()
        with lock:
            for s, n in mine.items():
                counts[s] = counts.get(s, 0) + n

    ts = [threading.Thread(target=client, args=(i,)) for i in range(n_clients)]
    for t in ts: t.start()
    for t in ts: t.join()
    return dict(sorted(counts.items(), key=lambda kv: str(kv[0])))


def latency(port, path, auth):
    c, ms = http.client.HTTPConnection("127.0.0.1", port, timeout=5), []
    for _ in range(50):
        t = time.perf_counter(); ask(c, path, auth); ms.append((time.perf_counter() - t) * 1000)
    c.close()
    return round(statistics.median(ms), 2)


def stop(p):
    p.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill(); p.wait()


def live_case():
    # Latency first, then the guesses, so a paused owner does not time 429s.
    p, port, store = start("live-public", ["live", "--public"], {"IKAM_AUTH": line("owner", RIGHT)})
    if p is None:
        print({"case": "live --public", "started": False}, flush=True); return
    owner = basic("owner", RIGHT)
    out = {"case": "live --public", "owner_ms_p50": latency(port, "/api/tools", owner)}
    out["guesses"] = guess(port, "/api/tools", "owner")
    out["right_after"] = once(port, "/api/tools", owner)
    out["guest_read_after"] = once(port, "/api/tools", None)
    out["guest_write_after"] = once(port, "/dav/x.txt", None, "PUT")
    out["paused_lines"] = sum(b"paused after" in l for l in open(store + ".log", "rb"))
    stop(p); print(out, flush=True)


def db_case():
    env = {"IKAM_AUTH": line("app", RIGHT), "IKAM_READ_AUTH": line("viewer", READ)}
    p, port, store = start("db-serve", ["db", "serve"], env)
    if p is None:
        print({"case": "db serve", "started": False}, flush=True); return
    app = basic("app", RIGHT)
    out = {"case": "db serve", "app_ms_p50": latency(port, "/db/t/head", app)}
    out["guesses"] = guess(port, "/db/t/head", "app")
    out["right_after"] = once(port, "/db/t/head", app)
    out["reader_after"] = once(port, "/db/t/head", basic("viewer", READ))
    out["reader_write_x10"] = [once(port, "/db/t/append", basic("viewer", READ), "POST")
                               for _ in range(10)]
    out["reader_read_after_writes"] = once(port, "/db/t/head", basic("viewer", READ))
    out["paused_lines"] = sum(b"paused after" in l for l in open(store + ".log", "rb"))
    stop(p); print(out, flush=True)


def no_password_case():
    # A limit with nothing to count against is refused at start.
    if not extra:
        return
    d = os.path.join(work, "no-auth"); shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    env = {k: v for k, v in os.environ.items() if k not in ("IKAM_AUTH", "IKAM_READ_AUTH")}
    flags = list(extra) if extra != ["spec"] else []
    if not flags:
        return
    r = subprocess.run([binary, "--store", os.path.join(d, "store"), "db", "serve"] + flags
                       + [str(free_port())], env=env, capture_output=True, text=True, timeout=20)
    print({"case": "db serve without IKAM_AUTH", "exit": r.returncode,
           "said": r.stderr.strip().splitlines()[-1:]}, flush=True)


live_case()
db_case()
no_password_case()
