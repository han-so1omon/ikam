//! E468: pure subgraphs lowered to MLIR. The op graph checks what it is
//! given and is an ikam artifact (its spec reads back to the same id); the
//! reference evaluator gives the plain loop's bits; moving slices to the
//! inputs changes no bit; and a kernel compiled at run time gives the
//! evaluator's bits, fused per row or not. E469: a sum's order is a spec
//! setting, and a compiled kernel gives each order's bits, along a row or
//! across rows, with zeros, infinities and NaNs. The compile tests skip,
//! saying so, where MLIR's tools are not on PATH (or in MLIR_BIN).
#![cfg(feature = "lower")]

use std::collections::HashMap;

use ikam_kernel::lower::chains::{cosine_softmax, mean_l2, mean_l2_in};
use ikam_kernel::lower::emit::{lower, pushdown};
use ikam_kernel::lower::eval::{Array, ArrayRef, Data, eval};
use ikam_kernel::lower::{Bin, DType, LowerError, Op, OpGraph, Red, Un};
use ikam_kernel::sum_order::SumOrder;
use ikam_kernel::{MemStore, Repo};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn f(&mut self) -> f32 {
        (self.next() % 2001) as f32 / 1000.0 - 1.0
    }
}

/// A batch of texts as padded ids and mask, and the table.
struct Batch {
    texts: Vec<Vec<i32>>,
    len: usize,
    ids: Vec<i32>,
    mask: Vec<i32>,
}

fn batch(rng: &mut Rng, n: usize, rows: usize) -> Batch {
    let texts: Vec<Vec<i32>> = (0..n)
        .map(|i| {
            // One empty text, to check the count's floor of 1.
            let k = if i == 3 {
                0
            } else {
                1 + (rng.next() % 9) as usize
            };
            (0..k).map(|_| (rng.next() % rows as u64) as i32).collect()
        })
        .collect();
    let len = texts.iter().map(Vec::len).max().unwrap().max(1);
    let (mut ids, mut mask) = (vec![0; n * len], vec![0; n * len]);
    for (i, t) in texts.iter().enumerate() {
        for (j, &id) in t.iter().enumerate() {
            ids[i * len + j] = id;
            mask[i * len + j] = 1;
        }
    }
    Batch {
        texts,
        len,
        ids,
        mask,
    }
}

/// E464's plain loop (`Direct::embed`), the order the chain promises.
fn plain(table: &[f32], dims: usize, texts: &[Vec<i32>], width: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for t in texts {
        let mut v = vec![0f32; width];
        for &i in t {
            for (a, b) in v.iter_mut().zip(&table[i as usize * dims..][..width]) {
                *a += b;
            }
        }
        let n = t.len().max(1) as f32;
        v.iter_mut().for_each(|x| *x /= n);
        let norm = v.iter().fold(0f32, |a, x| a + x * x).sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        out.extend(v);
    }
    out
}

/// [`plain`] with both sums in order `q`, each text's own rows only.
fn plain_in(q: SumOrder, table: &[f32], dims: usize, texts: &[Vec<i32>], width: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for t in texts {
        let n = t.len().max(1) as f32;
        let mut v: Vec<f32> = (0..width)
            .map(|c| q.sum(t.len(), |j| table[t[j] as usize * dims + c]) / n)
            .collect();
        let norm = q.sum(width, |k| v[k] * v[k]).sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        out.extend(v);
    }
    out
}

/// The orders a compiled kernel computes (pairwise stays in Rust).
fn lowered_orders() -> impl Iterator<Item = SumOrder> {
    SumOrder::ALL
        .into_iter()
        .filter(|&q| q != SumOrder::Pairwise)
}

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn f32s(out: &HashMap<String, Array>, name: &str) -> Vec<f32> {
    out[name].f32s().unwrap().to_vec()
}

const ROWS: usize = 50;
const DIMS: usize = 24;

fn embed_case(seed: u64) -> (Vec<f32>, Batch) {
    let mut rng = Rng(seed);
    let table: Vec<f32> = (0..ROWS * DIMS).map(|_| rng.f()).collect();
    (table, batch(&mut rng, 7, ROWS))
}

