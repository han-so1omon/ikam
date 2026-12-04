"""E700: invent decompositions by search, against the hand-written ones.

PR 218 (E622) packs a graph by decompositions written as rule lists in a
project's studio.yaml and scores each on packed bytes, edit bytes (repacked
per one-node change) and read bytes (unpacked to read one part). This script
asks whether a search over that same rule grammar finds decompositions the
hand-written ten do not reach, whether an archive search (parents taken
from the Pareto front, as in MAP-Elites and the Darwin Goedel Machine) beats
random sampling at the same budget, and whether what is found on one graph
holds on others.

It talks to a running `ikam live --studio PORT` built from PR 218 only through
two public routes: `PUT /dav/studio.yaml` (the project's spec) and
`GET /api/studio/decompose?path=G`. Nothing in ikam changes.

    python3 -I e700_invent.py PORT build          # three graphs, see below
    python3 -I e700_invent.py PORT run [BUDGET] [SEEDS] [LEVELS] > e700.json
    python3 -I e700_invent.py PORT run --spec e700.yaml > e700.json
    python3 -I e700_invent.py summary e700.json

Graphs: `e700/mixed.graph` (as PR 218's mixed bench: 100 nets, 2,000 tables,
100 chains, 10,000 claims, 5,000 notes), `e700/cases.graph` (the documents of
the 24 business cases in tests/fixtures/cases, pictures and scripts left out,
each case a node with `part` links to its files and `like` links between
files of the same name across cases) and `e700/corpus.graph` (20,000
paragraphs in volumes, each reading the one before and citing an earlier one).
"""
import json
import math
import os
import random
import re
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
CASES = os.path.join(ROOT, "tests", "fixtures", "cases")
# The small order net of PR 218's graph-editor demo (made up).
NET = """net orders 1
place new 3
place paid
place packed
place shipped
place refunded
transition pay pure: new -> paid
transition pack cmd: paid -> packed
transition ship human: packed -> shipped
transition refund human: paid -> refunded
"""
DOCS = {"md", "xlsx", "json", "pdf", "pptx", "docx"}
GRAPHS = ["e700/mixed.graph", "e700/cases.graph", "e700/corpus.graph"]

# The ten decompositions PR 218 ships (src/bin/ikam/studio/studio.yaml).
HAND = {
    "store": {"by": ["store"]},
    "whole": {"by": ["whole"]},
    "folders": {"by": ["folder"]},
    "parts": {"by": ["part"]},
    "types": {"by": ["type"]},
    "types_ir": {"by": ["type"], "cut": "ir"},
    "types_64k": {"by": ["type"], "max": 65536},
    "parts_types": {"by": ["part", "type"]},
    "parts_types_ir": {"by": ["part", "type"], "cut": "ir"},
    "linked": {"by": ["component"]},
}

RULES = ["part", "type", "ext", "folder:1", "folder:2", "folder:3", "component"]
MAXES = [None, 16384, 65536, 262144]
# zstd levels a candidate may take. The hand-written ones all use 3, and a
# higher level packs smaller for many times the time, which the three
# objectives do not count; so by default only the structure is searched.
LEVELS = [3]
CUTS = [None, "ir"]
LENGTHS = [1, 1, 2, 2, 3]
METHODS = ["random", "archive"]
PER_CALL = 6

SPEC_KEYS = {
    "target": {"studio.decompose"},
    "space": {"by", "max", "cut", "level"},
    "space.by": {"rules", "length"},
    "score": {"objectives", "keep"},
    "method": {"compare", "parents", "novelty", "budget", "per_round", "seeds"},
}


