"""E760: is a cheap yardstick rank-faithful to the north score?

DuoDiscover's check (arXiv 2610.17184), applied to ikam's own self-loop:
every single change in self-loop/catalog.tsv is built and run once on the
full north set (the truth, deterministic bytes). Each north corpus alone is
a candidate yardstick. analyse() asks two things:

1. fidelity: Kendall tau between yardstick and truth over pairs whose truth
   differs (north is deterministic, so the noise floor is 0), with a
   permutation p-value; DuoDiscover keeps a yardstick at tau >= 0.5, p < 0.05.
2. replay: at a budget of B true runs, does "rank all by the yardstick,
   confirm the top B with the truth" find the keeps that "truth in catalog
   order" finds, and at what time cost?

Usage (a worktree of the commit under test, with its own target dir so
binaries from other worktrees are never reused):

    python3 fidelity.py run <worktree> <target-dir> <out.jsonl>
    python3 fidelity.py analyse <out.jsonl>
"""
import itertools, json, math, os, random, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
CATALOG = os.path.join(HERE, "..", "self-loop", "catalog.tsv")
CORPORA = ["north/cases", "north/multiformat", "north/tables"]
TOL_N = 0.005  # the self-loop's keep threshold on north (fixed.py)


def rows():
    out = []
    for line in open(CATALOG):
        if not line.startswith("#"):
            name, file, l, value, tries = line.rstrip("\n").split("\t")
            out.append(dict(name=name, file=file, line=l, value=value, tries=tries.split(",")))
    return out


def timed(cmd, cwd, env=None):
    t = time.time()
    r = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    return r, time.time() - t


def scores(stdout):
    out = {}
    for l in stdout.splitlines():
        if l.startswith("{"):
            j = json.loads(l)
            if j["corpus"] in CORPORA:
                out[j["corpus"]] = dict(kernel=j["kernel"], baseline=j["baseline"])
            elif j["corpus"] == "_north":
                out["_north"] = j["north_score"]
    return out


def run(wt, target, out):
    k = os.path.join(wt, "packages/kernel")
    env = dict(os.environ, CARGO_TARGET_DIR=target)
    exe = os.path.join(target, "release/examples/bench")
    done = set()
    if os.path.exists(out):
        done = {json.loads(l)["id"] for l in open(out)}
    cands = [("base", None, None)] + [(f"{r['name']}={v}", r, v) for r in rows() for v in r["tries"]]
    for cid, row, value in cands:
        if cid in done:
            continue
        rec = dict(id=cid)
        p = s = None
        try:
            if row:
                p = os.path.join(k, row["file"])
                s = open(p).read()
                assert s.count(row["line"]) == 1, row["line"]
                open(p, "w").write(s.replace(row["line"], row["line"].replace(f"= {row['value']};", f"= {value};")))
            b, rec["build_s"] = timed(["cargo", "build", "--release", "--example", "bench"], k, env)
            if b.returncode:
                rec["error"] = "build"
            else:
                r, rec["north_s"] = timed([exe, "--json", *CORPORA], k)
                rec["error"] = None if r.returncode == 0 else "bench"
                rec["scores"] = scores(r.stdout)
                if cid == "base":
                    for c in CORPORA:  # the yardsticks' own cost, each corpus alone
                        _, rec[f"{c}_s"] = timed([exe, "--json", c], k)
        finally:
            if p:
                open(p, "w").write(s)
        with open(out, "a") as f:
            f.write(json.dumps(rec) + "\n")
        print(cid, rec.get("error"), round(rec.get("build_s", 0)), round(rec.get("north_s", 0)), flush=True)


def tau(x, y):
    """Kendall tau over pairs whose truth y differs; yardstick ties count 0."""
    c = d = n = 0
    for i, j in itertools.combinations(range(len(y)), 2):
        if y[i] == y[j]:
            continue
        n += 1
        s = (x[i] - x[j]) * (y[i] - y[j])
        c += s > 0
        d += s < 0
    return (c - d) / n if n else float("nan"), n


def perm_p(x, y, t, reps=5000, seed=760):
    rnd, xs, hit = random.Random(seed), list(x), 0
    for _ in range(reps):
        rnd.shuffle(xs)
        hit += tau(xs, y)[0] >= t
    return (hit + 1) / (reps + 1)


