"""E715: does ikam as a whole run faster with PR 219 (E711 to E714)?

main against PR 219's head on one corpus, each case a whole process, the two
builds alternated: a commit into a fresh store, ingest (commit, repack,
verify), reads of the ingested store (ls -r, grep, stats, fsck), mcp from
start to exit (no spec, --spec FILE, and on PR 219 settings from the store's
config branch), db serve from start to listening; and what a config change
costs, E713 against PR 219 (time, files and bytes).

DIR holds the binaries and the corpus; the script writes DIR/work and
DIR/results.json. Build each binary in a target directory of its own (with
one shared target, cargo can take one worktree's build for another's):

    git worktree add DIR/src-main <main's commit>
    (cd DIR/src-main/packages/kernel && CARGO_TARGET_DIR=DIR/t-main \\
        cargo build --release --bin ikam && cp DIR/t-main/release/ikam DIR/bin/ikam-main)
    # the same for ikam-e713 (E713's commit) and ikam-pr (PR 219's head)
    mkdir DIR/corpus && git archive <main's commit> docs packages/kernel/src \\
        packages/kernel/examples packages/kernel/tests | tar -x -C DIR/corpus
    python3 -I e715_whole.py DIR [commit ingest reads starts serve config]
"""
import json, os, re, shutil, socket, statistics as st, subprocess as sp, sys, time

H = os.path.abspath(sys.argv[1])
B = {k: f"{H}/bin/ikam-{k}" for k in ("main", "e713", "pr")}
C = f"{H}/corpus"
W = f"{H}/work"
DN = sp.DEVNULL
out = {}


def run(b, store, *args):
    t = time.perf_counter()
    r = sp.run([B[b], "--store", store, *args], stdin=DN, stdout=sp.PIPE, stderr=sp.PIPE)
    dt = time.perf_counter() - t
    if r.returncode:
        sys.exit(f"{b} {args}: {r.stderr.decode()[-400:]}")
    return dt, r.stdout.decode() + r.stderr.decode()


def size(d):
    n = b = 0
    for root, _, fs in os.walk(d):
        for f in fs:
            n += 1
            b += os.path.getsize(os.path.join(root, f))
    return n, b


def save():
    prev = json.load(open(f"{H}/results.json")) if os.path.exists(f"{H}/results.json") else {}
    prev.update(out)
    json.dump(prev, open(f"{H}/results.json", "w"), indent=1)


def ms(xs):
    """Median and quartiles, in ms."""
    q = st.quantiles(xs, n=4)
    return [round(x * 1000, 2) for x in (q[0], st.median(xs), q[2])]


def fresh(name):
    p = f"{W}/{name}"
    shutil.rmtree(p, ignore_errors=True)
    os.makedirs(W, exist_ok=True)
    return p


def spec(name, body):
    f = f"{W}/{name}.yaml"
    with open(f, "w") as fh:
        fh.write(f"apiVersion: ikam/v1\nkind: Build\nspec:\n{body}")
    return f


def turns(cases, i):
    return cases if i % 2 == 0 else cases[::-1]


which = sys.argv[2:] or ["commit", "ingest", "reads", "starts", "serve", "config"]
pair = ["main", "pr"]
# mcp.render.tools adds tools to the list and no work at start, so a run
# with it times the reading of settings, not what a setting does.
MCP = "  mcp.render.tools: true\n"

if "commit" in which:
    ts = {b: [] for b in pair}
    for i in range(15):
        for b in turns(pair, i):
            s = fresh(f"c-{b}")
            ts[b].append(run(b, s, "commit", C)[0])
            out.setdefault("commit_store", {})[b] = size(s)
    out["commit_ms"] = {b: ms(ts[b]) for b in pair}
    save()

if "ingest" in which:
    rows = {b: [] for b in pair}
    for i in range(3):
        for b in turns(pair, i):
            s = fresh(f"i-{b}")
            dt, text = run(b, s, "ingest", C)
            m = dict(re.findall(r"(\w+_ms)=(\d+)", text))
            rows[b].append((dt * 1000, *(int(m[k]) for k in ("ingest_ms", "repack_ms", "verify_ms"))))
            out.setdefault("ingest_store", {})[b] = size(s)
    keys = ("wall_ms", "ingest_ms", "repack_ms", "verify_ms")
    out["ingest"] = {b: {k: round(st.median(r[j] for r in rows[b])) for j, k in enumerate(keys)} for b in pair}
    save()

