"""E530: a fresh sample of PyPI READMEs and known-item queries, in E338's
layout (docs.tsv: key TAB text with newlines as \\x1e; queries.tsv: five
columns, the query text last), for `examples/bm25_prune.rs`.

    python3 readmes.py OUT [ROWS]

Each query is a package's own summary (its known item is that package).
Nothing here is committed but this script: the sample is drawn fresh, so
two runs differ as PyPI does.
"""

import json
import os
import random
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor


def get(url, accept="application/json"):
    req = urllib.request.Request(url, headers={"Accept": accept})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def one(name):
    try:
        info = get(f"https://pypi.org/pypi/{name}/json")["info"]
    except Exception:
        return None
    text = (info.get("description") or "").strip()
    summary = (info.get("summary") or "").strip()
    if len(text) < 300 or len(summary.split()) < 3:
        return None
    return name, text, summary


def main():
    out = sys.argv[1]
    rows = int(sys.argv[2]) if len(sys.argv) > 2 else 20000
    names = [
        p["name"]
        for p in get("https://pypi.org/simple/", "application/vnd.pypi.simple.v1+json")[
            "projects"
        ]
    ]
    rng = random.Random(530)
    rng.shuffle(names)
    os.makedirs(out, exist_ok=True)
    got = []
    with ThreadPoolExecutor(64) as pool:
        for start in range(0, len(names), 4000):
            got += [r for r in pool.map(one, names[start : start + 4000]) if r]
            print(len(got), "rows", file=sys.stderr)
            if len(got) >= rows:
                break
    got = got[:rows]
    clean = lambda s: s.replace("\t", " ").replace("\r", "").replace("\n", "\x1e")
    with open(f"{out}/docs.tsv", "w") as f:
        for i, (name, text, _) in enumerate(got):
            f.write(f"{i:06d}\t{clean(text)}\n")
    with open(f"{out}/queries.tsv", "w") as f:
        for i, (_, _, summary) in enumerate(got):
            if i % 10 == 0:
                f.write(f"q{i:06d}\tknown\t{i:06d}\t-\t{clean(summary)}\n")


if __name__ == "__main__":
    main()
