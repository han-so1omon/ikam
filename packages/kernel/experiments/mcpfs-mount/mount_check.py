#!/usr/bin/env python3
"""E863: ikam's MCP server mounted through OpenAI's mcpfs, next to ikam's own
WebDAV mount, over the same store.

    python3 -I mount_check.py IKAM MCPFS_FUSEFS WORK CORPUS [--dav] [--reps N] [--reuse]

Ingests CORPUS into WORK/store, then, each on its own copy of that store:

- direct: JSON-RPC over stdio to `ikam --store COPY mcp --skills`, every
  call timed (the first call, and the median of the rest);
- mcpfs: `mcpfs-fusefs mount stdio:// MNT -- ikam --store COPY mcp --skills`;
  lists the mount, checks the built-in skill's bytes, runs the same calls as
  `MNT/tools/NAME '{json}'`, times them and compares their output with the
  direct answers byte for byte;
- dav (with --dav): `ikam --store COPY live` on a free local port and davfs2
  on a second mount point; lists it, reads every file back against CORPUS,
  greps it, writes a file through the mount and checks the commit.

With --reuse, a WORK/store left by an earlier run of the same CORPUS is
used as is (no ingest). Prints one JSON line. Local files and 127.0.0.1 only. Needs fuse3
(`fusermount3`), and davfs2 run as root for --dav.
"""
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import time
import urllib.request

TIMEOUT_S = 5.0  # mcpfs's REQUEST_TIMEOUT for a resource read or tool call


def ms(t):
    return round((time.perf_counter() - t) * 1e3, 2)


def corpus_files(corpus):
    out = []
    for root, dirs, names in os.walk(corpus):
        dirs.sort()
        for n in sorted(names):
            p = os.path.join(root, n)
            out.append((os.path.relpath(p, corpus), os.path.getsize(p)))
    return out


def text_files(corpus, files):
    texts = []
    for rel, size in files:
        try:
            with open(os.path.join(corpus, rel), encoding="utf-8") as f:
                texts.append((rel, size, f.read()))
        except (UnicodeDecodeError, OSError):
            pass
    return texts


def pick(corpus, files):
    """A small and a large text file, a common word and a question."""
    texts = text_files(corpus, files)
    small = min((t for t in texts if t[1] >= 200 and t[0].endswith(".md")),
                key=lambda t: t[1], default=min(texts, key=lambda t: abs(t[1] - 2000)))[0]
    big = max(texts, key=lambda t: t[1])[0]
    df = {}
    for _, _, t in texts:
        for w in set(t.lower().split()):
            if len(w) >= 8 and w.isalpha():
                df[w] = df.get(w, 0) + 1
    word = max(sorted(df), key=lambda w: df[w])
    return small, big, word, f"what is said about {word}?"


def plan(small, big, word, question):
    """(label, tool, arguments) of the read-only calls, in order."""
    return [
        ("list", "list", {"path": ""}),
        ("read_small", "read", {"path": small}),
        ("read_big", "read", {"path": big}),
        ("search", "search", {"query": word}),
        ("passages", "passages", {"question": question}),
        ("rank", "rank", {"query": word}),
        ("history", "history", {"path": small}),
        ("status", "status", {}),
        ("diff", "diff", {"from": "main", "to": "work"}),
        ("drafts", "drafts", {}),
    ]


class Rpc:
    def __init__(self, argv, log):
        self.p = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=log, text=True, bufsize=1)
        self.n = 0

    def call(self, method, params=None):
        self.n += 1
        msg = {"jsonrpc": "2.0", "id": self.n, "method": method}
        if params is not None:
            msg["params"] = params
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise SystemExit(f"server closed during {method}")
            m = json.loads(line)
            if m.get("id") == self.n:
                return m

    def note(self, method):
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.p.stdin.flush()

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=120)