def load_spec(path):
    """Read a `kind: Improve` spec (e700.yaml) into the search's settings.

    Only the search space and the method come from the spec. The scorer is
    PR 218's and cannot be changed here, so a spec that asks for other
    objectives or another keep rule is refused rather than ignored."""
    import yaml
    with open(path) as f:
        doc = yaml.safe_load(f)
    if doc.get("apiVersion") != "ikam/v1" or doc.get("kind") != "Improve":
        sys.exit(f"{path}: not an ikam/v1 kind: Improve spec")
    spec = doc.get("spec") or {}

    def keys(where, d, allowed):
        bad = set(d) - allowed
        if bad:
            sys.exit(f"{path}: unknown keys under {where}: {', '.join(sorted(bad))}")

    keys("spec", spec, {"target", "space", "score", "method"})
    if spec.get("target") not in SPEC_KEYS["target"]:
        sys.exit(f"{path}: target must be studio.decompose")
    space, score_, method = spec.get("space") or {}, spec.get("score") or {}, spec.get("method") or {}
    keys("space", space, SPEC_KEYS["space"])
    keys("space.by", space.get("by") or {}, SPEC_KEYS["space.by"])
    keys("score", score_, SPEC_KEYS["score"])
    keys("method", method, SPEC_KEYS["method"])
    if score_.get("objectives", ["packed", "edit", "read"]) != ["packed", "edit", "read"] or \
            score_.get("keep", "front") != "front":
        sys.exit(f"{path}: the scorer is fixed (objectives packed, edit, read; keep front)")
    if method.get("parents", "front") != "front" or method.get("novelty", "spec") != "spec":
        sys.exit(f"{path}: this harness has parents: front and novelty: spec only")
    by = space.get("by") or {}
    rules = by.get("rules", RULES)
    unknown = [r for r in rules if not re.fullmatch(r"part|type|ext|folder(:\d+)?|component(:\w+)?", r)]
    if unknown:
        sys.exit(f"{path}: unknown rules {unknown}")
    RULES[:] = rules
    LENGTHS[:] = [int(n) for n in by.get("length", LENGTHS)]
    if not LENGTHS or min(LENGTHS) < 1 or max(LENGTHS) > len(RULES):
        sys.exit(f"{path}: length must be between 1 and the number of rules")
    MAXES[:] = [None if m in (None, "none") else int(m) for m in space.get("max", MAXES)]
    CUTS[:] = [None if c in (None, "plain") else c for c in space.get("cut", ["plain", "ir"])]
    if any(c not in (None, "ir") for c in CUTS):
        sys.exit(f"{path}: cut is plain or ir")
    LEVELS[:] = [int(l) for l in space.get("level", LEVELS)]
    METHODS[:] = list(method.get("compare", METHODS))
    if any(m not in ("random", "archive") for m in METHODS) or "archive" not in METHODS:
        sys.exit(f"{path}: compare is random and archive (archive needed for the transfer)")
    global PER_CALL
    PER_CALL = int(method.get("per_round", PER_CALL))
    return int(method.get("budget", 120)), [int(x) for x in method.get("seeds", [1, 2, 3])]


def call(port, method, path, body=None, headers=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body, method=method,
                                 headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=600) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def batch(port, path, ops):
    for i in range(0, len(ops), 2000):
        body = json.dumps({"path": path, "create": True, "ops": ops[i:i + 2000]}).encode()
        code, out = call(port, "POST", "/api/studio/batch", body,
                         {"X-Ikam": "1", "Content-Type": "application/json"})
        if code != 200:
            raise SystemExit(f"{path}: {code} {out[:300]!r}")
    print(f"{path}: {len(ops)} nodes", file=sys.stderr)


def node(label, text=None, edges=(), raw=None):
    op = {"op": "set", "node": label, "edges": [list(e) for e in edges]}
    if raw is not None:
        op["target"] = {"type": "inline", "hex": raw.hex()}
    else:
        op["text"] = text or ""
    return op


def net_ops(prefix):
    lines = NET.splitlines()
    places = [l.split()[1] for l in lines if l.startswith("place ")]
    trans = [l.split()[1] for l in lines if l.startswith("transition ")]
    text = {("p/" if l.startswith("place") else "t/") + l.split()[1]: l + "\n" for l in lines[1:]}
    ops = [node(prefix + "net", lines[0] + "\n", [(f"place p/{places[0]}", f"{prefix}p/{places[0]}"),
                                                (f"transition t/{trans[0]}", f"{prefix}t/{trans[0]}")])]
    for kind, names in (("p", places), ("t", trans)):
        for i, n in enumerate(names):
            nxt = [(f"next {kind}/{names[i + 1]}", f"{prefix}{kind}/{names[i + 1]}")] if i + 1 < len(names) else []
            ops.append(node(f"{prefix}{kind}/{n}", text[f"{kind}/{n}"], nxt))
    return ops


