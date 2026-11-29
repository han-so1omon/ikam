//! Lowering an embed graph's stages (E468, with the `embed` feature).
//!
//! A [`Segment`] is a run of stages as one op graph: it starts from the
//! value a stage takes (tokens, states or vectors, each an input of the op
//! graph) and each stage that can be lowered adds its ops
//! ([`crate::embed_graph::Stage::lower`]). The kernel's stages that lower
//! are a plain-table `lookup`, `truncate`, and the ordered `pool` by mean
//! and `l2` ([`crate::embed_graph::OrderedMean`],
//! [`crate::embed_graph::OrderedL2`], in any order of
//! [`crate::sum_order::SumOrder`] but `pairwise`, E469); the default `pool`
//! and `l2` keep candle's order, which no compiled loop reproduces, so they
//! don't.
//!
//! [`Lowering`] (Linux and macOS) plans a graph's range of stages into
//! stages and compiled kernels, runs them, and on a kernel's first batch
//! runs the stages too and compares every bit: a kernel that differs is
//! dropped for the stages, and counted.

use candle_core::Tensor;

use super::chains::{l2_in, masked_mean_in};
use super::ir::{DType, NodeId, OpGraph};
use crate::embed_graph::Flow;
use crate::sum_order::SumOrder;

/// The op graph value a segment is at.
#[derive(Clone, Copy, Debug)]
pub enum Cur {
    Tokens { ids: NodeId, mask: NodeId },
    States { x: NodeId, mask: NodeId },
    Vectors(NodeId),
}

/// A run of stages being lowered.
#[derive(Clone)]
pub struct Segment {
    pub g: OpGraph,
    pub cur: Cur,
    /// Inputs bound to tensors (lookup tables), by input name.
    pub tables: Vec<(String, Tensor)>,
    pub start: Flow,
}

impl Segment {
    /// A segment taking `start` (states and vectors of `width`, when known).
    pub fn new(start: Flow, width: Option<usize>) -> Option<Segment> {
        let mut g = OpGraph::new();
        let d = width.map_or("D".to_string(), |w| w.to_string());
        let cur = match start {
            Flow::Texts => return None,
            Flow::Tokens => Cur::Tokens {
                ids: g.input("ids", DType::I32, "N,L").ok()?,
                mask: g.input("mask", DType::I32, "N,L").ok()?,
            },
            Flow::States => Cur::States {
                x: g.input("x", DType::F32, &format!("N,L,{d}")).ok()?,
                mask: g.input("mask", DType::I32, "N,L").ok()?,
            },
            Flow::Vectors => Cur::Vectors(g.input("v", DType::F32, &format!("N,{d}")).ok()?),
        };
        Some(Segment {
            g,
            cur,
            tables: Vec::new(),
            start,
        })
    }

    /// Tokens to the rows of `table` `[rows, dims]`.
    pub fn lookup(&mut self, table: &Tensor) -> bool {
        let (Cur::Tokens { ids, mask }, Ok((_, dims))) = (self.cur, table.dims2()) else {
            return false;
        };
        let name = format!("t{}", self.tables.len());
        let Ok(t) = self
            .g
            .input(&name, DType::F32, &format!("V{},{dims}", self.tables.len()))
        else {
            return false;
        };
        let Ok(x) = self.g.gather(t, ids) else {
            return false;
        };
        self.tables.push((name, table.clone()));
        self.cur = Cur::States { x, mask };
        true
    }

    /// States to their masked mean, with the sum in order `q`.
    pub fn mean(&mut self, q: SumOrder) -> bool {
        let Cur::States { x, mask } = self.cur else {
            return false;
        };
        match masked_mean_in(&mut self.g, x, mask, q) {
            Ok(v) => {
                self.cur = Cur::Vectors(v);
                true
            }
            Err(_) => false,
        }
    }

    /// Vectors to their first `dims` numbers.
    pub fn truncate(&mut self, dims: usize) -> bool {
        let Cur::Vectors(v) = self.cur else {
            return false;
        };
        match self.g.slice(v, 1, 0, dims) {
            Ok(v) => {
                self.cur = Cur::Vectors(v);
                true
            }
            Err(_) => false,
        }
    }

