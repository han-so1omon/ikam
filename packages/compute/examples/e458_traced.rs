//! E458: stored evaluation with one trace per run (`trace::eval_traced`)
//! against E431's per-node records (`memo::eval_stored`) and whole-graph
//! records (`memo::eval_graph_stored`), on parameter sweeps over the
//! compute crate's own graphs: a first run, an exact rerun, and reruns
//! after one input changes. Every run's output ids are checked equal
//! across the three and against `eval`.
//!
//! `cargo run --release --example e458_traced -- [reps] [mem|fs DIR] [hot]`

use std::collections::BTreeMap;
use std::time::Instant;

use ikam_compute::Tensor;
use ikam_compute::eval::{Env, eval};
use ikam_compute::grad::{grad, hvp};
use ikam_compute::ir::{Graph, Op, V};
use ikam_compute::memo::{eval_graph_stored, eval_stored};
use ikam_compute::trace::{Keep, eval_traced};
use ikam_kernel::{Db, FsStore, Id, MemStore, Repo, Store};

fn loaded_rod(n: usize) -> (Graph, V, BTreeMap<String, Vec<usize>>) {
    let mut g = Graph::new();
    let phi = g.input("phi");
    let load = g.input("load");
    let h = 1.0 / n as f64;
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let sh = g.concat(&[zero, prev]);
    let d = g.sub(phi, sh);
    let mut w = vec![1.0 / (2.0 * h); n];
    w[0] = 1.0 / h;
    let w = g.konst(Tensor::vector(w));
    let dd = g.mul(d, d);
    let wd = g.mul(w, dd);
    let bend = g.sum(wd);
    let s = g.unary(Op::Sin, phi);
    let ys = g.sum(s);
    let hh = g.scalar(h);
    let lh = g.mul(load, hh);
    let wp = g.mul(lh, ys);
    let e = g.sub(bend, wp);
    (g, e, BTreeMap::from([("phi".into(), vec![n]), ("load".into(), vec![])]))
}

/// tests/engine.rs's mixed graph (every differentiable op, four inputs).
fn mixed() -> (Graph, V, BTreeMap<String, Vec<usize>>, Env) {
    let t = |s: &[usize], d: &[f64]| Tensor::new(s.to_vec(), d.to_vec()).unwrap();
    let mut g = Graph::new();
    let w = g.input("w");
    let x = g.input("x");
    let u = g.input("u");
    let k = g.input("k");
    let y = g.push(Op::MatMul, &[w, x]);
    let yt = g.push(Op::Transpose, &[y]);
    let ys = g.unary(Op::Sin, yt);
    let ye = g.unary(Op::Exp, ys);
    let a = g.mul(ye, yt);
    let fl = g.scalar(0.1);
    let m = g.max(yt, fl);
    let a = g.add(a, m);
    let s1 = g.sum(a);
    let c = g.cumsum(u);
    let sl = g.slice(c, 1, 3);
    let p = g.concat(&[sl, u]);
    let pp = g.mul(p, p);
    let one = g.scalar(1.0);
    let q = g.add(pp, one);
    let l = g.unary(Op::Ln, q);
    let r = g.unary(Op::Sqrt, q);
    let th = g.unary(Op::Tanh, p);
    let co = g.unary(Op::Cos, p);
    let z = g.add(l, r);
    let z = g.add(z, th);
    let z = g.sub(z, co);
    let z = g.div(z, k);
    let pad = g.push(Op::Pad { start: 2, total: 10 }, &[z]);
    let neg = g.neg(pad);
    let s2 = g.sum(neg);
    let col = g.push(Op::Reshape { shape: vec![5, 1] }, &[u]);
    let row = g.push(Op::Transpose, &[col]);
    let outer = g.push(Op::MatMul, &[col, row]);
    let o2 = g.mul(outer, outer);
    let s3 = g.sum(o2);
    let f = g.add(s1, s2);
    let f = g.add(f, s3);
    let shapes = BTreeMap::from([
        ("w".into(), vec![2, 3]),
        ("x".into(), vec![3, 1]),
        ("u".into(), vec![5]),
        ("k".into(), vec![]),
    ]);
    let env = Env::from([
        ("w".into(), t(&[2, 3], &[0.3, -0.2, 0.5, 0.1, 0.4, -0.6])),
        ("x".into(), t(&[3, 1], &[1.0, 0.5, -0.25])),
        ("u".into(), t(&[5], &[0.2, -0.7, 1.1, 0.05, -0.3])),
        ("k".into(), Tensor::scalar(1.7)),
    ]);
    (g, f, shapes, env)
}

