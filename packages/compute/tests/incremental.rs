//! E457: graph passes and incremental evaluation keep every bit. Optimized
//! graphs give the outputs `eval` gives; the incremental interpreter and
//! incremental plans give the outputs a full evaluation gives over a
//! sequence of input changes, running fewer nodes; Newton-CG solves with
//! each option take the same steps to the same bits, interpreted and
//! planned, including warm-started ticks with a load that changes. The
//! plain side of each comparison is set explicitly (`Minimizer::plain`,
//! `Options { fused: false, .. }`, `PlanMode::Full`,
//! `Continuation::plain`), since optimized and fused is the default.

use std::collections::BTreeMap;

use ikam_compute::Tensor;
use ikam_compute::eval::{Arith, Env, eval, eval_with};
use ikam_compute::grad::{grad, hvp};
use ikam_compute::incr::{Incremental, Passes, depends, optimize};
use ikam_compute::ir::{Graph, Op, V};
use ikam_compute::plan::Plan;
use ikam_compute::solve::{Minimizer, Options, PlanMode};

fn t(shape: &[usize], data: &[f64]) -> Tensor {
    Tensor::new(shape.to_vec(), data.to_vec()).unwrap()
}

/// A scalar over several inputs and most ops (as tests/engine.rs's).
fn mixed() -> (Graph, V, BTreeMap<String, Vec<usize>>, Env) {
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
    // Constant subgraphs, a repeated expression and a node no output reads.
    let two = g.scalar(2.0);
    let c2 = g.push(Op::Fill { shape: vec![5] }, &[two]);
    let c3 = g.unary(Op::Exp, c2);
    let cu = g.mul(c3, u);
    let cu2 = g.mul(u, c3);
    let s4 = g.sum(cu);
    let s5 = g.sum(cu2);
    let _unused = g.unary(Op::Cos, s5);
    let f = g.add(s1, s2);
    let f = g.add(f, s3);
    let f = g.add(f, s4);
    let f = g.add(f, s5);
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
    let tip_angle = g.sum(last);
    let mv = g.scalar(m);
    let work_m = g.mul(mv, tip_angle);
    let s = g.unary(Op::Sin, phi);
    let ys = g.sum(s);
    let ph = g.scalar(p * h);
    let work_p = g.mul(ph, ys);
    let e = g.sub(bend, work_m);
    let e = g.sub(e, work_p);
    (g, e)
}

/// A rod whose end load is an input, so one solver serves every load.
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

fn bits_eq_all(a: &[Tensor], b: &[Tensor]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.bits_eq(y))
}

/// A sequence of environments: each changes one input, or none, or drops
/// `v:x`.
fn envs(env: &Env, names: &[&str], steps: usize) -> Vec<Env> {
    let mut out = Vec::new();
    let mut e = env.clone();
    for s in 0..steps {
        if s % 5 == 4 {
            out.push(e.clone());
            continue;
        }
        let name = names[s % names.len()];
        if let Some(t) = e.get_mut(name) {
            for (i, v) in t.data.iter_mut().enumerate() {
                *v += 0.01 * ((s * 7 + i * 3) % 11) as f64 - 0.05;
            }
        }
        out.push(e.clone());
    }
    out
}

#[test]
fn optimized_graphs_give_the_same_bits() {
    let (g, f, shapes, mut env) = mixed();
    let gg = grad(&g, &shapes, f, &["w", "x", "u", "k"]).unwrap();
    let hh = hvp(&g, &shapes, f, &["u", "x"]).unwrap();
    env.insert("v:u".into(), t(&[5], &[0.3, 0.1, -0.2, 0.5, 0.7]));
    env.insert("v:x".into(), t(&[3, 1], &[-0.4, 0.2, 0.9]));
    for (name, graph) in [("grad", &gg), ("hvp", &hh)] {
        let want = eval(graph, &env).unwrap();
        let (opt, stats) = optimize(graph, Passes::ALL).unwrap();
        assert!(bits_eq_all(&eval(&opt, &env).unwrap(), &want), "{name}");
        assert!(stats.dead > 0 && stats.merged > 0 && stats.folded > 0, "{name}: {stats:?}");
        assert_eq!(stats.after, opt.nodes.len());
        assert_eq!(stats.before, graph.nodes.len());
        assert!(stats.after < stats.before);
        // Each pass alone keeps the bits too, and the inputs stay.
        for p in [
            Passes { dead: true, merge: false, fold: false },
            Passes { dead: false, merge: true, fold: false },
            Passes { dead: false, merge: false, fold: true },
        ] {
            let (o, _) = optimize(graph, p).unwrap();
            assert!(bits_eq_all(&eval(&o, &env).unwrap(), &want), "{name} {p:?}");
            let mut a = o.input_names();
            let mut b = graph.input_names();
            a.sort();
            b.sort();
            assert_eq!(a, b);
        }
        // The optimized graph plans to the same bits.
        let mut s2 = shapes.clone();
        s2.insert("v:u".into(), vec![5]);
        s2.insert("v:x".into(), vec![3, 1]);
        let mut plan = Plan::new(&opt, &s2).unwrap();
        for (k, v) in &env {
            if opt.input_node(k).is_some() {
                plan.set(k, &v.data).unwrap();
            }
        }
        plan.run();
        for (k, w) in want.iter().enumerate() {
            assert!(plan.output_tensor(k).bits_eq(w), "{name} planned output {k}");
        }
    }
}

