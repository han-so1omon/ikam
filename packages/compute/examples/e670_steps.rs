//! E670: compute's stored evaluation on the kernel's step cache
//! (`steps::eval_steps`, one recorded step per op, and
//! `steps::eval_graph_steps`, one step per graph) against E431's memo
//! (`memo::eval_stored`, `memo::eval_graph_stored`), on E458's sweeps over
//! the compute crate's own graphs: a first run, an exact rerun, a checked
//! rerun, and reruns after one input changes, on a MemStore, an FsStore or
//! a PackStore. The memo's database is committed to a ref after each run
//! that adds records, as a live server keeps it; a step moves its own ref.
//! Every run's output ids are checked equal across the four and against
//! `eval`. `checks` adds E442's bounded checks on an unrolled damped
//! chain, on the memo and on steps.
//!
//! `cargo run --release --example e670_steps -- [reps] [mem|fs DIR|packs DIR|packs-log DIR] [hot] [checks]`
//! (`hot`: `Repo::plain_hot_writes`, content stored plain with no search
//! for plans, as in E458; `E670_ONLY` and `E670_SKIP` pick workloads by
//! a part of their names; `E670_METHODS` picks methods by number, as
//! `0,2`.)

use std::collections::BTreeMap;
use std::time::Instant;

use ikam_compute::Tensor;
use ikam_compute::bounds::{Verdict, fill_from_prediction};
use ikam_compute::eval::{Arith, Env, eval};
use ikam_compute::ir::{Graph, Op};
use ikam_compute::memo::{check_bounded, eval_graph_stored, eval_stored};
use ikam_compute::steps::{StepOptions, check_steps_bounded, eval_graph_steps, eval_steps};
use ikam_kernel::backends::{PackOptions, PackStore};
use ikam_kernel::{Db, FsStore, Id, MemStore, Repo, Store};

#[path = "common/workloads.rs"]
mod workloads;
use workloads::{Work, chain_step, median, works};

const METHODS: [&str; 4] =
    ["memo per node (eval_stored)", "memo whole graph (eval_graph_stored)", "steps per node (eval_steps)", "steps whole graph (eval_graph_steps)"];

#[derive(Default, Clone)]
struct Row {
    first: f64,
    exact: f64,
    check: f64,
    sweep: f64,
    computed: f64,
    objects: f64,
    refs: f64,
    bytes: f64,
    total: f64,
    list: f64,
    gc: f64,
}

fn dir_bytes(p: &std::path::Path) -> u64 {
    let mut t = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let m = e.metadata().unwrap();
            t += if m.is_dir() { dir_bytes(&e.path()) } else { m.len() };
        }
    }
    t
}

/// Objects' stored lengths and refs (name and id): what a MemStore holds.
fn logical_bytes<S: Store>(s: &S) -> u64 {
    let objs: usize = s.ids().unwrap().iter().map(|id| s.stored_len(id).unwrap()).sum();
    let refs: usize = s.refs().unwrap().iter().map(|(n, _)| n.len() + 32).sum();
    (objs + refs) as u64
}

fn counts<S: Store>(s: &S) -> (usize, usize) {
    (s.ids().unwrap().len(), s.refs().unwrap().len())
}

