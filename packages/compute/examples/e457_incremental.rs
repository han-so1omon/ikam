//! E457: graph passes and incremental evaluation against E430-E432's
//! evaluation, on the compute crate's own workloads: graph sizes, the
//! interpreted elastica solves, planned solves, a fixed-period tick loop
//! (warm-started, two Newton steps a tick, the load set by a PI
//! controller), and single-graph evaluation. Every variant is checked for
//! the same bits and the same steps as the baseline before it is timed.
//! The baseline is set explicitly (`Minimizer::plain`,
//! `Options { fused: false, .. }`, `PlanMode::Full`, `Continuation::plain`),
//! since optimized and fused became the default; the "default" columns
//! time `Minimizer::new` with `Options::default()` and `plan`, and
//! `Continuation::new`.
//!
//! `cargo run --release --example e457_incremental -- [reps] [sections]`,
//! sections a comma list of sizes, interpreted, planned, ticks,
//! continuation and single (all when left out).

use std::collections::BTreeMap;
use std::time::Instant;

use ikam_compute::Tensor;
use ikam_compute::eval::{Env, eval};
use ikam_compute::grad::grad;
use ikam_compute::incr::{Incremental, Passes, depends, optimize};
use ikam_compute::ir::{Graph, Op, V};
use ikam_compute::plan::Plan;
use ikam_compute::solve::{Minimizer, Options, PlanMode, Report};

fn elastica(n: usize, len: f64, ei: f64, m: f64, p: f64) -> (Graph, V) {
    let h = len / n as f64;
    let mut g = Graph::new();
    let phi = g.input("phi");
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let shifted = g.concat(&[zero, prev]);
    let d = g.sub(phi, shifted);
    let mut w = vec![ei / (2.0 * h); n];
    w[0] = ei / h;
    let w = g.konst(Tensor::vector(w));
    let dd = g.mul(d, d);
    let wd = g.mul(w, dd);
    let bend = g.sum(wd);
    let last = g.slice(phi, n - 1, 1);
    let ta = g.sum(last);
    let mv = g.scalar(m);
    let wm = g.mul(mv, ta);
    let s = g.unary(Op::Sin, phi);
    let ys = g.sum(s);
    let ph = g.scalar(p * h);
    let wp = g.mul(ph, ys);
    let e = g.sub(bend, wm);
    let out = g.sub(e, wp);
    (g, out)
}

/// The rod with its end load as an input (one planned solver for every load).
fn loaded_rod(n: usize) -> (Graph, V, BTreeMap<String, Vec<usize>>) {
    let (len, ei) = (1.0, 1.0);
    let mut g = Graph::new();
    let phi = g.input("phi");
    let load = g.input("load");
    let h = len / n as f64;
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let sh = g.concat(&[zero, prev]);
    let d = g.sub(phi, sh);
    let mut w = vec![ei / (2.0 * h); n];
    w[0] = ei / h;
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

/// tests/engine.rs's mixed graph (every differentiable op).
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

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * q).round() as usize]
}

fn same_steps(a: &Report, b: &Report) -> bool {
    (a.iterations, a.cg_steps, a.evals, a.energy.to_bits()) == (b.iterations, b.cg_steps, b.evals, b.energy.to_bits())
}

fn sizes() {
    println!("## graph sizes (nodes): before -> after all passes (dead, merged, folded); HVP nodes reading v");
    println!("| graph | energy | gradient | HVP | fused | HVP nodes reading v |");
    println!("| --- | --- | --- | --- | --- | --- |");
    let mut rows: Vec<(String, Minimizer)> = Vec::new();
    for n in [24usize, 100, 400] {
        let (g, e) = elastica(n, 1.0, 2.0, 1.0, 1.0);
        let shapes = BTreeMap::from([("phi".into(), vec![n])]);
        rows.push((format!("elastica n={n}"), Minimizer::plain(&g, e, "phi", &shapes).unwrap()));
    }
    let (g, f, shapes, _) = mixed();
    rows.push(("mixed (w)".into(), Minimizer::plain(&g, f, "w", &shapes).unwrap()));
    for (name, m) in rows {
        let mut cells = Vec::new();
        for gr in [&m.energy, &m.gradient, &m.hessian_vec, &m.fused] {
            let (_, s) = optimize(gr, Passes::ALL).unwrap();
            cells.push(format!("{} -> {} ({}, {}, {})", s.before, s.after, s.dead, s.merged, s.folded));
        }
        let (names, deps) = depends(&m.hessian_vec);
        let vb = 1u64 << names.iter().position(|x| x.starts_with("v:")).unwrap();
        let reads_v = deps.iter().filter(|d| *d & vb != 0).count();
        let (oh, _) = optimize(&m.hessian_vec, Passes::ALL).unwrap();
        let (names2, deps2) = depends(&oh);
        let vb2 = 1u64 << names2.iter().position(|x| x.starts_with("v:")).unwrap();
        let reads_v2 = deps2.iter().filter(|d| *d & vb2 != 0).count();
        println!(
            "| {name} | {} | {} | {} | {} | {reads_v} of {} ({:.0}%); optimized {reads_v2} of {} |",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            m.hessian_vec.nodes.len(),
            100.0 * reads_v as f64 / m.hessian_vec.nodes.len() as f64,
            oh.nodes.len()
        );
    }
}

