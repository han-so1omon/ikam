#!/usr/bin/env python3
"""E961 end to end: two `ikam watch` processes watch the same flapping check,
one with a phone channel only (as nodes run today), one with the same phone
channel and a subscription that mails digests through send-mail.sh to a
local SMTP stand-in. The mail server refuses mail for a while, and the
watcher is killed and started again while it does. The mails are then read
back with digest_read.py, as Claude would read them out of a mailbox.

    python3 e961_e2e.py /path/to/ikam      (prints one JSON line)
"""
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import digest_read  # noqa: E402


class Smtp:
    """Just enough SMTP for curl: keeps each message; `down` answers 451."""

    def __init__(self):
        self.s = socket.socket()
        self.s.bind(("127.0.0.1", 0))
        self.s.listen(8)
        self.port = self.s.getsockname()[1]
        self.down = False
        self.mails, self.refused = [], 0
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            c, _ = self.s.accept()
            threading.Thread(target=self.one, args=(c,), daemon=True).start()

    def one(self, c):
        f = c.makefile("rb")
        say = lambda t: c.sendall((t + "\r\n").encode())
        say("220 test")
        while True:
            line = f.readline()
            if not line:
                return
            cmd = line.decode(errors="replace").strip().upper()
            if cmd.startswith(("EHLO", "HELO")):
                say("250 test")
            elif cmd.startswith("MAIL FROM"):
                if self.down:
                    self.refused += 1
                    say("451 try later")
                else:
                    say("250 ok")
            elif cmd.startswith("RCPT TO"):
                say("250 ok")
            elif cmd == "DATA":
                say("354 go")
                body = []
                while (l := f.readline()) not in (b".\r\n", b".\n", b""):
                    body.append(l.decode(errors="replace"))
                self.mails.append("".join(body))
                say("250 kept")
            elif cmd == "QUIT":
                say("221 bye")
                return c.close()
            else:
                say("250 ok")


def spec(d, name, sub):
    phone = f"cat >> {d}/{name}.phone; echo; echo PUSH >> {d}/{name}.phone"
    text = f"""apiVersion: ikam/v1
kind: Build
metadata:
  name: {name}
spec:
  watch:
    every: 1
    check:
      collect:
        kind: command
        run: [/bin/sh, "-c", 'test ! -e {d}/bad']
        fail_after: 1
        repeat: 20
    notify:
      phone:
        kind: command
        run: [/bin/sh, "-c", '{phone}']
"""
    if sub:
        text += f"""      mail:
        kind: command
        run: [{HERE}/send-mail.sh]
    subscribe:
      claude:
        via: mail
        every: 15
        idle_every: 40
        states: [firing, recovered]
"""
    p = f"{d}/{name}.yaml"
    open(p, "w").write(text)
    return p


def start(ikam, d, name, env):
    log = open(f"{d}/{name}.log", "ab")
    return subprocess.Popen(
        [ikam, "--store", f"{d}/{name}.store", "watch", f"{d}/{name}.yaml"],
        stdout=log, stderr=log, env=env, start_new_session=True)


def du(p):
    return sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(p) for f in fs)


def main(ikam):
    d = tempfile.mkdtemp(prefix="e961-")
    smtp = Smtp()
    env = dict(os.environ, SMTP_URL=f"smtp://127.0.0.1:{smtp.port}",
               MAIL_FROM="node@example.com", MAIL_TO="owner@example.com")
    spec(d, "plain", False)
    spec(d, "subbed", True)
    procs = {n: start(ikam, d, n, env) for n in ("plain", "subbed")}
    bad = f"{d}/bad"
    t0 = time.time()
    flaps = 0

    def at(s):
        time.sleep(max(0, t0 + s - time.time()))

    def toggle(on):
        nonlocal flaps
        if on:
            open(bad, "w").close()
            flaps += 1
        elif os.path.exists(bad):
            os.remove(bad)

    # 0-60 s: six short outages of the check (5 s each).
    for i in range(6):
        at(5 + i * 10); toggle(True)
        at(10 + i * 10); toggle(False)
    # 60 s: the mail server refuses; the check fails at 65 s; both
    # watchers are killed at 72 s and started at 75 s (the phone sink
    # works throughout, as ntfy did).
    at(60); smtp.down = True
    at(65); toggle(True)
    at(72)
    for n, p in procs.items():
        os.killpg(p.pid, signal.SIGKILL)
        p.wait()
    at(75)
    procs = {n: start(ikam, d, n, env) for n in ("plain", "subbed")}
    at(95); smtp.down = False
    at(110); toggle(False)
    # 110-200 s: quiet; one idle digest is due.
    at(200)
    for p in procs.values():
        os.killpg(p.pid, signal.SIGTERM)
        p.wait()
    rep = digest_read.read(smtp.mails)
    phone = {n: open(f"{d}/{n}.phone").read() for n in ("plain", "subbed")}
    r = rep[0]
    states = [n["state"] for n in r["notices"]]
    out = {
        "experiment": "E961",
        "check_outages": flaps,
        "mails": len(smtp.mails),
        "mails_refused": smtp.refused,
        "digests_read": r["digests"],
        "notices_in_mail": len(states),
        "firing": states.count("firing"),
        "recovered": states.count("recovered"),
        "gaps": r["gaps"],
        "open_now": r["open_now"],
        "phone_pushes": {n: p.count("PUSH") for n, p in phone.items()},
        "phone_firing": {n: p.count("collect failing since") for n, p in phone.items()},
        "store_bytes": {n: du(f"{d}/{n}.store") for n in ("plain", "subbed")},
        "subject_example": next(l for l in smtp.mails[0].splitlines() if l.startswith("Subject:")),
    }
    print(json.dumps(out))
    if os.environ.get("E961_SHOW"):
        sys.stderr.write(smtp.mails[0] + "\n======\n" + smtp.mails[-1] + "\n")
    return 0 if not r["gaps"] and states.count("firing") == flaps else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