fn run<S: Store>(mk: &dyn Fn() -> Repo<S>, size: &dyn Fn(&Repo<S>) -> u64, w: &Work, method: usize, hot: bool) -> Row {
    let mut repo = mk();
    repo.plain_hot_writes = hot;
    let gid = w.g.put(&mut repo).unwrap();
    let mut db: Db = repo.db_empty().unwrap();
    let o = StepOptions::default();
    let want: Vec<Vec<Id>> =
        w.sweep.iter().map(|e| eval(&w.g, e).unwrap().iter().map(|t| Id::of_content(&t.encode())).collect()).collect();
    let ops = w.g.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    let once = |repo: &mut Repo<S>, db: &mut Db, i: usize, check: bool| -> (f64, usize) {
        let e = &w.sweep[i];
        let t0 = Instant::now();
        let (ids, computed) = match method {
            0 | 1 => {
                let (ids, d2, computed) = if method == 0 {
                    let (ids, d2, s) = eval_stored(repo, db, &w.g, e, check).unwrap();
                    (ids, d2, s.misses)
                } else {
                    let (ids, d2, hit) = eval_graph_stored(repo, db, &w.g, &gid, e, check).unwrap();
                    (ids, d2, if hit { 0 } else { ops })
                };
                if d2 != *db {
                    repo.db_commit("heads/compute", &d2, "eval").unwrap();
                    *db = d2;
                }
                (ids, computed)
            }
            2 => {
                let (ids, s) = eval_steps(repo, &w.g, e, check, &o).unwrap();
                (ids, s.misses)
            }
            _ => {
                let (ids, hit) = eval_graph_steps(repo, &w.g, &gid, e, check, &o).unwrap();
                (ids, if hit { 0 } else { ops })
            }
        };
        let us = t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(ids, want[i], "{} method {method}", w.name);
        (us, computed)
    };
    let (first, _) = once(&mut repo, &mut db, 0, false);
    let (exact, c) = once(&mut repo, &mut db, 0, false);
    assert_eq!(c, 0, "{} method {method}: an exact rerun computes nothing", w.name);
    let (check, _) = once(&mut repo, &mut db, 0, true);
    let b0 = size(&repo);
    let (o0, r0) = counts(repo.store());
    let mut ts = Vec::new();
    let mut comp = 0;
    for i in 1..w.sweep.len() {
        let (us, c) = once(&mut repo, &mut db, i, false);
        ts.push(us);
        comp += c;
    }
    let (o1, r1) = counts(repo.store());
    let b1 = size(&repo);
    // What a store's upkeep pays for the records: listing every ref (gc,
    // backup and fsck start there), then a gc.
    let t0 = Instant::now();
    let nrefs = repo.store().refs().unwrap().len();
    let list = t0.elapsed().as_secs_f64() * 1e3;
    let t0 = Instant::now();
    repo.gc().unwrap();
    let gc = t0.elapsed().as_secs_f64() * 1e3;
    assert_eq!(repo.store().refs().unwrap().len(), nrefs);
    let k = (w.sweep.len() - 1) as f64;
    Row {
        first,
        exact,
        check,
        sweep: median(ts),
        computed: comp as f64 / k,
        objects: (o1 - o0) as f64 / k,
        refs: (r1 - r0) as f64 / k,
        bytes: (b1 - b0) as f64 / k,
        total: b1 as f64,
        list,
        gc,
    }
}

enum Kind {
    Mem,
    Fs(String),
    Packs(String, bool),
}

fn one(kind: &Kind, w: &Work, m: usize, r: usize, hot: bool) -> Row {
    let dir = |d: &str| {
        let dir = format!("{d}/r{r}m{m}");
        let _ = std::fs::remove_dir_all(&dir);
        dir
    };
    match kind {
        Kind::Mem => run(&|| Repo::new(MemStore::default()), &|r| logical_bytes(r.store()), w, m, hot),
        Kind::Fs(d) => {
            let dir = dir(d);
            let row = run(
                &|| Repo::new(FsStore::open(&dir).unwrap()),
                &|_| dir_bytes(std::path::Path::new(&dir)),
                w,
                m,
                hot,
            );
            let _ = std::fs::remove_dir_all(&dir);
            row
        }
        Kind::Packs(d, log) => {
            let dir = dir(d);
            // `db serve --packs`'s options, with or without E172's ref log.
            let opts = PackOptions { lazy_checkpoint: true, ref_log: *log, filters: true };
            let row = run(
                &|| Repo::new(PackStore::open_with(&dir, opts).unwrap()),
                &|_| dir_bytes(std::path::Path::new(&dir)),
                w,
                m,
                hot,
            );
            let _ = std::fs::remove_dir_all(&dir);
            row
        }
    }
}