def tool_text(m):
    r = m.get("result") or {}
    return "".join(c.get("text", "") for c in r.get("content", []) if c.get("type") == "text"), bool(r.get("isError"))


def summary(times):
    return {"first_ms": times[0],
            "median_ms": round(statistics.median(times[1:] or times), 2),
            "over_5s": sum(1 for t in times if t > TIMEOUT_S * 1e3)}


def direct(ikam, store, calls, reps, log):
    out, texts = {"calls": {}}, {}
    t = time.perf_counter()
    rpc = Rpc([ikam, "--store", store, "mcp", "--skills"], log)
    init = rpc.call("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                   "clientInfo": {"name": "e863", "version": "0"}})
    rpc.note("notifications/initialized")
    out["init_ms"] = ms(t)
    out["protocol"] = init["result"]["protocolVersion"]
    t = time.perf_counter()
    tl = rpc.call("tools/list")
    out["tools_list_ms"] = ms(t)
    out["tools_list_bytes"] = len(json.dumps(tl["result"]))
    out["tools"] = len(tl["result"]["tools"])
    rl = rpc.call("resources/list")
    out["resources"] = [r["uri"] for r in rl.get("result", {}).get("resources", [])]
    for label, tool, args in calls:
        times = []
        for _ in range(reps):
            t = time.perf_counter()
            m = rpc.call("tools/call", {"name": tool, "arguments": args})
            times.append(ms(t))
        text, err = tool_text(m)
        texts[label] = text
        out["calls"][label] = dict(summary(times), bytes=len(text.encode()), error=err)
    for label, tool in (("write", "write"), ("commit", "commit")):
        out["calls"][label] = []
    for i in range(reps):
        t = time.perf_counter()
        rpc.call("tools/call", {"name": "write", "arguments": {"path": "e863/w.md", "content": f"rep {i}\n"}})
        out["calls"]["write"].append(ms(t))
        t = time.perf_counter()
        rpc.call("tools/call", {"name": "commit", "arguments": {"message": f"e863 direct {i}"}})
        out["calls"]["commit"].append(ms(t))
    for label in ("write", "commit"):
        out["calls"][label] = summary(out["calls"][label])
    rpc.close()
    return out, texts


def wait_for(path, secs):
    t = time.perf_counter()
    while time.perf_counter() - t < secs:
        if os.path.exists(path):
            return True
        time.sleep(0.02)
    return False


def run(argv, stdin=None):
    t = time.perf_counter()
    p = subprocess.run(argv, capture_output=True, input=stdin, timeout=120)
    return p, ms(t)


def mcpfs(ikam, fusefs, store, mnt, calls, reps, texts, builtin, log):
    out = {"calls": {}, "same_as_direct": {}, "failed": {}}
    os.makedirs(mnt, exist_ok=True)
    t = time.perf_counter()
    daemon = subprocess.Popen([fusefs, "mount", "stdio://", mnt, "--",
                               ikam, "--store", store, "mcp", "--skills"],
                              stdout=log, stderr=log)
    if not wait_for(os.path.join(mnt, "tools"), 60):
        daemon.kill()
        out["error"] = "mount did not appear in 60 s"
        return out
    out["mount_ms"] = ms(t)
    try:
        entries, files = [], 0
        t = time.perf_counter()
        for root, dirs, names in os.walk(mnt):
            dirs.sort()
            for n in sorted(dirs) + sorted(names):
                entries.append(os.path.relpath(os.path.join(root, n), mnt))
            files += len(names)
        out["walk_ms"] = ms(t)
        out["entries"] = len(entries)
        out["files"] = files
        out["top"] = sorted(os.listdir(mnt))
        out["tools"] = sorted(os.listdir(os.path.join(mnt, "tools")))
        sk = os.path.join(mnt, "skills")
        out["skills"] = sorted(e for e in entries if e.startswith("skills/"))
        md = os.path.join(sk, "ikam-store", "SKILL.md")
        if os.path.exists(md):
            with open(md, "rb") as f:
                out["skill_md_exact"] = f.read() == builtin
        out["has_resources"] = os.path.isdir(os.path.join(mnt, "resources"))
        p, out["bash_ms"] = run(["bash", "-c", ":"])
        read = os.path.join(mnt, "tools", "read")
        p, out["help_ms"] = run([read, "--help"])
        out["help_bytes"] = len(p.stdout)
        with open(read, "rb") as f:
            out["script_bytes"] = len(f.read())
        p, out["search_catalog_ms"] = run([os.path.join(mnt, "search"), "commit"])
        out["search_catalog"] = p.stdout.decode().split()
        for label, tool, args in calls:
            times, last = [], None
            for _ in range(reps):
                p, dt = run([os.path.join(mnt, "tools", tool), json.dumps(args)])
                times.append(dt)
                last = p
            out["calls"][label] = dict(summary(times), bytes=len(last.stdout), exit=last.returncode)
            if last.returncode != 0:
                out["failed"][label] = last.stderr.decode()[:300]
            out["same_as_direct"][label] = last.stdout.decode() == texts[label]
        w, c = [], []
        for i in range(reps):
            p, dt = run([os.path.join(mnt, "tools", "write"),
                         json.dumps({"path": "e863/w.md", "content": f"rep {i}\n"})])
            w.append(dt)
            p, dt = run([os.path.join(mnt, "tools", "commit"), json.dumps({"message": f"e863 mount {i}"})])
            c.append(dt)
        out["calls"]["write"] = summary(w)
        out["calls"]["commit"] = summary(c)
        p, _ = run([os.path.join(mnt, "tools", "history"), "--path", "e863/w.md", "--limit", "2"])
        out["history_flags_exit"] = p.returncode
        out["history_flags_tail"] = p.stdout.decode()[-200:]
    finally:
        subprocess.run(["fusermount3", "-u", "--", mnt], capture_output=True)
        try:
            daemon.wait(timeout=60)
        except subprocess.TimeoutExpired:
            daemon.kill()
    out["daemon_exit"] = daemon.returncode
    return out


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def dav(ikam, store, mnt, work, corpus, files, word, log):
    out = {}
    port = free_port()
    live = subprocess.Popen([ikam, "--store", store, "live", str(port)], stdout=log, stderr=log)
    base = f"http://127.0.0.1:{port}"
    t = time.perf_counter()
    while True:
        try:
            urllib.request.urlopen(base + "/api/status", timeout=1).read()
            break
        except OSError:
            if time.perf_counter() - t > 60:
                live.kill()
                return {"error": "live did not answer"}
            time.sleep(0.05)
    conf = os.path.join(work, "davfs2.conf")
    with open(conf, "w") as f:
        f.write("ask_auth 0\ndelay_upload 0\nuse_locks 0\n")
    os.makedirs(mnt, exist_ok=True)
    t = time.perf_counter()
    p = subprocess.run(["mount", "-t", "davfs", base + "/dav/", mnt, "-o", f"conf={conf}"],
                       input=b"\n\n", capture_output=True, timeout=60)
    out["mount_ms"] = ms(t)
    if p.returncode != 0:
        live.terminate()
        live.wait(timeout=60)
        return {"error": p.stderr.decode()[:300]}
    try:
        t = time.perf_counter()
        seen = []
        for root, dirs, names in os.walk(mnt):
            dirs[:] = sorted(d for d in dirs if d != "lost+found")
            for n in sorted(names):
                seen.append(os.path.relpath(os.path.join(root, n), mnt))
        out["walk_ms"] = ms(t)
        want = [rel for rel, _ in files]
        out["files"] = len(seen)
        out["same_names"] = sorted(seen) == sorted(want)
        t = time.perf_counter()
        exact = 0
        for rel in want:
            with open(os.path.join(mnt, rel), "rb") as f, open(os.path.join(corpus, rel), "rb") as g:
                exact += f.read() == g.read()
        out["read_all_ms"] = ms(t)
        out["exact"] = exact
        t = time.perf_counter()
        exact = 0
        for rel in want:
            with open(os.path.join(mnt, rel), "rb") as f, open(os.path.join(corpus, rel), "rb") as g:
                exact += f.read() == g.read()
        out["read_all_again_ms"] = ms(t)
        p, out["grep_ms"] = run(["grep", "-rIil", "--", word, mnt])
        out["grep_files"] = len(p.stdout.split())
        q, _ = run(["grep", "-rIil", "--", word, corpus])
        out["grep_same_count"] = len(q.stdout.split()) == out["grep_files"]
        os.makedirs(os.path.join(mnt, "e863"), exist_ok=True)
        t = time.perf_counter()
        with open(os.path.join(mnt, "e863", "w.md"), "w") as f:
            f.write("written through the WebDAV mount\n")
        out["write_ms"] = ms(t)
    finally:
        t = time.perf_counter()
        subprocess.run(["umount", mnt], capture_output=True, timeout=120)
        out["umount_ms"] = ms(t)
        time.sleep(2.0)  # ikam live commits after 1.5 s of quiet
        live.terminate()
        live.wait(timeout=60)
    p, _ = run([ikam, "--store", store, "cat", "main:e863/w.md"])
    out["write_committed"] = p.stdout == b"written through the WebDAV mount\n"
    return out


def main():
    args = sys.argv[1:]
    reps = 5
    if "--reps" in args:
        i = args.index("--reps")
        reps = int(args[i + 1])
        del args[i:i + 2]
    with_dav = "--dav" in args
    reuse = "--reuse" in args
    args = [a for a in args if a not in ("--dav", "--reuse")]
    ikam, fusefs, work, corpus = (os.path.abspath(a) for a in args[:4])
    os.makedirs(work, exist_ok=True)
    log = open(os.path.join(work, "log.txt"), "a")
    files = corpus_files(corpus)
    res = {"files": len(files), "bytes": sum(s for _, s in files), "reps": reps}
    base = os.path.join(work, "store")
    if not (reuse and os.path.isdir(base)):
        shutil.rmtree(base, ignore_errors=True)
        t = time.perf_counter()
        subprocess.run([ikam, "--store", base, "ingest", corpus, "-m", "e863"], check=True,
                       stdout=log, stderr=log)
        res["ingest_ms"] = ms(t)
    small, big, word, question = pick(corpus, files)
    calls = plan(small, big, word, question)
    res["picked"] = {"small_bytes": dict(files)[small], "big_bytes": dict(files)[big], "word_len": len(word)}

    def copy(name):
        d = os.path.join(work, name)
        shutil.rmtree(d, ignore_errors=True)
        shutil.copytree(base, d)
        return d

    res["direct"], texts = direct(ikam, copy("s-direct"), calls, reps, log)
    builtin = subprocess.run([ikam, "--store", copy("s-skill"), "mcp", "--skills"], input=(
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "e863", "version": "0"}}})
        + "\n" + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "resources/read",
                             "params": {"uri": "skill://ikam-store/SKILL.md"}}) + "\n").encode(),
        capture_output=True).stdout.decode().splitlines()
    builtin = [json.loads(l) for l in builtin if l.strip()]
    contents = [m for m in builtin if m.get("id") == 2][0]["result"]["contents"][0]
    builtin_bytes = contents.get("text", "").encode()
    res["mcpfs"] = mcpfs(ikam, fusefs, copy("s-mcpfs"), os.path.join(work, "mnt-mcpfs"),
                         calls, reps, texts, builtin_bytes, log)
    if with_dav:
        res["dav"] = dav(ikam, copy("s-dav"), os.path.join(work, "mnt-dav"), work, corpus, files, word, log)
    print(json.dumps(res))


if __name__ == "__main__":
    main()
