//! E469: orders for adding up `f32` numbers (`ikam_kernel::sum_order`)
//! against the exact, correctly rounded sum, in the experiments format:
//!
//! 1. Accuracy: for each order and kind of numbers, how often the sum is
//!    the exact sum's bits, and its mean and largest error in ulps.
//! 2. Speed in Rust: one sum (an `l2` of 1,024, a sum of 2^20) and the
//!    row-at-a-time sums of a `pool` (512 rows of 1,024).
//! 3. Speed in compiled kernels: sums along a row and across rows of a
//!    2,048 x 1,024 matrix, each order but pairwise.
//! 4. The embedder graph (lookup, pool by mean, truncate, l2) in each
//!    order: its stages and its lowered kernel, their time, their bits, and
//!    the error of the vectors against exact sums.
//! 5. Bits across vector widths: each lowered order built for several CPUs
//!    (SSE2 to AVX-512 on x86-64), against the Rust order; the registers
//!    each build uses; and, as the control, the plain loop built by clang
//!    with reassociation allowed (what a "fast" or unordered sum does).
//! 6. Sharing: a lowered graph's corpus run finds the stages' result in the
//!    memo, for every order; digests of fixed outputs to compare with
//!    another machine (run this there and compare the `digest` lines).
//!
//! Run: `cargo run --release` (MLIR_BIN names the tools' folder, else PATH;
//! CC names a C compiler for the control, else `clang`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use candle_core::{Device, Tensor};
use ikam_kernel::embed_graph::{
    CorpusOptions, EmbedGraph, L2, Lookup, OrderedL2, OrderedMean, Pool, Pooling, Stage, SumOrder,
    Tokenize, Tokens, Truncate, Value, synthetic,
};
use ikam_kernel::lower::embed::Lowering;
use ikam_kernel::lower::emit::lower;
use ikam_kernel::lower::eval::{ArrayRef, Inputs};
use ikam_kernel::lower::jit::{Cpu, Jit, JitOptions, PASSES, triple};
use ikam_kernel::lower::{DType, OpGraph};
use ikam_kernel::sum_order::exact;
use ikam_kernel::{Arg, Id, MemStore, Node, Repo, Target};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Uniform in [-1, 1), 24 random bits.
    fn f(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }
}

fn lowered() -> impl Iterator<Item = SumOrder> {
    SumOrder::ALL
        .into_iter()
        .filter(|&q| q != SumOrder::Pairwise)
}

fn ulps(a: f32, b: f32) -> u64 {
    if a.to_bits() == b.to_bits() {
        return 0;
    }
    if !a.is_finite() || !b.is_finite() {
        return u64::MAX;
    }
    let key = |x: f32| {
        let b = x.to_bits() as i32;
        i64::from(if b < 0 { i32::MIN - b } else { b })
    };
    key(a).abs_diff(key(b))
}

fn best_ms<T>(mut f: impl FnMut() -> T) -> (f64, T) {
    let mut v = f();
    let mut best = f64::INFINITY;
    for _ in 0..5 {
        let t = Instant::now();
        v = f();
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
    }
    (best, v)
}

fn digest(v: &[f32]) -> String {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    Id::of_content(&bytes).to_string()[..16].to_string()
}

// ---- 1. Accuracy --------------------------------------------------------

/// Numbers of one kind: `uniform` in [-1, 1); `squares` of those (an
/// `l2`'s terms); `wide`, across sixty binades; `cancelling`, pairs that
/// cancel exactly (magnitudes up to 2^10) around remainders below 2^-10, so
/// the sum is far smaller than its terms (the run prints the condition
/// number, `sum |x| / |sum x|`).
fn numbers(kind: &str, n: usize, rng: &mut Rng) -> Vec<f32> {
    match kind {
        "uniform" => (0..n).map(|_| rng.f()).collect(),
        "squares" => (0..n).map(|_| rng.f() * rng.f()).map(|x| x.abs()).collect(),
        "wide" => (0..n)
            .map(|_| rng.f() * 2f32.powi((rng.next() % 61) as i32 - 30))
            .collect(),
        "cancelling" => {
            let mut v = Vec::with_capacity(n);
            while v.len() + 2 <= n * 9 / 10 {
                let x = rng.f() * 2f32.powi((rng.next() % 11) as i32);
                v.push(x);
                v.push(-x);
            }
            while v.len() < n {
                v.push(rng.f() * 2f32.powi(-10));
            }
            for i in (1..v.len()).rev() {
                v.swap(i, (rng.next() % (i as u64 + 1)) as usize);
            }
            v
        }
        _ => unreachable!(),
    }
}