fn sweeps(kind: &Kind, reps: usize, hot: bool) {
    println!(
        "| workload (nodes) | method | first run | exact rerun | checked rerun | after one input changes | ops computed | objects | refs | store bytes | store after | list refs ms | gc ms | vs memo per node |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    // `E670_METHODS`: the methods to run, by number (as METHODS), comma separated.
    let methods: Vec<usize> = std::env::var("E670_METHODS")
        .map(|s| s.split(',').map(|m| m.trim().parse().unwrap()).collect())
        .unwrap_or_else(|_| (0..METHODS.len()).collect());
    let only = std::env::var("E670_ONLY").unwrap_or_default();
    let skip = std::env::var("E670_SKIP").ok().filter(|s| !s.is_empty());
    for w in works().into_iter().filter(|w| w.name.contains(&only) && !skip.as_ref().is_some_and(|s| w.name.contains(s))) {
        let mut rows: Vec<Vec<Row>> = vec![Vec::new(); METHODS.len()];
        for r in 0..reps {
            for (m, rs) in rows.iter_mut().enumerate().filter(|(m, _)| methods.contains(m)) {
                rs.push(one(kind, &w, m, r, hot));
            }
        }
        let med = |rs: &[Row], f: fn(&Row) -> f64| median(rs.iter().map(f).collect());
        let base = if rows[0].is_empty() { f64::NAN } else { med(&rows[0], |r| r.sweep) };
        for (m, rs) in rows.iter().enumerate().filter(|(_, rs)| !rs.is_empty()) {
            let sweep = med(rs, |r| r.sweep);
            println!(
                "| {} ({}) | {} | {:.0} | {:.0} | {:.0} | {:.0} | {:.1} | {:.1} | {:.1} | {:.0} | {:.0} | {:.2} | {:.1} | {} |",
                w.name,
                w.g.nodes.len(),
                METHODS[m],
                med(rs, |r| r.first),
                med(rs, |r| r.exact),
                med(rs, |r| r.check),
                sweep,
                med(rs, |r| r.computed),
                med(rs, |r| r.objects),
                med(rs, |r| r.refs),
                med(rs, |r| r.bytes),
                med(rs, |r| r.total),
                med(rs, |r| r.list),
                med(rs, |r| r.gc),
                if base.is_nan() { "-".to_string() } else { format!("{:.2}x", base / sweep) }
            );
        }
    }
}

/// float_bounds.rs's unrolled loop: `steps` chain steps in one graph, with
/// a local bound on each step's state or a carried one on the last.
fn unrolled(step: &Graph, steps: usize, per_step: bool) -> Graph {
    let mut g = Graph::new();
    let mut s = g.input("s");
    let b = Op::Within { ulp: 0, abs: 0.0, rel: 0.0, local: per_step };
    for k in 1..=steps {
        let uk = g.scalar(50.0 * libm::sin(2.0 * std::f64::consts::PI * 3.0 * k as f64 * 1e-3));
        let out = g.inline(step, &BTreeMap::from([("s".into(), s), ("u".into(), uk)])).unwrap()[0];
        s = if per_step || k == steps { g.push(b.clone(), &[out]) } else { out };
    }
    g.outputs = vec![s];
    g
}

fn ms<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let t0 = Instant::now();
    let v = f();
    (v, t0.elapsed().as_secs_f64() * 1e3)
}

fn verdicts(r: &ikam_compute::bounds::Report) -> String {
    let c = |v| r.bounds.iter().filter(|b| b.verdict == v).count();
    format!("{} / {} / {}", c(Verdict::Same), c(Verdict::Within), c(Verdict::Outside))
}

