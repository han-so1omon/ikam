"""E535: a fresh sample of OSI-licensed PyPI projects and three judged
tasks over their READMEs, for `examples/fusion_methods.rs`.

    python3 -I pypi.py OUT [ROWS]

Writes OUT/docs.tsv (key TAB the README, newlines as U+001E; paragraphs
holding the project's own summary left out, as E259 did) and
OUT/queries.tsv (task TAB id TAB split TAB relevant keys, comma TAB
text). The tasks, judged from the data's structure as E258 and E259's:

- known: a project's summary finds its README (1,000 projects);
- topic: a Trove "Topic ::" classifier finds the projects tagged with it
  (classifiers held by 5 to 300 projects);
- framework: a "Framework :: X" classifier's first level finds the
  projects tagged with it (5 to 300 projects).

A query's split (dev or test) follows a hash of its id, so tuning on dev
and scoring on test never share a query. Nothing here is committed but
this script: the sample is drawn fresh from PyPI's JSON API, so two runs
differ as PyPI does.
"""

import hashlib
import json
import os
import random
import re
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor

SEED = 535


def get(url, accept="application/json"):
    req = urllib.request.Request(url, headers={"Accept": accept})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def norm(s):
    return re.sub(r"\s+", " ", s).strip()


def one(name):
    try:
        info = get(f"https://pypi.org/pypi/{name}/json")["info"]
    except Exception:
        return None
    cls = info.get("classifiers") or []
    if not any(c.startswith("License :: OSI Approved") for c in cls):
        return None
    summary = norm(info.get("summary") or "")
    desc = (info.get("description") or "").replace("\r\n", "\n")
    if len(desc) < 300 or len(summary.split()) < 3:
        return None
    paras = []
    for p in re.split(r"\n\s*\n", desc):
        p = norm(p)
        if p and summary.lower() not in p.lower():
            paras.append(p[:4000])
    if len(paras) < 2:
        return None
    return info["name"], summary, paras[:300], cls


def split(qid):
    return "dev" if hashlib.sha1(qid.encode()).digest()[0] % 2 == 0 else "test"


def main():
    out = sys.argv[1]
    rows = int(sys.argv[2]) if len(sys.argv) > 2 else 12000
    names = [
        p["name"]
        for p in get("https://pypi.org/simple/", "application/vnd.pypi.simple.v1+json")["projects"]
    ]
    rng = random.Random(SEED)
    rng.shuffle(names)
    os.makedirs(out, exist_ok=True)
    got, seen = [], set()
    with ThreadPoolExecutor(64) as pool:
        for start in range(0, len(names), 4000):
            for r in pool.map(one, names[start : start + 4000]):
                if r:
                    key = "d/" + re.sub(r"[^a-z0-9]+", "-", r[0].lower())
                    if key not in seen:
                        seen.add(key)
                        got.append((key,) + r[1:])
            print(len(got), "rows", file=sys.stderr)
            if len(got) >= rows:
                break
    got = sorted(got[:rows])
    clean = lambda s: s.replace("\t", " ").replace("\n", " ")
    with open(f"{out}/docs.tsv", "w", encoding="utf-8") as f:
        for key, _, paras, _ in got:
            f.write(f"{key}\t{chr(0x1e).join(clean(p) for p in paras)}\n")
    qs = []
    for key, summary, _, _ in random.Random(SEED + 1).sample(got, min(1000, len(got))):
        qid = "k/" + key[2:]
        qs.append(("known", qid, split(qid), [key], summary))
    for task, pat in (("topic", "Topic :: "), ("framework", "Framework :: ")):
        tagged = {}
        for key, _, _, cls in got:
            for c in cls:
                if not c.startswith(pat):
                    continue
                c = c if task == "topic" else " :: ".join(c.split(" :: ")[:2])
                tagged.setdefault(c, set()).add(key)
        for c, keys in sorted(tagged.items()):
            if 5 <= len(keys) <= 300:
                qid = task[0] + "/" + hashlib.sha1(c.encode()).hexdigest()[:10]
                text = norm(re.sub(r"[:/]+", " ", c[len(pat):]))
                qs.append((task, qid, split(qid), sorted(keys), text))
    with open(f"{out}/queries.tsv", "w", encoding="utf-8") as f:
        for task, qid, sp, keys, text in qs:
            f.write(f"{task}\t{qid}\t{sp}\t{','.join(keys)}\t{clean(text)}\n")
    by = {}
    for q in qs:
        by.setdefault((q[0], q[2]), 0)
        by[(q[0], q[2])] += 1
    print("docs", len(got), "queries", sorted(by.items()), file=sys.stderr)


if __name__ == "__main__":
    main()
