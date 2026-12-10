"""E722: what do trees stored with whole ids (`read.trees: whole`) cost and
save against short ones (`short`, the default until E723)?

For each corpus (DIR/<name>, as E716), with DIR/bin/ikam (this change):
ROUNDS rounds, the two settings' order alternated, of `ingest` into a new
store with `--trees short` and with `--trees whole`; then, on the last two
stores, ROUNDS rounds of `ls -r`, `ls` and `stats` on each, after one untimed
run of each. Wall time (median, ms); whether `ls -r` and `ls` give the same
output on both stores; each store's stored bytes and trees (objects and
bytes); under strace if it is installed, the calls that open a file and that
read a folder in one `ls -r`. Then, on a copy of the short store, `--trees
whole repack` and `--trees short repack` (E722 ran a plain `repack`, short by
default then): the trees after each, and whether `ls -r` still gives the same
output.

    python3 -I e722_trees.py DIR ROUNDS corpus-s corpus corpus-l > e722.json
"""
import json, os, re, shutil, statistics as st, subprocess as sp, sys, time

H, R, NAMES = os.path.abspath(sys.argv[1]), int(sys.argv[2]), sys.argv[3:]
IKAM = f"{H}/bin/ikam"
W = f"{H}/e722"
FORMS = ["short", "whole"]
CASES = {"ls -r": ["ls", "-r"], "ls": ["ls"], "stats": ["stats"]}


def run(store, *args):
    t = time.perf_counter()
    out = sp.run([IKAM, "--store", store, *args], capture_output=True, check=True).stdout
    return (time.perf_counter() - t) * 1000, out


def calls(store, args):
    if not shutil.which("strace"):
        return None
    err = sp.run(["strace", "-c", "-f", IKAM, "--store", store, *args], capture_output=True, check=True).stderr
    # Rows: % time, seconds, usecs/call, calls, [errors,] syscall.
    n = {t[-1]: int(t[3]) for t in map(str.split, err.decode().splitlines()) if len(t) in (5, 6) and t[3].isdigit()}
    return {"open": n.get("openat", 0), "folder reads": n.get("getdents64", 0)}


def sizes(store):
    out = run(store, "stats")[1].decode()
    m = re.search(r"^tree\s+(\d+) objects\s+(\d+) bytes", out, re.M)
    return {
        "stored bytes": int(re.search(r"stored_bytes=(\d+)", out).group(1)),
        "trees": int(m.group(1)),
        "tree bytes": int(m.group(2)),
    }


out = {}
for name in NAMES:
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    src = f"{H}/{name}"
    ingest = {f: [] for f in FORMS}
    for i in range(R):
        for f in (FORMS if i % 2 == 0 else FORMS[::-1]):
            shutil.rmtree(f"{W}/{f}", ignore_errors=True)
            ingest[f].append(run(f"{W}/{f}", "--trees", f, "ingest", src)[0])
    res = {f: {"ingest": round(st.median(ingest[f]), 1)} for f in FORMS}
    outs = {f: {c: run(f"{W}/{f}", *a)[1] for c, a in CASES.items()} for f in FORMS}
    times = {f: {c: [] for c in CASES} for f in FORMS}
    for i in range(R):
        for f in (FORMS if i % 2 == 0 else FORMS[::-1]):
            for c, a in CASES.items():
                ms, got = run(f"{W}/{f}", *a)
                times[f][c].append(ms)
                assert got == outs[f][c], (name, f, c)
    for f in FORMS:
        res[f] |= {c: round(st.median(v), 1) for c, v in times[f].items()}
        res[f] |= sizes(f"{W}/{f}")
        res[f]["calls, ls -r"] = calls(f"{W}/{f}", CASES["ls -r"])
    res["same"] = {c: outs["short"][c] == outs["whole"][c] for c in ("ls -r", "ls")}
    # A store moved from one form to the other by repack, and back.
    moved = f"{W}/moved"
    shutil.copytree(f"{W}/short", moved, symlinks=True)
    steps = {}
    for step, args in (("--trees whole repack", ["--trees", "whole", "repack"]), ("--trees short repack", ["--trees", "short", "repack"])):
        run(moved, *args)
        steps[step] = sizes(moved) | {"same ls -r": run(moved, "ls", "-r")[1] == outs["short"]["ls -r"]}
    res["repack"] = steps
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)
shutil.rmtree(W, ignore_errors=True)
print(json.dumps(out, indent=1))
