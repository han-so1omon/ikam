"""E717: does decoding each group once per command make ikam's reads faster?

On the stores E716 ingested (DIR/work/<name>), each read command with the
group cache off and on (`--group-cache 0` and `--group-cache BYTES`),
alternated, 9 runs each: wall, user and system time, peak memory, and the
distinct outputs each way. Every output with the cache on must be one the
command also gave with it off (`grep` gives one of two outputs run to run on
main too, cache or none, so equal hashes alone would not do). Then single reads,
`cat main:PATH` for 40 files spread over the store, 5 runs each way: a
member read alone decodes its whole group when the cache is on, where it
decoded the group only up to itself.

    python3 -I e717_groups.py DIR corpus-s corpus corpus-l > e717.json
"""
import hashlib, json, os, statistics as st, subprocess as sp, sys, time

H = os.path.abspath(sys.argv[1])
IKAM = f"{H}/bin/ikam"
ON = str(64 << 20)
CMDS = {"ls -r": ["ls", "-r"], "stats": ["stats"], "grep": ["grep", "Petri"], "fsck": ["fsck"]}


def run(store, cache, args):
    t = time.perf_counter()
    p = sp.Popen([IKAM, "--store", store, "--group-cache", cache, *args], stdout=sp.PIPE, stderr=sp.DEVNULL)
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
        rows = {"0": [], ON: []}
        for i in range(9):
            for cache in (["0", ON] if i % 2 == 0 else [ON, "0"]):
                rows[cache].append(run(store, cache, a))
        off, on = {r[4] for r in rows["0"]}, {r[4] for r in rows[ON]}
        res[c] = {
            k: {"wall": med(rows[x], 0), "user": med(rows[x], 1), "sys": med(rows[x], 2), "max_rss_mb": med(rows[x], 3)}
            for k, x in (("off", "0"), ("on", ON))
        }
        res[c]["outputs"] = {"off": len(off), "on": len(on), "on_within_off": on <= off}
    listing = sp.run([IKAM, "--store", store, "ls", "-r"], capture_output=True, text=True, check=True).stdout
    paths = [l.split(None, 1)[1] for l in listing.splitlines()]
    sample = paths[:: max(1, len(paths) // 40)][:40]
    ratios = []
    for p in sample:
        t = {"0": [], ON: []}
        for i in range(5):
            for cache in (["0", ON] if i % 2 == 0 else [ON, "0"]):
                t[cache].append(run(store, cache, ["cat", f"main:{p}"])[0])
        ratios.append((st.median(t[ON]) / st.median(t["0"]), st.median(t["0"]), st.median(t[ON])))
    res["cat one file"] = {
        "files": len(sample),
        "off_ms_median": round(st.median(r[1] for r in ratios), 2),
        "on_ms_median": round(st.median(r[2] for r in ratios), 2),
        "on_over_off": {"median": round(st.median(r[0] for r in ratios), 3), "max": round(max(r[0] for r in ratios), 3)},
    }
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)

print(json.dumps(out, indent=1))
