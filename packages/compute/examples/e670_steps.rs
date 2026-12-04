//! E670: compute's stored evaluation on the kernel's step cache
//! (`steps::eval_steps`, one recorded step per op, and
//! `steps::eval_graph_steps`, one step per graph) against E431's memo
//! (`memo::eval_stored`, `memo::eval_graph_stored`), on E458's sweeps over
//! the compute crate's own graphs: a first run, an exact rerun, a checked
//! rerun, reruns after one input changes and (E674) a first run on a store
//! in use, every input changed after the sweep, on a MemStore, an FsStore
//! or a PackStore. The memo's database is committed to a ref after each run
//! that adds records, as a live server keeps it; a step moves its own ref.
//! Every run's output ids are checked equal across the methods and
//! against `eval`. `checks` adds E442's bounded checks on an unrolled
//! damped chain, on the memo and on steps.
//!
//! Methods 2 and 3 have every option off (no batch, planned writes, no
//! kept lookups, no parts, no known values), as E670 ran; 4 turns on E671's batch; 5 and 6 E672's
//! plain writes; 7 and 8 are the defaults, which add E673's kept lookups
//! and (E677) step refs that wait for the store's next sync where it keeps
//! them in order without one (the ref log, or with ref files the later log,
//! E678, or with ref files alone in memory, E684); 9 and 10 are the
//! defaults with that off (E676's defaults), each
//! run making its step refs durable (with the later log, a record each and
//! one sync, E678); 11 checks per node one node at a time (before E679);
//! 12 is the whole graph without parts filed (E680 off) and 13 without
//! known values (E681 off); 14 and 15 are per node and the whole graph
//! with their values compressed as they are written (E683's raw values
//! off).
//! What is not an option applies to every steps method: the miss path
//! without a second lookup and the checked rerun that writes nothing
//! (E672), values hashed where they are encoded, a graph's input names
//! kept and, with the batch, object writes held for its syncs (E674), and a
//! whole graph's output list kept by its id (E675). On
//! disk, `cold` is an exact rerun by a new handle on the same store after
//! the sweep, as after a restart, and each method starts after a `sync`,
//! so none pays for the teardown of the one before it. An exact and a
//! checked rerun are each the mean of a run of them in a row, at least
//! three and as many as take 5 ms (E674; E670 timed one of each). Each
//! default runs next to the memo of its kind in every repetition, first in
//! even ones and second in odd ones, and is set against it by the median
//! of each repetition's own ratio (E674): on disk a first run's time
//! swings 2 to 5x over minutes with the machine's disk. Each phase that
//! writes is also timed with a sync of the store after it (E684): the
//! first run, the sweep (a run's mean with its share of one sync) and the
//! first run on a store in use, so steps whose refs wait for a sync pay
//! for it there; the memo's commits are durable already, and gc and the
//! cold rerun find nothing waiting.
//!
//! `cargo run --release --example e670_steps -- [reps] [mem|fs DIR|packs DIR|packs-files DIR|packs-log DIR] [hot] [checks]`
//! (`packs`: `db serve --packs`, ref files with the later log, E678;
//! `packs-files`: `--packs --no-later-log`; `packs-log`: `--live`'s ref log)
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

const METHODS: [&str; 16] = [
    "memo per node (eval_stored)",
    "memo whole graph (eval_graph_stored)",
    "steps per node, options off (eval_steps)",
    "steps whole graph, options off (eval_graph_steps)",
    "steps per node, batch (E671)",
    "steps per node, batch, plain writes (E672)",
    "steps whole graph, plain writes (E672)",
    "steps per node, defaults (E671 to E679)",
    "steps whole graph, defaults (E671 to E681)",
    "steps per node, defaults, durable step refs (E676)",
    "steps whole graph, defaults, durable step refs (E676)",
    "steps per node, defaults, checks one node at a time (before E679)",
    "steps whole graph, defaults, no parts filed (E680 off)",
    "steps whole graph, defaults, no known values (E681 off)",
    "steps per node, defaults, values compressed (E683 raw values off)",
    "steps whole graph, defaults, values compressed (E683 raw values off)",
];

