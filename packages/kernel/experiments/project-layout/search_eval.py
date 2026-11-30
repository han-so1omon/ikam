"""Known-item search through `ikam mcp`: each query is a project's summary,
its answer the project's README. Scores `rank` (files) and `passages`.

    python3 -I search_eval.py IKAM STORE QUERIES_TSV NAMING N [MCP_FLAG ...]

NAMING: desc (t/<slug>.md), opaque (t/<hash>.md), copies (t/<slug>/vK.md,
any version counts), hist (t/<slug>.md, only projects with versions).
Prints one JSON line."""
import json, os, re, statistics, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcpc import Mcp

ikam, store, qpath, naming, n = sys.argv[1:6]
flags = sys.argv[6:]
qs = []
for line in open(qpath):
    s, h, nv, summary = line.rstrip("\n").split("\t", 3)
    if naming in ("copies", "hist") and int(nv) == 0:
        continue
    qs.append((s, h, summary))
qs = qs[: int(n)]
RANK = re.compile(r"^\d+\. (\S+) \(score ")
PASS = re.compile(r"^(\S+?)(?: \(.*\))? line \d+ \(score ")


def project(path):
    parts = path.split("/")
    if naming == "copies":
        return parts[-2]
    return parts[-1].removesuffix(".md")


m = Mcp(ikam, store, ["--rank-files", "--passage-index", *flags])
res = {"rank": [], "passages": []}
distinct, latest_first, times = [], 0, {"rank": [], "passages": []}
for s, h, summary in qs:
    want = h if naming == "opaque" else s
    t = time.perf_counter()
    out = m.call("rank", query=summary, k=10, passages=0)
    times["rank"].append(time.perf_counter() - t)
    paths = [mm.group(1) for l in out.splitlines() if (mm := RANK.match(l))]
    projs = [project(p) for p in paths]
    res["rank"].append(projs.index(want) + 1 if want in projs else 0)
    distinct.append(len(set(projs)))
    if naming == "copies" and projs and projs[0] == want:
        latest_first += paths[0] == max(
            (p for p in paths if project(p) == want), key=lambda p: int(p.rsplit("/v", 1)[1][:-3]))
    t = time.perf_counter()
    out = m.call("passages", question=summary, k=10)
    times["passages"].append(time.perf_counter() - t)
    files = []
    for l in out.splitlines():
        if (mm := PASS.match(l)) and project(mm.group(1)) not in files:
            files.append(project(mm.group(1)))
    res["passages"].append(files.index(want) + 1 if want in files else 0)
m.close()


def summary_of(r):
    return {"r@1": round(sum(1 for x in r if x == 1) / len(r), 4),
            "r@10": round(sum(1 for x in r if x) / len(r), 4),
            "mrr": round(sum(1 / x for x in r if x) / len(r), 4)}


print(json.dumps({"store": os.path.basename(store), "naming": naming, "flags": flags,
                  "queries": len(qs),
                  "rank": summary_of(res["rank"]), "passages": summary_of(res["passages"]),
                  "rank_distinct_projects_top10": round(statistics.mean(distinct), 2),
                  "copies_latest_first": latest_first,
                  "ms_p50": {k: round(statistics.median(v) * 1e3, 2) for k, v in times.items()}}),
      flush=True)
