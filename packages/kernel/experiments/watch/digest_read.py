#!/usr/bin/env python3
"""Read `ikam watch` digests (E961) out of mails or any text: the JSON block
between `--- ikam watch digest ---` and `--- end ---`, or a JSON line.

    python3 digest_read.py FILE...     (mail bodies, .eml files or JSON lines)

Prints, per watch and subscription: the notices in item order with
duplicates dropped, any gap in the item numbers (a digest that never
arrived), and what the newest digest says is open now. Exit 1 on a gap.
"""
import json
import re
import sys

BLOCK = re.compile(r"--- ikam watch digest ---\s*(\{.*?\})\s*--- end ---", re.S)


def digests(text):
    found = [m.group(1) for m in BLOCK.finditer(text)]
    if not found:
        found = [l for l in text.splitlines() if l.startswith('{"ikam":"watch-digest/')]
    for raw in found:
        # Mail can wrap long lines; the JSON itself has no newlines.
        d = json.loads(re.sub(r"=?\r?\n", "", raw))
        if d.get("ikam") == "watch-digest/1":
            yield d


def read(texts):
    streams = {}
    for t in texts:
        for d in digests(t):
            streams.setdefault((d["watch"], d["subscription"]), []).append(d)
    report = []
    for key, ds in sorted(streams.items()):
        ds.sort(key=lambda d: d["sent_at"])
        seen = {}
        for d in ds:
            for n in d["notices"]:
                seen.setdefault(n["seq"], n)
        seqs = sorted(seen)
        # Each digest covers feed numbers from..to (items it does not take
        # included); a gap is a range no digest covered.
        gaps, upto = [], None
        for d in sorted(ds, key=lambda d: (d["from"], d["to"])):
            if upto is not None and d["from"] > upto + 1:
                gaps.append((upto + 1, d["from"] - 1))
            upto = d["to"] if upto is None else max(upto, d["to"])
        report.append({
            "watch": key[0],
            "subscription": key[1],
            "digests": len(ds),
            "notices": [seen[s] for s in seqs],
            "gaps": gaps,
            "open_now": ds[-1]["open"],
            "newest_at": ds[-1]["sent_at"],
        })
    return report


def main(paths):
    texts = [open(p, encoding="utf-8", errors="replace").read() for p in paths]
    rep = read(texts)
    print(json.dumps(rep, indent=1))
    return 1 if any(r["gaps"] for r in rep) else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