#[test]
fn within_nodes_are_kept_and_never_folded() {
    let mut g = Graph::new();
    let c = g.scalar(3.0);
    let w = g.within(c, 4, 0.0, 0.0, true);
    let x = g.input("x");
    let y = g.mul(w, x);
    g.outputs = vec![y];
    let (o, s) = optimize(&g, Passes::ALL).unwrap();
    assert_eq!(s.folded, 0);
    assert!(o.nodes.iter().any(|n| matches!(n.op, Op::Within { .. })));
}

#[test]
fn incremental_evaluation_matches_full_evaluation() {
    let (g, f, shapes, mut env) = mixed();
    let hh = hvp(&g, &shapes, f, &["u", "x"]).unwrap();
    env.insert("v:u".into(), t(&[5], &[0.3, 0.1, -0.2, 0.5, 0.7]));
    env.insert("v:x".into(), t(&[3, 1], &[-0.4, 0.2, 0.9]));
    let mut inc = Incremental::new(&hh);
    let seq = envs(&env, &["v:u", "v:x", "v:u", "w", "v:x", "k", "v:u", "u", "x"], 40);
    let mut full_nodes = 0;
    for (s, e) in seq.iter().enumerate() {
        let want = eval(&hh, e).unwrap();
        let got = inc.eval_with(e, Arith::Pinned).unwrap();
        assert!(bits_eq_all(&got, &want), "step {s}");
        full_nodes += hh.nodes.len();
    }
    assert!(inc.stats.ran < full_nodes / 2, "{:?} of {full_nodes}", inc.stats);
    // Another arithmetic starts again rather than mixing values.
    let want = eval_with(&hh, &seq[39], Arith::Host).unwrap();
    assert!(bits_eq_all(&inc.eval_with(&seq[39], Arith::Host).unwrap(), &want));
    // An input missing that an asked-for output reads fails as eval does;
    // outputs that do not read it are still given.
    let mut gg = grad(&g, &shapes, f, &["u"]).unwrap();
    let v = gg.input("v:u");
    let o = gg.outputs[1];
    let p = gg.mul(o, v);
    gg.outputs.push(p);
    let mut inc = Incremental::new(&gg);
    let e = seq[3].clone();
    assert!(inc.outputs_with(&e, Arith::Pinned, &[2]).is_ok());
    let mut e2 = e.clone();
    e2.remove("v:u");
    assert!(inc.outputs_with(&e2, Arith::Pinned, &[2]).is_err());
    let want = eval(&grad(&g, &shapes, f, &["u"]).unwrap(), &e2).unwrap();
    assert!(bits_eq_all(&inc.outputs_with(&e2, Arith::Pinned, &[0, 1]).unwrap(), &want));
    // Back again: the value for v:u is computed, not the stale one kept.
    let got = inc.outputs_with(&e, Arith::Pinned, &[2]).unwrap();
    let mut gg2 = gg.clone();
    gg2.outputs = vec![p];
    assert!(bits_eq_all(&got, &eval(&gg2, &e).unwrap()));
}

