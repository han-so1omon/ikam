//! The compute crate's own workloads for stored-evaluation benches,
//! shared by examples/e458_traced.rs and examples/e670_steps.rs: a loaded
//! rod's gradient and HVP, tests/engine.rs's mixed graph, an unrolled
//! damped chain, and a matrix stage, each with a parameter sweep.

use std::collections::BTreeMap;

use ikam_compute::Tensor;
use ikam_compute::eval::Env;
use ikam_compute::grad::{grad, hvp};
use ikam_compute::ir::{Graph, Op, V};

pub fn loaded_rod(n: usize) -> (Graph, V, BTreeMap<String, Vec<usize>>) {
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
pub fn mixed() -> (Graph, V, BTreeMap<String, Vec<usize>>, Env) {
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
pub fn chain_step(c: f64) -> Graph {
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
pub fn unrolled_chain(steps: usize, windows: usize) -> Graph {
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
pub fn matrix_stage(n: usize) -> (Graph, Tensor) {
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

pub fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// A workload: a graph and the sweep's environments (the first is the
/// first run; each later one changes the swept input).
pub struct Work {
    pub name: String,
    pub g: Graph,
    pub sweep: Vec<Env>,
}

pub fn works() -> Vec<Work> {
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
