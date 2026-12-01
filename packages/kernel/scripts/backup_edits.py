#!/usr/bin/env python3
"""E579: what backups cost across a sequence of edits.

Replays a path of a git repository commit by commit (oldest first) into a
working directory. Each round commits the directory to an ikam store and
backs that store up (`ikam backup`), and keeps the same round three other
ways: a zstd -19 archive of the directory, a git commit (packed with
`git gc --aggressive` at the end) and a restic snapshot (compression max).
Then it restores every ikam snapshot into a fresh store, checks it out,
compares it byte for byte with the round's files and runs fsck.

    python3 scripts/backup_edits.py --git REPO --path PATH --rounds 40 \\
        --work DIR --ikam target/release/ikam [--all-commits]

`--concurrent` instead backs a store up over and over while another
process commits rounds to it, collects garbage and repacks it, then
restores and checks every snapshot.

Prints one JSON object. Sizes are apparent bytes (the files' lengths) and,
where it differs, bytes allocated on disk (`du`).
"""

import argparse
import json
import os
import shutil
import subprocess
import tarfile
import io
import time


def sh(args, **kw):
    return subprocess.run(args, check=True, capture_output=True, **kw)


def sizes(path):
    apparent = 0
    for root, _, files in os.walk(path):
        for f in files:
            apparent += os.lstat(os.path.join(root, f)).st_size
    allocated = int(sh(["du", "-s", "--block-size=1", path]).stdout.split()[0])
    return apparent, allocated


def commits(git, path, n, all_commits):
    args = ["git", "-C", git, "log", "--format=%H", "-n", str(n)]
    if not all_commits:
        args.append("--first-parent")
    out = sh(args + ["--", path]).stdout.decode().split()
    return list(reversed(out))


def extract(git, commit, path, dest):
    if os.path.exists(dest):
        shutil.rmtree(dest)
    os.makedirs(dest)
    data = sh(["git", "-C", git, "archive", commit, path]).stdout
    with tarfile.open(fileobj=io.BytesIO(data)) as t:
        t.extractall(dest, filter="data")
    return os.path.join(dest, path)


def ikam(binary, store, *args):
    return sh([binary, "--store", store, *args]).stdout.decode()


def report(line):
    return {k: v for k, v in (p.split("=", 1) for p in line.split())}


def same_tree(a, b):
    return subprocess.run(["diff", "-r", "-q", a, b], capture_output=True).returncode == 0


def restore_all(binary, backup, rounds_dir, work, n):
    """Restore each snapshot, check it out and compare with its round."""
    ok = 0
    for k in range(1, n + 1):
        out = os.path.join(work, f"restore-{k}")
        files = os.path.join(work, f"checkout-{k}")
        sh([binary, "backup", "restore", "--from", backup, "--snapshot", str(k), "--to", out, "--prune"])
        assert ikam(binary, out, "fsck").strip().endswith("ok"), f"fsck of snapshot {k}"
        ikam(binary, out, "checkout", "main", files)
        if rounds_dir is None or same_tree(files, rounds_dir[k - 1]):
            ok += 1
        shutil.rmtree(out)
        shutil.rmtree(files)
    return ok