def mixed():
    ops = []
    for i in range(100):
        ops += net_ops(f"orders{i:03}/")
    for i in range(2000):
        ops.append(node(f"data/d{i:04}.csv", f"Site,Q3\nNorth,{100 + i % 50}\nHill,{i}\n"))
    for i in range(100):
        r, d = f"report{i:03}/", f"data/d{i * 7:04}.csv"
        ops += [node(f"{r}op/total", "sum\ncol=Q3\n", [("in/000", d)]),
                node(f"{r}out/total", f"out/{i}/total.txt", [("in/000", f"{r}op/total")]),
                node(f"{r}op/ready", "sum\ncol=count\n", [("in/000", f"orders{i:03}/p/paid")]),
                node(f"{r}out/ready", f"out/{i}/ready.txt", [("in/000", f"{r}op/ready")])]
    for i in range(10_000):
        ops.append(node(f"claims/c/{i:05}", f"Claim {i} about site {i % 2000}.", [("evidence", f"data/d{i % 2000:04}.csv")]))
    for i in range(5000):
        ops.append(node(f"notes/n{i:04}.md", f"# Note {i}\n\nOn report {i % 100}.\n",
                        [("describes", f"report{i % 100:03}/out/total")]))
    return ops


def cases():
    ops, first = [], {}
    for case in sorted(os.listdir(CASES)):
        d = os.path.join(CASES, case)
        if case.startswith("_") or not os.path.isdir(d):
            continue
        files = []
        for dp, dn, fn in os.walk(d):
            dn.sort()
            for f in sorted(fn):
                if f.rsplit(".", 1)[-1] in DOCS:
                    files.append(os.path.relpath(os.path.join(dp, f), d))
        for rel in files:
            raw = open(os.path.join(d, rel), "rb").read()
            label = f"{case}/{rel}"
            edges = []
            name = os.path.basename(rel)
            if name in first:
                edges.append(("like", first[name]))
            else:
                first[name] = label
            try:
                ops.append(node(label, raw.decode("utf-8"), edges))
            except UnicodeDecodeError:
                ops.append(node(label, raw=raw, edges=edges))
        ops.append(node(f"{case}/case", f"{case}\n", [("part", f"{case}/{r}") for r in files]))
    return ops


def corpus(n=20000):
    rnd = random.Random(7)
    label = lambda i: f"vol{i // 1000:03}/para{i % 1000:04}"
    ops = []
    for i in range(n):
        edges = [("next", label(i - 1))] if i % 1000 else []
        if i > 50:
            edges.append(("cites", label(rnd.randrange(0, i - 1))))
        ops.append(node(label(i), f"Paragraph {i % 1000} of volume {i // 1000}: made-up text for the demo.\n", edges))
    return ops


def key(c):
    return json.dumps(c, sort_keys=True)


def yaml_of(cands, hand_on):
    out = ["apiVersion: ikam/v1", "kind: Build", "metadata:", "  name: studio", "spec:", "  studio:",
           "    decompose:", "      choose:", "        pick: " + ("store" if hand_on else "auto")]
    if not hand_on:
        for h in HAND:
            out += [f"      {h}:", "        off: true"]
    for name, c in cands.items():
        out += [f"      {name}:", "        by: [" + ", ".join(c["by"]) + "]"]
        if c.get("max"):
            out.append(f"        max: {c['max']}")
        if c.get("cut"):
            out.append(f"        cut: {c['cut']}")
        if c.get("level"):
            out.append(f"        level: {c['level']}")
    return "\n".join(out) + "\n"


def score(port, graph, cands, hand_on=False):
    body = yaml_of(cands, hand_on).encode()
    code, out = call(port, "PUT", "/dav/studio.yaml", body, {"Content-Type": "text/yaml"})
    if code not in (201, 204):
        raise SystemExit(f"PUT studio.yaml: {code} {out[:300]!r}")
    t = time.time()
    code, out = call(port, "GET", f"/api/studio/decompose?path={graph}")
    if code != 200:
        raise SystemExit(f"decompose {graph}: {code} {out[:300]!r}")
    a = json.loads(out)
    rows = {r["name"]: r for r in a["scores"]}
    return a, rows, time.time() - t


def random_cand(rnd):
    n = rnd.choice(LENGTHS)
    by = rnd.sample(RULES, n)
    return {"by": by, "max": rnd.choice(MAXES), "cut": rnd.choice(CUTS), "level": rnd.choice(LEVELS)}


