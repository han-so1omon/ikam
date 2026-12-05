"""E719: do ls -r and stats get faster when they take lengths from what the
store records instead of unpacking every file?

On the stores E716 ingested (DIR/work/<name>), `ls -r` and `stats` with each
`--sizes` mode, the order rotated each round, 9 rounds: `read` unpacks every
file (as before E719); `recorded` takes a group member's length from its
entry and a concat's from its arguments; `kept first` is `kept` with the
store's `cache/sizes` removed before the run, so it works out every length
and writes the file; `kept` is a run with the file in place. Wall, user and
system time, peak memory, and whether every output equals `read`'s. Then the
file's lines and bytes.

    python3 -I e719_sizes.py DIR corpus-s corpus corpus-l > e719.json
"""
import hashlib, json, os, statistics as st, subprocess as sp, sys, time

H = os.path.abspath(sys.argv[1])
IKAM = f"{H}/bin/ikam"
CMDS = {"ls -r": ["ls", "-r"], "stats": ["stats"]}
MODES = ["read", "recorded", "kept first", "kept"]


def run(store, mode, args):
    kept = f"{store}/cache/sizes"
    if mode == "kept first" and os.path.exists(kept):
        os.remove(kept)
    flag = mode.split()[0]
    t = time.perf_counter()
    p = sp.Popen([IKAM, "--store", store, "--sizes", flag, *args], stdout=sp.PIPE, stderr=sp.DEVNULL)
    out = p.stdout.read()
    _, status, ru = os.wait4(p.pid, 0)
    if status:
        sys.exit(f"{args} failed on {store}")
    wall = (time.perf_counter() - t) * 1000
    return wall, ru.ru_utime * 1000, ru.ru_stime * 1000, ru.ru_maxrss / 1024, hashlib.sha256(out).hexdigest()


def med(rows, j):
    return round(st.median(r[j] for r in rows), 1)


out = {}
for name in sys.argv[2:]:
    store = f"{H}/work/{name}"
    res = {}
    for c, a in CMDS.items():
        rows = {m: [] for m in MODES}
        for i in range(9):
            order = MODES[i % 4:] + MODES[: i % 4]
            # `kept` needs the file: after `kept first` in the round, or
            # from the round before.
            if i == 0:
                run(store, "kept first", a)
            for m in order:
                rows[m].append(run(store, m, a))
        base = {r[4] for r in rows["read"]}
        res[c] = {m: {"wall": med(rows[m], 0), "user": med(rows[m], 1), "sys": med(rows[m], 2), "max_rss_mb": med(rows[m], 3)} for m in MODES}
        res[c]["outputs"] = {m: {r[4] for r in rows[m]} == base for m in MODES} | {"read_distinct": len(base)}
    kept = open(f"{store}/cache/sizes", "rb").read()
    res["cache/sizes"] = {"lines": kept.count(b"\n"), "bytes": len(kept)}
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)

print(json.dumps(out, indent=1))