def edits(a):
    w = a.work
    shutil.rmtree(w, ignore_errors=True)
    os.makedirs(w)
    src, bak, gitdir, restic = (os.path.join(w, d) for d in ("src", "backup", "git", "restic"))
    env = dict(os.environ, RESTIC_PASSWORD="bench-only", RESTIC_CACHE_DIR=os.path.join(w, "restic-cache"))
    sh(["restic", "-r", restic, "init"], env=env)
    sh(["git", "init", "-q", gitdir])
    rounds, kept, zstd_bytes = [], [], 0
    times = {"ikam_commit": 0.0, "ikam_backup": 0.0, "git": 0.0, "restic": 0.0}
    for i, c in enumerate(commits(a.git, a.path, a.rounds, a.all_commits)):
        tree = extract(a.git, c, a.path, os.path.join(w, f"round-{i + 1}"))
        kept.append(tree)
        t = time.time()
        ikam(a.ikam, src, "commit", tree, "-m", f"round {i + 1}")
        times["ikam_commit"] += time.time() - t
        t = time.time()
        r = report(ikam(a.ikam, src, "backup", "--to", bak))
        times["ikam_backup"] += time.time() - t
        tar = sh(["tar", "-C", tree, "-cf", "-", "."]).stdout
        z = len(sh(["zstd", "-19", "-T0", "-c"], input=tar).stdout)
        zstd_bytes += z
        t = time.time()
        for e in os.listdir(gitdir):
            if e != ".git":
                full = os.path.join(gitdir, e)
                shutil.rmtree(full) if os.path.isdir(full) else os.remove(full)
        shutil.copytree(tree, gitdir, dirs_exist_ok=True)
        sh(["git", "-C", gitdir, "add", "-A"])
        sh(["git", "-C", gitdir, "-c", "user.name=bench", "-c", "user.email=bench@invalid", "commit", "-q", "--allow-empty", "-m", str(i)])
        times["git"] += time.time() - t
        t = time.time()
        sh(["restic", "-r", restic, "backup", "--compression", "max", "--host", "bench", "."], env=env, cwd=tree)
        times["restic"] += time.time() - t
        rounds.append({
            "round": i + 1,
            "tree_bytes": len(tar),
            "zstd_round": z,
            "backup_added": int(r["bytes"]),
            "backup_objects": int(r["objects"]),
            "backup_total": sizes(bak)[0],
            "restic_total": sizes(restic)[0],
        })
    t = time.time()
    sh(["git", "-C", gitdir, "gc", "-q", "--aggressive", "--prune=now"])
    times["git_gc"] = time.time() - t
    repacked = os.path.join(w, "backup-repacked")
    shutil.copytree(bak, repacked)
    t = time.time()
    rp = ikam(a.ikam, repacked, "repack")
    times["ikam_repack_once"] = time.time() - t
    assert ikam(a.ikam, bak, "fsck").strip().endswith("ok")
    restored = restore_all(a.ikam, bak, kept, w, len(kept))
    git_objects = os.path.join(gitdir, ".git", "objects")
    return {
        "path": a.path,
        "rounds": len(kept),
        "commits": "all" if a.all_commits else "first-parent",
        "last_tree_bytes": rounds[-1]["tree_bytes"],
        "sum_tree_bytes": sum(r["tree_bytes"] for r in rounds),
        "ikam_source": sizes(src),
        "ikam_backup": sizes(bak),
        "ikam_backup_repacked": sizes(repacked),
        "ikam_backup_first_round": rounds[0]["backup_added"],
        "ikam_backup_later_rounds": sum(r["backup_added"] for r in rounds[1:]),
        "zstd_every_round": zstd_bytes,
        "zstd_first_round": rounds[0]["zstd_round"],
        "git_packed": sizes(git_objects),
        "restic": sizes(restic),
        "restored_exact": f"{restored}/{len(kept)}",
        "repack_once": rp.strip(),
        "seconds": {k: round(v, 1) for k, v in times.items()},
        "per_round": rounds,
    }


def concurrent(a):
    """Back up while another process writes, collects and repacks."""
    w = a.work
    shutil.rmtree(w, ignore_errors=True)
    os.makedirs(w)
    src, bak = os.path.join(w, "src"), os.path.join(w, "backup")
    trees = [extract(a.git, c, a.path, os.path.join(w, f"round-{i}"))
             for i, c in enumerate(commits(a.git, a.path, a.rounds, a.all_commits))]
    ikam(a.ikam, src, "commit", trees[0], "-m", "start")
    script = "; ".join(
        f"{a.ikam} --store {src} commit {t} -m r{i} >/dev/null"
        + (f"; {a.ikam} --store {src} gc >/dev/null; {a.ikam} --store {src} repack >/dev/null" if i % 5 == 4 else "")
        for i, t in enumerate(trees[1:]))
    writer = subprocess.Popen(["sh", "-c", script])
    runs, failed = 0, 0
    while writer.poll() is None or runs == 0:
        r = subprocess.run([a.ikam, "--store", src, "backup", "--to", bak], capture_output=True)
        runs += 1
        failed += r.returncode != 0
    assert writer.returncode == 0
    assert ikam(a.ikam, bak, "fsck").strip().endswith("ok")
    n = len(sh([a.ikam, "backup", "list", "--from", bak]).stdout.splitlines())
    restored = restore_all(a.ikam, bak, None, w, n)
    return {"path": a.path, "rounds": len(trees), "backup_runs": runs, "runs_failed": failed,
            "snapshots": n, "restored_and_fsck_clean": f"{restored}/{n}"}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--git", required=True)
    p.add_argument("--path", required=True)
    p.add_argument("--rounds", type=int, default=40)
    p.add_argument("--work", required=True)
    p.add_argument("--ikam", required=True)
    p.add_argument("--all-commits", action="store_true")
    p.add_argument("--concurrent", action="store_true")
    a = p.parse_args()
    a.ikam = os.path.abspath(a.ikam)
    print(json.dumps(concurrent(a) if a.concurrent else edits(a), indent=1))


if __name__ == "__main__":
    main()
