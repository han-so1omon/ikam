"""Times what the studio asks of ikam live for the demo project: opening
the editor (project, graph, canvas) and three saved edits as the page makes
them (a file written over WebDAV with If-Match, then the spec drawn again).
Usage: python3 -I time_studio.py PORT RUNS"""

import http.client
import json
import statistics
import sys
import time

PORT, RUNS = int(sys.argv[1]), int(sys.argv[2])


def call(method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=60)
    h = dict(headers or {})
    if method != "GET":
        h["X-Ikam"] = "1"
    t = time.perf_counter()
    c.request(method, path, body=body, headers=h)
    r = c.getresponse()
    data = r.read()
    ms = (time.perf_counter() - t) * 1000
    c.close()
    return r.status, dict(r.getheaders()), data, ms


def get_file(path):
    s, h, d, _ = call("GET", "/dav/" + path)
    assert s == 200, (path, s)
    return d.decode(), h.get("ETag") or h.get("Etag")


def save(path, text):
    _, etag = get_file(path)
    t = time.perf_counter()
    s, _, d, _ = call("PUT", "/dav/" + path, text.encode(), {"If-Match": etag} if etag else {})
    assert s in (200, 201, 204), (s, d[:200])
    body = json.dumps({"spec": "render/q3.yaml", "graph": "render/q3.graph"})
    s, _, d, _ = call("POST", "/api/tool/render", body, {"Content-Type": "application/json"})
    assert s == 200, (s, d[:300])
    ans = json.loads(d)["text"]
    return (time.perf_counter() - t) * 1000, ans


def main():
    opens = {"project": [], "graph": [], "canvas": []}
    for _ in range(RUNS):
        opens["project"].append(call("GET", "/api/studio/project")[3])
        opens["graph"].append(call("GET", "/api/studio/graph?path=render/q3.graph&spec=render/q3.yaml")[3])
        opens["canvas"].append(call("GET", "/api/studio/canvas?graph=render/q3.graph&page=review")[3])
    for k, v in opens.items():
        print(f"open {k}: median {statistics.median(v):.1f} ms (min {min(v):.1f}, max {max(v):.1f})")
    notes, _ = get_file("notes/summary.md")
    sales, _ = get_file("data/sales.csv")
    theme, _ = get_file("design/theme.css")
    edits = {
        "words (a heading in notes/summary.md)": ("notes/summary.md", notes, notes.replace("Rentals are up at every site", "Rentals rose at all four sites", 1)),
        "number (one cell of data/sales.csv)": ("data/sales.csv", sales, sales.replace("North trail,120,140,165", "North trail,120,140,210", 1)),
        "colour (--muted in design/theme.css)": ("design/theme.css", theme, theme.replace("--muted: #94a3b8", "--muted: #5b6b80", 1)),
    }
    for name, (path, before, after) in edits.items():
        assert before != after, name
        ms, first = [], ""
        for _ in range(RUNS):
            t, ans = save(path, after)
            ms.append(t)
            first = first or ans
            save(path, before)
        head = first.splitlines()[0]
        wrote = sum(1 for l in first.splitlines() if l.startswith("wrote "))
        print(f"edit {name}: median {statistics.median(ms):.1f} ms (min {min(ms):.1f}, max {max(ms):.1f}); {head}; pages written {wrote}")


main()