fn embed_inputs<'a>(table: &'a [f32], b: &'a Batch) -> HashMap<&'static str, ArrayRef<'a>> {
    let n = b.texts.len();
    HashMap::from([
        ("ids", ArrayRef::i32(&[n, b.len], &b.ids)),
        ("mask", ArrayRef::i32(&[n, b.len], &b.mask)),
        ("table", ArrayRef::f32(&[ROWS, DIMS], table)),
    ])
}

#[test]
fn ops_are_checked_and_interned() {
    let mut g = OpGraph::new();
    let x = g.input("x", DType::F32, "N,D").unwrap();
    let r = g.input("r", DType::F32, "N").unwrap();
    let c = g.input("c", DType::F32, "D").unwrap();
    let a = g.binary(Bin::Add, x, r).unwrap();
    assert_eq!(
        g.binary(Bin::Add, x, r).unwrap(),
        a,
        "the same op is one node"
    );
    assert_eq!(g.node(a).dims, g.node(x).dims);
    g.binary(Bin::Mul, x, c).unwrap();
    let i = g.input("i", DType::I32, "N").unwrap();
    assert!(matches!(
        g.binary(Bin::Add, x, i),
        Err(LowerError::Invalid(_))
    ));
    let other = g.input("o", DType::F32, "M").unwrap();
    assert!(matches!(
        g.binary(Bin::Add, x, other),
        Err(LowerError::Shape(_))
    ));
    // [D] against [D, D] is both a prefix and a suffix: refused.
    let mut h = OpGraph::new();
    let sq = h.input("sq", DType::F32, "D,D").unwrap();
    let v = h.input("v", DType::F32, "D").unwrap();
    assert!(matches!(
        h.binary(Bin::Add, sq, v),
        Err(LowerError::Shape(_))
    ));
    assert!(g.reduce(Red::Sum, x, 2).is_err());
    assert!(g.slice(x, 1, 0, 0).is_err());
    assert!(g.output("bad name", a).is_err());
    let s = g.reduce(Red::Sum, r, 0).unwrap();
    assert!(g.output("s", s).is_err(), "a scalar output is refused");
}

#[test]
fn graph_ids_ignore_build_order_and_specs_read_back() {
    let g = cosine_softmax(0.05).unwrap();
    // The same graph, built with the inputs and the branches the other
    // way round.
    let mut h = OpGraph::new();
    let q = h.input("q", DType::F32, "D").unwrap();
    let qq = h.binary(Bin::Mul, q, q).unwrap();
    let qq = h.reduce(Red::Sum, qq, 0).unwrap();
    let qn = h.unary(Un::Sqrt, qq).unwrap();
    let x = h.input("x", DType::F32, "N,D").unwrap();
    let xx = h.binary(Bin::Mul, x, x).unwrap();
    let xx = h.reduce(Red::Sum, xx, 1).unwrap();
    let xn = h.unary(Un::Sqrt, xx).unwrap();
    let xq = h.binary(Bin::Mul, x, q).unwrap();
    let dot = h.reduce(Red::Sum, xq, 1).unwrap();
    let den = h.binary(Bin::Mul, xn, qn).unwrap();
    let eps = h.constf(1e-12);
    let den = h.binary(Bin::Max, den, eps).unwrap();
    let cos = h.binary(Bin::Div, dot, den).unwrap();
    let t = h.constf(0.05);
    let s = h.binary(Bin::Div, cos, t).unwrap();
    let m = h.reduce(Red::Max, s, 0).unwrap();
    let sm = h.binary(Bin::Sub, s, m).unwrap();
    let e = h.unary(Un::Exp, sm).unwrap();
    let z = h.reduce(Red::Sum, e, 0).unwrap();
    let p = h.binary(Bin::Div, e, z).unwrap();
    h.output("p", p).unwrap();
    h.output("cos", cos).unwrap();
    assert_eq!(g.id(), h.id());
    let back = OpGraph::from_spec(&g.spec()).unwrap();
    assert_eq!(back.id(), g.id());
    // A repo keeps a node's edges sorted by target: the operands' order
    // comes back from the edge labels.
    let mut repo = Repo::new(MemStore::default());
    let root = repo.put_graph(g.spec()).unwrap();
    let stored = repo.graph_nodes(&root).unwrap();
    assert!(
        stored
            .iter()
            .any(|n| n.edges.len() == 2 && n.edges[0].label == "b"),
        "some edges come back b first"
    );
    assert_eq!(OpGraph::from_spec(&stored).unwrap().id(), g.id());
    // Swapping the labels of a division's operands is another graph.
    let mut swapped = g.spec();
    let k = swapped
        .iter()
        .position(|n| n.label.ends_with(" div") && n.edges[0].to != n.edges[1].to)
        .unwrap();
    for e in &mut swapped[k].edges {
        e.label = if e.label == "a" { "b" } else { "a" }.into();
    }
    assert_ne!(OpGraph::from_spec(&swapped).unwrap().id(), g.id());
    assert_ne!(cosine_softmax(0.1).unwrap().id(), g.id());
    assert!(!g.exact(), "exp is not correctly rounded");
    assert!(mean_l2(DIMS, 16).unwrap().exact());
    // A spec edited by hand to a different parameter text is refused.
    let mut spec = g.spec();
    let k = spec.iter().position(|n| n.label.ends_with(" sum")).unwrap();
    if let ikam_kernel::Target::Inline(p) = &mut spec[k].target {
        p.extend_from_slice(b"\nextra=1");
    }
    assert!(OpGraph::from_spec(&spec).is_err());
}

