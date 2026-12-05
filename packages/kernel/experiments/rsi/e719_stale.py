"""E719: can a kept length go stale when a store's graph shape changes?

A length is kept under the content's id, and an id is the hash of the
content's bytes, so a different length means a different id. This checks
it. On a copy of one of E716's stores (DIR/work/<name>, copied to WORK):
list with `--sizes kept`, so `cache/sizes` holds every file's length. Then
(1) ingest the same files into a new store with other settings
(`--group-size 4096 --slow-codec-max 0`: other groups, no brotli), copy the
first store's `cache/sizes` into it, and list from that; (2) change files
(grow one, cut one, empty one, add one) and commit, so those paths hold new
contents; (3) repack and gc. After each, `ls -r` and `stats` with
`--sizes recorded`, `kept` and `kept` again must print what `--sizes read`
(every file unpacked) prints; the objects by kind show the shape changed,
and the kept file's lines show which lengths were added.

    python3 -I e719_stale.py DIR corpus WORK > e719_stale.json
"""
import json, os, shutil, subprocess as sp, sys

H, NAME, WORK = os.path.abspath(sys.argv[1]), sys.argv[2], os.path.abspath(sys.argv[3])
IKAM = f"{H}/bin/ikam"
STORE, TREE = f"{WORK}/store", f"{WORK}/tree"


def ikam(*args, sizes="read"):
    return sp.run([IKAM, "--store", STORE, "--sizes", sizes, *args], capture_output=True, check=True).stdout


def kinds():
    return {l.rsplit(None, 4)[0]: int(l.split()[-4]) for l in ikam("stats").decode().splitlines()[1:]}


def compare(step):
    out = {"step": step, "kinds": kinds()}
    kept = f"{STORE}/cache/sizes"
    out["kept lines before"] = open(kept).read().count("\n") if os.path.exists(kept) else 0
    for c in (["ls", "-r"], ["stats"]):
        want = ikam(*c)
        # The first `kept` run adds the lengths not kept yet; the second reads them.
        out[" ".join(c)] = {k: ikam(*c, sizes=k.split()[0]) == want for k in ("recorded", "kept", "kept again")}
    out["kept lines after"] = open(kept).read().count("\n")
    return out


shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
shutil.copytree(f"{H}/work/{NAME}", STORE, symlinks=True)
if os.path.exists(f"{STORE}/cache/sizes"):
    os.remove(f"{STORE}/cache/sizes")
ikam("checkout", "main", TREE)
steps = [compare("as ingested")]
first = STORE
STORE = f"{WORK}/store2"
ikam("--group-size", "4096", "--slow-codec-max", "0", "ingest", TREE)
os.makedirs(f"{STORE}/cache", exist_ok=True)
shutil.copy(f"{first}/cache/sizes", f"{STORE}/cache/sizes")
steps.append(compare("same files ingested into a new store with other settings, first store's kept file copied in"))
files = sorted(os.path.join(d, f) for d, _, fs in os.walk(TREE) for f in fs)
texts = [f for f in files if f.endswith((".md", ".rs", ".py", ".txt"))][:3]
with open(texts[0], "ab") as f:
    f.write(b"\nA line added for E719.\n")
with open(texts[1], "r+b") as f:
    f.truncate(os.path.getsize(texts[1]) // 2)
open(texts[2], "wb").close()
with open(f"{TREE}/e719-new.txt", "wb") as f:
    f.write(b"a new file\n")
ikam("commit", TREE, "-m", "E719 edits")
steps.append(compare("3 files changed and 1 added, committed"))
ikam("repack")
ikam("gc")
steps.append(compare("repacked and gc"))
print(json.dumps(steps, indent=1))