def analyse(path):
    recs = [json.loads(l) for l in open(path)]
    base = next(r for r in recs if r["id"] == "base")
    ratio = lambda sc, c: sc[c]["kernel"] / sc[c]["baseline"]
    north = lambda sc: math.exp(sum(math.log(ratio(sc, c)) for c in CORPORA) / len(CORPORA))
    bn = north(base["scores"])
    assert abs(bn - base["scores"]["_north"]) < 1e-4
    ok = [r for r in recs if r["id"] != "base" and not r.get("error")]
    truth = [north(r["scores"]) / bn - 1 for r in ok]
    print(f"base north {bn:.4f}; {len(ok)} candidates ran, {len(recs) - 1 - len(ok)} failed")
    print(f"base cost: build {base['build_s']:.0f} s (first), full north {base['north_s']:.0f} s; "
          + ", ".join(f"{c} alone {base[c + '_s']:.0f} s" for c in CORPORA))
    builds = sorted(r["build_s"] for r in ok)
    print(f"candidate rebuild: median {builds[len(builds) // 2]:.0f} s, north run median "
          f"{sorted(r['north_s'] for r in ok)[len(ok) // 2]:.0f} s")
    keeps = {r["id"] for r, t in zip(ok, truth) if t < -TOL_N}
    print("true keeps (dn < -0.5%):", sorted(keeps) or "none")
    print("candidates whose bytes match base exactly:",
          sum(all(r["scores"][c] == base["scores"][c] for c in CORPORA) for r in ok))
    # A yardstick is a set of corpora: one alone, or two (geometric mean).
    sets = [(c,) for c in CORPORA] + list(itertools.combinations(CORPORA, 2))
    gm = lambda sc, cs: math.exp(sum(math.log(ratio(sc, c)) for c in cs) / len(cs))
    name = lambda cs: "+".join(c.split("/")[1] for c in cs)
    yard = {name(cs): [gm(r["scores"], cs) / gm(base["scores"], cs) - 1 for r in ok] for cs in sets}
    ycost = {name(cs): sum(base[c + "_s"] for c in cs) for cs in sets}
    print("\nyardstick fidelity (truth = full north; pairs with distinct truth)")
    for c in yard:
        t, n = tau(yard[c], truth)
        p = perm_p(yard[c], truth, t)
        verdict = "valid" if t >= 0.5 and p < 0.05 else "invalid"
        print(f"  {c:<22} tau {t:+.3f} over {n} pairs, p {p:.4f} -> {verdict}")
    print("\nreplay at a budget of B true runs (best dn found; keeps found)")
    order = list(range(len(ok)))  # catalog order: the loop's fixed ranking
    cost_full = sorted(r["build_s"] + r["north_s"] for r in ok)[len(ok) // 2]
    build = sorted(r["build_s"] for r in ok)[len(ok) // 2]
    for c in yard:
        rank = sorted(order, key=lambda i: yard[c][i])
        print(f"  yardstick {c}: screening all {len(ok)} costs ~{len(ok) * (build + ycost[c]) / 60:.0f} min "
              f"(full run of all: ~{len(ok) * cost_full / 60:.0f} min)")
        for B in (3, 5, 8, 12):
            pick_y, pick_t = rank[:B], order[:B]
            fy = {ok[i]["id"] for i in pick_y} & keeps
            ft = {ok[i]["id"] for i in pick_t} & keeps
            print(f"    B={B:<2} yardstick-first best {min(truth[i] for i in pick_y):+.4f} keeps {len(fy)}/{len(keeps)}"
                  f" | catalog-order best {min(truth[i] for i in pick_t):+.4f} keeps {len(ft)}/{len(keeps)}")
    print("\nseconds until the best candidate, and every keep, has been confirmed by the truth")
    print("  (truth in catalog order: build + north per candidate; yardstick first: build +")
    print("  yardstick for all, then north for each in yardstick order, reusing the build)")
    north_s = sorted(r["north_s"] for r in ok)[len(ok) // 2]
    best = min(range(len(ok)), key=lambda i: truth[i])
    want = [i for i in order if ok[i]["id"] in keeps] or [best]
    upto = lambda seq, targets, each: (seq.index(max(targets, key=seq.index)) + 1) * each
    # Each catalog constant is compiled in, so every candidate pays a rebuild;
    # "no rebuild" is the same sum as if the constants were read at run time.
    for label, b in (("with a rebuild each", build), ("no rebuild", 0)):
        t_best = (order.index(best) + 1) * (b + north_s)
        t_keep = upto(order, want, b + north_s)
        print(f"  {label}: truth only, best after {t_best / 60:.1f} min, every keep after "
              f"{t_keep / 60:.1f} min; all {len(ok)} after {len(ok) * (b + north_s) / 60:.1f} min")
        for c in yard:
            rank = sorted(order, key=lambda i: yard[c][i])
            screen = len(ok) * (b + ycost[c])
            print(f"    {c:<22} screen {screen / 60:.1f} min, best after "
                  f"{(screen + (rank.index(best) + 1) * north_s) / 60:.1f} min (rank {rank.index(best) + 1}), "
                  f"every keep after {(screen + upto(rank, want, north_s)) / 60:.1f} min")

    print("\nper candidate: id, truth dn, then each corpus's dn (cases, multiformat, tables)")
    for r, t in sorted(zip(ok, truth), key=lambda z: z[1]):
        i = ok.index(r)
        print(f"  {r['id']:<24} {t:+.4f}  " + "  ".join(f"{yard[name((c,))][i]:+.4f}" for c in CORPORA))


if __name__ == "__main__":
    if sys.argv[1] == "run":
        run(*sys.argv[2:5])
    else:
        analyse(sys.argv[2])