/// examples/float_bounds.rs's damped chain step (8 masses, a tanh
/// nonlinearity, symplectic Euler at dt 1e-3), with its forcing `u` as an
/// input.
fn chain_step(c: f64) -> Graph {
    let n = 8;
    let k = 1e4;
    let mut kd = vec![0.0; n * n];
    for i in 0..n {
        kd[i * n + i] = 2.0 * k;
        if i > 0 {
            kd[i * n + i - 1] = -k;
        }
        if i + 1 < n {
            kd[i * n + i + 1] = -k;
        }
    }
    let mut g = Graph::new();
    let s = g.input("s");
    let u = g.input("u");
    let q = g.slice(s, 0, n);
    let p = g.slice(s, n, n);
    let kmat = g.konst(Tensor::new(vec![n, n], kd).unwrap());
    let qc = g.push(Op::Reshape { shape: vec![n, 1] }, &[q]);
    let kq = g.push(Op::MatMul, &[kmat, qc]);
    let kq = g.push(Op::Reshape { shape: vec![n] }, &[kq]);
    let th = g.unary(Op::Tanh, q);
    let beta = g.scalar(50.0);
    let nl = g.mul(beta, th);
    let cc = g.scalar(c);
    let damp = g.mul(cc, p);
    let f = g.add(kq, nl);
    let f = g.add(f, damp);
    let f = g.neg(f);
    let mut e0 = vec![0.0; n];
    e0[0] = 1.0;
    let e0 = g.konst(Tensor::vector(e0));
    let fu = g.mul(u, e0);
    let f = g.add(f, fu);
    let dt = g.scalar(1e-3);
    let dp = g.mul(dt, f);
    let p2 = g.add(p, dp);
    let dq = g.mul(dt, p2);
    let q2 = g.add(q, dq);
    let out = g.concat(&[q2, p2]);
    g.outputs = vec![out];
    g
}

/// `steps` chain steps unrolled into one graph, the forcing at step k the
/// amplitude of its window (inputs `a0`..`a{windows-1}`) times a sine:
/// a piecewise forcing schedule, as a what-if over one window of a
/// simulation is.
fn unrolled_chain(steps: usize, windows: usize) -> Graph {
    let step = chain_step(5.0);
    let mut g = Graph::new();
    let mut s = g.input("s");
    let amps: Vec<V> = (0..windows).map(|w| g.input(&format!("a{w}"))).collect();
    for k in 1..=steps {
        let shape = g.scalar((2.0 * std::f64::consts::PI * 3.0 * k as f64 * 1e-3).sin());
        let uk = g.mul(amps[(k - 1) * windows / steps], shape);
        s = g.inline(&step, &BTreeMap::from([("s".into(), s), ("u".into(), uk)])).unwrap()[0];
    }
    g.outputs = vec![s];
    g
}

