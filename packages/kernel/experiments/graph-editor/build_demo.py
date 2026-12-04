#!/usr/bin/env python3
"""E616-E623 demo: graphs of several kinds, made through the graph editor's
own batch call (POST /api/studio/batch) on a running `ikam live --studio`.

    python3 -I build_demo.py PORT [NODES] [knowledge,flow,net,corpus,mixed]

Makes, with made-up content:
- knowledge/links.graph: fragments (text, a table, a page, a spec, JSON,
  a picture's bytes), the documents they make up and claims they support:
  the studio's semantic_links kind.
- flows/intake.graph: steps reading data, inputs in order: the `flow` kind
  the project's own studio.yaml adds.
- nets/orders.graph: a net kept as fragments (place and transition lines):
  the net kind, checked to still read as a net after every edit.
- corpus/big.graph: NODES paragraphs (20000 if not given) in volumes, each
  reading the one before and citing another: a large plain graph.
- mixed/q3.graph (E620-E623): one graph of many types. The orders net
  under orders/, a table under data/, a render chain under report/ that
  sums the table's Q3 column and the tokens in the net's `paid` place,
  specs, claims resting on the data and on the chain's outputs, and a
  note reading one output. Each folder is a part of its own kind, and the
  graph runs as one computation (`flow`).
"""
import json
import os
import random
import sys
import time
import urllib.request

PORT = sys.argv[1]
NODES = int(sys.argv[2]) if len(sys.argv) > 2 else 20000


def batch(path, ops):
    for i in range(0, len(ops), 10000):
        body = json.dumps({"path": path, "create": True, "ops": ops[i:i + 10000]}).encode()
        req = urllib.request.Request(
            f"http://127.0.0.1:{PORT}/api/studio/batch", data=body, method="POST",
            headers={"X-Ikam": "1", "Content-Type": "application/json"})
        t = time.time()
        with urllib.request.urlopen(req) as r:
            a = json.load(r)
        print(f"{path}: {a['summary']} ({(time.time() - t) * 1000:.0f} ms)")


def node(label, text=None, edges=(), target=None):
    op = {"op": "set", "node": label, "edges": [list(e) for e in edges]}
    if target is not None:
        op["target"] = target
    else:
        op["text"] = text or ""
    return op


def knowledge():
    png = "89504e470d0a1a0a0000000d4948445200000001000000010806000000" \
          "1f15c4890000000d49444154789c6360f8cfc0f01f0005000201e2a8f0f30000000049454e44ae426082"
    return [
        node("f/sales.csv", "site,q1,q2,q3\nnorth,120,140,165\nharbour,90,95,110\nhill,60,72,81\n"),
        node("f/summary.md", "Rentals grew every quarter at all three sites.\n"),
        node("f/card.html", "<section><h2>North</h2><p>165 bikes out in Q3.</p></section>\n", [("cites", "f/sales.csv")]),
        node("f/forecast.yaml", "apiVersion: ikam/v1\nkind: View\nmetadata:\n  name: forecast\nspec:\n  from: f/sales.csv\n  growth: 0.08\n",
             [("reads", "f/sales.csv")]),
        node("f/limits.json", '{"bikes_per_site": 200, "alert_at": 0.9}\n'),
        node("f/logo.png", target={"type": "inline", "hex": png}),
        node("d/q3-review", "Q3 review\n", [("part", "f/summary.md"), ("part", "f/card.html"), ("part", "f/logo.png")]),
        node("d/plan", "Plan for next year\n", [("part", "f/forecast.yaml"), ("part", "f/limits.json")]),
        node("c/growth", "Every site rented more bikes each quarter.\n", [("evidence", "f/sales.csv"), ("stated_in", "d/q3-review")]),
        node("c/capacity", "North reaches its limit within a year at this growth.\n",
             [("evidence", "f/forecast.yaml"), ("evidence", "f/limits.json"), ("depends", "c/growth")]),
    ]


def flow():
    return [
        node("data/applications.csv", "id,name,amount\n1,A. Rider,40\n2,B. Rider,55\n"),
        node("data/rules.yaml", "max_amount: 50\n"),
        node("step/validate", "keep rows where amount is a number\n", [("a0", "data/applications.csv")]),
        node("step/score", "flag rows over max_amount\n", [("a0", "step/validate"), ("a1", "data/rules.yaml")]),
        node("step/notify", "write one line per flagged row\n", [("a0", "step/score")]),
    ]


def net(prefix=""):
    lines = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "demo", "nets", "orders.net")).read().splitlines()
    places = [l.split()[1] for l in lines if l.startswith("place ")]
    trans = [l.split()[1] for l in lines if l.startswith("transition ")]
    text = {("p/" + l.split()[1] if l.startswith("place") else "t/" + l.split()[1]): l + "\n"
            for l in lines[1:]}
    ops = [node(prefix + "net", lines[0] + "\n", [(f"place p/{places[0]}", f"{prefix}p/{places[0]}"),
                                                (f"transition t/{trans[0]}", f"{prefix}t/{trans[0]}")])]
    for kind, names in (("p", places), ("t", trans)):
        for i, n in enumerate(names):
            nxt = [(f"next {kind}/{names[i + 1]}", f"{prefix}{kind}/{names[i + 1]}")] if i + 1 < len(names) else []
            ops.append(node(f"{prefix}{kind}/{n}", text[f"{kind}/{n}"], nxt))
    return ops


def mixed():
    return net("orders/") + [
        node("data/sales.csv", "site,Q2,Q3\nnorth,140,165\nharbour,95,110\nhill,72,81\n"),
        node("report/op/total", "sum\ncol=Q3\n", [("in/000", "data/sales.csv")]),
        node("report/out/total", "out/total.txt", [("in/000", "report/op/total")]),
        node("report/op/paid", "sum\ncol=count\n", [("in/000", "orders/p/paid")]),
        node("report/out/paid", "out/paid.txt", [("in/000", "report/op/paid")]),
        node("specs/report.yaml", "report:\n  col: Q3\n  out: out/total.txt\n"),
        node("specs/limits.json", '{"bikes_per_site": 200}\n'),
        node("claims/c/q3", "Every site rented more bikes in Q3 than in Q2.\n", [("evidence", "data/sales.csv")]),
        node("claims/c/total", "The three sites rented 356 bikes in Q3.\n",
             [("depends", "report/out/total"), ("stated_in", "notes/summary.md")]),
        node("claims/c/paid", "Every new order has been paid.\n", [("depends", "report/out/paid")]),
        node("notes/summary.md", "# Q3\n\nThe total is in the report.\n", [("reads", "report/out/total"), ("describes", "specs/report.yaml")]),
    ]


def corpus():
    rnd = random.Random(7)
    label = lambda i: f"vol{i // 1000:03}/para{i % 1000:04}"
    ops = []
    for i in range(NODES):
        edges = []
        if i % 1000:
            edges.append(("next", label(i - 1)))
        if i > 50:
            edges.append(("cites", label(rnd.randrange(0, i - 1))))
        ops.append(node(label(i), f"Paragraph {i % 1000} of volume {i // 1000}: made-up text for the demo.\n", edges))
    return ops


ONLY = sys.argv[3].split(",") if len(sys.argv) > 3 else None
for name, path, make in (("knowledge", "knowledge/links.graph", knowledge), ("flow", "flows/intake.graph", flow),
                         ("net", "nets/orders.graph", net), ("corpus", "corpus/big.graph", corpus),
                         ("mixed", "mixed/q3.graph", mixed)):
    if not ONLY or name in ONLY:
        batch(path, make())