fn accuracy() {
    println!("## 1. Accuracy against the exact sum");
    println!("error is |sum - exact| / (2^-24 * sum |x|), the plain loop's bound per addition");
    println!(
        "kind\tn\ttrials\tcondition\torder\tcorrectly_rounded\tmean_ulps\tmax_ulps\tmax_error"
    );
    let cases: &[(&str, &[usize])] = &[
        ("uniform", &[64, 512, 4096, 65536, 1 << 20]),
        ("squares", &[1024, 65536]),
        ("wide", &[4096, 65536]),
        ("cancelling", &[4096, 65536]),
    ];
    let mut rng = Rng(0x0e46_9a11);
    for &(kind, sizes) in cases {
        for &n in sizes {
            let trials = ((1 << 22) / n).clamp(4, 200);
            let mut ok = [0usize; 6];
            let mut sum = [0f64; 6];
            let mut worst = [0u64; 6];
            let mut err = [0f64; 6];
            let mut cond = 0f64;
            for _ in 0..trials {
                let x = numbers(kind, n, &mut rng);
                let e = exact(&x);
                let abs: f64 = x.iter().map(|v| f64::from(v.abs())).sum();
                cond += abs / f64::from(e.abs()).max(f64::MIN_POSITIVE);
                for (k, q) in SumOrder::ALL.into_iter().enumerate() {
                    let s = q.sum_slice(&x);
                    let u = ulps(s, e);
                    ok[k] += usize::from(u == 0);
                    sum[k] += u as f64;
                    worst[k] = worst[k].max(u);
                    let r = (f64::from(s) - f64::from(e)).abs() / (2f64.powi(-24) * abs);
                    err[k] = err[k].max(r);
                }
            }
            for (k, q) in SumOrder::ALL.into_iter().enumerate() {
                println!(
                    "{kind}\t{n}\t{trials}\t{:.1e}\t{}\t{:.1}%\t{:.2}\t{}\t{:.2e}",
                    cond / trials as f64,
                    q.name(),
                    100.0 * ok[k] as f64 / trials as f64,
                    sum[k] / trials as f64,
                    worst[k],
                    err[k]
                );
            }
        }
    }
}

// ---- 2. Speed in Rust ---------------------------------------------------

fn rust_speed() {
    println!("\n## 2. Speed in Rust (ns per number, best of 5)");
    println!("order\tl2_1024\tsum_2^20\tpool_512x1024\texact_2^20");
    let mut rng = Rng(7);
    let short: Vec<f32> = (0..1024).map(|_| rng.f()).collect();
    let long: Vec<f32> = (0..1 << 20).map(|_| rng.f()).collect();
    let rows: Vec<Vec<f32>> = (0..512)
        .map(|_| (0..1024).map(|_| rng.f()).collect())
        .collect();
    let (te, _) = best_ms(|| exact(std::hint::black_box(&long)));
    for q in SumOrder::ALL {
        let reps = 2000;
        let (ts, _) = best_ms(|| {
            let mut a = 0f32;
            for _ in 0..reps {
                a += q.sum_slice(std::hint::black_box(&short));
            }
            a
        });
        let (tl, _) = best_ms(|| q.sum_slice(std::hint::black_box(&long)));
        let mut out = vec![0f32; 1024];
        let (tp, _) = best_ms(|| {
            q.sum_rows(512, |j| Some(&rows[j][..]), &mut out);
            out[0]
        });
        println!(
            "{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}",
            q.name(),
            ts * 1e6 / (reps * 1024) as f64,
            tl * 1e6 / (1 << 20) as f64,
            tp * 1e6 / (512 * 1024) as f64,
            te * 1e6 / (1 << 20) as f64
        );
    }
}

// ---- 3. Speed in compiled kernels ---------------------------------------

