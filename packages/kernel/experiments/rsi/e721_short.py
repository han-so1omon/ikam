"""E721: why is listing a store slower after an ingest than after a commit,
and how much faster are reads when a tree's short ids are looked up in the
ledger's listing in memory rather than with one folder scan each?

For each corpus (DIR/<name>, as E716): ingest it into one new store and
commit it into another, with DIR/bin/ikam. Then ROUNDS rounds, the builds'
order alternated, of DIR/bin/ikam-e720 (the build before) and DIR/bin/ikam
(this change): `ls -r`, `ls` and `stats` on the ingested store and `ls -r`
on the committed one, after one untimed run of each. Wall time of each
(median, ms); whether every output equals the build before's; under strace
if it is installed, the calls that open a file and that read a folder in
one `ls -r`; and the ingested store's trees (objects and stored bytes).

If DIR/bin/ikam-full exists (a probe, not this change: this branch with the
`b'T' if abbreviate` arm of `encode_object_with` in src/dict.rs never
taken, so trees keep whole ids), the corpus is also ingested with it, and
that store's `ls -r` timed with DIR/bin/ikam, with its trees.

    python3 -I e721_short.py DIR ROUNDS corpus-s corpus corpus-l > e721.json
"""
import json, os, re, shutil, statistics as st, subprocess as sp, sys, time

H, R, NAMES = os.path.abspath(sys.argv[1]), int(sys.argv[2]), sys.argv[3:]
BUILDS = {"before": f"{H}/bin/ikam-e720", "after": f"{H}/bin/ikam"}
FULL = f"{H}/bin/ikam-full"
W = f"{H}/e721"
CASES = {"ls -r": ("ing", ["ls", "-r"]), "ls": ("ing", ["ls"]), "stats": ("ing", ["stats"]),
         "ls -r after commit": ("com", ["ls", "-r"])}


def run(ikam, store, args):
    t = time.perf_counter()
    out = sp.run([ikam, "--store", store, *args], capture_output=True, check=True).stdout
    return (time.perf_counter() - t) * 1000, out


def calls(ikam, store, args):
    if not shutil.which("strace"):
        return None
    err = sp.run(["strace", "-c", "-f", ikam, "--store", store, *args], capture_output=True, check=True).stderr
    # Rows: % time, seconds, usecs/call, calls, [errors,] syscall.
    n = {t[-1]: int(t[3]) for t in map(str.split, err.decode().splitlines()) if len(t) in (5, 6) and t[3].isdigit()}
    return {"open": n.get("openat", 0), "folder reads": n.get("getdents64", 0)}


def tree_bytes(store):
    out = run(BUILDS["after"], store, ["stats"])[1].decode()
    m = re.search(r"^tree\s+(\d+) objects\s+(\d+) bytes", out, re.M)
    return {"objects": int(m.group(1)), "bytes": int(m.group(2))}


out = {}
for name in NAMES:
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    run(BUILDS["after"], f"{W}/ing", ["ingest", f"{H}/{name}"])
    run(BUILDS["after"], f"{W}/com", ["commit", f"{H}/{name}"])
    times = {b: {c: [] for c in CASES} for b in BUILDS}
    outs = {b: {} for b in BUILDS}
    for b, ikam in BUILDS.items():
        for c, (store, args) in CASES.items():
            outs[b][c] = run(ikam, f"{W}/{store}", args)[1]
    for i in range(R):
        for b in (list(BUILDS) if i % 2 == 0 else list(BUILDS)[::-1]):
            for c, (store, args) in CASES.items():
                ms, got = run(BUILDS[b], f"{W}/{store}", args)
                times[b][c].append(ms)
                assert got == outs[b][c], (name, b, c)
    res = {b: {c: round(st.median(v), 1) for c, v in times[b].items()} for b in BUILDS}
    res["same"] = all(outs["before"][c] == outs["after"][c] for c in CASES)
    res["calls, ls -r"] = {b: calls(BUILDS[b], f"{W}/ing", ["ls", "-r"]) for b in BUILDS}
    res["trees"] = tree_bytes(f"{W}/ing")
    if os.path.exists(FULL):
        run(FULL, f"{W}/full", ["ingest", f"{H}/{name}"])
        run(BUILDS["after"], f"{W}/full", ["ls", "-r"])
        full = [run(BUILDS["after"], f"{W}/full", ["ls", "-r"]) for _ in range(R)]
        res["whole-id trees"] = {
            "ls -r": round(st.median(ms for ms, _ in full), 1),
            "same": full[0][1] == outs["after"]["ls -r"],
            "trees": tree_bytes(f"{W}/full"),
            "calls, ls -r": calls(BUILDS["after"], f"{W}/full", ["ls", "-r"]),
        }
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)
shutil.rmtree(W, ignore_errors=True)
print(json.dumps(out, indent=1))
