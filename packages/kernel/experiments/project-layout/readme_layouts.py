"""Lay out PyPI READMEs (fetch_pypi.py's JSONL) as folders for the layout
experiments. Nothing is committed; OUT is scratch.

    python3 -I readme_layouts.py READMES_JSONL OUT

Writes:
- OUT/desc/t/<slug>.md and OUT/opaque/t/<hash>.md: every kept README, once
  under a name that says what it is (the project's name) and once under a
  name that does not (8 hex digits of a hash of the name);
- OUT/hist/v1 .. v6/t/<slug>.md: the projects with 3 or more releases'
  READMEs, version k of each (a project with fewer versions keeps its last);
- OUT/hist-copies/t/<slug>/v<k>.md: the same versions side by side;
- OUT/hist-latest/t/<slug>.md: only the newest;
- OUT/queries.tsv: slug, hashed name, number of versions, summary.
"""
import hashlib, json, os, re, sys

src, out = sys.argv[1], sys.argv[2]


def slug(name):
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


def put(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


seen = set()
os.makedirs(out, exist_ok=True)
with open(os.path.join(out, "queries.tsv"), "w") as q:
    for line in open(src):
        p = json.loads(line)
        s = slug(p["name"])
        if not s or s in seen:
            continue
        seen.add(s)
        h = hashlib.blake2b(s.encode(), digest_size=4).hexdigest()
        put(f"{out}/desc/t/{s}.md", p["description"])
        put(f"{out}/opaque/t/{h}.md", p["description"])
        vs = [v["description"] for v in p.get("history", []) if v.get("description")]
        if len(vs) >= 3:
            for k in range(6):
                put(f"{out}/hist/v{k + 1}/t/{s}.md", vs[min(k, len(vs) - 1)])
            for k, text in enumerate(vs):
                put(f"{out}/hist-copies/t/{s}/v{k + 1}.md", text)
            put(f"{out}/hist-latest/t/{s}.md", vs[-1])
        summary = " ".join(p["summary"].split())
        q.write(f"{s}\t{h}\t{len(vs) if len(vs) >= 3 else 0}\t{summary}\n")
print(len(seen))
