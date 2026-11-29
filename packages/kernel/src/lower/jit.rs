//! Compile a lowered graph with MLIR's and LLVM's tools at run time, and
//! call it (E468, Linux and macOS).
//!
//! The tools are found when a [`Jit`] is made: `mlir-opt`, `mlir-translate`
//! and `llc` (and `opt`, when the build asks for it) in `MLIR_BIN` or on
//! `PATH`, and `cc` (or `$CC`) to link. Nothing is linked into the kernel:
//! a host without the tools gets [`LowerError::Tool`] and runs the graph
//! another way. Every build is in a fresh private folder that is removed
//! once the library is loaded; compiled kernels are kept per process, by a
//! key over the module, the pipeline, the tools' versions and the target.
//!
//! No build uses fast-math or FMA contraction: a compiled kernel gives the
//! reference evaluator's bits (exactly so for graphs without `exp` or
//! `log`, whose platform functions are not correctly rounded).

use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::LowerError;
use super::emit::{self, FUNC, Kernel, sliced_input};
use super::eval::{Array, Data, Inputs, View, bind, sizes};
use super::ir::{DType, Op, OpGraph};

/// The MLIR conversion passes, from the emitted dialects to LLVM's.
pub const PASSES: &[&str] = &[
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

/// Which CPU to build for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cpu {
    /// This host's (fastest; the library runs only on this kind of CPU).
    Native,
    /// The target's baseline.
    Generic,
    /// An LLVM CPU name, such as `x86-64-v3` or `apple-m1` (E469 builds one
    /// graph for several vector widths to compare their bits).
    Named(&'static str),
}

#[derive(Clone, Debug)]
pub struct JitOptions {
    pub cpu: Cpu,
    /// Run LLVM's `opt -O3` before `llc` (vectorizes; off: llc alone).
    pub opt: bool,
    /// Fuse per row where the graph allows it.
    pub fuse: bool,
}

impl Default for JitOptions {
    fn default() -> Self {
        JitOptions {
            cpu: Cpu::Native,
            opt: true,
            fuse: true,
        }
    }
}

#[derive(Clone, Debug)]
struct Tools {
    mlir_opt: PathBuf,
    mlir_translate: PathBuf,
    llc: PathBuf,
    opt: Option<PathBuf>,
    cc: PathBuf,
    versions: String,
}

/// An MLIR or LLVM tool: in `MLIR_BIN` when that is set, else on `PATH`.
fn find(name: &str) -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("MLIR_BIN") {
        let p = Path::new(&dir).join(name);
        return p.is_file().then_some(p);
    }
    on_path(name)
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn version(tool: &Path) -> Result<String, LowerError> {
    let out = Command::new(tool).arg("--version").output()?;
    if !out.status.success() {
        return Err(LowerError::Tool(format!(
            "{} --version failed",
            tool.display()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Tools {
    fn find(opt: bool) -> Result<Tools, LowerError> {
        let need = |n: &str| find(n).ok_or_else(|| LowerError::Tool(format!("no {n}")));
        let cc = match std::env::var_os("CC") {
            Some(cc) => PathBuf::from(cc),
            None => on_path("cc").ok_or_else(|| LowerError::Tool("no cc".into()))?,
        };
        let (mlir_opt, mlir_translate, llc) =
            (need("mlir-opt")?, need("mlir-translate")?, need("llc")?);
        let opt = if opt { Some(need("opt")?) } else { None };
        let mut versions = String::new();
        for t in [
            Some(&mlir_opt),
            Some(&mlir_translate),
            Some(&llc),
            opt.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            versions.push_str(&version(t)?);
        }
        Ok(Tools {
            mlir_opt,
            mlir_translate,
            llc,
            opt,
            cc,
            versions,
        })
    }
}

/// This host's LLVM triple. Without one in the IR, `opt`'s cost model sees
/// no vector registers and vectorizes nothing.
pub fn triple() -> Result<&'static str, LowerError> {
    Ok(match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-macosx",
        ("aarch64", "macos") => "arm64-apple-macosx",
        other => return Err(LowerError::Unsupported(format!("no triple for {other:?}"))),
    })
}

/// A private folder, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch, LowerError> {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("ikam-lower-{}-{nanos}-{n}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(cmd: &mut Command) -> Result<(), LowerError> {
    let out = cmd.output()?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let tool = cmd.get_program().to_string_lossy().into_owned();
    Err(LowerError::Tool(format!(
        "{tool}: {}",
        err.lines().take(8).collect::<Vec<_>>().join("\n")
    )))
}

/// Compiles graphs and keeps what it compiled.
pub struct Jit {
    tools: Tools,
    options: JitOptions,
    triple: &'static str,
    done: Mutex<HashMap<String, Arc<Compiled>>>,
}

/// What a compile cost.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuildTimes {
    pub emit_ms: f64,
    pub tools_ms: f64,
}

impl Jit {
    /// Find the tools (errors when one is missing).
    pub fn new(options: JitOptions) -> Result<Jit, LowerError> {
        Ok(Jit {
            tools: Tools::find(options.opt)?,
            triple: triple()?,
            options,
            done: Mutex::new(HashMap::new()),
        })
    }

    pub fn options(&self) -> &JitOptions {
        &self.options
    }

    fn key(&self, mlir: &str) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"ikam-lower-build/1\0");
        for part in [
            mlir,
            &PASSES.join(" "),
            &self.tools.versions,
            self.triple,
            &format!("{:?} {}", self.options.cpu, self.options.opt),
        ] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        h.finalize().to_hex().to_string()
    }

    /// Lower and compile `g`, or reuse this process's earlier build of it.
    pub fn compile(&self, g: &OpGraph) -> Result<Arc<Compiled>, LowerError> {
        let t = Instant::now();
        let kernel = emit::lower(g, self.options.fuse)?;
        let emit_ms = t.elapsed().as_secs_f64() * 1e3;
        let key = self.key(&kernel.mlir);
        if let Some(c) = self.done.lock().unwrap().get(&key) {
            return Ok(c.clone());
        }
        let t = Instant::now();
        let mut c = self.build(kernel)?;
        c.times = BuildTimes {
            emit_ms,
            tools_ms: t.elapsed().as_secs_f64() * 1e3,
        };
        let c = Arc::new(c);
        self.done.lock().unwrap().insert(key, c.clone());
        Ok(c)
    }

    fn build(&self, kernel: Kernel) -> Result<Compiled, LowerError> {
        let dir = Scratch::new()?;
        let p = |ext: &str| dir.0.join(format!("k.{ext}"));
        std::fs::write(p("mlir"), &kernel.mlir)?;
        run(Command::new(&self.tools.mlir_opt)
            .args(PASSES)
            .arg(p("mlir"))
            .arg("-o")
            .arg(p("llvm.mlir")))?;
        run(Command::new(&self.tools.mlir_translate)
            .arg("--mlir-to-llvmir")
            .arg(p("llvm.mlir"))
            .arg("-o")
            .arg(p("ll")))?;
        let cpu = match self.options.cpu {
            Cpu::Native => "-mcpu=native".to_string(),
            Cpu::Generic => "-mcpu=generic".to_string(),
            Cpu::Named(name) => format!("-mcpu={name}"),
        };
        let triple = format!("-mtriple={}", self.triple);
        let mut ir = p("ll");
        if let Some(opt) = &self.tools.opt {
            run(Command::new(opt)
                .args(["-O3", &triple, &cpu])
                .arg(&ir)
                .arg("-o")
                .arg(p("bc")))?;
            ir = p("bc");
        }
        run(Command::new(&self.tools.llc)
            .args([
                "-O2",
                "-filetype=obj",
                "-relocation-model=pic",
                &triple,
                &cpu,
            ])
            .arg(&ir)
            .arg("-o")
            .arg(p("o")))?;
        run(Command::new(&self.tools.cc)
            .arg("-shared")
            .arg(p("o"))
            .arg("-o")
            .arg(p("so"))
            .arg("-lm"))?;
        let path = CString::new(p("so").into_os_string().into_encoded_bytes())
            .map_err(|_| LowerError::Tool("a NUL in the build path".into()))?;
        let sym = CString::new(format!("_mlir_ciface_{FUNC}")).unwrap();
        // SAFETY: the library was just built in a private folder from the
        // module `kernel` holds; its C interface wrapper takes one pointer
        // to a memref descriptor per argument. It stays loaded until the
        // Compiled is dropped.
        let (lib, f) = unsafe {
            let lib = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Err(LowerError::Tool("dlopen failed".into()));
            }
            let f = libc::dlsym(lib, sym.as_ptr());
            if f.is_null() {
                libc::dlclose(lib);
                return Err(LowerError::Tool(format!("no {}", sym.to_string_lossy())));
            }
            (lib, f)
        };
        let args = kernel.inputs.len() + kernel.outputs.len();
        if args > MAX_ARGS {
            // SAFETY: loaded above, and nothing else holds it.
            unsafe { libc::dlclose(lib) };
            return Err(LowerError::Unsupported(format!("{args} arguments")));
        }
        Ok(Compiled {
            kernel,
            lib,
            f,
            times: BuildTimes::default(),
        })
    }
}