/// The fewest exact or checked reruns timed in a row (E674).
const RERUNS: usize = 3;

/// Whether method `m` is per node.
fn per_node(m: usize) -> bool {
    matches!(m, 0 | 2 | 4 | 5 | 7 | 9 | 11 | 14)
}

/// The step options of method `m`, and the lookups its repo keeps.
fn options(m: usize) -> (StepOptions, usize) {
    let d = StepOptions::default();
    let keep = Repo::new(MemStore::default()).step_keep;
    match m {
        2 | 3 => (
            StepOptions {
                batch: false,
                plain_writes: false,
                sync_later: false,
                check_parts: false,
                known_bytes: 0,
                raw_values: false,
                ..d
            },
            0,
        ),
        4 => (StepOptions { plain_writes: false, sync_later: false, ..d }, 0),
        5 | 6 => (StepOptions { sync_later: false, ..d }, 0),
        9 | 10 => (StepOptions { sync_later: false, ..d }, keep),
        11 => (StepOptions { check_threads: 1, ..d }, keep),
        12 => (StepOptions { check_parts: false, ..d }, keep),
        13 => (StepOptions { known_bytes: 0, ..d }, keep),
        14 | 15 => (StepOptions { raw_values: false, ..d }, keep),
        _ => (d, keep),
    }
}

