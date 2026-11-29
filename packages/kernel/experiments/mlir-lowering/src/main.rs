//! E468: ikam graphs lowered to MLIR by the kernel's `lower` feature and
//! compiled at run time. Two chains:
//!
//! 1. The embedder chain lookup -> pool(mean) -> truncate -> l2 (E464,
//!    E467) on a 32,000 x 1,024 table: A, the graph's candle stages; S, the
//!    same graph with the plain-loop-order `pool` and `l2`; L, S with
//!    lowering on (the graph's run hands the four stages to one kernel);
//!    B, the plain loop; E, the evaluator on the op graph; R, that op graph
//!    compiled and run directly (fused per row, and not); H, E467's
//!    hand-written kernel.
//! 2. Cosine scores and their softmax over 100,000 x 256 rows: the plain
//!    loop, the evaluator and the compiled kernel, and the op graph stored
//!    in a repo, read back and compiled again.
//!
//! Run: `cargo run --release` (MLIR_BIN names the tools' folder, else PATH).

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use candle_core::{Device, Tensor};
use ikam_kernel::embed_graph::{
    EmbedGraph, L2, Lookup, OrderedL2, OrderedMean, Pool, Pooling, Stage, SumOrder, Tokenize,
    Tokens, Truncate, Value, synthetic,
};
use ikam_kernel::lower::OpGraph;
use ikam_kernel::lower::chains;
use ikam_kernel::lower::embed::Lowering;
use ikam_kernel::lower::eval::{ArrayRef, Inputs, eval};
use ikam_kernel::lower::jit::{Compiled, Jit, JitOptions, PASSES, triple};
use ikam_kernel::{Id, MemStore, Repo};

const ROWS: usize = 32_000;
const WIDTH: usize = 1024;
const TEXTS: usize = 1000;
const BATCH: usize = 32;
const N: usize = 100_000;
const D: usize = 256;
const TEMPERATURE: f32 = 0.07;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn f32(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5
    }
}

/// A batch: ids and mask padded to the longest text.
struct Batch {
    texts: Vec<Vec<u32>>,
    len: usize,
    ids: Vec<i32>,
    mask: Vec<i32>,
}

fn batches(rng: &mut Rng) -> Vec<Batch> {
    let texts: Vec<Vec<u32>> = (0..TEXTS)
        .map(|_| {
            let n = 32 + (rng.next() % 33) as usize;
            (0..n).map(|_| (rng.next() % ROWS as u64) as u32).collect()
        })
        .collect();
    texts
        .chunks(BATCH)
        .map(|b| {
            let len = b.iter().map(Vec::len).max().unwrap();
            let (mut ids, mut mask) = (vec![0i32; b.len() * len], vec![0i32; b.len() * len]);
            for (i, t) in b.iter().enumerate() {
                for (j, &id) in t.iter().enumerate() {
                    ids[i * len + j] = id as i32;
                    mask[i * len + j] = 1;
                }
            }
            Batch {
                texts: b.to_vec(),
                len,
                ids,
                mask,
            }
        })
        .collect()
}

fn tokens(b: &Batch) -> Value {
    let n = b.texts.len();
    let u = |v: &[i32]| {
        Tensor::from_vec(
            v.iter().map(|&x| x as u32).collect::<Vec<_>>(),
            (n, b.len),
            &Device::Cpu,
        )
        .unwrap()
    };
    Value::Tokens(Tokens {
        ids: u(&b.ids),
        types: u(&vec![0; n * b.len]),
        mask: u(&b.mask),
    })
}

/// A, S and L: a graph's run over every batch after its tokenize stage,
/// as `embed` runs it.
fn graph(g: &EmbedGraph, batches: &[Batch]) -> Vec<Vec<f32>> {
    let mut out = Vec::new();
    for b in batches {
        let Value::Vectors(x) = g.run_range(1, g.stages().len(), tokens(b)).unwrap() else {
            panic!("not vectors")
        };
        out.extend(x.to_vec2::<f32>().unwrap());
    }
    out
}

fn stages(table: &Tensor, dims: usize, sequential: bool) -> Vec<Box<dyn Stage>> {
    let words = synthetic::word_tokenizer(ROWS);
    let tokenize = Box::new(Tokenize::new("tokenizer.json", words.as_bytes(), 512, false).unwrap());
    let lookup = Lookup::table(table.clone(), "e468".into()).unwrap();
    if sequential {
        vec![
            tokenize,
            Box::new(lookup),
            Box::new(OrderedMean(SumOrder::Sequential)),
            Box::new(Truncate(dims)),
            Box::new(OrderedL2(SumOrder::Sequential)),
        ]
    } else {
        vec![
            tokenize,
            Box::new(lookup),
            Box::new(Pool(Pooling::Mean)),
            Box::new(Truncate(dims)),
            Box::new(L2),
        ]
    }
}