    /// Vectors to unit length, with the sum of squares in order `q`.
    pub fn l2(&mut self, q: SumOrder) -> bool {
        let Cur::Vectors(v) = self.cur else {
            return false;
        };
        match l2_in(&mut self.g, v, q) {
            Ok(v) => {
                self.cur = Cur::Vectors(v);
                true
            }
            Err(_) => false,
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub use run::{LowerStats, Lowering};

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod run {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use candle_core::{CpuStorage, Device, Storage, StorageRef, Tensor};

    use super::{Cur, Segment};
    use crate::embed::EmbedError;
    use crate::embed_graph::{EmbedGraph, Flow, Value, with_f32};
    use crate::lower::eval::{ArrayRef, Data};
    use crate::lower::jit::{Compiled, Jit};

    /// What lowering did, for a graph.
    #[derive(Clone, Debug, Default)]
    pub struct LowerStats {
        /// Kernels compiled (one a lowerable run of stages).
        pub kernels: usize,
        /// Batches run by a kernel.
        pub kernel_batches: usize,
        /// First batches also run by the stages, and how many differed.
        pub verified: usize,
        pub mismatches: usize,
        /// Batches a kernel could not run (the stages ran them).
        pub fallbacks: usize,
        /// Why a run of stages was not lowered or compiled (the first few).
        pub notes: Vec<String>,
    }

    struct KernelPiece {
        from: usize,
        to: usize,
        start: Flow,
        compiled: Arc<Compiled>,
        tables: Vec<(String, Tensor)>,
        width: usize,
        /// Off once a batch gave other bits than the stages.
        ok: AtomicBool,
        checked: AtomicBool,
    }

    enum Piece {
        Stages(usize, usize),
        Kernel(Arc<KernelPiece>),
    }

    /// A plan per stage range `(from, to)`.
    type Plans = HashMap<(usize, usize), Arc<Vec<Piece>>>;

    /// Compiled kernels for an embed graph's lowerable stages.
    pub struct Lowering {
        jit: Arc<Jit>,
        verify: bool,
        plans: Mutex<Plans>,
        stats: Mutex<LowerStats>,
    }

    fn note(stats: &Mutex<LowerStats>, msg: String) {
        let mut s = stats.lock().unwrap();
        if s.notes.len() < 8 {
            s.notes.push(msg);
        }
    }

    impl Lowering {
        /// Lowering with `jit`, checking each kernel's first batch.
        pub fn new(jit: Arc<Jit>) -> Self {
            Lowering {
                jit,
                verify: true,
                plans: Mutex::new(HashMap::new()),
                stats: Mutex::new(LowerStats::default()),
            }
        }

        /// Skip the first-batch check (a kernel is trusted as compiled).
        pub fn without_check(mut self) -> Self {
            self.verify = false;
            self
        }

        pub fn stats(&self) -> LowerStats {
            self.stats.lock().unwrap().clone()
        }

        fn plan(&self, g: &EmbedGraph, from: usize, to: usize) -> Arc<Vec<Piece>> {
            if let Some(p) = self.plans.lock().unwrap().get(&(from, to)) {
                return p.clone();
            }
            let stages = g.stages();
            let mut pieces = Vec::new();
            let mut i = from;
            while i < to {
                let start = stages[i].flow().0;
                // The longest run from i that lowers and ends in vectors.
                let mut best: Option<(usize, Segment)> = None;
                if let Some(mut seg) = Segment::new(start, g.width_at(i)) {
                    for (k, s) in stages.iter().enumerate().take(to).skip(i) {
                        if !s.lower(&mut seg) {
                            break;
                        }
                        if matches!(seg.cur, Cur::Vectors(_)) {
                            best = Some((k + 1, seg.clone()));
                        }
                    }
                }
                let Some((j, mut seg)) = best else {
                    match pieces.last_mut() {
                        Some(Piece::Stages(_, end)) if *end == i => *end = i + 1,
                        _ => pieces.push(Piece::Stages(i, i + 1)),
                    }
                    i += 1;
                    continue;
                };
                let Cur::Vectors(out) = seg.cur else {
                    unreachable!()
                };
                let width = g.width_at(j).unwrap_or(0);
                let compiled = seg
                    .g
                    .output("vectors", out)
                    .and_then(|_| self.jit.compile(&seg.g));
                match compiled {
                    Ok(compiled) => {
                        self.stats.lock().unwrap().kernels += 1;
                        pieces.push(Piece::Kernel(Arc::new(KernelPiece {
                            from: i,
                            to: j,
                            start,
                            compiled,
                            tables: seg.tables,
                            width,
                            ok: AtomicBool::new(true),
                            checked: AtomicBool::new(false),
                        })));
                        i = j;
                    }
                    Err(e) => {
                        note(&self.stats, format!("stages {i}..{j}: {e}"));
                        pieces.push(Piece::Stages(i, j));
                        i = j;
                    }
                }
            }
            let p = Arc::new(pieces);
            self.plans.lock().unwrap().insert((from, to), p.clone());
            p
        }

        /// Stages `from..to` on a batch, lowered where planned.
        pub fn run(
            &self,
            g: &EmbedGraph,
            from: usize,
            to: usize,
            mut v: Value,
        ) -> Result<Value, EmbedError> {
            for piece in self.plan(g, from, to).iter() {
                v = match piece {
                    Piece::Stages(a, b) => g.run_stages(*a, *b, v)?,
                    Piece::Kernel(k) if !k.ok.load(Ordering::Relaxed) => {
                        g.run_stages(k.from, k.to, v)?
                    }
                    Piece::Kernel(k) => match self.kernel(k, &v) {
                        Ok(out) => {
                            self.stats.lock().unwrap().kernel_batches += 1;
                            if self.verify && !k.checked.swap(true, Ordering::Relaxed) {
                                let want = g.run_stages(k.from, k.to, v)?;
                                let same = same_bits(&want, &out)?;
                                let mut s = self.stats.lock().unwrap();
                                s.verified += 1;
                                if !same {
                                    s.mismatches += 1;
                                    k.ok.store(false, Ordering::Relaxed);
                                    drop(s);
                                    note(
                                        &self.stats,
                                        format!("stages {}..{}: other bits, dropped", k.from, k.to),
                                    );
                                    want
                                } else {
                                    out
                                }
                            } else {
                                out
                            }
                        }
                        Err(e) => {
                            self.stats.lock().unwrap().fallbacks += 1;
                            note(&self.stats, format!("stages {}..{}: {e}", k.from, k.to));
                            g.run_stages(k.from, k.to, v)?
                        }
                    },
                };
            }
            Ok(v)
        }

        fn kernel(&self, k: &KernelPiece, v: &Value) -> Result<Value, EmbedError> {
            let bad = |m: String| EmbedError::Config(format!("lowered: {m}"));
            let i32s = |t: &Tensor| -> Result<Vec<i32>, EmbedError> {
                t.flatten_all()?
                    .to_vec1::<u32>()?
                    .into_iter()
                    .map(|x| i32::try_from(x).map_err(|_| bad(format!("id {x}"))))
                    .collect()
            };
            let mut ints: Vec<(&str, Vec<usize>, Vec<i32>)> = Vec::new();
            let mut floats: Vec<(&str, Vec<usize>, Held)> = Vec::new();
            let n = match (k.start, v) {
                (Flow::Tokens, Value::Tokens(t)) => {
                    let d = t.ids.dims().to_vec();
                    ints.push(("ids", d.clone(), i32s(&t.ids)?));
                    ints.push(("mask", d.clone(), i32s(&t.mask)?));
                    d[0]
                }
                (Flow::States, Value::States { x, tokens }) => {
                    ints.push(("mask", tokens.mask.dims().to_vec(), i32s(&tokens.mask)?));
                    floats.push(("x", x.dims().to_vec(), hold(x)?));
                    x.dims()[0]
                }
                (Flow::Vectors, Value::Vectors(x)) => {
                    floats.push(("v", x.dims().to_vec(), hold(x)?));
                    x.dims()[0]
                }
                _ => return Err(bad("unexpected value".into())),
            };
            for (name, t) in &k.tables {
                floats.push((name.as_str(), t.dims().to_vec(), hold(t)?));
            }
            let mut inputs = HashMap::new();
            for (name, d, v) in &ints {
                inputs.insert(*name, ArrayRef::i32(d, v));
            }
            for (name, d, h) in &floats {
                inputs.insert(*name, ArrayRef::f32(d, h.slice()));
            }
            let mut out = k.compiled.run(&inputs).map_err(|e| bad(e.to_string()))?;
            let Some(Data::F32(out)) = out.remove("vectors").map(|a| a.data) else {
                return Err(bad("no vectors".into()));
            };
            Ok(Value::Vectors(Tensor::from_vec(
                out,
                (n, k.width),
                &Device::Cpu,
            )?))
        }
    }

    /// A tensor's f32 values held for a call: borrowed from its storage
    /// when contiguous f32 on the CPU (tables are, as loaded), else copied.
    enum Held<'a> {
        Ref(StorageRef<'a>, usize, usize),
        Own(Vec<f32>),
    }

    impl Held<'_> {
        fn slice(&self) -> &[f32] {
            match self {
                Held::Ref(s, a, b) => match &**s {
                    Storage::Cpu(CpuStorage::F32(v)) => &v[*a..*b],
                    _ => unreachable!("checked in hold"),
                },
                Held::Own(v) => v,
            }
        }
    }

    fn hold(t: &Tensor) -> Result<Held<'_>, EmbedError> {
        let (s, l) = t.storage_and_layout();
        if let (Storage::Cpu(CpuStorage::F32(_)), Some((a, b))) = (&*s, l.contiguous_offsets()) {
            return Ok(Held::Ref(s, a, b));
        }
        drop(s);
        Ok(Held::Own(with_f32(t, |x| x.to_vec())?))
    }

    fn same_bits(a: &Value, b: &Value) -> Result<bool, EmbedError> {
        let (Value::Vectors(a), Value::Vectors(b)) = (a, b) else {
            return Ok(false);
        };
        if a.dims() != b.dims() {
            return Ok(false);
        }
        let (a, b) = (with_f32(a, |x| x.to_vec())?, with_f32(b, |x| x.to_vec())?);
        Ok(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()))
    }
}