/// Expensive nodes ahead of a cheap parameter: three n-by-n matrix
/// products of `m` (an assembly, say), then a scale `s` and a sum.
fn matrix_stage(n: usize) -> (Graph, Tensor) {
    let mut g = Graph::new();
    let m = g.input("m");
    let s = g.input("s");
    let p = g.push(Op::MatMul, &[m, m]);
    let q = g.push(Op::MatMul, &[p, m]);
    let mt = g.push(Op::Transpose, &[m]);
    let r = g.push(Op::MatMul, &[q, mt]);
    let y = g.mul(r, s);
    let t = g.unary(Op::Tanh, y);
    let out = g.push(Op::Sum, &[t]);
    g.outputs = vec![out];
    let data = (0..n * n).map(|i| ((i * 7919 % 1000) as f64 / 1000.0 - 0.5) / n as f64).collect();
    (g, Tensor::new(vec![n, n], data).unwrap())
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// A workload: a graph and the sweep's environments (the first is the
/// first run; each later one changes the swept input).
struct Work {
    name: String,
    g: Graph,
    sweep: Vec<Env>,
}

fn works() -> Vec<Work> {
    let mut out = Vec::new();
    for n in [100usize, 1000] {
        let (g, e, shapes) = loaded_rod(n);
        let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
        let phi = Tensor::vector((0..n).map(|i| 0.5 * (i as f64 / n as f64)).collect());
        let mk =
            |load: f64, phi: &Tensor| Env::from([("phi".into(), phi.clone()), ("load".into(), Tensor::scalar(load))]);
        out.push(Work {
            name: format!("rod gradient n={n}, load sweep"),
            g: gg.clone(),
            sweep: (0..41).map(|i| mk(0.05 * i as f64, &phi)).collect(),
        });
        out.push(Work {
            name: format!("rod gradient n={n}, phi sweep (every node reads phi)"),
            g: gg,
            sweep: (0..41)
                .map(|i| mk(1.0, &Tensor::vector(phi.data.iter().map(|p| p * (1.0 + 0.01 * i as f64)).collect())))
                .collect(),
        });
        let hh = hvp(&g, &shapes, e, &["phi"]).unwrap();
        out.push(Work {
            name: format!("rod HVP n={n}, v sweep (CG directions)"),
            g: hh,
            sweep: (0..41)
                .map(|i| {
                    let mut en = mk(1.0, &phi);
                    en.insert(
                        "v:phi".into(),
                        Tensor::vector((0..n).map(|j| ((j % 13) as f64 - 6.0) * (1.0 + 0.01 * i as f64)).collect()),
                    );
                    en
                })
                .collect(),
        });
    }
    let (g, f, shapes, env) = mixed();
    let mg = grad(&g, &shapes, f, &["w", "x", "u", "k"]).unwrap();
    let chain = unrolled_chain(1000, 10);
    let mut s0 = vec![0.0; 16];
    for (i, v) in s0.iter_mut().take(8).enumerate() {
        *v = 0.01 * (i as f64 + 1.0);
    }
    let base: Env = std::iter::once(("s".to_string(), Tensor::vector(s0)))
        .chain((0..10).map(|w| (format!("a{w}"), Tensor::scalar(50.0))))
        .collect();
    for (label, which) in [("last window", 9usize), ("middle window", 5), ("first window", 0)] {
        out.push(Work {
            name: format!("chain unrolled 1,000 steps, {label}'s forcing sweep"),
            g: chain.clone(),
            sweep: (0..6)
                .map(|i| {
                    let mut e = base.clone();
                    e.insert(format!("a{which}"), Tensor::scalar(50.0 + 2.0 * i as f64));
                    e
                })
                .collect(),
        });
    }
    let (mg3, m0) = matrix_stage(128);
    let mk3 = |m: &Tensor, s: f64| Env::from([("m".into(), m.clone()), ("s".into(), Tensor::scalar(s))]);
    out.push(Work {
        name: "matrix stage n=128, scale sweep (products reused)".into(),
        g: mg3.clone(),
        sweep: (0..21).map(|i| mk3(&m0, 1.0 + 0.1 * i as f64)).collect(),
    });
    out.push(Work {
        name: "matrix stage n=128, matrix sweep (nothing reusable)".into(),
        g: mg3,
        sweep: (0..21)
            .map(|i| {
                mk3(
                    &Tensor::new(m0.shape.clone(), m0.data.iter().map(|v| v * (1.0 + 0.01 * i as f64)).collect())
                        .unwrap(),
                    1.0,
                )
            })
            .collect(),
    });
    out.push(Work {
        name: "mixed gradient, k sweep (one input of four)".into(),
        g: mg,
        sweep: (0..41)
            .map(|i| {
                let mut e = env.clone();
                e.insert("k".into(), Tensor::scalar(1.0 + 0.05 * i as f64));
                e
            })
            .collect(),
    });
    out
}

#[derive(Default, Clone)]
struct Row {
    first: f64,
    exact: f64,
    sweep: f64,
    computed: f64,
    events: f64,
    bytes: f64,
    listed: f64,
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

fn run<S: Store>(mk: &dyn Fn() -> Repo<S>, size: &dyn Fn() -> u64, w: &Work, method: usize, hot: bool) -> Row {
    let mut repo = mk();
    repo.plain_hot_writes = hot;
    let gid = w.g.put(&mut repo).unwrap();
    let mut db: Db = repo.db_empty().unwrap();
    let want: Vec<Vec<Id>> =
        w.sweep.iter().map(|e| eval(&w.g, e).unwrap().iter().map(|t| Id::of_content(&t.encode())).collect()).collect();
    let once = |repo: &mut Repo<S>, db: &mut Db, i: usize| -> (f64, usize, usize) {
        let e = &w.sweep[i];
        let t0 = Instant::now();
        let inputs = w.g.nodes.iter().filter(|n| matches!(n.op, Op::Input(_))).count();
        let (ids, d2, computed, listed) = match method {
            0 => {
                let (ids, d2, s) = eval_stored(repo, db, &w.g, e, false).unwrap();
                (ids, d2, s.misses, w.g.nodes.len() - inputs)
            }
            1 => {
                let (ids, d2, hit) = eval_graph_stored(repo, db, &w.g, &gid, e, false).unwrap();
                (ids, d2, if hit { 0 } else { w.g.nodes.len() }, w.g.outputs.len())
            }
            m => {
                let keep = if m == 2 { Keep::All } else { Keep::Cut };
                let (ids, d2, _, s) = eval_traced(repo, db, &w.g, &gid, e, keep, false).unwrap();
                (ids, d2, s.computed, s.listed)
            }
        };
        let us = t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(ids, want[i], "{} method {method}", w.name);
        *db = d2;
        (us, computed, listed)
    };
    let (first, _, listed) = once(&mut repo, &mut db, 0);
    let (exact, _, _) = once(&mut repo, &mut db, 0);
    let h0 = repo.db_head(&db.log).unwrap();
    let b0 = size();
    let mut ts = Vec::new();
    let mut comp = 0;
    for i in 1..w.sweep.len() {
        let (us, c, _) = once(&mut repo, &mut db, i);
        ts.push(us);
        comp += c;
    }
    let h1 = repo.db_head(&db.log).unwrap();
    let k = (w.sweep.len() - 1) as f64;
    let bytes = (size() - b0) as f64 / k;
    Row {
        first,
        exact,
        sweep: median(ts),
        computed: comp as f64 / k,
        events: (h1 - h0) as f64 / k,
        bytes,
        listed: listed as f64,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let reps: usize = args.get(1).map(|s| s.parse().unwrap()).unwrap_or(3);
    let fs_dir = (args.get(2).map(|s| s.as_str()) == Some("fs")).then(|| args[3].clone());
    // `hot`: every store skips the content planner's searches
    // (`Repo::plain_hot_writes`), as the kernel's derive scratch does.
    let hot = args.iter().any(|a| a == "hot");
    let names =
        ["per node (eval_stored)", "whole graph (eval_graph_stored)", "traced, keep all", "traced, keep the cut"];
    println!(
        "## stored evaluation, {} store{}; us a run, median of {reps} (each run's sweep median); nodes computed and database events a sweep run",
        if fs_dir.is_some() { "FsStore" } else { "MemStore" },
        if hot { ", plain hot writes" } else { "" }
    );
    println!(
        "| workload (nodes) | method | first run | exact rerun | after one input changes | nodes computed | ids listed | events | store bytes | vs per node | vs whole graph |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let only = std::env::var("E458_ONLY").unwrap_or_default();
    for w in works().into_iter().filter(|w| w.name.contains(&only)) {
        let mut rows: Vec<Vec<Row>> = vec![Vec::new(); 4];
        for r in 0..reps {
            for (m, rs) in rows.iter_mut().enumerate() {
                let row = match &fs_dir {
                    None => run(&|| Repo::new(MemStore::default()), &|| 0, &w, m, hot),
                    Some(d) => {
                        let dir = format!("{d}/r{r}m{m}");
                        let _ = std::fs::remove_dir_all(&dir);
                        let row = run(
                            &|| Repo::new(FsStore::open(&dir).unwrap()),
                            &|| dir_bytes(std::path::Path::new(&dir)),
                            &w,
                            m,
                            hot,
                        );
                        let _ = std::fs::remove_dir_all(&dir);
                        row
                    }
                };
                rs.push(row);
            }
        }
        let med = |rs: &[Row], f: fn(&Row) -> f64| median(rs.iter().map(f).collect());
        let base = med(&rows[0], |r| r.sweep);
        let whole = med(&rows[1], |r| r.sweep);
        for (m, rs) in rows.iter().enumerate() {
            let sweep = med(rs, |r| r.sweep);
            println!(
                "| {} ({}) | {} | {:.0} | {:.0} | {:.0} | {:.1} | {:.0} | {:.0} | {:.0} | {:.1}x | {:.2}x |",
                w.name,
                w.g.nodes.len(),
                names[m],
                med(rs, |r| r.first),
                med(rs, |r| r.exact),
                sweep,
                med(rs, |r| r.computed),
                med(rs, |r| r.listed),
                med(rs, |r| r.events),
                med(rs, |r| r.bytes),
                base / sweep,
                whole / sweep
            );
        }
    }
}
