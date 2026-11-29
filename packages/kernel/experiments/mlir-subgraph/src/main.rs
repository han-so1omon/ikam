//! E467: is the embedder chain lookup -> pool(mean) -> truncate -> l2
//! (E464) the same bits, and how fast, when MLIR compiles it as one fused
//! kernel? Three ways on the same synthetic table and token batches:
//! A, the graph's own stages (candle); B, the plain loop E464 compared
//! against; C, `kernel.mlir` through MLIR 18 and LLVM, in four builds.
//! Run: `cargo run --release` (MLIR_BIN names the tools' folder, else PATH).

use std::ffi::CString;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use candle_core::{Device, Tensor};
use ikam_kernel::Id;
use ikam_kernel::embed_graph::{L2, Lookup, Pool, Pooling, Stage, Tokens, Truncate, Value};

const ROWS: usize = 32_000;
const WIDTH: usize = 1024;
const TEXTS: usize = 1000;
const BATCH: usize = 32;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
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

type Kernel = extern "C" fn(*mut Desc<f32>, *mut Desc<i32>, *mut Desc<i32>, *mut Desc<f32>);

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

/// A: the graph's stages, as `EmbedGraph::run_range` runs them.
fn graph(stages: &[Box<dyn Stage>], batches: &[Batch]) -> Vec<Vec<f32>> {
    let mut out = Vec::new();
    for b in batches {
        let n = b.texts.len();
        let u = |v: &[i32]| {
            Tensor::from_vec(
                v.iter().map(|&x| x as u32).collect::<Vec<_>>(),
                (n, b.len),
                &Device::Cpu,
            )
        };
        let tokens = Tokens {
            ids: u(&b.ids).unwrap(),
            types: u(&vec![0; n * b.len]).unwrap(),
            mask: u(&b.mask).unwrap(),
        };
        let mut v = Value::Tokens(tokens);
        for s in stages {
            v = s.run(v).unwrap();
        }
        let Value::Vectors(x) = v else {
            panic!("not vectors")
        };
        out.extend(x.to_vec2::<f32>().unwrap());
    }
    out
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
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm);
            }
            v
        })
        .collect()
}

/// C: the compiled kernel over every batch.
fn fused(k: Kernel, table: &mut [f32], batches: &mut [Batch], dims: usize) -> Vec<Vec<f32>> {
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

fn run(cmd: &mut Command) -> f64 {
    let t = Instant::now();
    let out = cmd.output().expect("tool");
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );
    t.elapsed().as_secs_f64() * 1e3
}

const LOWER: &[&str] = &[
    "--convert-scf-to-cf",
    "--convert-math-to-llvm",
    "--expand-strided-metadata",
    "--finalize-memref-to-llvm",
    "--convert-arith-to-llvm",
    "--convert-index-to-llvm",
    "--convert-func-to-llvm",
    "--convert-cf-to-llvm",
    "--reconcile-unrealized-casts",
];

/// The host's LLVM triple. Without one in the IR, opt's cost model sees
/// no vector registers and vectorizes nothing.
fn triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-macosx",
        ("aarch64", "macos") => "arm64-apple-macosx",
        other => panic!("no triple for {other:?}"),
    }
}