/// B: the plain loop E464 compares against (its `Direct::embed`).
fn plain(table: &[f32], batches: &[Batch], dims: usize) -> Vec<Vec<f32>> {
    let texts = batches.iter().flat_map(|b| &b.texts);
    texts
        .map(|ids| {
            let mut v = vec![0f32; dims];
            for &i in ids {
                for (a, b) in v.iter_mut().zip(&table[i as usize * WIDTH..][..dims]) {
                    *a += b;
                }
            }
            let n = ids.len().max(1) as f32;
            v.iter_mut().for_each(|x| *x /= n);
            let norm = v.iter().fold(0f32, |a, x| a + x * x).sqrt();
            if norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm);
            }
            v
        })
        .collect()
}

fn chain_inputs<'a>(table: &'a [f32], b: &'a Batch) -> Inputs<'a> {
    let n = b.texts.len();
    HashMap::from([
        ("ids", ArrayRef::i32(&[n, b.len], &b.ids)),
        ("mask", ArrayRef::i32(&[n, b.len], &b.mask)),
        ("table", ArrayRef::f32(&[ROWS, WIDTH], table)),
    ])
}

/// E: the evaluator on the chain's op graph.
fn evaluated(g: &OpGraph, table: &[f32], batches: &[Batch], dims: usize) -> Vec<Vec<f32>> {
    let mut out = Vec::new();
    for b in batches {
        let r = eval(g, &chain_inputs(table, b)).unwrap();
        out.extend(
            r["vectors"]
                .f32s()
                .unwrap()
                .chunks(dims)
                .map(<[f32]>::to_vec),
        );
    }
    out
}

/// R: the compiled op graph, run directly.
fn compiled(c: &Compiled, table: &[f32], batches: &[Batch], dims: usize) -> Vec<Vec<f32>> {
    let mut out = Vec::new();
    for b in batches {
        let r = c.run(&chain_inputs(table, b)).unwrap();
        out.extend(
            r["vectors"]
                .f32s()
                .unwrap()
                .chunks(dims)
                .map(<[f32]>::to_vec),
        );
    }
    out
}

/// A 2-d memref descriptor, as `llvm.emit_c_interface` takes it.
#[repr(C)]
struct Desc<T> {
    allocated: *mut T,
    aligned: *mut T,
    offset: i64,
    sizes: [i64; 2],
    strides: [i64; 2],
}

fn desc<T>(v: &mut [T], rows: usize, cols: usize) -> Desc<T> {
    assert_eq!(v.len(), rows * cols);
    let p = v.as_mut_ptr();
    Desc {
        allocated: p,
        aligned: p,
        offset: 0,
        sizes: [rows as i64, cols as i64],
        strides: [cols as i64, 1],
    }
}

type Hand = extern "C" fn(*mut Desc<f32>, *mut Desc<i32>, *mut Desc<i32>, *mut Desc<f32>);

/// H: E467's hand-written kernel over every batch.
fn hand(k: Hand, table: &mut [f32], batches: &mut [Batch], dims: usize) -> Vec<Vec<f32>> {
    let mut out = Vec::with_capacity(TEXTS);
    for b in batches.iter_mut() {
        let n = b.texts.len();
        let mut o = vec![0f32; n * dims];
        let (mut t, mut i) = (desc(table, ROWS, WIDTH), desc(&mut b.ids, n, b.len));
        let (mut m, mut d) = (desc(&mut b.mask, n, b.len), desc(&mut o, n, dims));
        k(&mut t, &mut i, &mut m, &mut d);
        out.extend(o.chunks(dims).map(<[f32]>::to_vec));
    }
    out
}

fn tool(name: &str) -> String {
    std::env::var("MLIR_BIN")
        .map(|d| format!("{d}/{name}"))
        .unwrap_or_else(|_| name.to_string())
}

