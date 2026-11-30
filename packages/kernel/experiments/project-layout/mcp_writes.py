"""E554: the same text files put into a fresh store through `ikam mcp`
`write` + `commit` (one commit per case folder, as an agent filling projects
one at a time) versus `ikam ingest`. Bytes are read before and after
`repack` + `gc`; every file is read back from the last commit.

    python3 -I mcp_writes.py IKAM STORES_DIR TEXT_ROOT [MCP_FLAG ...]

Prints one JSON line."""
import json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcpc import Mcp

ikam, stores, root = sys.argv[1:4]
flags = sys.argv[4:]
tag = "mcp" + "".join(f.replace("-", "").replace("=", "_") for f in flags)
store = os.path.join(stores, "e554", tag)
shutil.rmtree(store, ignore_errors=True)
os.makedirs(store)


def run(*args):
    out = subprocess.run([ikam, "--store", store, *args], capture_output=True, text=True)
    if out.returncode != 0:
        sys.exit(f"{args}: {out.stderr[-2000:]}")
    return out.stdout


def stored():
    return int(dict(re.findall(r"(\w+)=(\S+)", run("stats").splitlines()[0]))["stored_bytes"])


t = time.time()
m = Mcp(ikam, store, flags)
files = 0
for case in sorted(os.listdir(root)):
    for d, _, fs in os.walk(os.path.join(root, case)):
        for f in sorted(fs):
            p = os.path.join(d, f)
            m.call("write", path=os.path.relpath(p, root), content=open(p, encoding="utf-8").read())
            files += 1
    m.call("commit", message=case)
m.close()
write_s = round(time.time() - t, 1)
before = stored()
t = time.time()
run("repack")
run("gc")
repack_s = round(time.time() - t, 1)
after = stored()
dest = store + ".out"
shutil.rmtree(dest, ignore_errors=True)
run("checkout", "main", dest)
bad = subprocess.run(["diff", "-r", "-q", root, dest], capture_output=True).returncode != 0
shutil.rmtree(dest)
print(json.dumps({"layout": tag, "files": files, "stored_before_repack": before,
                  "stored_after_repack": after, "write_s": write_s, "repack_s": repack_s, "checkout_differs": bad,
                  "fsck": run("fsck").strip().splitlines()[-1][:80]}), flush=True)
