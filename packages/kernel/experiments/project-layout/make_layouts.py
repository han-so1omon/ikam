"""E550/E551: lay the business-case fixtures out as projects, as hard links
(nothing is copied or committed). Each layout is a folder of top-level
folders; `layouts.py` ingests each top-level folder as its own store.

    python3 -I make_layouts.py CASES_DIR OUT

CASES_DIR is tests/fixtures/cases (24 cases: 4 sizes by 6 industries).
Images (.png) are left out of every layout but img-*. Writes:
- all/all/<case>/...            one project holding every case (E550, E551 by case)
- percase/<case>/<case>/...     one project per case
- perindustry/<industry>/<case>/...  one per industry (4 cases each)
- persize/<size>/<case>/...     one per size (6 cases each)
- bytype/<ext>/<case>/...       one per file type
- flat/<case>__<path with / as __>   every file in one folder (E551)
- img-all, img-percase          all and percase with the images (E126 again)
"""
import os
import sys

src, out = sys.argv[1], sys.argv[2]
cases = sorted(d for d in os.listdir(src)
               if os.path.isdir(os.path.join(src, d)) and not d.startswith("_"))


def files(case, images):
    for root, _, fs in os.walk(os.path.join(src, case)):
        for f in fs:
            if not images and f.lower().endswith(".png"):
                continue
            p = os.path.join(root, f)
            yield p, os.path.relpath(p, os.path.join(src, case))


def link(a, b):
    b = os.path.join(out, b)
    os.makedirs(os.path.dirname(b), exist_ok=True)
    os.link(a, b)


n = 0
for case in cases:
    size, *rest = case.split("-")
    industry = "-".join(rest[:-1])
    for p, rel in files(case, False):
        link(p, f"percase/{case}/{case}/{rel}")
        link(p, f"perindustry/{industry}/{case}/{rel}")
        link(p, f"persize/{size}/{case}/{rel}")
        link(p, f"all/all/{case}/{rel}")
        ext = os.path.splitext(rel)[1].lstrip(".").lower() or "none"
        link(p, f"bytype/{ext}/{case}/{rel}")
        link(p, f"flat/flat/{case}__" + rel.replace("/", "__"))
        n += 1
    for p, rel in files(case, True):
        link(p, f"img-percase/{case}/{case}/{rel}")
        link(p, f"img-all/all/{case}/{rel}")
print(n, "files,", len(cases), "cases")
