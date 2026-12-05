#!/usr/bin/env python3
"""E660: the ikam-search task's solution and check run directly on the host,
with no container, to compare with a Harbor trial.

    python3 -I host_run.py IKAM_BIN CORPUS WORK_DIR [RUNS]

Each run commits CORPUS to a fresh store under WORK_DIR, searches "Petri",
and compares the file names with a scan (grep -rli), as tests/test.sh does.
Prints one JSON line a run and a summary line.
"""
import json, os, subprocess, sys, time

b, corpus, work = sys.argv[1:4]
runs = int(sys.argv[4]) if len(sys.argv) > 4 else 5
gold = sorted({os.path.basename(p) for p in subprocess.run(
    ["grep", "-rli", "petri", corpus], capture_output=True, text=True).stdout.split()})
ms = []
for i in range(runs):
    st = os.path.join(work, f"store-{i}")
    t = time.perf_counter()
    subprocess.run([b, "--store", st, "commit", corpus], check=True, capture_output=True)
    out = subprocess.run([b, "--store", st, "search", "Petri"], check=True, capture_output=True, text=True).stdout
    got = sorted({os.path.basename(l.split(" (")[0]) for l in out.splitlines() if l and not l.startswith(" ")})
    ms.append((time.perf_counter() - t) * 1e3)
    hit = len(set(got) & set(gold))
    print(json.dumps({"run": i, "ms": round(ms[-1], 1), "gold": len(gold), "answered": len(got),
                      "recall": hit / len(gold) if gold else 0, "precision": hit / len(got) if got else 0}))
print(json.dumps({"_summary": True, "runs": runs, "median_ms": round(sorted(ms)[len(ms) // 2], 1)}))