const MAX_ARGS: usize = 12;

/// A compiled graph, callable from any thread.
pub struct Compiled {
    kernel: Kernel,
    lib: *mut c_void,
    f: *mut c_void,
    times: BuildTimes,
}

// SAFETY: the kernel is a pure function of its arguments (it allocates its
// own buffers per call and keeps no state), so concurrent calls are fine;
// the handles are only closed on drop.
unsafe impl Send for Compiled {}
unsafe impl Sync for Compiled {}

impl Drop for Compiled {
    fn drop(&mut self) {
        // SAFETY: opened in Jit::build and closed only here.
        unsafe { libc::dlclose(self.lib) };
    }
}

/// A memref descriptor: allocated and aligned pointers, offset, sizes,
/// strides (row-major, contiguous).
fn descriptor(ptr: *mut c_void, dims: &[usize]) -> Vec<u64> {
    let mut d = vec![ptr as u64, ptr as u64, 0];
    d.extend(dims.iter().map(|&n| n as u64));
    let mut strides = vec![1u64; dims.len()];
    for i in (0..dims.len().saturating_sub(1)).rev() {
        strides[i] = strides[i + 1] * dims[i + 1] as u64;
    }
    d.extend(strides);
    d
}

impl Compiled {
    /// The lowered graph: its MLIR, rewritten graph and whether it fused.
    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    pub fn times(&self) -> BuildTimes {
        self.times
    }