#[derive(Default, Clone)]
struct Row {
    cold: f64,
    first: f64,
    durable: f64,
    sweep_synced: f64,
    used_synced: f64,
    used: f64,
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

fn run<S: Store>(
    mk: &dyn Fn() -> Repo<S>,
    size: &dyn Fn(&Repo<S>) -> u64,
    w: &Work,
    method: usize,
    hot: bool,
    disk: bool,
) -> Row {
    let (o, keep) = options(method);
    let mk = || {
        let mut r = mk();
        r.plain_hot_writes = hot;
        r.step_keep = keep;
        r
    };
    let mut repo = mk();
    let gid = w.g.put(&mut repo).unwrap();
    let mut db: Db = repo.db_empty().unwrap();
    // On disk, each method starts with nothing waiting to be written
    // (E674): the previous method's teardown (its directory removed) is
    // flushed by whichever sync comes next, and a batch's one syncfs
    // (E671) flushes the whole filesystem, so without this a method would
    // pay for the one before it.
    if disk {
        let _ = std::process::Command::new("sync").status();
    }
    let want: Vec<Vec<Id>> =
        w.sweep.iter().map(|e| eval(&w.g, e).unwrap().iter().map(|t| Id::of_content(&t.encode())).collect()).collect();
    let ops = w.g.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    let run_env = |repo: &mut Repo<S>, db: &mut Db, e: &Env, want: &[Id], check: bool| -> (f64, usize) {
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
            m if per_node(m) => {
                let (ids, s) = eval_steps(repo, &w.g, e, check, &o).unwrap();
                (ids, s.misses)
            }
            _ => {
                let (ids, hit) = eval_graph_steps(repo, &w.g, &gid, e, check, &o).unwrap();
                (ids, if hit { 0 } else { ops })
            }
        };
        let us = t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(ids, want, "{} method {method}", w.name);
        (us, computed)
    };
    let once = |repo: &mut Repo<S>, db: &mut Db, i: usize, check: bool| run_env(repo, db, &w.sweep[i], &want[i], check);
    let (first, _) = once(&mut repo, &mut db, 0, false);
    // The first run and then a sync of the store (E684): what it takes for
    // everything the first run wrote to be durable. The memo's commit is
    // durable already; steps that wait for the next sync (E677, E678,
    // E684) pay for that sync here.
    let t0 = Instant::now();
    repo.sync().unwrap();
    let durable = first + t0.elapsed().as_secs_f64() * 1e6;
    // Exact and checked reruns write nothing, so each is the mean of a
    // run of them in a row (E674): at least RERUNS, and more until they
    // took 5 ms. A single one of a few microseconds is mostly the noise
    // of a first call.
    let repeat = |repo: &mut Repo<S>, db: &mut Db, check: bool| -> f64 {
        let (mut total, mut n) = (0.0, 0);
        while n < RERUNS || (total < 5000.0 && n < 10_000) {
            let (us, c) = once(repo, db, 0, check);
            assert!(check || c == 0, "{} method {method}: an exact rerun computes nothing", w.name);
            total += us;
            n += 1;
        }
        total / n as f64
    };
    let exact = repeat(&mut repo, &mut db, false);
    let check = repeat(&mut repo, &mut db, true);
    let b0 = size(&repo);
    let (o0, r0) = counts(repo.store());
    let mut ts = Vec::new();
    let mut comp = 0;
    for i in 1..w.sweep.len() {
        let (us, c) = once(&mut repo, &mut db, i, false);
        ts.push(us);
        comp += c;
    }
    // The sweep's runs and then a sync (E684), a run's share of it: what
    // its refs that wait cost to write, as the memo's commits are durable
    // already. After it, the ref files count in the store's bytes.
    let t0 = Instant::now();
    repo.sync().unwrap();
    let sweep_synced = (ts.iter().sum::<f64>() + t0.elapsed().as_secs_f64() * 1e6) / ts.len() as f64;
    let (o1, r1) = counts(repo.store());
    let b1 = size(&repo);
    // A first run on a store in use (E674): every input changed from the
    // first run's, after the sweep's records, as a new problem on a live
    // store. An empty store is the memo's best case, whose first commit
    // writes a small database.
    let fresh: Env = (w.sweep[0].iter())
        .map(|(k, t)| (k.clone(), Tensor { shape: t.shape.clone(), data: t.data.iter().map(|x| x * 1.25 + 0.125).collect() }))
        .collect();
    let used = match eval(&w.g, &fresh) {
        Ok(out) => {
            let ids: Vec<Id> = out.iter().map(|t| Id::of_content(&t.encode())).collect();
            run_env(&mut repo, &mut db, &fresh, &ids, false).0
        }
        Err(_) => f64::NAN,
    };
    let t0 = Instant::now();
    repo.sync().unwrap();
    let used_synced = used + t0.elapsed().as_secs_f64() * 1e6;
    // What a store's upkeep pays for the records: listing every ref (gc,
    // backup and fsck start there), then a gc.
    let t0 = Instant::now();
    let nrefs = repo.store().refs().unwrap().len();
    let list = t0.elapsed().as_secs_f64() * 1e3;
    let t0 = Instant::now();
    repo.gc().unwrap();
    let gc = t0.elapsed().as_secs_f64() * 1e3;
    assert_eq!(repo.store().refs().unwrap().len(), nrefs);
    // A new handle's exact rerun, as after a restart (disk stores).
    let cold = if disk {
        drop(repo);
        let mut repo = mk();
        let (cold, c) = once(&mut repo, &mut db, 0, false);
        assert_eq!(c, 0);
        cold
    } else {
        f64::NAN
    };
    let k = (w.sweep.len() - 1) as f64;
    Row {
        cold,
        first,
        durable,
        sweep_synced,
        used_synced,
        used,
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

/// A pack store's ref modes: ref files, ref files with the later log
/// (E678; `db serve --packs`), or the ref log (E172; `--live`).
#[derive(Clone, Copy, PartialEq)]
enum Refs {
    Files,
    Later,
    Log,
}

enum Kind {
    Mem,
    Fs(String),
    Packs(String, Refs),
}

fn one(kind: &Kind, w: &Work, m: usize, r: usize, hot: bool) -> Row {
    let dir = |d: &str| {
        let dir = format!("{d}/r{r}m{m}");
        let _ = std::fs::remove_dir_all(&dir);
        dir
    };
    match kind {
        Kind::Mem => run(&|| Repo::new(MemStore::default()), &|r| logical_bytes(r.store()), w, m, hot, false),
        Kind::Fs(d) => {
            let dir = dir(d);
            let row = run(
                &|| Repo::new(FsStore::open(&dir).unwrap()),
                &|_| dir_bytes(std::path::Path::new(&dir)),
                w,
                m,
                hot,
                true,
            );
            let _ = std::fs::remove_dir_all(&dir);
            row
        }
        Kind::Packs(d, log) => {
            let dir = dir(d);
            // `db serve`'s pack options: `--packs` (the later log, E678),
            // `--packs --no-later-log` (ref files) or `--live` (the ref log).
            let opts = PackOptions {
                lazy_checkpoint: true,
                ref_log: *log == Refs::Log,
                filters: true,
                later_log: *log == Refs::Later,
            };
            let row = run(
                &|| Repo::new(PackStore::open_with(&dir, opts).unwrap()),
                &|_| dir_bytes(std::path::Path::new(&dir)),
                w,
                m,
                hot,
                true,
            );
            let _ = std::fs::remove_dir_all(&dir);
            row
        }
    }
}

fn sweeps(kind: &Kind, reps: usize, hot: bool) {
    println!(
        "| workload (nodes) | method | first run | exact rerun | checked rerun | after one input changes | cold exact rerun | ops computed | objects | refs | store bytes | store after | list refs ms | gc ms | first run, store in use | first run, then sync | sweep run, then sync | in use, then sync | vs memo per node |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    // `E670_METHODS`: the methods to run, by number (as METHODS), comma separated.
    let methods: Vec<usize> = std::env::var("E670_METHODS")
        .map(|s| s.split(',').map(|m| m.trim().parse().unwrap()).collect())
        .unwrap_or_else(|_| (0..METHODS.len()).collect());
    let only = std::env::var("E670_ONLY").unwrap_or_default();
    let skip = std::env::var("E670_SKIP").ok().filter(|s| !s.is_empty());
    for w in works().into_iter().filter(|w| w.name.contains(&only) && !skip.as_ref().is_some_and(|s| w.name.contains(s))) {
        let mut rows: Vec<Vec<Row>> = vec![Vec::new(); METHODS.len()];
        // Each default runs next to the memo of its kind, first on even
        // repetitions and second on odd ones (E674): on disk a first run's
        // time swings 2 to 5x over minutes with the machine's disk, so the
        // pair is timed under the same conditions and neither always goes
        // first. The whole graph without parts (12) and without known
        // values (13) run next to the defaults (8), after them on even
        // repetitions and before them on odd ones (E681: in E680, 12
        // always ran after 8, on what 8 had warmed); so do the defaults
        // with values compressed, per node (14) after 7 and the whole graph
        // (15) after 8 (E683).
        const ORDER: [[usize; 16]; 2] = [
            [0, 7, 14, 1, 8, 12, 13, 15, 2, 3, 4, 5, 6, 9, 10, 11],
            [14, 7, 0, 15, 13, 12, 8, 1, 11, 10, 9, 6, 5, 4, 3, 2],
        ];
        for r in 0..reps {
            for m in ORDER[r % 2].into_iter().filter(|m| methods.contains(m)) {
                rows[m].push(one(kind, &w, m, r, hot));
            }
        }
        let med = |rs: &[Row], f: fn(&Row) -> f64| median(rs.iter().map(f).collect());
        // Each of the defaults against the memo of its kind, every phase:
        // memo time over steps time (above 1, steps are faster), the
        // median of each repetition's own ratio (E674; E670 divided the
        // medians).
        for (s, m) in [(7, 0), (8, 1), (9, 0), (10, 1), (5, 0), (6, 1), (11, 0), (12, 1), (13, 1), (14, 0), (15, 1)] {
            if rows[s].is_empty() || rows[m].is_empty() {
                continue;
            }
            let x = |f: fn(&Row) -> f64| median(rows[m].iter().zip(&rows[s]).map(|(a, b)| f(a) / f(b)).collect());
            let v = [x(|r| r.first), x(|r| r.exact), x(|r| r.check), x(|r| r.sweep), x(|r| r.cold), x(|r| r.used)];
            let lost = v.iter().any(|v| *v < 1.0);
            // E684: the phases that write, each then a sync, both sides
            // (first run, a sweep run's mean with its share of a sync, the
            // first run on a store in use); reported apart, as refs that
            // wait for a sync were a choice of E677.
            let synced = [x(|r| r.durable), x(|r| r.sweep_synced), x(|r| r.used_synced)];
            let lost_synced = synced.iter().any(|v| *v < 1.0);
            eprintln!(
                "VS\t{}\t{}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\tsynced\t{:.2}\t{:.2}\t{:.2}{}{}",
                w.name,
                METHODS[s],
                v[0],
                v[1],
                v[2],
                v[3],
                v[4],
                v[5],
                synced[0],
                synced[1],
                synced[2],
                if lost { "\tLOSES" } else { "" },
                if lost_synced { "\tLOSES-SYNCED" } else { "" }
            );
        }
        let base = if rows[0].is_empty() { f64::NAN } else { med(&rows[0], |r| r.sweep) };
        for (m, rs) in rows.iter().enumerate().filter(|(_, rs)| !rs.is_empty()) {
            let sweep = med(rs, |r| r.sweep);
            println!(
                "| {} ({}) | {} | {:.0} | {:.0} | {:.0} | {:.0} | {:.0} | {:.1} | {:.1} | {:.1} | {:.0} | {:.0} | {:.2} | {:.1} | {:.0} | {:.0} | {:.0} | {:.0} | {} |",
                w.name,
                w.g.nodes.len(),
                METHODS[m],
                med(rs, |r| r.first),
                med(rs, |r| r.exact),
                med(rs, |r| r.check),
                sweep,
                med(rs, |r| r.cold),
                med(rs, |r| r.computed),
                med(rs, |r| r.objects),
                med(rs, |r| r.refs),
                med(rs, |r| r.bytes),
                med(rs, |r| r.total),
                med(rs, |r| r.list),
                med(rs, |r| r.gc),
                med(rs, |r| r.used),
                med(rs, |r| r.durable),
                med(rs, |r| r.sweep_synced),
                med(rs, |r| r.used_synced),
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
        // Steps, E670's options and the defaults.
        for (name, (o, keep)) in [("steps per node, E670", options(2)), ("steps per node, defaults", options(7))] {
        let mut repo = Repo::new(MemStore::default());
        repo.step_keep = keep;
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
        println!("| {label} | {name} | {} | {rec:.1} | {exact:.1} | {bp:.1} | {bh:.1} | {v} | {kernel} | {added} |", g.nodes.len());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let reps: usize = args.get(1).map(|s| s.parse().unwrap()).unwrap_or(3);
    let kind = match args.get(2).map(|s| s.as_str()) {
        Some("fs") => Kind::Fs(args[3].clone()),
        Some("packs") => Kind::Packs(args[3].clone(), Refs::Later),
        Some("packs-files") => Kind::Packs(args[3].clone(), Refs::Files),
        Some("packs-log") => Kind::Packs(args[3].clone(), Refs::Log),
        _ => Kind::Mem,
    };
    let store = match &kind {
        Kind::Mem => "MemStore",
        Kind::Fs(_) => "FsStore",
        Kind::Packs(_, Refs::Files) => "PackStore (lazy checkpoint, filters, ref files)",
        Kind::Packs(_, Refs::Later) => "PackStore (lazy checkpoint, filters, ref files, later log)",
        Kind::Packs(_, Refs::Log) => "PackStore (lazy checkpoint, filters, ref log)",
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
