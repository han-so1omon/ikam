"""E716: where do ikam's read commands spend their time, and how does it grow?

For each ingested store: wall, user and system time of ls, ls -r, stats,
grep and fsck (median of 9), and what reading every group member decodes:
each member entry ("S", group prefix, start, length) is read by decoding
its group from the start to the member's end, so one read of every member
decodes the sum of (start + length) against the sum of lengths.

DIR holds bin/ikam (the build under test) and one corpus directory per
size; the script ingests each into DIR/work/<name> and writes DIR/e716.json.

    python3 -I e716_reads.py DIR corpus-s corpus corpus-l

Where the instructions go (decode, groups, listings) comes from
valgrind --tool=callgrind --collect-systime=nsec on the same commands.
"""
import json, os, re, statistics as st, subprocess as sp, sys, time
from collections import defaultdict

H = os.path.abspath(sys.argv[1])
IKAM = f"{H}/bin/ikam"
CMDS = {"ls": ["ls"], "ls -r": ["ls", "-r"], "stats": ["stats"], "grep": ["grep", "Petri"], "fsck": ["fsck"]}


def varint(b, i):
    n = s = 0
    while True:
        x = b[i]
        i += 1
        n |= (x & 0x7F) << s
        s += 7
        if x < 0x80:
            return n, i


def groups(store):
    """Members, groups, member bytes, and bytes decoded to read every member once."""
    g = defaultdict(list)
    objects = 0
    for d, _, fs in os.walk(f"{store}/objects"):
        for f in fs:
            objects += 1
            with open(os.path.join(d, f), "rb") as fh:
                b = fh.read()
            if b[:1] == b"S":
                start, i = varint(b, 9)  # "S", 8-byte group prefix
                length, _ = varint(b, i)
                g[b[1:9]].append((start, length))
    members = [m for ms in g.values() for m in ms]
    return {
        "objects": objects,
        "members": len(members),
        "groups": len(g),
        "member_bytes": sum(l for _, l in members),
        "decoded_bytes": sum(s + l for s, l in members),
    }


def timed(store, args):
    rows = []
    for _ in range(9):
        t = time.perf_counter()
        p = sp.Popen([IKAM, "--store", store, *args], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        _, status, ru = os.wait4(p.pid, 0)
        if status:
            sys.exit(f"{args} failed on {store}")
        rows.append(((time.perf_counter() - t) * 1000, ru.ru_utime * 1000, ru.ru_stime * 1000))
    return {k: round(st.median(r[j] for r in rows), 1) for j, k in enumerate(("wall", "user", "sys"))}


out = {}
for name in sys.argv[2:]:
    store = f"{H}/work/{name}"
    if not os.path.isdir(store):
        r = sp.run([IKAM, "--store", store, "ingest", f"{H}/{name}"], capture_output=True, text=True, check=True)
        out.setdefault("ingest", {})[name] = dict(re.findall(r"(\w+)=(\d+)", r.stdout))
    out[name] = {"store": groups(store), "ms": {c: timed(store, a) for c, a in CMDS.items()}}
    print(name, json.dumps(out[name]), flush=True)

with open(f"{H}/e716.json", "w") as fh:
    json.dump(out, fh, indent=1)
