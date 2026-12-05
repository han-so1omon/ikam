"""E720: is the first `ls -r` or `stats` after an ingest or a commit fast
when ingest and commit keep each file's length as they store it?

For each corpus (DIR/<name>, as E716) and each build (DIR/bin/ikam-e719,
the build before, and DIR/bin/ikam, this change), ROUNDS rounds with the
builds' order alternated, both at the shipped default (`read.sizes: kept`):
ingest into a new store, then on two copies of it the first `ls -r` and the
first `stats`; and `commit` into another new store, then its first `ls -r`.
Wall time of each; whether each first output, and the input bytes ingest
prints, equal what `--sizes read` (every file unpacked) gives on the same
store; and the kept file's lines after ingest and after commit.

    python3 -I e720_ingest.py DIR ROUNDS corpus-s corpus corpus-l > e720.json
"""
import json, os, re, shutil, statistics as st, subprocess as sp, sys, time

H, R, NAMES = os.path.abspath(sys.argv[1]), int(sys.argv[2]), sys.argv[3:]
BUILDS = {"before": f"{H}/bin/ikam-e719", "after": f"{H}/bin/ikam"}
W = f"{H}/e720"


def timed(ikam, store, *args):
    t = time.perf_counter()
    out = sp.run([ikam, "--store", store, *args], capture_output=True, check=True).stdout
    return (time.perf_counter() - t) * 1000, out


def unpacked(store, *args):
    return sp.run([BUILDS["after"], "--store", store, "--sizes", "read", *args], capture_output=True, check=True).stdout


def kept_lines(store):
    p = f"{store}/cache/sizes"
    return open(p).read().count("\n") if os.path.exists(p) else 0


def one(ikam, src):
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    s, s2, c = f"{W}/s", f"{W}/s2", f"{W}/c"
    row = {}
    row["ingest"], out = timed(ikam, s, "ingest", src)
    row["kept after ingest"] = kept_lines(s)
    shutil.copytree(s, s2, symlinks=True)
    row["first ls -r"], ls = timed(ikam, s, "ls", "-r")
    row["first stats"], stats = timed(ikam, s2, "stats")
    want = unpacked(s, "stats")
    printed = re.search(rb"input_bytes=(\d+)", out).group(1)
    row["same"] = {
        "first ls -r": ls == unpacked(s, "ls", "-r"),
        "first stats": stats == want,
        "ingest input_bytes": printed == re.search(rb"input_bytes=(\d+)", want).group(1),
    }
    row["commit"], _ = timed(ikam, c, "commit", src)
    row["kept after commit"] = kept_lines(c)
    row["first ls -r after commit"], ls = timed(ikam, c, "ls", "-r")
    row["same"]["first ls -r after commit"] = ls == unpacked(c, "ls", "-r")
    return row


out = {}
for name in NAMES:
    rows = {b: [] for b in BUILDS}
    for i in range(R):
        for b in (list(BUILDS) if i % 2 == 0 else list(BUILDS)[::-1]):
            rows[b].append(one(BUILDS[b], f"{H}/{name}"))
    res = {}
    for b, rs in rows.items():
        res[b] = {k: round(st.median(r[k] for r in rs), 1) for k in rs[0] if k != "same" and not k.startswith("kept")}
        res[b] |= {k: sorted({r[k] for r in rs}) for k in rs[0] if k.startswith("kept")}
        res[b]["same"] = {k: all(r["same"][k] for r in rs) for k in rs[0]["same"]}
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)
shutil.rmtree(W, ignore_errors=True)
print(json.dumps(out, indent=1))