/// Build one variant: `fm` is "" or a fastmath attribute, `opt` an LLVM
/// opt level or none, `cpu` llc's -mcpu. The kernel and the build's
/// stage times (ms).
fn build(dir: &Path, tag: &str, fm: &str, opt: Option<&str>, cpu: &str) -> (Kernel, Vec<f64>) {
    let src = include_str!("kernel.mlir").replace(" FM ", &format!(" {fm} "));
    let p = |ext: &str| dir.join(format!("{tag}.{ext}"));
    std::fs::write(p("mlir"), src).unwrap();
    let mut ms = vec![run(Command::new(tool("mlir-opt"))
        .args(LOWER)
        .arg(p("mlir"))
        .arg("-o")
        .arg(p("ll.mlir")))];
    ms.push(run(Command::new(tool("mlir-translate"))
        .arg("--mlir-to-llvmir")
        .arg(p("ll.mlir"))
        .arg("-o")
        .arg(p("ll"))));
    let mut ir = p("ll");
    let (cpu, mtriple) = (format!("-mcpu={cpu}"), format!("-mtriple={}", triple()));
    if let Some(level) = opt {
        let args = [format!("-{level}"), mtriple.clone(), cpu.clone()];
        ms.push(run(Command::new(tool("opt"))
            .args(args)
            .arg(&ir)
            .arg("-o")
            .arg(p("bc"))));
        ir = p("bc");
    }
    let llc = [
        "-O2",
        "-filetype=obj",
        "-relocation-model=pic",
        &mtriple,
        &cpu,
    ];
    ms.push(run(Command::new(tool("llc"))
        .args(llc)
        .arg(&ir)
        .arg("-o")
        .arg(p("o"))));
    ms.push(run(Command::new("cc")
        .arg("-shared")
        .arg(p("o"))
        .arg("-o")
        .arg(p("so"))));
    let path = CString::new(p("so").to_str().unwrap()).unwrap();
    // SAFETY: the library was just built from kernel.mlir, whose C
    // interface wrapper has the Kernel signature; it stays loaded.
    let k = unsafe {
        let h = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        assert!(!h.is_null(), "dlopen failed");
        let sym = libc::dlsym(h, c"_mlir_ciface_embed".as_ptr());
        assert!(!sym.is_null(), "no _mlir_ciface_embed");
        std::mem::transmute::<*mut libc::c_void, Kernel>(sym)
    };
    (k, ms)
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

/// Texts whose vectors are the same bits, and the largest difference.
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

fn best_ms(mut f: impl FnMut() -> Vec<Vec<f32>>) -> (f64, Vec<Vec<f32>>) {
    let mut out = (f64::MAX, Vec::new());
    for _ in 0..5 {
        let t = Instant::now();
        let v = f();
        out = (out.0.min(t.elapsed().as_secs_f64() * 1e3), v);
    }
    out
}

fn main() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut table: Vec<f32> = (0..ROWS * WIDTH)
        .map(|_| (rng.next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5)
        .collect();
    let mut batches = batches(&mut rng);
    let dir = tempfile::tempdir().unwrap();
    let variants = [
        ("llc", "", None, "generic"),
        ("opt3", "", Some("O3"), "generic"),
        ("opt3-native", "", Some("O3"), "native"),
        ("opt3-native-fast", "fastmath<fast>", Some("O3"), "native"),
    ];
    let kernels: Vec<(&str, Kernel)> = variants
        .iter()
        .map(|&(tag, fm, opt, cpu)| {
            let (k, ms) = build(dir.path(), tag, fm, opt, cpu);
            let total: f64 = ms.iter().sum();
            println!("build {tag}: {total:.0} ms (stages {ms:.0?})");
            (tag, k)
        })
        .collect();
    let lookup = Lookup::table(
        Tensor::from_vec(table.clone(), (ROWS, WIDTH), &Device::Cpu).unwrap(),
        "e467".into(),
    )
    .unwrap();
    let mut stages: Vec<Box<dyn Stage>> = vec![
        Box::new(lookup),
        Box::new(Pool(Pooling::Mean)),
        Box::new(Truncate(WIDTH)),
        Box::new(L2),
    ];
    for dims in [1024, 256, 64] {
        stages[2] = Box::new(Truncate(dims));
        let (ta, a) = best_ms(|| graph(&stages, &batches));
        let (tb, b) = best_ms(|| plain(&table, &batches, dims));
        let (ab, ad) = compare(&a, &b);
        println!(
            "dims {dims}: A graph {ta:.1} ms, B plain {tb:.1} ms per {TEXTS} texts; A=B bits {ab}/{TEXTS} (max diff {ad:.1e}), ids equal {}",
            id(&a) == id(&b)
        );
        for &(tag, k) in &kernels {
            let (tc, cv) = best_ms(|| fused(k, &mut table, &mut batches, dims));
            let ((cb, db), (ca, _)) = (compare(&cv, &b), compare(&cv, &a));
            println!(
                "  C {tag}: {tc:.1} ms; C=B bits {cb}/{TEXTS} (max diff {db:.1e}), C=A {ca}/{TEXTS}; id = B's {}, = A's {}",
                id(&cv) == id(&b),
                id(&cv) == id(&a)
            );
        }
    }
}