fn sum_graph(q: SumOrder, axis: usize) -> OpGraph {
    let mut g = OpGraph::new();
    let x = g.input("x", DType::F32, "N,D").unwrap();
    let s = g.sum_in(q, x, axis).unwrap();
    g.output("s", s).unwrap();
    g
}

fn kernel_speed(jit: &Jit) {
    println!("\n## 3. Speed in compiled kernels (ns per number, best of 5; 2048 x 1024)");
    println!("order\talong_rows\tacross_rows\tbits_=_rust");
    let (n, d) = (2048, 1024);
    let mut rng = Rng(11);
    let x: Vec<f32> = (0..n * d).map(|_| rng.f()).collect();
    let inputs: Inputs = HashMap::from([("x", ArrayRef::f32(&[n, d], &x))]);
    for q in lowered() {
        let mut ms = Vec::new();
        let mut same = true;
        for axis in [1, 0] {
            let k = jit.compile(&sum_graph(q, axis)).unwrap();
            let (t, out) = best_ms(|| k.run(&inputs).unwrap());
            let got = out["s"].f32s().unwrap().to_vec();
            let want: Vec<f32> = if axis == 1 {
                (0..n).map(|i| q.sum_slice(&x[i * d..][..d])).collect()
            } else {
                (0..d).map(|c| q.sum(n, |i| x[i * d + c])).collect()
            };
            same &= digest(&got) == digest(&want);
            ms.push(t * 1e6 / (n * d) as f64);
        }
        println!("{}\t{:.3}\t{:.3}\t{same}", q.name(), ms[0], ms[1]);
    }
}

// ---- 4. The embedder graph in each order --------------------------------

const ROWS: usize = 32_000;
const WIDTH: usize = 1024;
const TEXTS: usize = 1000;
const BATCH: usize = 32;

