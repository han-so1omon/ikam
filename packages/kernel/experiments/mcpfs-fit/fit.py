#!/usr/bin/env python3
"""E861: how much of an ikam tree OpenAI's mcpfs could mount, if `ikam mcp`
listed each file at a commit as a resource (`ikam://REV/PATH`).

mcpfs (github.com/openai/mcpfs, read at 48b359f, Dec 1 2026) lists every
resource eagerly at mount time and stops the mount when either limit is
passed:

- 262,144 projected nodes (`vfs/src/tree.rs`, MAX_PROJECTED_NODES). A path
  reserves one node per component plus one, times 2 on a named
  (multi-server) mount.
- 64 MiB of catalog bytes (`vfs/src/catalog_budget.rs`), charged for the
  decoded `resources/list` page (`charge_page`, `heap_bytes`), the entry
  (`Paths::store`), the path key (`Paths::path_id`) and the tree's nodes and
  child names (`Tree::build`).

This script reimplements those charges as an estimate. Two sizes are not in
the source as numbers (Rust `size_of` of mcpfs's own `Entry` and `Node`), so
they are a low and a high guess and both are printed. Nothing here runs
mcpfs; E863 checks the estimate against a real mount.

Usage: fit.py [--min] NAME LISTFILE [NAME LISTFILE ...]
  --min lists uri and name only (no mimeType or size).
  LISTFILE has one repository-relative path per line (`git ls-tree -r
  --name-only`, `find`). Output: one JSON line per tree and a sweep.
"""
import json
import sys

MAX_NODES = 262_144
MAX_BYTES = 64 * 1024 * 1024
VALUE = 32  # serde_json::Value
STRING = 24  # String / Vec
PAIR_SLOT = 56 + 8  # size_of::<(String, Value)>() + size_of::<usize>()
ENTRY = {"low": 96, "high": 160}  # size_of::<Entry>(): guess
NODE = {"low": 64, "high": 128}  # size_of::<Node>(): guess
REV = "0" * 12  # a 12-hex commit prefix, as `read` shows versions (E588)


FULL = True  # with mimeType and size (mcpfs shows size before open)


def descriptor(path):
    """A `resources/list` entry: uri and name (required), and with FULL the
    mimeType and size, which mcpfs uses for st_size before a file is read."""
    d = {"uri": f"ikam://{REV}/{path}", "name": path.rsplit("/", 1)[-1]}
    if FULL:
        d["mimeType"] = "application/octet-stream"
        d["size"] = 12345
    return d


def heap_bytes(v):
    if isinstance(v, str):
        return len(v.encode())
    if isinstance(v, list):
        return len(v) * VALUE + sum(heap_bytes(x) for x in v)
    if isinstance(v, dict):
        slots = (len(v) * 2 + (12 if v else 0)) * PAIR_SLOT
        return slots + sum(len(k) + heap_bytes(x) for k, x in v.items())
    return 0


def components(path):
    # uri_path: resources / scheme / authority / segments
    return ["resources", "ikam", REV] + path.split("/")


def charge(paths, guess, named=False):
    """(nodes, bytes) mcpfs would reserve for these files on one server."""
    proj = 2 if named else 1
    nodes = 1 + (1 if named else 0) + 1  # server root, merged root, search
    total = 0
    dirs = set()
    for p in paths:
        d = descriptor(p)
        comps = components(p)
        total += 2 * VALUE + heap_bytes(d)  # charge_page
        attrs = len(d["uri"]) + len(d["name"]) + len(d.get("mimeType", ""))
        total += ENTRY[guess] + len(d["uri"]) + attrs  # store
        total += len(comps) * STRING + sum(len(c) for c in comps) + 8  # path_id
        nodes += (len(comps) + 1) * proj
        for i in range(1, len(comps)):
            dirs.add("/".join(comps[:i]))
    # Tree::build: a Node per inode, a (name, ino) pair per child link
    inodes = len(paths) + len(dirs)
    total += inodes * NODE[guess]
    total += sum(32 + len(c.rsplit("/", 1)[-1]) for c in dirs)
    total += sum(32 + len(p.rsplit("/", 1)[-1]) for p in paths)
    return nodes, total


def max_copies(paths, guess):
    """How many copies of this tree (under distinct prefixes) one mount
    holds, by the node limit and by the byte limit."""
    n, b = charge(paths, guess)
    return (MAX_NODES - 3) // max(n - 3, 1), MAX_BYTES // max(b, 1)


def main(argv):
    global FULL
    if argv[:1] == ["--min"]:
        FULL, argv = False, argv[1:]
    if len(argv) < 2 or len(argv) % 2:
        sys.exit(__doc__)
    for name, listfile in zip(argv[::2], argv[1::2]):
        with open(listfile) as f:
            paths = [line.strip() for line in f if line.strip()]
        depth = sum(p.count("/") + 1 for p in paths) / len(paths)
        row = {"tree": name, "descriptor": "full" if FULL else "min",
               "files": len(paths), "mean_depth": round(depth, 2)}
        for g in ("low", "high"):
            n, b = charge(paths, g)
            kn, kb = max_copies(paths, g)
            k = min(kn, kb)
            row[g] = {
                "nodes": n,
                "nodes_share": round(n / MAX_NODES, 4),
                "bytes": b,
                "bytes_share": round(b / MAX_BYTES, 4),
                "bytes_per_file": round(b / len(paths)),
                "max_files": k * len(paths),
                "binding": "nodes" if kn <= kb else "bytes",
            }
            n2, _ = charge(paths, g, named=True)
            row[g]["named_nodes"] = n2
        print(json.dumps(row))


if __name__ == "__main__":
    main(sys.argv[1:])