def mutate(c, rnd):
    c = {"by": list(c["by"]), "max": c.get("max"), "cut": c.get("cut"), "level": c.get("level") or LEVELS[0]}
    if c["by"] in (["store"], ["whole"]):
        c["by"] = [rnd.choice(RULES)]
    op = rnd.choice(["swap_rule", "add_rule", "drop_rule", "order", "max", "cut"] + (["level"] if len(LEVELS) > 1 else []))
    if (op == "max" and len(MAXES) < 2) or (op == "cut" and len(CUTS) < 2):
        op = "order"
    free = [r for r in RULES if r not in c["by"]]
    if op == "swap_rule" and free:
        c["by"][rnd.randrange(len(c["by"]))] = rnd.choice(free)
    elif op == "add_rule" and free and len(c["by"]) < max(LENGTHS):
        c["by"].insert(rnd.randrange(len(c["by"]) + 1), rnd.choice(free))
    elif op == "drop_rule" and len(c["by"]) > 1:
        c["by"].pop(rnd.randrange(len(c["by"])))
    elif op == "order" and len(c["by"]) > 1:
        rnd.shuffle(c["by"])
    elif op == "max":
        c["max"] = rnd.choice([m for m in MAXES if m != c["max"]])
    elif op == "cut":
        others = [x for x in CUTS if x != c["cut"]]
        c["cut"] = others[0] if len(others) == 1 else rnd.choice(others)
    elif len(LEVELS) > 1:
        c["level"] = rnd.choice([l for l in LEVELS if l != c["level"]])
    return c


def objs(r):
    return (r["packed"], r["edit"], r["read"])


def dominates(a, b):
    return all(x <= y for x, y in zip(a, b)) and any(x < y for x, y in zip(a, b))


def front(points):
    return [p for p in points if not any(dominates(q[1], p[1]) for q in points)]


def hv3(points, ref):
    """Exact hypervolume of minimising points under ref, in log10 space."""
    pts = sorted({tuple(math.log10(max(v, 1.0)) for v in p) for p in points}, key=lambda p: p[2])
    ref = tuple(math.log10(max(v, 1.0)) for v in ref)
    pts = [p for p in pts if all(x < r for x, r in zip(p, ref))]
    vol = 0.0
    for i, p in enumerate(pts):
        z_next = pts[i + 1][2] if i + 1 < len(pts) else ref[2]
        if z_next <= p[2]:
            continue
        slab = sorted((q[0], q[1]) for q in pts[:i + 1])
        area, best_y = 0.0, ref[1]
        for j, (x, y) in enumerate(slab):
            if y < best_y:
                x_next = ref[0]
                area += (ref[0] - x) * (best_y - y)
                best_y = y
        vol += area * (z_next - p[2])
    return vol


def weighted(r, lows, w=(1, 1, 1)):
    return sum(wi * v / max(l, 1.0) for wi, v, l in zip(w, objs(r), lows))


def search(port, graph, method, budget, seed, hand_rows, per_call=None):
    per_call = per_call or PER_CALL
    rnd = random.Random(seed)
    seen = {key(c) for c in HAND.values()}
    evaluated = [(n, objs(r), HAND[n]) for n, r in hand_rows.items() if n in HAND]
    found = []
    calls = 0
    while len(found) < budget:
        batch_c = {}
        tries = 0
        while len(batch_c) < min(per_call, budget - len(found)) and tries < 1000:
            tries += 1
            if method == "random":
                c = random_cand(rnd)
            else:
                pool = front(evaluated)
                c = mutate(rnd.choice(pool)[2], rnd)
            k = key(c)
            if k in seen:
                continue
            seen.add(k)
            batch_c[f"x{len(found) + len(batch_c):03}"] = c
        a, rows, secs = score(port, graph, batch_c)
        calls += 1
        for name, c in batch_c.items():
            r = rows[name]
            evaluated.append((name, objs(r), c))
            found.append({"name": name, "spec": c, "packed": r["packed"], "edit": r["edit"], "read": r["read"],
                          "groups": r["groups"], "ms": r["ms"]})
        print(f"  {graph} {method} seed {seed}: {len(found)}/{budget} ({secs:.1f} s)", file=sys.stderr)
    return found


def run(port, budget, seeds):
    out = {"budget": budget, "seeds": seeds, "graphs": {}}
    for g in GRAPHS:
        a, rows, secs = score(port, g, {}, hand_on=True)
        hand = {n: {"packed": r["packed"], "edit": r["edit"], "read": r["read"], "groups": r["groups"],
                    "raw": r["raw"], "ms": r["ms"]} for n, r in rows.items()}
        gout = {"nodes": a["nodes"], "hand": hand, "runs": {}}
        print(f"{g}: {a['nodes']} nodes, hand-written scored in {secs:.1f} s", file=sys.stderr)
        for method in METHODS:
            for s in seeds:
                gout["runs"][f"{method}/{s}"] = search(port, g, method, budget, s, hand)
        out["graphs"][g] = gout
    # Transfer: the archive's front on the mixed graph, scored as is on the others.
    src = out["graphs"][GRAPHS[0]]
    pool = [(f["name"] + "@" + run_id, objs(f), f["spec"]) for run_id, fs in src["runs"].items()
            if run_id.startswith("archive") for f in fs]
    moved = {f"t{i:03}": p[2] for i, p in enumerate(front(pool))}
    out["transfer"] = {"specs": moved, "scores": {}}
    for g in GRAPHS[1:]:
        _, rows, _ = score(port, g, moved)
        out["transfer"]["scores"][g] = {n: {"packed": r["packed"], "edit": r["edit"], "read": r["read"]}
                                        for n, r in rows.items() if n in moved}
    return out


