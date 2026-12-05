"""E718: does `ikam grep` list only each file's own lines, the same every run?

On the stores E716 ingested (DIR/work/<name>, from DIR/<name>), each
pattern with the build before (DIR/bin/ikam-old) and after (DIR/bin/ikam),
alternated, 8 runs each: how many distinct outputs; how many listed lines
are not the file's own line at that number (a container file, a docx or a
PDF, is listed by the text of its parts and is left out of this count);
how many listed files do not hold the pattern at all (containers again
left out); and the median wall time.

    python3 -I e718_grep.py DIR corpus-s corpus corpus-l > e718.json
"""
import json, os, statistics as st, subprocess as sp, sys, time

H = os.path.abspath(sys.argv[1])
BUILDS = {"before": f"{H}/bin/ikam-old", "after": f"{H}/bin/ikam"}
PATTERNS = ["Petri", "the", "fn ", "ikam", "Revenue"]


def grep(ikam, store, pattern):
    t = time.perf_counter()
    out = sp.run([ikam, "--store", store, "grep", pattern], capture_output=True, check=True).stdout
    return (time.perf_counter() - t) * 1000, out


def parse(out):
    hits, path = {}, None
    for line in out.decode("utf-8", "replace").split("\n"):
        if line and not line.startswith("  "):
            path = line
            hits[path] = []
        elif line:
            n, s = line[2:].split(": ", 1)
            hits[path].append((int(n), s))
    return hits


def check(src, pattern, hits):
    lines = not_own = no_text = 0
    for path, ls in hits.items():
        raw = open(os.path.join(src, path), "rb").read()
        if raw[:2] == b"PK" or raw[:4] == b"%PDF" or b"\0" in raw[:4096]:
            continue
        no_text += pattern.encode() not in raw
        text = raw.decode("utf-8", "replace").split("\n")
        for n, s in ls:
            lines += 1
            not_own += n > len(text) or s not in text[n - 1]
    return {"lines": lines, "not_own": not_own, "files_without_pattern": no_text}


out = {}
for name in sys.argv[2:]:
    store, src = f"{H}/work/{name}", os.path.realpath(f"{H}/{name}")
    res = {}
    for p in PATTERNS:
        runs = {b: [] for b in BUILDS}
        for i in range(8):
            for b in (list(BUILDS) if i % 2 == 0 else list(BUILDS)[::-1]):
                runs[b].append(grep(BUILDS[b], store, p))
        res[p] = {
            b: {
                "distinct_outputs": len({o for _, o in rs}),
                "files": len(parse(rs[0][1])),
                **check(src, p, parse(rs[0][1])),
                "ms": round(st.median(t for t, _ in rs), 1),
            }
            for b, rs in runs.items()
        }
    out[name] = res
    print(name, json.dumps(res), file=sys.stderr, flush=True)

print(json.dumps(out, indent=1))
