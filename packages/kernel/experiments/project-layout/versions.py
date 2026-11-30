"""E552: the same README versions stored three ways, each in a fresh store:
- commits: one path a project, a commit a version (v1..v6);
- copies: every version side by side in one commit (t/<slug>/vK.md);
- latest: only the newest version, one commit.
Each store is repacked, fscked and every file of every commit read back.

    python3 -I versions.py IKAM STORES_DIR HIST_ROOT
"""
import json, os, re, shutil, subprocess, sys, time

ikam, stores, root = sys.argv[1:4]


def run(store, *args):
    out = subprocess.run([ikam, "--store", store, *args], capture_output=True, text=True)
    if out.returncode != 0:
        sys.exit(f"{args}: {out.stderr[-2000:]}")
    return out.stdout


def stats(store):
    kv = dict(re.findall(r"(\w+)=(\S+)", run(store, "stats").splitlines()[0]))
    return int(kv["stored_bytes"])


def check(store, commits, dirs):
    bad = 0
    for c, d in zip(commits, dirs):
        dest = store + ".out"
        shutil.rmtree(dest, ignore_errors=True)
        run(store, "checkout", c, dest)
        a = subprocess.run(["diff", "-r", "-q", d, dest], capture_output=True)
        bad += a.returncode != 0
        shutil.rmtree(dest)
    return bad


for name, dirs in [("commits", [f"{root}/hist/v{k}" for k in range(1, 7)]),
                   ("copies", [f"{root}/hist-copies"]),
                   ("latest", [f"{root}/hist-latest"])]:
    store = f"{stores}/versions-{name}"
    shutil.rmtree(store, ignore_errors=True)
    t = time.time()
    commits = [run(store, "commit", d, "-m", os.path.basename(d)).split()[0] for d in dirs]
    before = stats(store)
    run(store, "repack")
    run(store, "gc")
    fsck = run(store, "fsck")
    after = stats(store)
    bad = check(store, commits, dirs)
    print(json.dumps({"layout": name, "commits": len(commits), "stored_before_repack": before,
                      "stored_after_repack": after, "mismatched_checkouts": bad,
                      "fsck": fsck.strip().splitlines()[-1][:80], "wall_s": round(time.time() - t, 1)}),
          flush=True)