if {"reads", "starts", "serve"} & set(which):
    if not all(os.path.isdir(f"{W}/i-{b}") for b in pair):
        sys.exit("run ingest first")
    # PR 219's store with a config branch: a backup and an mcp object. No
    # serve object: one setting auth.fails needs IKAM_AUTH; db serve reads
    # serve/default through the branch to the shipped one.
    cfg = fresh("i-pr-config")
    shutil.copytree(f"{W}/i-pr", cfg)
    run("pr", cfg, "config", "put", "backup", "default", spec("backup", "  backup.keep: 7\n"))
    run("pr", cfg, "config", "put", "mcp", "default", spec("mcp", MCP))
    out["config_head_bytes"] = os.path.getsize(f"{cfg}/heads/config")
    save()

if "reads" in which:
    cmds = {"ls -r": ["ls", "-r"], "grep": ["grep", "Petri"], "stats": ["stats"], "fsck": ["fsck"]}
    ts = {(c, b): [] for c in cmds for b in pair}
    for i in range(21):
        for c, a in cmds.items():
            for b in turns(pair, i):
                ts[(c, b)].append(run(b, f"{W}/i-{b}", *a)[0])
    out["reads_ms"] = {c: {b: ms(ts[(c, b)]) for b in pair} for c in cmds}
    save()

if "starts" in which:
    # A backup's time follows how many snapshots its destination holds and
    # whether it prunes, not its start, so only mcp is timed.
    mspec = spec("mcp", MCP)
    cases = [
        ("main, no spec", "main", "i-main", False),
        ("main, --spec", "main", "i-main", True),
        ("pr, no config branch", "pr", "i-pr", False),
        ("pr, --spec", "pr", "i-pr", True),
        ("pr, config branch", "pr", "i-pr-config", False),
    ]
    ts = {c[0]: [] for c in cases}
    for i in range(21):
        for name, b, s, with_spec in turns(cases, i):
            ts[name].append(run(b, f"{W}/{s}", "mcp", *(["--spec", mspec] if with_spec else []))[0])
    out["mcp_ms"] = {n: ms(ts[n]) for n in ts}
    save()

if "serve" in which:
    def listen(b, store):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        t = time.perf_counter()
        p = sp.Popen([B[b], "--store", store, "db", "serve", str(port)], stdout=DN, stderr=DN)
        while True:
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.05).close()
                break
            except OSError:
                if p.poll() is not None:
                    sys.exit(f"db serve ({b}) exited {p.returncode}")
                time.sleep(0.0005)
        dt = time.perf_counter() - t
        p.terminate()
        p.wait()
        return dt

    cases = [("main", "main", "i-main"), ("pr, no config branch", "pr", "i-pr"), ("pr, config branch", "pr", "i-pr-config")]
    ts = {c[0]: [] for c in cases}
    for i in range(15):
        for name, b, s in turns(cases, i):
            ts[name].append(listen(b, f"{W}/{s}"))
    out["serve_listen_ms"] = {n: ms(ts[n]) for n in ts}
    save()

if "config" in which:
    # Three config changes into a fresh store, E713 against PR 219.
    bodies = {"backup": "  backup.keep: 7\n", "mcp": MCP, "serve": "  auth.fails.per: 5\n"}
    ts = {b: [] for b in ("e713", "pr")}
    for i in range(15):
        for b in turns(["e713", "pr"], i):
            s = fresh(f"k-{b}")
            sp.run([B[b], "--store", s, "stats"], stdout=DN, stderr=DN)  # opening a store makes it
            for kind, body in bodies.items():
                ts[b].append(run(b, s, "config", "put", kind, "default", spec(kind, body))[0])
    res = {}
    for b in ts:
        s = f"{W}/k-{b}"
        head = f"{s}/heads/config"
        res[b] = {"put_ms": ms(ts[b]), "store": size(s), "head_bytes": os.path.getsize(head) if os.path.exists(head) else 0}
    out["config_put"] = res
    save()

print(json.dumps(out, indent=1))