fn run(cmd: &mut Command) {
    let out = cmd.output().expect("tool");
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// E467's kernel built as its "opt -O3, host CPU" variant (the same
/// pipeline as the kernel's `Jit`), and the build's time in ms.
fn build_hand(dir: &Path) -> (Hand, f64) {
    let t = Instant::now();
    let src = include_str!("../../mlir-subgraph/src/kernel.mlir").replace(" FM ", " ");
    let p = |ext: &str| dir.join(format!("hand.{ext}"));
    std::fs::write(p("mlir"), src).unwrap();
    run(Command::new(tool("mlir-opt"))
        .args(PASSES)
        .arg(p("mlir"))
        .arg("-o")
        .arg(p("ll.mlir")));
    run(Command::new(tool("mlir-translate"))
        .arg("--mlir-to-llvmir")
        .arg(p("ll.mlir"))
        .arg("-o")
        .arg(p("ll")));
    let mtriple = format!("-mtriple={}", triple().unwrap());
    run(Command::new(tool("opt"))
        .args(["-O3", &mtriple, "-mcpu=native"])
        .arg(p("ll"))
        .arg("-o")
        .arg(p("bc")));
    run(Command::new(tool("llc"))
        .args([
            "-O2",
            "-filetype=obj",
            "-relocation-model=pic",
            &mtriple,
            "-mcpu=native",
        ])
        .arg(p("bc"))
        .arg("-o")
        .arg(p("o")));
    run(Command::new("cc")
        .arg("-shared")
        .arg(p("o"))
        .arg("-o")
        .arg(p("so")));
    let path = CString::new(p("so").to_str().unwrap()).unwrap();
    // SAFETY: the library was just built from kernel.mlir, whose C
    // interface wrapper has the Hand signature; it stays loaded.
    let k = unsafe {
        let h = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        assert!(!h.is_null(), "dlopen failed");
        let sym = libc::dlsym(h, c"_mlir_ciface_embed".as_ptr());
        assert!(!sym.is_null(), "no _mlir_ciface_embed");
        std::mem::transmute::<*mut libc::c_void, Hand>(sym)
    };
    (k, t.elapsed().as_secs_f64() * 1e3)
}

/// The content id of a set of vectors (their f32 bytes, in order).
fn id(v: &[Vec<f32>]) -> Id {
    Id::of_content(
        &v.iter()
            .flatten()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<u8>>(),
    )
}

/// Rows whose every element has the same bits, and the largest difference.
fn compare(a: &[Vec<f32>], b: &[Vec<f32>]) -> (usize, f32) {
    let same = a
        .iter()
        .zip(b)
        .filter(|(x, y)| x.iter().zip(*y).all(|(p, q)| p.to_bits() == q.to_bits()))
        .count();
    let diff = a
        .iter()
        .flatten()
        .zip(b.iter().flatten())
        .map(|(p, q)| (p - q).abs())
        .fold(0.0, f32::max);
    (same, diff)
}

/// Elements with the same bits, and the largest difference.
fn compare_flat(a: &[f32], b: &[f32]) -> (usize, f32) {
    let same = a
        .iter()
        .zip(b)
        .filter(|(p, q)| p.to_bits() == q.to_bits())
        .count();
    let diff = a
        .iter()
        .zip(b)
        .map(|(p, q)| (p - q).abs())
        .fold(0.0, f32::max);
    (same, diff)
}

fn best_ms<T>(mut f: impl FnMut() -> T) -> (f64, T) {
    let t = Instant::now();
    let mut v = f();
    let mut best = t.elapsed().as_secs_f64() * 1e3;
    for _ in 0..4 {
        let t = Instant::now();
        v = f();
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
    }
    (best, v)
}

fn embed_chain(jit: &Arc<Jit>, unfused: &Jit, dir: &Path) {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut table: Vec<f32> = (0..ROWS * WIDTH).map(|_| rng.f32()).collect();
    let mut batches = batches(&mut rng);
    let t = Tensor::from_vec(table.clone(), (ROWS, WIDTH), &Device::Cpu).unwrap();
    let (h, h_ms) = build_hand(dir);
    println!("H build: {h_ms:.0} ms");
    for dims in [1024, 256, 64] {
        let a = EmbedGraph::new(stages(&t, dims, false)).unwrap();
        let s = EmbedGraph::new(stages(&t, dims, true)).unwrap();
        let mut l = EmbedGraph::new(stages(&t, dims, true)).unwrap();
        l.set_lowering(Some(Lowering::new(jit.clone())));
        let start = Instant::now();
        let first = graph(&l, &batches);
        let first_ms = start.elapsed().as_secs_f64() * 1e3;
        let (tb, vb) = best_ms(|| plain(&table, &batches, dims));
        let (ta, va) = best_ms(|| graph(&a, &batches));
        let (ts, vs) = best_ms(|| graph(&s, &batches));
        let (tl, vl) = best_ms(|| graph(&l, &batches));
        let op = chains::mean_l2(WIDTH, dims).unwrap();
        let (te, ve) = best_ms(|| evaluated(&op, &table, &batches, dims));
        let r = jit.compile(&op).unwrap();
        let ru = unfused.compile(&op).unwrap();
        let (tr, vr) = best_ms(|| compiled(&r, &table, &batches, dims));
        let (tu, vu) = best_ms(|| compiled(&ru, &table, &batches, dims));
        let (th, vh) = best_ms(|| hand(h, &mut table, &mut batches, dims));
        let st = l.lowering().unwrap().stats();
        println!(
            "dims {dims}: graph ids A {} S {} L {} (S = L {}, A = S {})",
            &a.id()[..12],
            &s.id()[..12],
            &l.id()[..12],
            s.id() == l.id(),
            a.id() == s.id()
        );
        println!(
            "  L stats: kernels {} batches {} verified {} mismatches {} fallbacks {} notes {:?}; first run {first_ms:.0} ms; L first = L {}",
            st.kernels,
            st.kernel_batches,
            st.verified,
            st.mismatches,
            st.fallbacks,
            st.notes,
            id(&first) == id(&vl)
        );
        println!(
            "  R build: emit {:.1} ms, tools {:.0} ms, fused {}; R unfused build tools {:.0} ms, fused {}",
            r.times().emit_ms,
            r.times().tools_ms,
            r.kernel().fused,
            ru.times().tools_ms,
            ru.kernel().fused
        );
        for (tag, ms, v) in [
            ("B plain loop", tb, &vb),
            ("A graph, candle stages", ta, &va),
            ("S graph, sequential stages", ts, &vs),
            ("L graph, lowered", tl, &vl),
            ("E evaluator", te, &ve),
            ("R compiled, fused", tr, &vr),
            ("R compiled, not fused", tu, &vu),
            ("H E467 hand kernel", th, &vh),
        ] {
            let (same, diff) = compare(v, &vb);
            println!(
                "  {tag}: {ms:.1} ms per {TEXTS} texts; bits = B {same}/{TEXTS} (max diff {diff:.1e}); id = B's {}",
                id(v) == id(&vb)
            );
        }
    }
}

/// The plain loop for `chains::cosine_softmax`, in its reference order.
fn softmax_plain(x: &[f32], q: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let qn = q.iter().fold(0f32, |a, v| a + v * v).sqrt();
    let s: Vec<(f32, f32)> = x
        .chunks(D)
        .map(|r| {
            let dot = r.iter().zip(q).fold(0f32, |a, (u, v)| a + u * v);
            let xn = r.iter().fold(0f32, |a, v| a + v * v).sqrt();
            let den = xn * qn;
            let den = if den > 1e-12 { den } else { 1e-12 };
            let cos = dot / den;
            (cos, cos / TEMPERATURE)
        })
        .collect();
    let m = s
        .iter()
        .fold(f32::NEG_INFINITY, |a, &(_, v)| if v > a { v } else { a });
    let e: Vec<f32> = s.iter().map(|&(_, v)| (v - m).exp()).collect();
    let z = e.iter().fold(0f32, |a, v| a + v);
    (
        s.iter().map(|&(c, _)| c).collect(),
        e.iter().map(|v| v / z).collect(),
    )
}

fn softmax_chain(jit: &Jit) {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let x: Vec<f32> = (0..N * D).map(|_| rng.f32()).collect();
    let q: Vec<f32> = (0..D).map(|_| rng.f32()).collect();
    let inputs: Inputs = HashMap::from([
        ("x", ArrayRef::f32(&[N, D], &x)),
        ("q", ArrayRef::f32(&[D], &q)),
    ]);
    let g = chains::cosine_softmax(TEMPERATURE).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let root = repo.put_graph(g.spec()).unwrap();
    let back = OpGraph::from_spec(&repo.graph_nodes(&root).unwrap()).unwrap();
    let c = jit.compile(&g).unwrap();
    let c2 = jit.compile(&back).unwrap();
    println!(
        "softmax graph: exact {}; stored and read back: id equal {}, the same compiled kernel {}; build emit {:.1} ms, tools {:.0} ms, fused {}",
        g.exact(),
        g.id() == back.id(),
        Arc::ptr_eq(&c, &c2),
        c.times().emit_ms,
        c.times().tools_ms,
        c.kernel().fused
    );
    let (tp, (pc, pp)) = best_ms(|| softmax_plain(&x, &q));
    let (te, re) = best_ms(|| eval(&g, &inputs).unwrap());
    let (tc, rc) = best_ms(|| c.run(&inputs).unwrap());
    for (tag, ms, r) in [("evaluator", te, &re), ("compiled", tc, &rc)] {
        let (cs, cd) = compare_flat(r["cos"].f32s().unwrap(), &pc);
        let (ps, pd) = compare_flat(r["p"].f32s().unwrap(), &pp);
        println!(
            "  {tag}: {ms:.1} ms; cos bits = plain {cs}/{N} (max diff {cd:.1e}); p bits = plain {ps}/{N} (max diff {pd:.1e})"
        );
    }
    println!("  plain loop: {tp:.1} ms");
}

fn main() {
    let jit = Arc::new(Jit::new(JitOptions::default()).expect("MLIR tools"));
    let unfused = Jit::new(JitOptions {
        fuse: false,
        ..JitOptions::default()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    embed_chain(&jit, &unfused, dir.path());
    softmax_chain(&jit);
}