#[test]
fn incremental_plans_match_full_runs() {
    let (g, f, shapes, mut env) = mixed();
    let hh = hvp(&g, &shapes, f, &["u", "x"]).unwrap();
    env.insert("v:u".into(), t(&[5], &[0.3, 0.1, -0.2, 0.5, 0.7]));
    env.insert("v:x".into(), t(&[3, 1], &[-0.4, 0.2, 0.9]));
    let mut s2 = shapes.clone();
    s2.insert("v:u".into(), vec![5]);
    s2.insert("v:x".into(), vec![3, 1]);
    let mut full = Plan::new(&hh, &s2).unwrap();
    let mut inc = Plan::new(&hh, &s2).unwrap().incremental();
    let seq = envs(&env, &["v:u", "v:x", "v:u", "w", "v:x", "k", "v:u", "u", "x"], 40);
    for (s, e) in seq.iter().enumerate() {
        for (k, v) in e {
            full.set(k, &v.data).unwrap();
            inc.set(k, &v.data).unwrap();
        }
        full.run();
        // Ask for one output, then both, as a solver does.
        inc.run_for(&[1]);
        assert!(inc.output_tensor(1).bits_eq(&full.output_tensor(1)), "step {s} output 1 alone");
        inc.run_changed();
        for k in 0..hh.outputs.len() {
            assert!(inc.output_tensor(k).bits_eq(&full.output_tensor(k)), "step {s} output {k}");
        }
    }
    assert!(inc.ran < 40 * hh.nodes.len() / 2, "{} of {}", inc.ran, 40 * hh.nodes.len());
    // Without `incremental`, run_for runs everything, as run does.
    let mut plain = Plan::new(&hh, &s2).unwrap();
    plain.run_for(&[0]);
    assert_eq!(plain.ran, 0);
}

#[test]
fn many_inputs_share_the_last_bit_and_stay_right() {
    let mut g = Graph::new();
    let mut acc = g.scalar(0.0);
    for i in 0..70 {
        let x = g.input(&format!("x{i}"));
        let s = g.unary(Op::Sin, x);
        acc = g.add(acc, s);
    }
    g.outputs = vec![acc];
    let (names, deps) = depends(&g);
    assert_eq!(names.len(), 70);
    assert_eq!(deps[g.outputs[0]], u64::MAX);
    let mut env: Env = (0..70).map(|i| (format!("x{i}"), Tensor::scalar(i as f64 * 0.1))).collect();
    let mut inc = Incremental::new(&g);
    let shapes: BTreeMap<String, Vec<usize>> = (0..70).map(|i| (format!("x{i}"), vec![])).collect();
    let mut plan = Plan::new(&g, &shapes).unwrap().incremental();
    for step in 0..10 {
        let name = format!("x{}", 60 + step);
        env.insert(name.clone(), Tensor::scalar(step as f64));
        let want = eval(&g, &env).unwrap();
        assert!(bits_eq_all(&inc.eval_with(&env, Arith::Pinned).unwrap(), &want), "step {step}");
        for (k, v) in &env {
            plan.set(k, &v.data).unwrap();
        }
        plan.run_changed();
        assert!(plan.output_tensor(0).bits_eq(&want[0]), "planned step {step}");
    }
}

/// Options that evaluate every graph whole (before E457).
fn plain_options() -> Options {
    Options { fused: false, ..Options::default() }
}

fn solve_variants() -> Vec<(&'static str, Options, bool)> {
    let o = plain_options();
    vec![
        ("incremental", Options { incremental: true, ..o.clone() }, false),
        ("fused", Options { fused: true, ..o.clone() }, false),
        ("optimized", o.clone(), true),
        ("optimized incremental", Options { incremental: true, ..o.clone() }, true),
        ("optimized fused", Options { fused: true, ..o }, true),
    ]
}

#[test]
fn solves_with_each_option_take_the_same_steps_to_the_same_bits() {
    let theta = 2.0 * std::f64::consts::PI / 3.0;
    for (n, m, p) in [(40usize, theta * 2.0, 0.0), (60, 0.0, 1.0), (30, 1.0, 2.5)] {
        let (g, e) = elastica(n, 1.0, 2.0, m, p);
        let shapes = BTreeMap::from([("phi".into(), vec![n])]);
        let solver = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
        let (opt_solver, stats) = solver.optimized().unwrap();
        assert!(stats.iter().all(|s| s.after <= s.before));
        let base = plain_options();
        let (want, wr) = solver.minimize(&Env::new(), Tensor::zeros(&[n]), &base).unwrap();
        for (name, opt, optimized) in solve_variants() {
            let s = if optimized { &opt_solver } else { &solver };
            let (x, r) = s.minimize(&Env::new(), Tensor::zeros(&[n]), &opt).unwrap();
            assert!(x.bits_eq(&want), "{name} n={n}");
            assert_eq!(
                (r.iterations, r.cg_steps, r.evals, r.energy.to_bits()),
                (wr.iterations, wr.cg_steps, wr.evals, wr.energy.to_bits()),
                "{name} n={n}"
            );
            if opt.incremental || opt.fused {
                assert!(r.nodes.ran > 0 && r.nodes.kept > 0, "{name}: {:?}", r.nodes);
            }
        }
        // Host arithmetic too (no folding: the plain graphs).
        let (want, _) = solver.minimize_with(&Env::new(), Tensor::zeros(&[n]), &base, Arith::Host).unwrap();
        for o in [Options { incremental: true, ..base.clone() }, Options { fused: true, ..base.clone() }] {
            let (x, _) = solver.minimize_with(&Env::new(), Tensor::zeros(&[n]), &o, Arith::Host).unwrap();
            assert!(x.bits_eq(&want), "host n={n}");
        }
    }
}

