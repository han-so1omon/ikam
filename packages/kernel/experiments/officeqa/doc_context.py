#!/usr/bin/env python3
"""E501: a context table for a search build spec (`rows.context`): each
document's file name and the first line of its first page, to be indexed
with every page of the document.

    python3 -I doc_context.py DATA_DIR OUT.tsv [--chars N]

DATA_DIR comes from prepare.py (pages.tsv, `stem/page<TAB>text`, newlines
as U+001E). Writes one line a document, `p/STEM/<TAB>TEXT`: the stem with
`_` and `-` as spaces, then the first non-empty line of its lowest-numbered
page, cut to N characters (default 120). A row `p/STEM/PAGE` (as
officeqa_bench.py stores pages) takes it as its context. The table is made
from the dataset, so it stays beside the data and is never committed.
"""
import os
import sys

RS = "\x1e"


def main():
    args = sys.argv[1:]
    chars = 120
    if "--chars" in args:
        i = args.index("--chars")
        chars = int(args[i + 1])
        del args[i:i + 2]
    if len(args) != 2:
        raise SystemExit(__doc__)
    data, out = args
    first = {}
    for line in open(os.path.join(data, "pages.tsv"), encoding="utf-8"):
        key, text = line.rstrip("\n").split("\t", 1)
        stem, page = key.rsplit("/", 1)
        n = int(page) if page.isdigit() else float("inf")
        if stem not in first or n < first[stem][0]:
            head = next((x.strip() for x in text.split(RS) if x.strip()), "")
            first[stem] = (n, head)
    with open(out, "w", encoding="utf-8") as f:
        for stem in sorted(first):
            name = stem.replace("_", " ").replace("-", " ")
            head = " ".join(first[stem][1].split())[:chars]
            f.write(f"p/{stem}/\t{name} {head}".rstrip() + "\n")
    print({"docs": len(first), "out": os.path.basename(out)})


if __name__ == "__main__":
    main()
