#!/usr/bin/env python3
"""E640: FinanceBench's open sample as a second corpus for E501's search
specs. Turns the dataset's questions and PDFs into the files
experiments/officeqa/officeqa_bench.py reads, so the same bench and the same
specs run on it unchanged. The dataset (github.com/patronus-ai/financebench:
data/financebench_open_source.jsonl and pdfs/*.pdf) is not committed.

    python3 -I prepare.py REPO_DIR OUT_DIR

REPO_DIR is a clone of that repository. Each PDF's text is taken page by
page with `pdftotext -enc UTF-8` (poppler), pages split at form feeds.
Writes to OUT_DIR:
- pages.tsv: `stem/page<TAB>text`, one line a PDF page of every document
  under pdfs/ (the whole corpus, as a shared store), pages numbered as the
  PDF's (1 first), newlines stored as U+001E;
- queries.tsv: `id<TAB>gold pages<TAB>gold docs<TAB>question`, gold pages
  `stem/page` from each evidence entry's doc_name and evidence_page_num.

The dataset says evidence_page_num counts from 0. That is checked, not
assumed: for each base, how many evidence entries' own full-page text
(evidence_text_full_page) is closest, by shared words, to the page the base
names; the base that wins more is used, and both counts are printed.
"""
import json
import os
import re
import subprocess
import sys

RS = "\x1e"


def pdf_pages(path):
    r = subprocess.run(["pdftotext", "-enc", "UTF-8", path, "-"], capture_output=True)
    text = r.stdout.decode("utf-8", "replace")
    pages = text.split("\f")
    if pages and not pages[-1].strip():
        pages.pop()
    return pages


def words(t):
    return set(re.findall(r"[a-z0-9]+", t.lower()))


def overlap(a, b):
    a, b = words(a), words(b)
    return len(a & b) / max(1, len(a | b))


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    repo, out_dir = sys.argv[1:]
    os.makedirs(out_dir, exist_ok=True)
    rows = [json.loads(l) for l in open(os.path.join(repo, "data", "financebench_open_source.jsonl"),
                                        encoding="utf-8")]
    pdf_dir = os.path.join(repo, "pdfs")
    stems = sorted(os.path.splitext(n)[0] for n in os.listdir(pdf_dir) if n.endswith(".pdf"))
    docs = {s: pdf_pages(os.path.join(pdf_dir, s + ".pdf")) for s in stems}

    # The page base: which numbering puts each evidence entry on the page
    # its own full-page text matches best.
    wins = {0: 0, 1: 0}
    for r in rows:
        for e in r["evidence"]:
            pages, n, full = docs.get(e["doc_name"], []), e["evidence_page_num"], e.get(
                "evidence_text_full_page") or e["evidence_text"]
            got = {b: overlap(full, pages[n - b]) if 0 <= n - b < len(pages) else -1 for b in (0, 1)}
            if got[0] != got[1]:
                wins[max(got, key=got.get)] += 1
    base = max(wins, key=wins.get)

    keys = []
    with open(os.path.join(out_dir, "pages.tsv"), "w", encoding="utf-8") as f:
        for s in stems:
            for i, text in enumerate(docs[s]):
                keys.append(f"{s}/{i + 1}")
                f.write(f"{s}/{i + 1}\t" + text.replace("\t", " ").replace("\n", RS) + "\n")
    known = set(keys)
    found = total = 0
    with open(os.path.join(out_dir, "queries.tsv"), "w", encoding="utf-8") as f:
        for r in rows:
            gp = sorted({f"{e['doc_name']}/{e['evidence_page_num'] + 1 - base}" for e in r["evidence"]})
            gd = sorted({e["doc_name"] for e in r["evidence"]} | {r["doc_name"]})
            found += sum(k in known for k in gp)
            total += len(gp)
            q = " ".join(r["question"].split())
            f.write("\t".join([r["financebench_id"], ",".join(gp), ",".join(gd), q]) + "\n")
    empty = sum(not t.strip() for d in docs.values() for t in d)
    print(json.dumps({"questions": len(rows), "docs": len(stems), "pages": len(keys),
                      "empty_pages": empty,
                      "text_mb": round(sum(len(t.encode()) for d in docs.values() for t in d) / 1e6, 1),
                      "gold_pages": total, "gold_pages_in_text": found, "page_base": base,
                      "best_match_by_base": wins}))


if __name__ == "__main__":
    main()