#[test]
fn sum_orders_are_spec_settings() {
    let seq = mean_l2(DIMS, 16).unwrap();
    assert_eq!(
        mean_l2_in(DIMS, 16, SumOrder::Sequential).unwrap().id(),
        seq.id()
    );
    let text = |g: &OpGraph| {
        g.spec()
            .iter()
            .filter_map(|n| match &n.target {
                ikam_kernel::Target::Inline(p) => Some(String::from_utf8_lossy(p).into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        !text(&seq).contains("order="),
        "the plain loop's specs are unchanged"
    );
    let mut ids = vec![seq.id()];
    for q in SumOrder::ALL.into_iter().skip(1) {
        let g = mean_l2_in(DIMS, 16, q).unwrap();
        assert!(text(&g).contains(&format!("order={}", q.name())), "{q:?}");
        assert_eq!(OpGraph::from_spec(&g.spec()).unwrap().id(), g.id());
        ids.push(g.id());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(
        ids.len(),
        SumOrder::ALL.len(),
        "each order is another graph"
    );
    // An unknown order, the default written out, and an ordered max are
    // refused.
    let g = mean_l2_in(DIMS, 16, SumOrder::Lanes8).unwrap();
    for bad in ["order=fast", "order=sequential"] {
        let mut spec = g.spec();
        for n in &mut spec {
            if let ikam_kernel::Target::Inline(p) = &mut n.target {
                let t = String::from_utf8_lossy(p).replace("order=lanes8", bad);
                *p = t.into_bytes();
            }
        }
        assert!(OpGraph::from_spec(&spec).is_err(), "{bad}");
    }
    let mut h = OpGraph::new();
    let x = h.input("x", DType::F32, "N,D").unwrap();
    assert!(h.add(Op::Reduce(Red::Max, x, 1, SumOrder::Lanes8)).is_err());
    assert!(h.sum_in(SumOrder::Binned, x, 0).is_ok());
    // Pairwise is computed in Rust only.
    assert!(matches!(
        lower(&mean_l2_in(DIMS, 16, SumOrder::Pairwise).unwrap(), true),
        Err(LowerError::Unsupported(_))
    ));
}

#[test]
fn the_evaluator_gives_each_orders_bits() {
    for seed in [1, 7] {
        let (table, b) = embed_case(seed);
        for q in SumOrder::ALL {
            for width in [DIMS, 5] {
                let g = mean_l2_in(DIMS, width, q).unwrap();
                let out = eval(&g, &embed_inputs(&table, &b)).unwrap();
                let want = plain_in(q, &table, DIMS, &b.texts, width);
                assert_eq!(bits(&f32s(&out, "vectors")), bits(&want), "{q:?}");
            }
        }
        assert_eq!(
            bits(&plain_in(SumOrder::Sequential, &table, DIMS, &b.texts, 9)),
            bits(&plain(&table, DIMS, &b.texts, 9))
        );
    }
}

#[test]
fn evaluator_is_the_plain_loop() {
    for seed in [1, 7, 99] {
        let (table, b) = embed_case(seed);
        for width in [DIMS, 16, 5] {
            let g = mean_l2(DIMS, width).unwrap();
            let out = eval(&g, &embed_inputs(&table, &b)).unwrap();
            assert_eq!(out["vectors"].dims, vec![b.texts.len(), width]);
            let want = plain(&table, DIMS, &b.texts, width);
            assert_eq!(
                bits(&f32s(&out, "vectors")),
                bits(&want),
                "seed {seed} width {width}"
            );
        }
    }
}

#[test]
fn moving_slices_changes_no_bit() {
    let (table, b) = embed_case(3);
    let g = mean_l2(DIMS, 9).unwrap();
    let p = pushdown(&g).unwrap();
    assert_ne!(p.id(), g.id(), "the rewrite is another graph");
    let slices_on_inputs = p.nodes().iter().all(|n| match n.op {
        Op::Slice(x, ..) => matches!(p.node(x).op, Op::Input { .. }),
        _ => true,
    });
    assert!(slices_on_inputs);
    let inputs = embed_inputs(&table, &b);
    assert_eq!(
        bits(&f32s(&eval(&g, &inputs).unwrap(), "vectors")),
        bits(&f32s(&eval(&p, &inputs).unwrap(), "vectors"))
    );
}

#[test]
fn bad_inputs_are_refused() {
    let (table, mut b) = embed_case(5);
    let g = mean_l2(DIMS, 8).unwrap();
    let short = &table[..table.len() - 1];
    let mut inputs = embed_inputs(&table, &b);
    inputs.insert("table", ArrayRef::f32(&[ROWS, DIMS], short));
    assert!(matches!(eval(&g, &inputs), Err(LowerError::Shape(_))));
    b.ids[2] = ROWS as i32;
    assert!(matches!(
        eval(&g, &embed_inputs(&table, &b)),
        Err(LowerError::Shape(_))
    ));
}

#[test]
fn lowering_fuses_rows_where_it_can() {
    let k = lower(&mean_l2(DIMS, 8).unwrap(), true).unwrap();
    assert!(k.fused);
    assert!(k.mlir.contains("llvm.emit_c_interface"));
    let k = lower(&cosine_softmax(0.05).unwrap(), true).unwrap();
    assert!(!k.fused, "the softmax's max runs across rows");
    // A gather whose ids are computed is not lowered.
    let mut g = OpGraph::new();
    let t = g.input("t", DType::F32, "V,D").unwrap();
    let i = g.input("i", DType::I32, "N").unwrap();
    let j = g.consti(1);
    let one = g.constf(1.0);
    let zero = g.constf(0.0);
    let c = g.compare(ikam_kernel::lower::Cmp::Gt, i, j).unwrap();
    let pick = g.select(c, one, zero).unwrap();
    let _ = pick;
    let ids = g.select(c, i, i).unwrap();
    let x = g.gather(t, ids).unwrap();
    g.output("x", x).unwrap();
    assert!(matches!(lower(&g, true), Err(LowerError::Unsupported(_))));
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod compiled {
    use super::*;
    use ikam_kernel::lower::jit::{Jit, JitOptions};

    fn jit(options: JitOptions) -> Option<Jit> {
        match Jit::new(options) {
            Ok(j) => Some(j),
            Err(e) => {
                eprintln!("skipped: {e}");
                None
            }
        }
    }

    #[test]
    fn compiled_embed_chain_is_the_plain_loop() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        let unfused = jit(JitOptions {
            fuse: false,
            ..Default::default()
        })
        .unwrap();
        for width in [DIMS, 16, 5] {
            let g = mean_l2(DIMS, width).unwrap();
            let (k, u) = (j.compile(&g).unwrap(), unfused.compile(&g).unwrap());
            assert!(k.kernel().fused && !u.kernel().fused);
            for seed in [1, 7, 99] {
                let (table, b) = embed_case(seed);
                let inputs = embed_inputs(&table, &b);
                let want = bits(&plain(&table, DIMS, &b.texts, width));
                assert_eq!(bits(&f32s(&k.run(&inputs).unwrap(), "vectors")), want);
                assert_eq!(bits(&f32s(&u.run(&inputs).unwrap(), "vectors")), want);
            }
        }
        // The same graph twice is one build.
        let g = mean_l2(DIMS, 16).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &j.compile(&g).unwrap(),
            &j.compile(&g).unwrap()
        ));
    }

    /// Rows of the numbers a sum meets: across binades, cancelling, zero,
    /// subnormal, infinite and NaN.
    fn hard(rng: &mut Rng, n: usize, d: usize, case: usize) -> Vec<f32> {
        let mut x: Vec<f32> = (0..n * d)
            .map(|_| {
                let k = (rng.next() % 61) as i32 - 30;
                rng.f() * 2f32.powi(if case == 0 { 0 } else { k })
            })
            .collect();
        if case == 2 && n > 6 && d > 6 {
            x[2 * d + 3] = f32::NAN;
            x[4 * d + 1] = f32::INFINITY;
            x[5 * d + 1] = f32::NEG_INFINITY;
            x[5 * d + 2] = f32::INFINITY;
            for c in 0..d {
                x[3 * d + c] = if c % 2 == 0 { -0.0 } else { 0.0 };
                x[6 * d + c] = f32::from_bits(1 + c as u32);
            }
            x[d] = 3e38;
            x[d + 1] = 3e38;
            x[2] = 1e30;
            x[3 * d + 2] = -1e30;
        }
        x
    }

    /// Bit for bit, with any NaN equal to any NaN (a NaN's payload is the
    /// hardware's, not the order's).
    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()))
    }

    #[test]
    fn compiled_sums_keep_each_order() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        let unfused = jit(JitOptions {
            fuse: false,
            ..Default::default()
        })
        .unwrap();
        let mut rng = Rng(17);
        for q in lowered_orders() {
            let mut g = OpGraph::new();
            let x = g.input("x", DType::F32, "N,D").unwrap();
            let rows = g.sum_in(q, x, 1).unwrap();
            let cols = g.sum_in(q, x, 0).unwrap();
            g.output("rows", rows).unwrap();
            g.output("cols", cols).unwrap();
            let (k, u) = (j.compile(&g).unwrap(), unfused.compile(&g).unwrap());
            for (n, d) in [(37, 19), (9, 300), (300, 9), (1, 1), (8, 16), (13, 7)] {
                for case in 0..3 {
                    let v = hard(&mut rng, n, d, case);
                    let inputs = HashMap::from([("x", ArrayRef::f32(&[n, d], &v))]);
                    let want = eval(&g, &inputs).unwrap();
                    let r: Vec<f32> = (0..n).map(|i| q.sum_slice(&v[i * d..][..d])).collect();
                    let c: Vec<f32> = (0..d).map(|c| q.sum(n, |i| v[i * d + c])).collect();
                    assert!(same(&f32s(&want, "rows"), &r), "{q:?}");
                    assert!(same(&f32s(&want, "cols"), &c), "{q:?}");
                    for kernel in [&k, &u] {
                        let got = kernel.run(&inputs).unwrap();
                        for name in ["rows", "cols"] {
                            assert!(
                                same(&f32s(&got, name), &f32s(&want, name)),
                                "{q:?} {name} {n}x{d} case {case}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn compiled_binned_sums_past_their_headroom_stay_in_order() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        // 2^20 numbers and more no longer add exactly in f64: the kernel
        // keeps the index order there, as the Rust sum does.
        let mut rng = Rng(23);
        let n = (1 << ikam_kernel::sum_order::BINNED_HEADROOM) + 5;
        let random: Vec<f32> = (0..n).map(|_| rng.f() * 1e3).collect();
        // 2^21 + 5 ones and two numbers with a 2^-32 bit: in index order the
        // f64 sum rounds those bits away (2097157), eight running sums
        // would not (2097157.25), as `tests/sum_order.rs` shows.
        let t = 2f32.powi(-9) + 2f32.powi(-32);
        let mut built = vec![1f32; (1 << 21) + 8];
        let m = built.len();
        built[0] = 0.125 - 2f32.powi(-8);
        built[m - 2] = t;
        built[m - 1] = t;
        for (v, (shape, axis)) in [&random, &random, &built, &built].into_iter().zip([
            ("A,N", 1),
            ("N,A", 0),
            ("A,N", 1),
            ("N,A", 0),
        ]) {
            let n = v.len();
            let mut g = OpGraph::new();
            let x = g.input("x", DType::F32, shape).unwrap();
            let s = g.sum_in(SumOrder::Binned, x, axis).unwrap();
            g.output("s", s).unwrap();
            let dims = if axis == 1 { [1, n] } else { [n, 1] };
            let inputs = HashMap::from([("x", ArrayRef::f32(&dims, v))]);
            let want = SumOrder::Binned.sum_slice(v);
            assert_eq!(
                bits(&f32s(&eval(&g, &inputs).unwrap(), "s")),
                vec![want.to_bits()]
            );
            let got = j.compile(&g).unwrap().run(&inputs).unwrap();
            assert_eq!(bits(&f32s(&got, "s")), vec![want.to_bits()], "{shape}");
        }
    }

    #[test]
    fn compiled_ordered_chains_match_the_evaluator() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        let unfused = jit(JitOptions {
            fuse: false,
            ..Default::default()
        })
        .unwrap();
        for q in lowered_orders() {
            for width in [DIMS, 16, 5] {
                let g = mean_l2_in(DIMS, width, q).unwrap();
                let (k, u) = (j.compile(&g).unwrap(), unfused.compile(&g).unwrap());
                for seed in [1, 7, 99] {
                    let (table, b) = embed_case(seed);
                    let inputs = embed_inputs(&table, &b);
                    let want = bits(&plain_in(q, &table, DIMS, &b.texts, width));
                    assert_eq!(
                        bits(&f32s(&k.run(&inputs).unwrap(), "vectors")),
                        want,
                        "{q:?}"
                    );
                    assert_eq!(
                        bits(&f32s(&u.run(&inputs).unwrap(), "vectors")),
                        want,
                        "{q:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn compiled_kernels_check_their_inputs() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        let k = j.compile(&mean_l2(DIMS, 8).unwrap()).unwrap();
        let (table, mut b) = embed_case(2);
        b.ids[1] = -1;
        assert!(matches!(
            k.run(&embed_inputs(&table, &b)),
            Err(LowerError::Shape(_))
        ));
        b.ids[1] = 0;
        let mut inputs = embed_inputs(&table, &b);
        inputs.insert("mask", ArrayRef::f32(&[1, 1], &[0.0]));
        assert!(matches!(k.run(&inputs), Err(LowerError::Shape(_))));
    }

    #[test]
    fn compiled_softmax_matches_the_evaluator() {
        let Some(j) = jit(JitOptions::default()) else {
            return;
        };
        let g = cosine_softmax(0.05).unwrap();
        let k = j.compile(&g).unwrap();
        let mut rng = Rng(11);
        let (n, d) = (37, 19);
        let x: Vec<f32> = (0..n * d).map(|_| rng.f()).collect();
        let q: Vec<f32> = (0..d).map(|_| rng.f()).collect();
        let inputs = HashMap::from([
            ("x", ArrayRef::f32(&[n, d], &x)),
            ("q", ArrayRef::f32(&[d], &q)),
        ]);
        let (a, c) = (eval(&g, &inputs).unwrap(), k.run(&inputs).unwrap());
        assert_eq!(bits(&f32s(&a, "cos")), bits(&f32s(&c, "cos")));
        // exp is the platform's: the same library here, so the same bits,
        // but not promised elsewhere.
        let (pa, pc) = (f32s(&a, "p"), f32s(&c, "p"));
        let worst = pa
            .iter()
            .zip(&pc)
            .map(|(a, c)| (a - c).abs())
            .fold(0f32, f32::max);
        assert!(worst <= 1e-6, "{worst}");
        let total: f32 = pc.iter().sum();
        assert!((total - 1.0).abs() < 1e-4);
        let Data::F32(_) = &c["p"].data else { panic!() };
    }
}
