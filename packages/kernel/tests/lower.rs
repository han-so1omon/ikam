//! E468: pure subgraphs lowered to MLIR. The op graph checks what it is
//! given and is an ikam artifact (its spec reads back to the same id); the
//! reference evaluator gives the plain loop's bits; moving slices to the
//! inputs changes no bit; and a kernel compiled at run time gives the
//! evaluator's bits, fused per row or not. The compile tests skip, saying
//! so, where MLIR's tools are not on PATH (or in MLIR_BIN).
#![cfg(feature = "lower")]

use std::collections::HashMap;

use ikam_kernel::lower::chains::{cosine_softmax, mean_l2};
use ikam_kernel::lower::emit::{lower, pushdown};
use ikam_kernel::lower::eval::{Array, ArrayRef, Data, eval};
use ikam_kernel::lower::{Bin, DType, LowerError, Op, OpGraph, Red, Un};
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
