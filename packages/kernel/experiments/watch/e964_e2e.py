#!/usr/bin/env python3
"""E964 end to end: an `ikam watch` process with its feed endpoint on, a
flapping check, and a reader that polls `GET /feed?since=N` with its own
cursor, as a Claude session would through Funnel. The watcher is killed and
started again in the middle. Then strangers, writes and a flood are tried.

    python3 e964_e2e.py /path/to/ikam      (prints one JSON line)
"""
import json
import os
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def get(port, token, path="/feed?since=0", method="GET"):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    t = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return r.status, json.loads(r.read()), (time.perf_counter() - t) * 1000
    except urllib.error.HTTPError as e:
        return e.code, None, (time.perf_counter() - t) * 1000
    except OSError:
        return 0, None, 0


def main(ikam):
    d = tempfile.mkdtemp(prefix="e964-")
    port = free_port()
    token = secrets.token_hex(24)
    spec = f"""apiVersion: ikam/v1
kind: Build
metadata:
  name: node
spec:
  watch:
    every: 1
    feed:
      listen: "127.0.0.1:{port}"
      token_env: IKAM_FEED_TOKEN
      rate: 120
    check:
      collect:
        kind: command
        run: [/bin/sh, "-c", 'test ! -e {d}/bad']
        fail_after: 1
    notify:
      phone:
        kind: file
        path: {d}/phone.jsonl
"""
    open(f"{d}/w.yaml", "w").write(spec)
    env = dict(os.environ, IKAM_FEED_TOKEN=token)

    def start():
        log = open(f"{d}/w.log", "ab")
        return subprocess.Popen([ikam, "--store", f"{d}/store", "watch", f"{d}/w.yaml"],
                                stdout=log, stderr=log, env=env, start_new_session=True)

    w = start()
    t0 = time.time()
    cursor, seen, gaps, lat, answers, down = 0, [], [], [], [], 0
    toggled = {}
    plan = [(4 + i * 6, i % 2 == 0) for i in range(12)]  # six outages
    restart_at, restarted = 30, False
    while time.time() - t0 < 80:
        now = time.time() - t0
        for at, on in plan:
            if at <= now and at not in toggled:
                toggled[at] = time.time()
                if on:
                    open(f"{d}/bad", "w").close()
                elif os.path.exists(f"{d}/bad"):
                    os.remove(f"{d}/bad")
        if now >= restart_at and not restarted:
            os.killpg(w.pid, signal.SIGKILL)
            w.wait()
            time.sleep(3)
            w = start()
            restarted = True
        code, j, ms = get(port, token, f"/feed?since={cursor}")
        if code != 200:
            down += 1
        else:
            answers.append(ms)
            if j["notices"] and j["from"] != cursor + 1:
                gaps.append((cursor + 1, j["from"] - 1))
            for n in j["notices"]:
                seen.append((n["seq"], n["state"]))
                # Latency: from the toggle that caused it to the read.
                changed = max(t for a, t in toggled.items() if t <= time.time())
                lat.append(time.time() - changed)
            cursor = j["to"]
        time.sleep(1)
    code_open, _, _ = get(port, None)
    code_wrong, _, _ = get(port, "z" * 48)
    code_post, _, _ = get(port, token, "/feed", "POST")
    flood = [get(port, token)[0] for _ in range(150)]
    os.killpg(w.pid, signal.SIGTERM)
    w.wait()
    states = [s for _, s in seen]
    answers.sort()
    out = {
        "experiment": "E964",
        "outages": 6,
        "notices_read": len(seen),
        "firing": states.count("firing"),
        "recovered": states.count("recovered"),
        "in_order_once": [s for s, _ in seen] == list(range(1, len(seen) + 1)),
        "gaps": gaps,
        "polls_unanswered_during_restart": down,
        "read_after_change_s_median": round(sorted(lat)[len(lat) // 2], 1) if lat else None,
        "answer_ms_median": round(answers[len(answers) // 2], 2),
        "no_token": code_open,
        "wrong_token": code_wrong,
        "post": code_post,
        "flood_150": {str(c): flood.count(c) for c in sorted(set(flood))},
    }
    print(json.dumps(out))
    ok = out["in_order_once"] and not gaps and out["firing"] == 6 and out["recovered"] == 6
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