    /// Check every gather id against its table before a call, since the
    /// compiled code does not.
    fn check_ids(&self, inputs: &Inputs, b: &HashMap<String, usize>) -> Result<(), LowerError> {
        let g = &self.kernel.graph;
        let seen = g.reachable();
        for (i, n) in g.nodes().iter().enumerate() {
            let (true, Op::Gather(t, ids)) = (seen[i], &n.op) else {
                continue;
            };
            let rows = sizes(&g.node(*t).dims, b)[0];
            let input = sliced_input(g, *ids).expect("checked when lowered");
            let full = sizes(&g.node(input).dims, b);
            // The region of the input the ids read: slices, innermost first.
            let (mut lo, mut len) = (vec![0; full.len()], full.clone());
            let mut chain = Vec::new();
            let mut x = *ids;
            while let Op::Slice(y, axis, start, l) = g.node(x).op {
                chain.push((axis, start, l));
                x = y;
            }
            for &(axis, start, l) in chain.iter().rev() {
                lo[axis] += start;
                len[axis] = l;
            }
            let View::I32(v) = inputs[g.input_name(input)].data else {
                return Err(LowerError::Shape("gather ids: not i32".into()));
            };
            let mut strides = vec![1; full.len()];
            for k in (0..full.len().saturating_sub(1)).rev() {
                strides[k] = strides[k + 1] * full[k + 1];
            }
            let mut idx = vec![0usize; full.len()];
            if len.contains(&0) {
                continue;
            }
            loop {
                let flat: usize = (0..full.len()).map(|k| (lo[k] + idx[k]) * strides[k]).sum();
                let id = v[flat];
                if id < 0 || id as usize >= rows {
                    return Err(LowerError::Shape(format!("gather: id {id} of {rows}")));
                }
                let mut k = full.len();
                loop {
                    if k == 0 {
                        break;
                    }
                    k -= 1;
                    idx[k] += 1;
                    if idx[k] < len[k] {
                        break;
                    }
                    idx[k] = 0;
                }
                if idx.iter().all(|&i| i == 0) {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Run on `inputs`: every output, by name. Checks the inputs' types and
    /// sizes, every slice's bounds and every gather id first.
    pub fn run(&self, inputs: &Inputs) -> Result<HashMap<String, Array>, LowerError> {
        let g = &self.kernel.graph;
        let b = bind(g, inputs)?;
        self.check_ids(inputs, &b)?;
        let mut descs: Vec<Vec<u64>> = Vec::new();
        for &id in &self.kernel.inputs {
            let a = &inputs[g.input_name(id)];
            let ptr = match a.data {
                View::F32(v) => v.as_ptr() as *mut c_void,
                View::I32(v) => v.as_ptr() as *mut c_void,
            };
            descs.push(descriptor(ptr, &a.dims));
        }
        let mut outs: Vec<(String, Array)> = Vec::new();
        for (name, id) in &self.kernel.outputs {
            let n = g.node(*id);
            let dims = sizes(&n.dims, &b);
            let total = dims.iter().product();
            let data = match n.dtype {
                DType::F32 => Data::F32(vec![0.0; total]),
                DType::I32 => Data::I32(vec![0; total]),
                DType::Bool => unreachable!("outputs are never boolean"),
            };
            outs.push((name.clone(), Array { dims, data }));
        }
        for (_, a) in outs.iter_mut() {
            let ptr = match &mut a.data {
                Data::F32(v) => v.as_mut_ptr() as *mut c_void,
                Data::I32(v) => v.as_mut_ptr() as *mut c_void,
                Data::Bool(_) => unreachable!(),
            };
            descs.push(descriptor(ptr, &a.dims));
        }
        let p: Vec<*mut u64> = descs.iter_mut().map(|d| d.as_mut_ptr()).collect();
        // SAFETY: `f` is the module's C interface wrapper, which takes one
        // descriptor pointer per argument, inputs then outputs. Every
        // descriptor names a live, contiguous buffer of the sizes the
        // graph was bound to; the kernel only reads the inputs, writes the
        // outputs within their sizes, and reads tables at ids checked
        // above.
        unsafe { call(self.f, &p) };
        Ok(outs.into_iter().collect())
    }
}

type P = *mut u64;

/// Call `f` with `p.len()` pointer arguments.
///
/// # Safety
/// `f` must take exactly `p.len()` pointer arguments and return nothing.
unsafe fn call(f: *mut c_void, p: &[P]) {
    macro_rules! with {
        ($($i:tt),*) => {{
            let f: extern "C" fn($(with!(@t $i)),*) = unsafe { std::mem::transmute(f) };
            f($(p[$i]),*)
        }};
        (@t $i:tt) => { P };
    }
    match p.len() {
        1 => with!(0),
        2 => with!(0, 1),
        3 => with!(0, 1, 2),
        4 => with!(0, 1, 2, 3),
        5 => with!(0, 1, 2, 3, 4),
        6 => with!(0, 1, 2, 3, 4, 5),
        7 => with!(0, 1, 2, 3, 4, 5, 6),
        8 => with!(0, 1, 2, 3, 4, 5, 6, 7),
        9 => with!(0, 1, 2, 3, 4, 5, 6, 7, 8),
        10 => with!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9),
        11 => with!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10),
        12 => with!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11),
        n => unreachable!("{n} arguments"),
    }
}