struct Batch {
    texts: Vec<Vec<u32>>,
    len: usize,
    ids: Vec<u32>,
    mask: Vec<u32>,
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
            let (mut ids, mut mask) = (vec![0; b.len() * len], vec![0; b.len() * len]);
            for (i, t) in b.iter().enumerate() {
                for (j, &id) in t.iter().enumerate() {
                    ids[i * len + j] = id;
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
    let t = |v: &[u32]| Tensor::from_vec(v.to_vec(), (n, b.len), &Device::Cpu).unwrap();
    Value::Tokens(Tokens {
        ids: t(&b.ids),
        types: t(&vec![0; n * b.len]),
        mask: t(&b.mask),
    })
}

fn run(g: &EmbedGraph, batches: &[Batch]) -> Vec<f32> {
    let mut out = Vec::new();
    for b in batches {
        let Value::Vectors(x) = g.run_range(1, g.stages().len(), tokens(b)).unwrap() else {
            panic!("not vectors")
        };
        out.extend(x.flatten_all().unwrap().to_vec1::<f32>().unwrap());
    }
    out
}

/// The graph with `pool` and `l2` in order `q`, or candle's (`None`).
fn stages(table: &Tensor, dims: usize, q: Option<SumOrder>) -> Vec<Box<dyn Stage>> {
    let words = synthetic::word_tokenizer(ROWS);
    let tokenize = Box::new(Tokenize::new("tokenizer.json", words.as_bytes(), 512, false).unwrap());
    let lookup = Box::new(Lookup::table(table.clone(), "e469".into()).unwrap());
    let (pool, l2): (Box<dyn Stage>, Box<dyn Stage>) = match q {
        Some(q) => (Box::new(OrderedMean(q)), Box::new(OrderedL2(q))),
        None => (Box::new(Pool(Pooling::Mean)), Box::new(L2)),
    };
    vec![tokenize, lookup, pool, Box::new(Truncate(dims)), l2]
}

/// The vectors with every sum exact (each rounded once to f32).
fn exact_vectors(table: &[f32], batches: &[Batch], dims: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for t in batches.iter().flat_map(|b| &b.texts) {
        let n = t.len().max(1) as f32;
        let mut v: Vec<f32> = (0..dims)
            .map(|c| {
                let col: Vec<f32> = t.iter().map(|&i| table[i as usize * WIDTH + c]).collect();
                exact(&col) / n
            })
            .collect();
        let sq: Vec<f32> = v.iter().map(|x| x * x).collect();
        let norm = exact(&sq).sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        out.extend(v);
    }
    out
}

fn embed_graph(jit: &Arc<Jit>) {
    println!(
        "\n## 4. The embedder graph, {TEXTS} texts of 32-64 tokens, {ROWS} x {WIDTH} table, batches of {BATCH}"
    );
    println!(
        "dims\torder\tstages_ms\tlowered_ms\tlowered_bits_=_stages\tkernels\tmismatches\tvalues_=_exact\tmax_ulps_vs_exact\tid"
    );
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let table: Vec<f32> = (0..ROWS * WIDTH).map(|_| rng.f() * 0.5).collect();
    let bs = batches(&mut rng);
    let t = Tensor::from_vec(table.clone(), (ROWS, WIDTH), &Device::Cpu).unwrap();
    for dims in [1024, 64] {
        let want = exact_vectors(&table, &bs, dims);
        let mut orders: Vec<Option<SumOrder>> = vec![None];
        orders.extend(SumOrder::ALL.map(Some));
        for q in orders {
            let s = EmbedGraph::new(stages(&t, dims, q)).unwrap();
            let (ts, vs) = best_ms(|| run(&s, &bs));
            let (tl, same, st) = match q {
                Some(q) if q != SumOrder::Pairwise => {
                    let mut l = EmbedGraph::new(stages(&t, dims, Some(q))).unwrap();
                    l.set_lowering(Some(Lowering::new(jit.clone())));
                    let (tl, vl) = best_ms(|| run(&l, &bs));
                    let st = l.lowering().unwrap().stats();
                    (
                        format!("{tl:.1}"),
                        (digest(&vl) == digest(&vs)).to_string(),
                        format!("{}\t{}", st.kernels, st.mismatches),
                    )
                }
                _ => ("-".into(), "-".into(), "-\t-".into()),
            };
            let exact_n = vs
                .iter()
                .zip(&want)
                .filter(|(a, b)| a.to_bits() == b.to_bits())
                .count();
            let worst = vs
                .iter()
                .zip(&want)
                .map(|(a, b)| ulps(*a, *b))
                .max()
                .unwrap();
            println!(
                "{dims}\t{}\t{ts:.1}\t{tl}\t{same}\t{st}\t{:.1}%\t{worst}\t{}",
                q.map_or("candle", SumOrder::name),
                100.0 * exact_n as f64 / vs.len() as f64,
                &s.id()[..12]
            );
        }
    }
}

// ---- 5. Bits across vector widths ---------------------------------------

/// CPUs this host can run, from the narrowest vectors to the widest.
fn cpus() -> Vec<&'static str> {
    #[cfg(target_arch = "x86_64")]
    {
        let mut v = vec!["x86-64"];
        if std::is_x86_feature_detected!("sse4.2") {
            v.push("x86-64-v2");
        }
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            v.push("x86-64-v3");
        }
        if std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512bw") {
            v.push("x86-64-v4");
        }
        v
    }
    #[cfg(target_arch = "aarch64")]
    {
        vec!["generic", "apple-m1"]
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        vec!["generic"]
    }
}

fn tool(name: &str) -> String {
    std::env::var("MLIR_BIN")
        .map(|d| format!("{d}/{name}"))
        .unwrap_or_else(|_| name.to_string())
}