/// E442's checks on the store, the memo against steps: recording, the
/// exact check, the bounded check with the pinned and the host arithmetic.
fn checks() {
    println!("\n## Bounded checks, damped chain unrolled 1,000 steps (MemStore, ms)\n");
    println!(
        "| bounds | records | nodes | record | exact check | bounded, pinned | bounded, host | verdicts (same / within / outside) | kernel reruns (agree) | bytes the host check adds |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let mut s0 = vec![0.0; 16];
    for (i, v) in s0.iter_mut().take(8).enumerate() {
        *v = 0.01 * (i as f64 + 1.0);
    }
    let env = Env::from([("s".into(), Tensor::vector(s0))]);
    let step = chain_step(5.0);
    for (label, per_step, factor) in [
        ("per step, predicted x 1", true, 1.0),
        ("final only, predicted x 1", false, 1.0),
        ("final only, abs 1e-12", false, 0.0),
    ] {
        let g = unrolled(&step, 1000, per_step);
        let g = if factor > 0.0 {
            fill_from_prediction(&g, &env, &BTreeMap::new(), factor).unwrap()
        } else {
            let mut h = g.clone();
            let o = h.outputs[0];
            h.nodes[o].op = Op::Within { ulp: 0, abs: 1e-12, rel: 0.0, local: false };
            h
        };
        // The memo.
        let mut repo = Repo::new(MemStore::default());
        let db0 = repo.db_empty().unwrap();
        let ((_, db, _), rec) = ms(|| eval_stored(&mut repo, &db0, &g, &env, false).unwrap());
        let (_, exact) = ms(|| eval_stored(&mut repo, &db, &g, &env, true).unwrap());
        let (rp, bp) = ms(|| check_bounded(&repo, &db, &g, &env, Arith::Pinned).unwrap());
        assert!(rp.same());
        let b0 = logical_bytes(repo.store());
        let (rh, bh) = ms(|| check_bounded(&repo, &db, &g, &env, Arith::Host));
        let added = logical_bytes(repo.store()) - b0;
        let memo = rh.as_ref().map(verdicts).unwrap_or_else(|e| format!("refused: {e}"));
        println!(
            "| {label} | memo per node | {} | {rec:.1} | {exact:.1} | {bp:.1} | {bh:.1} | {memo} | - | {added} |",
            g.nodes.len()
        );
        // Steps.
        let mut repo = Repo::new(MemStore::default());
        let o = StepOptions::default();
        let (_, rec) = ms(|| eval_steps(&mut repo, &g, &env, false, &o).unwrap());
        let (_, exact) = ms(|| eval_steps(&mut repo, &g, &env, true, &o).unwrap());
        let (sp, bp) = ms(|| check_steps_bounded(&mut repo, &g, &env, Arith::Pinned, &o).unwrap());
        assert!(sp.report.same() && sp.reruns.is_empty());
        let b0 = logical_bytes(repo.store());
        let (sh, bh) = ms(|| check_steps_bounded(&mut repo, &g, &env, Arith::Host, &o));
        let added = logical_bytes(repo.store()) - b0;
        let (v, kernel) = match &sh {
            Ok(r) => {
                if let Ok(m) = &rh {
                    assert_eq!(&r.report, m, "{label}: the two checks agree");
                }
                let agree = r
                    .reruns
                    .iter()
                    .filter(|(i, run)| {
                        let compute = r.report.bounds.iter().find(|b| b.node == *i).map(|b| b.verdict != Verdict::Outside);
                        run.within == compute
                    })
                    .count();
                (verdicts(&r.report), format!("{} ({agree})", r.reruns.len()))
            }
            Err(e) => (format!("refused: {e}"), "-".into()),
        };
        println!("| {label} | steps per node | {} | {rec:.1} | {exact:.1} | {bp:.1} | {bh:.1} | {v} | {kernel} | {added} |", g.nodes.len());
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let reps: usize = args.get(1).map(|s| s.parse().unwrap()).unwrap_or(3);
    let kind = match args.get(2).map(|s| s.as_str()) {
        Some("fs") => Kind::Fs(args[3].clone()),
        Some("packs") => Kind::Packs(args[3].clone(), false),
        Some("packs-log") => Kind::Packs(args[3].clone(), true),
        _ => Kind::Mem,
    };
    let store = match &kind {
        Kind::Mem => "MemStore",
        Kind::Fs(_) => "FsStore",
        Kind::Packs(_, false) => "PackStore (lazy checkpoint, filters)",
        Kind::Packs(_, true) => "PackStore (lazy checkpoint, filters, ref log)",
    };
    let hot = args.iter().any(|a| a == "hot");
    println!(
        "## stored evaluation, {store}{}; us a run, median of {reps} (each run's sweep median); ops computed, objects, refs and store bytes added a sweep run; store after the sweep in bytes\n",
        if hot { ", plain hot writes" } else { "" }
    );
    sweeps(&kind, reps, hot);
    if args.iter().any(|a| a == "checks") {
        checks();
    }
}