fn interpreted(reps: usize) {
    println!(
        "\n## interpreted Newton-CG (Minimizer::minimize), ms, median of {reps} (variants interleaved); speedup against baseline"
    );
    println!(
        "| case | Newton / CG / evals | baseline | incremental | fused | optimized | optimized + incremental | optimized + fused | default | nodes run, baseline / optimized + fused |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let theta = 2.0 * std::f64::consts::PI / 3.0;
    let cases: Vec<(String, usize, f64, f64)> = vec![
        ("end moment 120 deg, n=100".into(), 100, theta * 2.0, 0.0),
        ("end moment 120 deg, n=200".into(), 200, theta * 2.0, 0.0),
        ("end moment 120 deg, n=400".into(), 400, theta * 2.0, 0.0),
        ("end load PL^2/EI=1, n=200".into(), 200, 0.0, 1.0),
    ];
    for (name, n, m, p) in cases {
        let ei = if p > 0.0 { 1.0 } else { 2.0 };
        let (g, e) = elastica(n, 1.0, ei, m, p);
        let shapes = BTreeMap::from([("phi".into(), vec![n])]);
        let solver = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
        let (os, _) = solver.optimized().unwrap();
        let dflt = Minimizer::new(&g, e, "phi", &shapes).unwrap();
        let base = Options { fused: false, ..Options::default() };
        let inc = Options { incremental: true, ..base.clone() };
        let fus = Options { fused: true, ..base.clone() };
        let dopt = Options::default();
        let variants: Vec<(&Minimizer, &Options)> = vec![
            (&solver, &base),
            (&solver, &inc),
            (&solver, &fus),
            (&os, &base),
            (&os, &inc),
            (&os, &fus),
            (&dflt, &dopt),
        ];
        let (want, wr) = solver.minimize(&Env::new(), Tensor::zeros(&[n]), &base).unwrap();
        // Variants interleaved within each repetition, so load on a shared
        // machine falls on all of them alike.
        let mut t: Vec<Vec<f64>> = vec![Vec::new(); variants.len()];
        let mut last = Report::default();
        for _ in 0..reps {
            for (k, (s, o)) in variants.iter().enumerate() {
                let t0 = Instant::now();
                let (x, r) = s.minimize(&Env::new(), Tensor::zeros(&[n]), o).unwrap();
                t[k].push(t0.elapsed().as_secs_f64() * 1e3);
                assert!(x.bits_eq(&want) && same_steps(&r, &wr), "{name}: a variant moved");
                if k == 5 {
                    last = r;
                }
            }
        }
        let ms: Vec<f64> = t.into_iter().map(median).collect();
        // Nodes a baseline solve runs: each evaluation runs its whole graph.
        let base_nodes = (wr.iterations + 1) * solver.gradient.nodes.len()
            + wr.cg_steps * solver.hessian_vec.nodes.len()
            + (wr.evals - wr.iterations - 1 - wr.cg_steps) * solver.energy.nodes.len();
        let cell = |i: usize| format!("{:.2} ({:.2}x)", ms[i], ms[0] / ms[i]);
        println!(
            "| {name} | {} / {} / {} | {:.2} | {} | {} | {} | {} | {} | {} | {base_nodes} / {} |",
            wr.iterations,
            wr.cg_steps,
            wr.evals,
            ms[0],
            cell(1),
            cell(2),
            cell(3),
            cell(4),
            cell(5),
            cell(6),
            last.nodes.ran
        );
    }
}

fn planned(reps: usize) {
    println!(
        "\n## planned Newton-CG (PlannedMinimizer::minimize), a solve from zero at load 1.0, us, median of {reps} (each the mean of 20 solves; variants interleaved)"
    );
    println!(
        "| n | Newton / CG | Full | Staged | Fused | optimized Full | optimized Staged | optimized Fused | default |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    for n in [24usize, 64, 200] {
        let (g, e, shapes) = loaded_rod(n);
        let solver = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
        let (os, _) = solver.optimized().unwrap();
        let opt = Options::default();
        let mut want = vec![0.0; n];
        let mut p0 = solver.plan_with(&shapes, PlanMode::Full).unwrap();
        p0.set("load", &[1.0]).unwrap();
        let wr = p0.minimize(&mut want, &opt).unwrap();
        let mut pms: Vec<_> = [
            (&solver, PlanMode::Full),
            (&solver, PlanMode::Staged),
            (&solver, PlanMode::Fused),
            (&os, PlanMode::Full),
            (&os, PlanMode::Staged),
            (&os, PlanMode::Fused),
        ]
        .into_iter()
        .map(|(s, mode)| s.plan_with(&shapes, mode).unwrap())
        .chain(std::iter::once(Minimizer::new(&g, e, "phi", &shapes).unwrap().plan(&shapes).unwrap()))
        .map(|mut pm| {
            pm.set("load", &[1.0]).unwrap();
            pm
        })
        .collect();
        let mut t: Vec<Vec<f64>> = vec![Vec::new(); pms.len()];
        for _ in 0..reps {
            for (k, pm) in pms.iter_mut().enumerate() {
                let t0 = Instant::now();
                for _ in 0..20 {
                    let mut x = vec![0.0; n];
                    let r = pm.minimize(&mut x, &opt).unwrap();
                    assert!(x.iter().zip(&want).all(|(a, b)| a.to_bits() == b.to_bits()) && same_steps(&r, &wr));
                }
                t[k].push(t0.elapsed().as_secs_f64() * 1e6 / 20.0);
            }
        }
        let us: Vec<f64> = t.into_iter().map(median).collect();
        let cell = |i: usize| format!("{:.0} ({:.2}x)", us[i], us[0] / us[i]);
        println!(
            "| {n} | {} / {} | {:.0} | {} | {} | {} | {} | {} | {} |",
            wr.iterations,
            wr.cg_steps,
            us[0],
            cell(1),
            cell(2),
            cell(3),
            cell(4),
            cell(5),
            cell(6)
        );
    }
}

/// A fixed-period loop: each tick a PI controller sets the end load from
/// the tip deflection's error against a moving target, and the rod's
/// equilibrium takes two warm-started Newton steps.
fn ticks(reps: usize) {
    let n = 24;
    let ticks = 3000;
    println!(
        "\n## tick loop: {n}-segment rod, {ticks} ticks, PI on tip deflection, 2 Newton steps a tick (budget); compute per tick in us, run with the median p50 of {reps}"
    );
    println!("| mode | p50 | p99 | max | ticks over 200 us | speedup at p50 |");
    println!("| --- | --- | --- | --- | --- | --- |");
    let (g, e, shapes) = loaded_rod(n);
    let solver = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
    let (os, _) = solver.optimized().unwrap();
    let dflt = Minimizer::new(&g, e, "phi", &shapes).unwrap();
    let tick = Options { max_iter: 2, budget: true, ..Options::default() };
    let h = 1.0 / n as f64;
    let mut base_p50 = 0.0;
    let mut want: Vec<u64> = Vec::new();
    for (name, s, mode) in [
        ("Full (E432)", &solver, PlanMode::Full),
        ("Staged", &solver, PlanMode::Staged),
        ("Fused", &solver, PlanMode::Fused),
        ("optimized Full", &os, PlanMode::Full),
        ("optimized Fused", &os, PlanMode::Fused),
        ("default (new, plan)", &dflt, PlanMode::default()),
    ] {
        let mut runs = Vec::new();
        for _ in 0..reps {
            let mut pm = s.plan_with(&shapes, mode).unwrap();
            let mut x: Vec<f64> = vec![0.0; n];
            let (mut load, mut integ) = (0.0f64, 0.0f64);
            let mut t = Vec::with_capacity(ticks);
            let mut trace = Vec::with_capacity(ticks);
            for k in 0..ticks {
                let target = 0.3 + 0.1 * (2.0 * std::f64::consts::PI * k as f64 / 1000.0).sin();
                let y: f64 = x.iter().map(|a| h * a.sin()).sum();
                let err = target - y;
                integ += err * 1e-3;
                load = (load + 0.5 * err + 20.0 * integ * 1e-3).clamp(-5.0, 5.0);
                let t0 = Instant::now();
                pm.set("load", &[load]).unwrap();
                pm.minimize(&mut x, &tick).unwrap();
                t.push(t0.elapsed().as_secs_f64() * 1e6);
                trace.push(x[n - 1].to_bits());
            }
            if want.is_empty() {
                want = trace;
            } else {
                assert_eq!(trace, want, "{name}: another trajectory");
            }
            let over = t.iter().filter(|v| **v > 200.0).count();
            let p50 = pct(&mut t, 0.5);
            runs.push((p50, pct(&mut t, 0.99), pct(&mut t, 1.0), over));
        }
        runs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let (p50, p99, max, over) = runs[runs.len() / 2];
        if base_p50 == 0.0 {
            base_p50 = p50;
        }
        println!("| {name} | {p50:.1} | {p99:.1} | {max:.1} | {over} | {:.2}x |", base_p50 / p50);
    }
}

fn single(reps: usize) {
    println!("\n## one graph, evaluated: us per evaluation, median of {reps}");
    println!("| graph | nodes before / after | eval | eval optimized | plan | plan optimized |");
    println!("| --- | --- | --- | --- | --- | --- |");
    let (g, e) = elastica(50, 1.0, 2.0, 1.0, 0.0);
    let shapes = BTreeMap::from([("phi".into(), vec![50])]);
    let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
    let env = Env::from([("phi".into(), Tensor::vector((0..50).map(|i| 0.01 * i as f64).collect()))]);
    let (mg, mf, mshapes, menv) = mixed();
    let mgrad = grad(&mg, &mshapes, mf, &["w", "x", "u", "k"]).unwrap();
    for (name, gr, sh, en) in
        [("elastica n=50 gradient", &gg, &shapes, &env), ("mixed gradient (4 inputs)", &mgrad, &mshapes, &menv)]
    {
        let (og, _) = optimize(gr, Passes::ALL).unwrap();
        let want = eval(gr, en).unwrap();
        assert!(eval(&og, en).unwrap().iter().zip(&want).all(|(a, b)| a.bits_eq(b)));
        let iters = 2000;
        let time_eval = |g: &Graph| {
            median(
                (0..reps)
                    .map(|_| {
                        let t0 = Instant::now();
                        for _ in 0..iters {
                            std::hint::black_box(eval(g, en).unwrap());
                        }
                        t0.elapsed().as_secs_f64() * 1e6 / iters as f64
                    })
                    .collect(),
            )
        };
        let time_plan = |g: &Graph| {
            let mut p = Plan::new(g, sh).unwrap();
            for (k, v) in en {
                p.set(k, &v.data).unwrap();
            }
            median(
                (0..reps)
                    .map(|_| {
                        let t0 = Instant::now();
                        for _ in 0..iters * 10 {
                            p.run();
                            std::hint::black_box(p.output(0)[0]);
                        }
                        t0.elapsed().as_secs_f64() * 1e6 / (iters * 10) as f64
                    })
                    .collect(),
            )
        };
        let (e0, e1, p0, p1) = (time_eval(gr), time_eval(&og), time_plan(gr), time_plan(&og));
        println!(
            "| {name} | {} / {} | {e0:.2} | {e1:.2} ({:.2}x) | {p0:.2} | {p1:.2} ({:.2}x) |",
            gr.nodes.len(),
            og.nodes.len(),
            e0 / e1,
            p0 / p1
        );
    }
    // Incremental, one input of four changing: the mixed gradient with `k` moving.
    let mut inc = Incremental::new(&mgrad);
    let mut e2 = menv.clone();
    let iters = 2000;
    let t = median(
        (0..reps)
            .map(|_| {
                let t0 = Instant::now();
                for i in 0..iters {
                    e2.insert("k".into(), Tensor::scalar(1.0 + (i % 7) as f64 * 0.1));
                    std::hint::black_box(inc.eval_with(&e2, Default::default()).unwrap());
                }
                t0.elapsed().as_secs_f64() * 1e6 / iters as f64
            })
            .collect(),
    );
    let full = median(
        (0..reps)
            .map(|_| {
                let t0 = Instant::now();
                for i in 0..iters {
                    e2.insert("k".into(), Tensor::scalar(1.0 + (i % 7) as f64 * 0.1));
                    std::hint::black_box(eval(&mgrad, &e2).unwrap());
                }
                t0.elapsed().as_secs_f64() * 1e6 / iters as f64
            })
            .collect(),
    );
    println!(
        "\nmixed gradient with only k changing: eval {full:.2} us, incremental {t:.2} us ({:.2}x), nodes run {:.1} of {} an evaluation",
        full / t,
        inc.stats.ran as f64 / inc.stats.evals as f64,
        mgrad.nodes.len()
    );
}

/// examples/e439_paths.rs's softening rod (`ln cosh` bending).
fn soft_rod(n: usize, hard: f64) -> (Graph, V, BTreeMap<String, Vec<usize>>) {
    let h = 1.0 / n as f64;
    let mut g = Graph::new();
    let phi = g.input("phi");
    let load = g.input("load");
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let sh = g.concat(&[zero, prev]);
    let d = g.sub(phi, sh);
    let mut lens = vec![h; n];
    lens[0] = h / 2.0;
    let lv = g.konst(Tensor::vector(lens));
    let k = g.div(d, lv);
    let ep = g.unary(Op::Exp, k);
    let nk = g.neg(k);
    let em = g.unary(Op::Exp, nk);
    let c = g.add(ep, em);
    let half = g.scalar(0.5);
    let c = g.mul(c, half);
    let lc = g.unary(Op::Ln, c);
    let kk = g.mul(k, k);
    let hh = g.scalar(0.5 * hard);
    let q = g.mul(kk, hh);
    let w = g.add(lc, q);
    let wl = g.mul(w, lv);
    let internal = g.sum(wl);
    let last = g.slice(phi, n - 1, 1);
    let tip = g.sum(last);
    let work = g.mul(load, tip);
    let e = g.sub(internal, work);
    (g, e, BTreeMap::from([("phi".into(), vec![n]), ("load".into(), vec![])]))
}

/// Arc-length continuation through the softening rod's plateau (E439):
/// `K` is built from `n` Hessian-vector products at each corrector step.
fn continuation(reps: usize) {
    use ikam_compute::path::{Continuation, PathOptions};
    println!(
        "\n## arc-length continuation (E439's softening rod, hard 0.05, from rest to tip curvature 20), ms, median of {reps}"
    );
    println!("| n | points / evals | baseline | incremental | optimized | optimized + incremental | default |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for n in [16usize, 40] {
        let (g, e, shapes) = soft_rod(n, 0.05);
        let opt = PathOptions { ds: 0.1, ds_max: 4.0, ..PathOptions::default() };
        let h = 1.0 / n as f64;
        let stop = |p: &ikam_compute::path::PathPoint| p.x[n - 1] / (1.0 - h / 2.0) >= 20.0;
        let base = Continuation::plain(&g, e, "phi", "load", &shapes).unwrap();
        let variants = [
            Continuation::plain(&g, e, "phi", "load", &shapes).unwrap(),
            Continuation::plain(&g, e, "phi", "load", &shapes).unwrap().incremental(),
            base.optimized().unwrap(),
            Continuation::plain(&g, e, "phi", "load", &shapes).unwrap().incremental().optimized().unwrap(),
            Continuation::new(&g, e, "phi", "load", &shapes).unwrap(),
        ];
        let want = base.follow(&Env::new(), &Tensor::zeros(&[n]), 0.0, &opt, stop).unwrap();
        let evals: usize = want.iter().map(|p| p.evals).sum();
        let mut ms = Vec::new();
        for c in &variants {
            let mut t = Vec::new();
            for _ in 0..reps {
                let t0 = Instant::now();
                let got = c.follow(&Env::new(), &Tensor::zeros(&[n]), 0.0, &opt, stop).unwrap();
                t.push(t0.elapsed().as_secs_f64() * 1e3);
                assert!(
                    got.len() == want.len()
                        && got.iter().zip(&want).all(|(a, b)| a.load.to_bits() == b.load.to_bits()
                            && a.x.iter().zip(&b.x).all(|(p, q)| p.to_bits() == q.to_bits()))
                );
            }
            ms.push(median(t));
        }
        let cell = |i: usize| format!("{:.2} ({:.2}x)", ms[i], ms[0] / ms[i]);
        println!(
            "| {n} | {} / {evals} | {:.1} | {} | {} | {} | {} |",
            want.len(),
            ms[0],
            cell(1),
            cell(2),
            cell(3),
            cell(4)
        );
    }
}

fn main() {
    let reps: usize = std::env::args().nth(1).map(|s| s.parse().unwrap()).unwrap_or(3);
    let only = std::env::args().nth(2);
    let run = |name: &str| only.as_deref().is_none_or(|o| o.split(',').any(|s| s == name));
    if run("sizes") {
        sizes();
    }
    if run("interpreted") {
        interpreted(reps);
    }
    if run("planned") {
        planned(reps);
    }
    if run("ticks") {
        ticks(reps);
    }
    if run("continuation") {
        continuation(reps);
    }
    if run("single") {
        single(reps);
    }
}