fn sh(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().expect("tool");
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// The vector registers a build of `g` for `cpu` names, as the kernel's
/// JIT builds it (opt -O3, llc -O2), counted from its assembly.
fn registers(g: &OpGraph, cpu: &str, dir: &Path) -> String {
    let k = lower(g, true).unwrap();
    let p = |e: &str| dir.join(format!("r.{e}"));
    std::fs::write(p("mlir"), &k.mlir).unwrap();
    sh(Command::new(tool("mlir-opt"))
        .args(PASSES)
        .arg(p("mlir"))
        .arg("-o")
        .arg(p("llvm.mlir")));
    sh(Command::new(tool("mlir-translate"))
        .arg("--mlir-to-llvmir")
        .arg(p("llvm.mlir"))
        .arg("-o")
        .arg(p("ll")));
    let (t, c) = (
        format!("-mtriple={}", triple().unwrap()),
        format!("-mcpu={cpu}"),
    );
    sh(Command::new(tool("opt"))
        .args(["-O3", &t, &c])
        .arg(p("ll"))
        .arg("-o")
        .arg(p("bc")));
    sh(Command::new(tool("llc"))
        .args(["-O2", &t, &c])
        .arg(p("bc"))
        .arg("-o")
        .arg(p("s")));
    let asm = std::fs::read_to_string(p("s")).unwrap();
    ["zmm", "ymm", "xmm", "v0.4s", "q0"]
        .iter()
        .map(|r| (r, asm.matches(r).count()))
        .filter(|(_, n)| *n > 0)
        .map(|(r, n)| format!("{r}:{n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The control: the plain loop in C, built by clang for `cpu` with
/// reassociation allowed or not, and its sums of `x`'s rows.
fn control(dir: &Path, cpu: &str, reassoc: bool, x: &[f32], n: usize, d: usize) -> Vec<f32> {
    let src = dir.join("plain.c");
    std::fs::write(
        &src,
        "float plain(const float *x, long n) {\n  float s = 0.0f;\n  for (long i = 0; i < n; i++) s += x[i];\n  return s;\n}\n",
    )
    .unwrap();
    let so = dir.join(format!("plain-{cpu}-{reassoc}.so"));
    let cc = std::env::var("CC").unwrap_or_else(|_| "clang".into());
    let march = if cfg!(target_arch = "x86_64") {
        format!("-march={cpu}")
    } else {
        format!("-mcpu={cpu}")
    };
    let mut cmd = Command::new(cc);
    cmd.args(["-O3", "-shared", "-fPIC", &march, "-ffp-contract=off"]);
    if reassoc {
        cmd.args([
            "-fassociative-math",
            "-fno-signed-zeros",
            "-fno-trapping-math",
        ]);
    }
    sh(cmd.arg(&src).arg("-o").arg(&so));
    unsafe {
        let path = std::ffi::CString::new(so.to_str().unwrap()).unwrap();
        let h = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        assert!(!h.is_null());
        let f = libc::dlsym(h, c"plain".as_ptr());
        assert!(!f.is_null());
        let f: extern "C" fn(*const f32, i64) -> f32 = std::mem::transmute(f);
        (0..n).map(|i| f(x[i * d..].as_ptr(), d as i64)).collect()
    }
}

fn widths() {
    println!(
        "\n## 5. Bits across vector widths ({}; reference: the Rust order)",
        triple().unwrap()
    );
    println!("order\tgraph\tcpu\topt\tbits_=_rust\tregisters");
    let dir = tempfile::tempdir().unwrap();
    let (n, d) = (512, 1000);
    let mut rng = Rng(31);
    let x: Vec<f32> = (0..n * d)
        .map(|_| rng.f() * 2f32.powi((rng.next() % 41) as i32 - 20))
        .collect();
    let inputs: Inputs = HashMap::from([("x", ArrayRef::f32(&[n, d], &x))]);
    let mut builds = vec![(Cpu::Native, true, "native".to_string())];
    for c in cpus() {
        builds.push((Cpu::Named(c), true, c.to_string()));
    }
    builds.push((Cpu::Generic, false, "generic".to_string()));
    let jits: Vec<(Jit, bool, String)> = builds
        .into_iter()
        .map(|(cpu, opt, name)| {
            let j = Jit::new(JitOptions {
                cpu,
                opt,
                fuse: true,
            })
            .unwrap();
            (j, opt, name)
        })
        .collect();
    for q in lowered() {
        for (gname, axis) in [("along rows", 1), ("across rows", 0)] {
            let g = sum_graph(q, axis);
            let want: Vec<f32> = if axis == 1 {
                (0..n).map(|i| q.sum_slice(&x[i * d..][..d])).collect()
            } else {
                (0..d).map(|c| q.sum(n, |i| x[i * d + c])).collect()
            };
            for (j, opt, name) in &jits {
                let got = j.compile(&g).unwrap().run(&inputs).unwrap();
                let got = got["s"].f32s().unwrap();
                let same = got
                    .iter()
                    .zip(&want)
                    .filter(|(a, b)| a.to_bits() == b.to_bits())
                    .count();
                let regs = if *opt && name != "native" {
                    registers(&g, name, dir.path())
                } else {
                    String::new()
                };
                println!(
                    "{}\t{gname}\t{name}\t{opt}\t{same}/{}\t{regs}",
                    q.name(),
                    want.len()
                );
            }
        }
    }
    println!("control: the plain loop in C, rows of {d}, built by clang");
    println!("cpu\treassociation\tbits_=_rust_sequential\tdigest");
    let want: Vec<f32> = (0..n)
        .map(|i| SumOrder::Sequential.sum_slice(&x[i * d..][..d]))
        .collect();
    for c in cpus() {
        for reassoc in [false, true] {
            let got = control(dir.path(), c, reassoc, &x, n, d);
            let same = got
                .iter()
                .zip(&want)
                .filter(|(a, b)| a.to_bits() == b.to_bits())
                .count();
            println!("{c}\t{reassoc}\t{same}/{n}\t{}", digest(&got));
        }
    }
}

// ---- 6. Sharing -----------------------------------------------------------

fn sharing(jit: &Arc<Jit>) {
    println!("\n## 6. Sharing the graph cache");
    println!("order\tlowered_run_finds_the_stages_result\tsame_root");
    let mut rng = Rng(41);
    let table: Vec<f32> = (0..ROWS * WIDTH).map(|_| rng.f() * 0.5).collect();
    let t = Tensor::from_vec(table, (ROWS, WIDTH), &Device::Cpu).unwrap();
    let docs: BTreeMap<String, String> = (0..200)
        .map(|i| {
            (
                format!("doc/{i:04}"),
                synthetic::words(i, 8 + i as usize % 50, ROWS),
            )
        })
        .collect();
    let o = CorpusOptions {
        batch: 32,
        ..Default::default()
    };
    for q in lowered() {
        let s = EmbedGraph::new(stages(&t, 256, Some(q))).unwrap();
        let mut l = EmbedGraph::new(stages(&t, 256, Some(q))).unwrap();
        l.set_lowering(Some(Lowering::new(jit.clone())));
        let mut repo = Repo::new(MemStore::default());
        let nodes = docs
            .iter()
            .map(|(label, text)| Node {
                label: label.clone(),
                target: Target::Content(Arg::Whole(repo.put_content(text.as_bytes()).unwrap().id)),
                edges: Vec::new(),
            })
            .collect();
        let corpus = repo.put_graph(nodes).unwrap();
        let a = repo.embed_corpus(&s, &corpus, None, &o).unwrap();
        let b = repo.embed_corpus(&l, &corpus, None, &o).unwrap();
        let mut fresh = Repo::new(MemStore::default());
        let nodes = docs
            .iter()
            .map(|(label, text)| Node {
                label: label.clone(),
                target: Target::Content(Arg::Whole(fresh.put_content(text.as_bytes()).unwrap().id)),
                edges: Vec::new(),
            })
            .collect();
        let corpus2 = fresh.put_graph(nodes).unwrap();
        let c = fresh.embed_corpus(&l, &corpus2, None, &o).unwrap();
        println!("{}\t{}\t{}", q.name(), b.stats.hit, c.output == a.output);
    }
    println!("digests of fixed outputs (compare with another machine's run):");
    let mut rng = Rng(51);
    let x: Vec<f32> = (0..256 * 4096).map(|_| rng.f()).collect();
    for q in SumOrder::ALL {
        let v: Vec<f32> = x.chunks(4096).map(|r| q.sum_slice(r)).collect();
        println!("digest\t{}\t{}", q.name(), digest(&v));
    }
}

fn main() {
    // E469_SECTIONS=1,2 runs only those sections; unset runs all six.
    let only = std::env::var("E469_SECTIONS").ok();
    let on = |k: &str| {
        only.as_deref()
            .is_none_or(|s| s.split(',').any(|p| p.trim() == k))
    };
    let jit = Arc::new(Jit::new(JitOptions::default()).expect("MLIR tools"));
    if on("1") {
        accuracy();
    }
    if on("2") {
        rust_speed();
    }
    if on("3") {
        kernel_speed(&jit);
    }
    if on("4") {
        embed_graph(&jit);
    }
    if on("5") {
        widths();
    }
    if on("6") {
        sharing(&jit);
    }
}