def summary(path):
    d = json.load(open(path))
    lines = [f"levels {d.get('levels', '?')}, budget {d['budget']}, seeds {d['seeds']}"]
    for g, gd in d["graphs"].items():
        hand = {n: objs(r) for n, r in gd["hand"].items() if n in HAND}
        everything = list(hand.values()) + [objs(f) for fs in gd["runs"].values() for f in fs]
        if g in d.get("transfer", {}).get("scores", {}):
            everything += [objs(r) for r in d["transfer"]["scores"][g].values()]
        ref = tuple(max(p[i] for p in everything) * 1.5 for i in range(3))
        lows = tuple(min(p[i] for p in hand.values()) for i in range(3))
        hv_hand = hv3(list(hand.values()), ref)
        best_hand = min(weighted(dict(zip(("packed", "edit", "read"), p)), lows) for p in hand.values())
        lines.append(f"{g}: {gd['nodes']} nodes; hand-written hypervolume {hv_hand:.3f}, best equal-weight score {best_hand:.3f}")
        for method in [m for m in ("random", "archive") if any(r.startswith(m + "/") for r in gd["runs"])]:
            hvs, bests, doms = [], [], []
            for run_id, fs in gd["runs"].items():
                if not run_id.startswith(method):
                    continue
                pts = list(hand.values()) + [objs(f) for f in fs]
                hvs.append(hv3(pts, ref) / hv_hand)
                bests.append(min(weighted(f, lows) for f in fs))
                doms.append(sum(1 for h in hand.values() if any(dominates(objs(f), h) for f in fs)))
            outcomes = [len({(f["packed"], f["edit"], f["read"], f["groups"]) for f in fs})
                        for run_id, fs in gd["runs"].items() if run_id.startswith(method)]
            lines.append(f"  {method}: hypervolume x{min(hvs):.3f}-{max(hvs):.3f} of hand-written; "
                         f"best equal-weight {min(bests):.3f}-{max(bests):.3f}; hand-written dominated {min(doms)}-{max(doms)}; "
                         f"distinct outcomes {min(outcomes)}-{max(outcomes)} of {d['budget']}")
        if g in d.get("transfer", {}).get("scores", {}):
            t = d["transfer"]["scores"][g]
            pts = list(hand.values()) + [objs(r) for r in t.values()]
            lines.append(f"  transfer from mixed ({len(t)} specs): hypervolume x{hv3(pts, ref) / hv_hand:.3f}; "
                         f"best equal-weight {min(weighted(r, lows) for r in t.values()):.3f}; hand-written dominated "
                         f"{sum(1 for h in hand.values() if any(dominates(objs(r), h) for r in t.values()))}")
    print("\n".join(lines))


if __name__ == "__main__":
    if sys.argv[1] == "summary":
        summary(sys.argv[2])
    elif sys.argv[2] == "build":
        port = sys.argv[1]
        batch(port, GRAPHS[0], mixed())
        batch(port, GRAPHS[1], cases())
        batch(port, GRAPHS[2], corpus())
    elif len(sys.argv) > 4 and sys.argv[3] == "--spec":
        budget, seeds = load_spec(sys.argv[4])
        out = run(sys.argv[1], budget, seeds)
        out["spec"] = os.path.basename(sys.argv[4])
        out["levels"] = LEVELS
        print(json.dumps(out, indent=1))
    else:
        budget = int(sys.argv[3]) if len(sys.argv) > 3 else 120
        seeds = [int(s) for s in sys.argv[4].split(",")] if len(sys.argv) > 4 else [1, 2, 3]
        if len(sys.argv) > 5:
            LEVELS[:] = [int(l) for l in sys.argv[5].split(",")]
        out = run(sys.argv[1], budget, seeds)
        out["levels"] = LEVELS
        print(json.dumps(out, indent=1))