#[test]
fn planned_modes_take_the_same_steps_on_warm_started_ticks() {
    let n = 32;
    let (g, e, shapes) = loaded_rod(n);
    let solver = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
    let (opt_solver, _) = solver.optimized().unwrap();
    let mut full = solver.plan_with(&shapes, PlanMode::Full).unwrap();
    let mut modes = [
        ("staged", solver.plan_with(&shapes, PlanMode::Staged).unwrap()),
        ("fused", solver.plan_with(&shapes, PlanMode::Fused).unwrap()),
        ("optimized full", opt_solver.plan_with(&shapes, PlanMode::Full).unwrap()),
        ("optimized fused", opt_solver.plan_with(&shapes, PlanMode::Fused).unwrap()),
    ];
    let tick = Options { max_iter: 2, budget: true, ..Options::default() };
    let mut xf = vec![0.0; n];
    let mut xs: Vec<Vec<f64>> = vec![vec![0.0; n]; modes.len()];
    let mut load = 0.0;
    for k in 0..200 {
        // A load that ramps, holds and moves back, as a controller sets it.
        if k % 50 < 30 {
            load += 0.02 * if k < 100 { 1.0 } else { -1.0 };
        }
        full.set("load", &[load]).unwrap();
        let rf = full.minimize(&mut xf, &tick).unwrap();
        for ((name, m), x) in modes.iter_mut().zip(xs.iter_mut()) {
            m.set("load", &[load]).unwrap();
            let r = m.minimize(x, &tick).unwrap();
            assert_eq!((r.iterations, r.cg_steps, r.evals), (rf.iterations, rf.cg_steps, rf.evals), "{name} tick {k}");
            assert!(Tensor::vector(x.clone()).bits_eq(&Tensor::vector(xf.clone())), "{name} tick {k}");
        }
    }
    // And full solves at three loads against the interpreted solver.
    for (name, m) in modes.iter_mut() {
        let mut x = vec![0.0; n];
        for p in [0.5, 1.0, 2.0] {
            let env = Env::from([("load".into(), Tensor::scalar(p))]);
            let (want, wr) = solver.minimize(&env, Tensor::vector(x.clone()), &plain_options()).unwrap();
            m.set("load", &[p]).unwrap();
            let r = m.minimize(&mut x, &Options::default()).unwrap();
            assert_eq!((r.iterations, r.cg_steps), (wr.iterations, wr.cg_steps), "{name} load {p}");
            assert!(Tensor::vector(x.clone()).bits_eq(&want), "{name} load {p}");
        }
        if !name.contains("full") {
            assert!(m.nodes_run() > 0);
        }
    }
}

/// tests/paths.rs's softening rod: `ln cosh` bending, a plateau in load.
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

#[test]
fn continuation_with_each_option_follows_the_same_path() {
    use ikam_compute::path::{Continuation, PathOptions};
    let n = 8;
    let (g, e, shapes) = soft_rod(n, 0.05);
    let base = Continuation::plain(&g, e, "phi", "load", &shapes).unwrap();
    let opt = PathOptions { ds: 0.1, ds_max: 2.0, ..PathOptions::default() };
    let h = 1.0 / n as f64;
    let kap = |p: &[f64]| p[n - 1] / (1.0 - h / 2.0);
    let want = base.follow(&Env::new(), &Tensor::zeros(&[n]), 0.0, &opt, |p| kap(&p.x) >= 10.0).unwrap();
    assert!(want.len() > 5);
    let variants = [
        ("incremental", Continuation::plain(&g, e, "phi", "load", &shapes).unwrap().incremental()),
        ("optimized", base.optimized().unwrap()),
        (
            "optimized incremental",
            Continuation::plain(&g, e, "phi", "load", &shapes).unwrap().incremental().optimized().unwrap(),
        ),
        ("default", Continuation::new(&g, e, "phi", "load", &shapes).unwrap()),
    ];
    for (name, c) in variants {
        let got = c.follow(&Env::new(), &Tensor::zeros(&[n]), 0.0, &opt, |p| kap(&p.x) >= 10.0).unwrap();
        assert_eq!(got.len(), want.len(), "{name}");
        for (a, b) in got.iter().zip(&want) {
            assert_eq!(a.load.to_bits(), b.load.to_bits(), "{name}");
            assert_eq!((a.iterations, a.retries, a.evals), (b.iterations, b.retries, b.evals), "{name}");
            assert!(a.x.iter().zip(&b.x).all(|(p, q)| p.to_bits() == q.to_bits()), "{name}");
            assert_eq!(a.det_sign.to_bits(), b.det_sign.to_bits(), "{name}");
        }
    }
}

