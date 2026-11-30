"""E553: can an agent find a file by asking for what its name says? Each
distinct file name (its stem, as words) in a store is a query; the answer
is every file with that stem. Scores `rank` and `passages` through
`ikam mcp --rank-files --passage-index` [MCP_FLAG ...].

    python3 -I name_eval.py IKAM STORE [MCP_FLAG ...]

Prints one JSON line: queries, the share whose first hit has the asked
name (hit@1), and the share of the asked files in the top 10 (recall@10,
of at most 10)."""
import json, os, re, statistics, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcpc import Mcp

ikam, store = sys.argv[1:3]
flags = sys.argv[3:]
m = Mcp(ikam, store, ["--rank-files", "--passage-index", *flags])
RANK = re.compile(r"^\d+\. (\S+) \(score ")
PASS = re.compile(r"^(\S+?)(?: \(.*\))? line \d+ \(score ")
ls = subprocess.run([ikam, "--store", store, "ls", "-r"], capture_output=True, text=True, check=True)
paths = [l.split(None, 1)[1] for l in ls.stdout.splitlines() if l.strip()]


def stem(p):
    return os.path.splitext(os.path.basename(p))[0]


by = {}
for p in paths:
    words = [w for w in re.split(r"[^A-Za-z0-9]+", stem(p)) if w]
    if len(words) >= 2:
        by.setdefault(" ".join(words).lower(), set()).add(p)
res = {"rank": [], "passages": []}
times = []
for q, want in sorted(by.items()):
    t = time.perf_counter()
    got = [mm.group(1) for l in m.call("rank", query=q, k=10, passages=0).splitlines()
           if (mm := RANK.match(l))]
    times.append(time.perf_counter() - t)
    res["rank"].append((bool(got) and got[0] in want, len(set(got) & want) / min(10, len(want))))
    files = []
    for l in m.call("passages", question=q, k=30).splitlines():
        if (mm := PASS.match(l)) and mm.group(1) not in files:
            files.append(mm.group(1))
    files = files[:10]
    res["passages"].append((bool(files) and files[0] in want, len(set(files) & want) / min(10, len(want))))
m.close()
print(json.dumps({"store": store.rstrip("/").split("/")[-2:], "flags": flags, "files": len(paths),
                  "queries": len(by),
                  **{k: {"hit@1": round(sum(a for a, _ in v) / len(v), 4),
                         "recall@10": round(statistics.mean(b for _, b in v), 4)} for k, v in res.items()},
                  "rank_ms_p50": round(statistics.median(times) * 1e3, 2)}), flush=True)
