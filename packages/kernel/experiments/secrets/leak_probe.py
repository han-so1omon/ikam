"""E954: where a secret's value ends up, for four ways of giving a command a
database password. A random canary is the value; each arm stores it, runs
a child that prints it once to stdout and once to stderr (a careless log
line) and sleeps, rotates it to a second canary, and then every place is
searched for both canaries' bytes:

  store     every byte under the store folder (objects, packs, refs, heads)
  disk      every other file under the arm's folder (env files, identities)
  config    what `ikam config get` and `ikam config ls` print
  log       the child's stdout and stderr as a log would keep them
  environ   /proc/PID/environ of the running child (readable by its user)
  audit     whether the read was recorded (a name, never the value)

Arms: plain (the value as a config key, the control), envfile (an
owner-only NAME=VALUE file outside the store, as E946's workload.env_file),
sealed (E952, `ikam secret put` and `exec --env`), broker (E953, `exec
--broker`) and sealed-file (E955, `exec --file`: the value in an owner-only
file the child reads, removed when it ends; TMPDIR is the arm's folder so
a file left behind shows under disk). Synthetic values only; Linux (/proc).
  python3 -I leak_probe.py IKAM_BIN WORK"""
import json, os, secrets as rnd, shutil, subprocess, sys, time

binary, work = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
FILE_CHILD = 'PW=$(cat "$PW_FILE"); '
CHILD = 'echo "connecting with password=$PW"; echo "auth failed for $PW" >&2; echo $$ > "$PIDFILE"; sleep 1'


def run(args, **kw):
    return subprocess.run([binary] + args, capture_output=True, **kw)


def spec(body):
    return "apiVersion: ikam/v1\nkind: Build\nspec:\n" + body


def files_under(root, skip=()):
    for d, _, fs in os.walk(root):
        for f in fs:
            p = os.path.join(d, f)
            if not any(p.startswith(s) for s in skip):
                yield p


def found(paths, canary):
    hits = []
    for p in paths:
        try:
            with open(p, "rb") as f:
                if canary in f.read():
                    hits.append(os.path.basename(p))
        except OSError:
            pass
    return hits


def child(store, arm, d, extra_env):
    """Run the child under the arm's way; its output and environ."""
    pidfile = os.path.join(d, "pid")
    env = dict(os.environ, PIDFILE=pidfile, **extra_env)
    if arm == "plain":
        # The control: a wrapper that reads the key from config and exports it.
        text = run(["--store", store, "config", "get", "secret", "db"], check=True).stdout.decode()
        pw = text.split('secret.sealed: "', 1)[1].split('"', 1)[0]
        cmd, env["PW"] = ["sh", "-c", CHILD], pw
    elif arm == "envfile":
        # As E946's node: the file read at each start, passed to the child.
        line = open(os.path.join(d, "db.env"), "rb").read().strip()
        cmd, env["PW"] = ["sh", "-c", CHILD], line.split(b"=", 1)[1].decode()
    elif arm == "sealed-file":
        os.makedirs(os.path.join(d, "tmp"), exist_ok=True)
        env["TMPDIR"] = os.path.join(d, "tmp")
        cmd = [binary, "--store", store, "secret", "exec", "--file", "PW_FILE=db",
               "--", "sh", "-c", FILE_CHILD + CHILD]
    else:
        cmd = [binary, "--store", store, "secret", "exec", "--env", "PW=db"]
        if arm == "broker":
            cmd += ["--broker", os.path.join(d, "run", "s.sock")]
        cmd += ["--", "sh", "-c", CHILD]
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    environ = b""
    for _ in range(100):
        time.sleep(0.02)
        if os.path.exists(pidfile):
            try:
                pid = int(open(pidfile).read().strip())
                environ = open("/proc/%d/environ" % pid, "rb").read()
                break
            except (ValueError, OSError):
                pass
    out, err = p.communicate()
    os.remove(pidfile)
    return out + err, environ, p.returncode


def arm_run(arm):
    d = os.path.join(work, arm)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    store = os.path.join(d, "store")
    run(["--store", store, "fsck"], check=True)  # opening a store makes it
    v1, v2 = ("e954-" + rnd.token_hex(12)).encode(), ("e954-" + rnd.token_hex(12)).encode()
    audit = os.path.join(d, "audit.jsonl")
    broker = None
    if arm in ("sealed", "broker", "sealed-file"):
        r = run(["secret", "keygen", os.path.join(d, "id.txt")], check=True).stdout.decode().strip()
        s = os.path.join(d, "s.yaml")
        open(s, "w").write(spec('  secrets.recipients: "%s"\n  secrets.identity.file: "%s"\n  secrets.audit: "%s"\n'
                                % (r, os.path.join(d, "id.txt"), audit)))
        run(["--store", store, "config", "put", "secrets", "default", s], check=True)
    rows = {}
    for n, v in ((1, v1), (2, v2)):
        if arm == "plain":
            f = os.path.join(d, "plain.yaml")
            open(f, "w").write(spec('  secret.sealed: "%s"\n' % v.decode()))
            run(["--store", store, "config", "put", "secret", "db", f], check=True)
            os.remove(f)  # the file a person wrote is gone; the store keeps it
        elif arm == "envfile":
            f = os.path.join(d, "db.env")
            fd = os.open(f, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            os.write(fd, b"PW=" + v + b"\n")
            os.close(fd)
        else:
            run(["--store", store, "secret", "put", "db"], input=v + b"\n", check=True)
        if arm == "broker" and broker is None:
            os.makedirs(os.path.join(d, "run"), mode=0o700)
            broker = subprocess.Popen([binary, "--store", store, "secret", "serve", "--socket",
                                       os.path.join(d, "run", "s.sock")], stderr=subprocess.DEVNULL)
            time.sleep(0.3)
        log, environ, code = child(store, arm, d, {})
        cfg = b"".join(run(["--store", store, "config"] + a).stdout
                       for a in (["ls"], ["get", "secret", "db"]))
        rows[n] = (log, environ, cfg, code)
    if broker:
        broker.terminate()
        broker.wait()
    store_files = list(files_under(store))
    disk_files = list(files_under(d, skip=(store,)))
    for n, v in ((1, v1), (2, v2)):
        log, environ, cfg, code = rows[n]
        print(json.dumps({
            "arm": arm, "value": "first" if n == 1 else "second (after rotation)",
            "child_exit": code,
            "store": found(store_files, v) != [],
            "disk": found(disk_files, v),
            "config": v in cfg,
            "log": v in log,
            "log_masked": b"***" in log,
            "environ": v in environ,
            "audit_lines": sum(1 for _ in open(audit)) if os.path.exists(audit) else 0,
            "audit_has_value": os.path.exists(audit) and v in open(audit, "rb").read(),
        }))


for arm in ("plain", "envfile", "sealed", "broker", "sealed-file"):
    arm_run(arm)