#[test]
fn inputs_no_output_reads_are_kept() {
    // A graph whose output does not read `y`: the passes keep its input
    // node, so a caller that sets it (a plan's `set`, an Incremental
    // evaluation) works on the optimized graph as on the original.
    let mut g = Graph::new();
    let x = g.input("x");
    let y = g.input("y");
    let _unused = g.unary(Op::Exp, y);
    let s = g.unary(Op::Sin, x);
    g.outputs = vec![s];
    let (o, st) = optimize(&g, Passes::ALL).unwrap();
    assert_eq!(st.dead, 1);
    assert_eq!(o.input_names(), vec!["x".to_string(), "y".to_string()]);
    let shapes = BTreeMap::from([("x".into(), vec![]), ("y".into(), vec![])]);
    let mut p = Plan::new(&o, &shapes).unwrap();
    p.set("y", &[1.0]).unwrap();
    p.set("x", &[0.5]).unwrap();
    p.run();
    assert_eq!(
        p.output(0)[0].to_bits(),
        eval(&g, &Env::from([("x".into(), Tensor::scalar(0.5)), ("y".into(), Tensor::scalar(1.0))])).unwrap()[0].data
            [0]
        .to_bits()
    );
}

#[test]
fn the_default_solver_is_optimized_and_fused_with_the_plain_bits() {
    // The owner's choice after E457: `Minimizer::new` optimizes, and the
    // default options and plan mode are fused. The plain path stays the
    // baseline, with the same steps and bits.
    assert!(Options::default().fused);
    assert_eq!(PlanMode::default(), PlanMode::Fused);
    let n = 32;
    let (g, e, shapes) = loaded_rod(n);
    let plain = Minimizer::plain(&g, e, "phi", &shapes).unwrap();
    let solver = Minimizer::new(&g, e, "phi", &shapes).unwrap();
    let (opt, _) = plain.optimized().unwrap();
    for (a, b, p) in [
        (&solver.energy, &opt.energy, &plain.energy),
        (&solver.gradient, &opt.gradient, &plain.gradient),
        (&solver.hessian_vec, &opt.hessian_vec, &plain.hessian_vec),
        (&solver.fused, &opt.fused, &plain.fused),
    ] {
        assert_eq!(a.nodes.len(), b.nodes.len());
        assert!(a.nodes.len() <= p.nodes.len());
    }
    assert!(solver.hessian_vec.nodes.len() < plain.hessian_vec.nodes.len());
    let mut planned = solver.plan(&shapes).unwrap();
    let mut x = vec![0.0; n];
    for p in [0.5, 1.0, 2.0] {
        let env = Env::from([("load".into(), Tensor::scalar(p))]);
        let x0 = Tensor::vector(x.clone());
        let (want, wr) = plain.minimize(&env, x0.clone(), &plain_options()).unwrap();
        let (got, r) = solver.minimize(&env, x0, &Options::default()).unwrap();
        assert!(got.bits_eq(&want), "load {p}");
        assert_eq!(
            (r.iterations, r.cg_steps, r.evals, r.energy.to_bits()),
            (wr.iterations, wr.cg_steps, wr.evals, wr.energy.to_bits()),
            "load {p}"
        );
        assert_eq!(wr.nodes.ran, 0);
        assert!(r.nodes.ran > 0 && r.nodes.kept > 0, "load {p}: {:?}", r.nodes);
        planned.set("load", &[p]).unwrap();
        let rp = planned.minimize(&mut x, &Options::default()).unwrap();
        assert_eq!((rp.iterations, rp.cg_steps, rp.evals), (wr.iterations, wr.cg_steps, wr.evals), "load {p}");
        assert!(Tensor::vector(x.clone()).bits_eq(&want), "planned load {p}");
    }
    assert!(planned.nodes_run() > 0);
}
