//! From an [`OpGraph`] to one MLIR function (E468).
//!
//! Two rewrites run first. Slices move toward the inputs (a truncation
//! after a mean becomes a narrower gather), which never changes a bit:
//! every op is elementwise or folds one axis, so the kept elements are
//! computed the same way. Then the graph is compacted.
//!
//! The function takes the inputs, then the outputs, each sorted by name, as
//! memrefs with every size dynamic. Elementwise ops, gathers and slices are
//! computed where they are used; a reduction is materialized in a buffer,
//! in the reference order; outputs are stored. When every output leads
//! with the same named size `S` and nothing needs a whole row set (no
//! reduction across rows), the function is one loop over `S` with
//! row-sized buffers, so a row's values stay in cache: row fusion.
//! Otherwise each reduction and output gets its own loop nest.
//!
//! A gather's ids must be an input (or a slice of one), so a run can check
//! every id against the table before calling the kernel: a compiled kernel
//! never reads outside its inputs.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use super::LowerError;
use super::ir::{Bcast, Bin, Cmp, DType, Dim, NodeId, Op, OpGraph, Red, Un, bcast};
use crate::sum_order::{BINNED_HEADROOM, SumOrder};

/// The C-interface symbol of every lowered function, with `_mlir_ciface_`.
pub const FUNC: &str = "ikam_kernel";

/// A lowered graph.
#[derive(Clone, Debug)]
pub struct Kernel {
    /// The MLIR module.
    pub mlir: String,
    /// The graph the module computes (the input graph, rewritten).
    pub graph: OpGraph,
    /// Input nodes, in argument order (by name), then outputs (by name).
    pub inputs: Vec<NodeId>,
    pub outputs: Vec<(String, NodeId)>,
    /// True when the function is one loop over rows.
    pub fused: bool,
}

/// Move every slice toward the inputs, then compact.
pub fn pushdown(g: &OpGraph) -> Result<OpGraph, LowerError> {
    let pushed = g.rebuild(|g, n, o| match n.op {
        Op::Slice(_, axis, start, len) => push(g, o[0], axis, start, len),
        _ => g.readd(n, o),
    })?;
    pushed.rebuild(|g, n, o| g.readd(n, o))
}

/// `slice(x, axis, start, len)`, pushed through `x` where that keeps the
/// same values.
fn push(
    g: &mut OpGraph,
    x: NodeId,
    axis: usize,
    start: usize,
    len: usize,
) -> Result<NodeId, LowerError> {
    let n = g.node(x).clone();
    let here = |g: &mut OpGraph| g.slice(x, axis, start, len);
    let rank = n.dims.len();
    // An operand of an elementwise op, sliced the same way where it has
    // the axis.
    let operand = |g: &mut OpGraph, o: NodeId| -> Result<NodeId, LowerError> {
        let od = g.node(o).dims.clone();
        match bcast(&n.dims, &od) {
            Some(Bcast::Same) => push(g, o, axis, start, len),
            Some(Bcast::Prefix) if axis < od.len() => push(g, o, axis, start, len),
            Some(Bcast::Suffix) if axis >= rank - od.len() => {
                push(g, o, axis - (rank - od.len()), start, len)
            }
            _ => Ok(o),
        }
    };
    let pushed = match n.op {
        Op::Slice(y, a2, s2, _) if a2 == axis => {
            return push(g, y, axis, s2 + start, len);
        }
        Op::Unary(u, y) => {
            let y = push(g, y, axis, start, len)?;
            g.unary(u, y)
        }
        Op::Binary(b, a, c) => {
            let (a, c) = (operand(g, a)?, operand(g, c)?);
            g.binary(b, a, c)
        }
        Op::Compare(k, a, c) => {
            let (a, c) = (operand(g, a)?, operand(g, c)?);
            g.compare(k, a, c)
        }
        Op::Select(k, a, c) => {
            let (k, a, c) = (operand(g, k)?, operand(g, a)?, operand(g, c)?);
            g.select(k, a, c)
        }
        Op::Reduce(r, y, raxis, q) => {
            let ya = if axis < raxis { axis } else { axis + 1 };
            let y = push(g, y, ya, start, len)?;
            g.add(Op::Reduce(r, y, raxis, q))
        }
        Op::Gather(t, ids) => {
            let ir = g.node(ids).dims.len();
            if axis < ir {
                let ids = push(g, ids, axis, start, len)?;
                g.gather(t, ids)
            } else {
                let t = push(g, t, axis - ir + 1, start, len)?;
                g.gather(t, ids)
            }
        }
        _ => return here(g),
    };
    // A rewrite that no longer type-checks (an operand that became
    // ambiguous to broadcast) keeps the slice where it was.
    pushed.or_else(|_| here(g))
}

/// The input under a chain of slices, if `x` is one.
pub fn sliced_input(g: &OpGraph, mut x: NodeId) -> Option<NodeId> {
    loop {
        match g.node(x).op {
            Op::Input { .. } => return Some(x),
            Op::Slice(y, ..) => x = y,
            _ => return None,
        }
    }
}

fn elem(t: DType) -> &'static str {
    match t {
        DType::F32 => "f32",
        DType::I32 => "i32",
        DType::Bool => "i1",
    }
}

fn memref(t: DType, rank: usize) -> String {
    format!("memref<{}{}>", "?x".repeat(rank), elem(t))
}

/// Which nodes a row loop can compute, or None when the graph can't be
/// fused (outputs that don't share a leading size, or a value that needs
/// more than its own row of a computed value).
fn rows(g: &OpGraph, seen: &[bool]) -> Option<(String, Vec<bool>)> {
    let lead = |id: NodeId| g.node(id).dims.first().cloned();
    let Some(Dim::Sym(s)) = lead(g.outputs()[0].1) else {
        return None;
    };
    if g.outputs()
        .iter()
        .any(|o| lead(o.1) != Some(Dim::Sym(s.clone())))
    {
        return None;
    }
    let mut row = vec![false; g.nodes().len()];
    for (i, n) in g.nodes().iter().enumerate() {
        if !seen[i] || matches!(n.op, Op::Input { .. } | Op::ConstF(_) | Op::ConstI(_)) {
            continue;
        }
        let is_row = n.dims.first() == Some(&Dim::Sym(s.clone()));
        // Operands this node reads at its own row index.
        let keeps_row = |o: NodeId, k: usize| -> bool {
            match &n.op {
                Op::Reduce(_, _, axis, _) => *axis != 0,
                Op::Gather(..) => k == 1 && !g.node(o).dims.is_empty(),
                Op::Slice(_, axis, ..) => *axis != 0,
                _ => matches!(
                    bcast(&n.dims, &g.node(o).dims),
                    Some(Bcast::Same | Bcast::Prefix)
                ),
            }
        };
        for (k, o) in n.op.operands().into_iter().enumerate() {
            if row[o] && !(is_row && keeps_row(o, k)) {
                return None;
            }
        }
        row[i] = is_row;
    }
    Some((s, row))
}

struct Emitter<'g> {
    g: &'g OpGraph,
    entry: String,
    body: String,
    depth: usize,
    next: usize,
    /// Entry-block constants, by text.
    consts: HashMap<String, String>,
    /// Values by (node, index), one map per open region.
    scopes: Vec<HashMap<(NodeId, Vec<String>), String>>,
    /// SSA size of each named size.
    syms: BTreeMap<String, String>,
    args: HashMap<NodeId, String>,
    bufs: HashMap<NodeId, String>,
    /// A sum's extra state buffers for its order (E469), with their types.
    extra: HashMap<NodeId, Vec<(String, String)>>,
    /// Row-local nodes (their buffers drop the row axis), when fused.
    row: Vec<bool>,
}

impl<'g> Emitter<'g> {
    fn fresh(&mut self) -> String {
        self.next += 1;
        format!("%v{}", self.next)
    }

    fn line(&mut self, s: &str) {
        for _ in 0..self.depth + 1 {
            self.body.push_str("  ");
        }
        self.body.push_str(s);
        self.body.push('\n');
    }

    /// `rhs` as a fresh value.
    fn def(&mut self, rhs: String) -> String {
        let v = self.fresh();
        self.line(&format!("{v} = {rhs}"));
        v
    }

    fn constant(&mut self, text: String) -> String {
        if let Some(v) = self.consts.get(&text) {
            return v.clone();
        }
        let v = format!("%k{}", self.consts.len());
        let _ = writeln!(self.entry, "    {v} = arith.constant {text}");
        self.consts.insert(text, v.clone());
        v
    }

    fn index(&mut self, n: usize) -> String {
        self.constant(format!("{n} : index"))
    }

    fn size(&mut self, d: &Dim) -> String {
        match d {
            Dim::Lit(n) => self.index(*n),
            Dim::Sym(s) => self.syms[s].clone(),
        }
    }

    fn sizes(&mut self, id: NodeId) -> Vec<String> {
        let dims = self.g.node(id).dims.clone();
        dims.iter().map(|d| self.size(d)).collect()
    }

    /// Open `for %i = 0 to size`, returning `%i`.
    fn open(&mut self, size: &str) -> String {
        let i = self.fresh();
        let (z, one) = (self.index(0), self.index(1));
        self.line(&format!("scf.for {i} = {z} to {size} step {one} {{"));
        self.depth += 1;
        self.scopes.push(HashMap::new());
        i
    }

    fn close(&mut self) {
        self.scopes.pop();
        self.depth -= 1;
        self.line("}");
    }

    /// Where node `id`'s buffer holds the value at `idx`.
    fn buf_index<'a>(&self, id: NodeId, idx: &'a [String]) -> &'a [String] {
        if self.row[id] { &idx[1..] } else { idx }
    }

    /// The value of `id` at `idx`.
    fn val(&mut self, id: NodeId, idx: &[String]) -> String {
        let key = (id, idx.to_vec());
        if let Some(v) = self.scopes.iter().rev().find_map(|s| s.get(&key)) {
            return v.clone();
        }
        let g = self.g;
        let n = g.node(id);
        let ty = elem(n.dtype);
        let sub = |o: NodeId| -> Vec<String> {
            let r = g.node(o).dims.len();
            match bcast(&n.dims, &g.node(o).dims).expect("checked when built") {
                Bcast::Same => idx.to_vec(),
                Bcast::Scalar => vec![],
                Bcast::Prefix => idx[..r].to_vec(),
                Bcast::Suffix => idx[idx.len() - r..].to_vec(),
            }
        };
        let v = match &n.op {
            Op::Input { .. } => {
                let (a, t) = (self.args[&id].clone(), memref(n.dtype, n.dims.len()));
                self.def(format!("memref.load {a}[{}] : {t}", idx.join(", ")))
            }
            Op::ConstF(bits) => return self.constant(format!("{bits:#010x} : f32")),
            Op::ConstI(v) => return self.constant(format!("{v} : i32")),
            Op::Reduce(..) => {
                let b = self.bufs[&id].clone();
                let bi = self.buf_index(id, idx).join(", ");
                let t = memref(n.dtype, n.dims.len() - usize::from(self.row[id]));
                self.def(format!("memref.load {b}[{bi}] : {t}"))
            }
            Op::Unary(u, x) => {
                let a = self.val(*x, &sub(*x));
                let xt = elem(g.node(*x).dtype);
                self.def(match u {
                    Un::Neg => format!("arith.negf {a} : f32"),
                    Un::Abs => format!("math.absf {a} : f32"),
                    Un::Sqrt => format!("math.sqrt {a} : f32"),
                    Un::Exp => format!("math.exp {a} : f32"),
                    Un::Log => format!("math.log {a} : f32"),
                    Un::ToF32 if xt == "i1" => format!("arith.uitofp {a} : i1 to f32"),
                    Un::ToF32 => format!("arith.sitofp {a} : i32 to f32"),
                })
            }
            Op::Binary(b, x, y) => {
                let (a, c) = (self.val(*x, &sub(*x)), self.val(*y, &sub(*y)));
                match b {
                    Bin::Add => self.def(format!("arith.addf {a}, {c} : f32")),
                    Bin::Sub => self.def(format!("arith.subf {a}, {c} : f32")),
                    Bin::Mul => self.def(format!("arith.mulf {a}, {c} : f32")),
                    Bin::Div => self.def(format!("arith.divf {a}, {c} : f32")),
                    Bin::Max | Bin::Min => {
                        let p = if *b == Bin::Max { "ogt" } else { "olt" };
                        let k = self.def(format!("arith.cmpf {p}, {a}, {c} : f32"));
                        self.def(format!("arith.select {k}, {a}, {c} : f32"))
                    }
                }
            }
            Op::Compare(k, x, y) => {
                let (a, c) = (self.val(*x, &sub(*x)), self.val(*y, &sub(*y)));
                let p = if g.node(*x).dtype == DType::F32 {
                    let p = match k {
                        Cmp::Eq => "oeq",
                        Cmp::Ne => "une",
                        Cmp::Lt => "olt",
                        Cmp::Le => "ole",
                        Cmp::Gt => "ogt",
                        Cmp::Ge => "oge",
                    };
                    format!("arith.cmpf {p}, {a}, {c} : f32")
                } else {
                    let p = match k {
                        Cmp::Eq => "eq",
                        Cmp::Ne => "ne",
                        Cmp::Lt => "slt",
                        Cmp::Le => "sle",
                        Cmp::Gt => "sgt",
                        Cmp::Ge => "sge",
                    };
                    format!("arith.cmpi {p}, {a}, {c} : i32")
                };
                self.def(p)
            }
            Op::Select(k, x, y) => {
                let c = self.val(*k, &sub(*k));
                let (a, b) = (self.val(*x, &sub(*x)), self.val(*y, &sub(*y)));
                self.def(format!("arith.select {c}, {a}, {b} : {ty}"))
            }
            Op::Gather(t, ids) => {
                let ir = g.node(*ids).dims.len();
                let id32 = self.val(*ids, &idx[..ir]);
                let row = self.def(format!("arith.index_cast {id32} : i32 to index"));
                let mut ti = vec![row];
                ti.extend_from_slice(&idx[ir..]);
                self.val(*t, &ti)
            }
            Op::Slice(x, axis, start, _) => {
                let mut xi = idx.to_vec();
                if *start > 0 {
                    let s = self.index(*start);
                    xi[*axis] = self.def(format!("arith.addi {}, {s} : index", idx[*axis]));
                }
                self.val(*x, &xi)
            }
        };
        self.scopes.last_mut().unwrap().insert(key, v.clone());
        v
    }

    fn fold(&mut self, r: Red, acc: &str, v: &str) -> String {
        match r {
            Red::Sum => self.def(format!("arith.addf {acc}, {v} : f32")),
            Red::Max => {
                let k = self.def(format!("arith.cmpf ogt, {v}, {acc} : f32"));
                self.def(format!("arith.select {k}, {v}, {acc} : f32"))
            }
        }
    }

    /// `scf.for %j = lo to hi step step iter_args(inits) -> (types)`, with
    /// `body(j, accs)` giving the next values. Returns the results.
    fn for_iter(
        &mut self,
        lo: &str,
        hi: &str,
        step: usize,
        inits: &[(String, &str)],
        mut body: impl FnMut(&mut Self, &str, &[String]) -> Vec<String>,
    ) -> Vec<String> {
        let st = self.index(step);
        let (res, j) = (self.fresh(), self.fresh());
        let accs: Vec<String> = inits.iter().map(|_| self.fresh()).collect();
        let args: Vec<String> = accs
            .iter()
            .zip(inits)
            .map(|(a, (i, _))| format!("{a} = {i}"))
            .collect();
        let tys: Vec<&str> = inits.iter().map(|x| x.1).collect();
        let lhs = if inits.len() == 1 {
            res.clone()
        } else {
            format!("{res}:{}", inits.len())
        };
        self.line(&format!(
            "{lhs} = scf.for {j} = {lo} to {hi} step {st} iter_args({}) -> ({}) {{",
            args.join(", "),
            tys.join(", ")
        ));
        self.depth += 1;
        self.scopes.push(HashMap::new());
        let next = body(self, &j, &accs);
        self.line(&format!(
            "scf.yield {} : {}",
            next.join(", "),
            tys.join(", ")
        ));
        self.close();
        if inits.len() == 1 {
            vec![res]
        } else {
            (0..inits.len()).map(|k| format!("{res}#{k}")).collect()
        }
    }

    /// `scf.if cond -> (ty)`, each branch giving its value.
    fn if_else(
        &mut self,
        cond: &str,
        ty: &str,
        then: impl FnOnce(&mut Self) -> String,
        els: impl FnOnce(&mut Self) -> String,
    ) -> String {
        let r = self.fresh();
        self.line(&format!("{r} = scf.if {cond} -> ({ty}) {{"));
        self.depth += 1;
        self.scopes.push(HashMap::new());
        let a = then(self);
        self.line(&format!("scf.yield {a} : {ty}"));
        self.scopes.pop();
        self.depth -= 1;
        self.line("} else {");
        self.depth += 1;
        self.scopes.push(HashMap::new());
        let b = els(self);
        self.line(&format!("scf.yield {b} : {ty}"));
        self.close();
        r
    }

    /// Neumaier's step: `(s, c)` after adding `v`.
    fn neumaier_step(&mut self, s: &str, c: &str, v: &str) -> (String, String) {
        let t = self.def(format!("arith.addf {s}, {v} : f32"));
        let as_ = self.def(format!("math.absf {s} : f32"));
        let av = self.def(format!("math.absf {v} : f32"));
        let k = self.def(format!("arith.cmpf oge, {as_}, {av} : f32"));
        let d1 = self.def(format!("arith.subf {s}, {t} : f32"));
        let e1 = self.def(format!("arith.addf {d1}, {v} : f32"));
        let d2 = self.def(format!("arith.subf {v}, {t} : f32"));
        let e2 = self.def(format!("arith.addf {d2}, {s} : f32"));
        let e = self.def(format!("arith.select {k}, {e1}, {e2} : f32"));
        let c2 = self.def(format!("arith.addf {c}, {e} : f32"));
        (t, c2)
    }

    /// Neumaier's result: `s + c`, or `s` when `s` is infinite or NaN.
    fn neumaier_end(&mut self, s: &str, c: &str) -> String {
        let inf = self.constant("0x7f800000 : f32".into());
        let a = self.def(format!("math.absf {s} : f32"));
        let fin = self.def(format!("arith.cmpf olt, {a}, {inf} : f32"));
        let sc = self.def(format!("arith.addf {s}, {c} : f32"));
        self.def(format!("arith.select {fin}, {sc}, {s} : f32"))
    }

    /// The running max of `|v|` from `m`.
    fn absmax_step(&mut self, m: &str, v: &str) -> String {
        // maximumf is NaN once either side is (sum_order::absmax).
        let a = self.def(format!("math.absf {v} : f32"));
        self.def(format!("arith.maximumf {a}, {m} : f32"))
    }

    /// [`crate::sum_order::binned_shift`] of `m`, as an `f64`.
    fn binned_shift(&mut self, m: &str) -> String {
        let (c23, c255, c0, c127) = (
            self.constant("23 : i32".into()),
            self.constant("255 : i32".into()),
            self.constant("0 : i32".into()),
            self.constant("127 : i32".into()),
        );
        let cm127 = self.constant("-127 : i32".into());
        let ck = self.constant(format!("{} : i32", BINNED_HEADROOM + 1023));
        let (c52, chalf) = (
            self.constant("52 : i64".into()),
            self.constant(format!("{} : i64", 1u64 << 51)),
        );
        let b = self.def(format!("arith.bitcast {m} : f32 to i32"));
        let f = self.def(format!("arith.shrui {b}, {c23} : i32"));
        let f = self.def(format!("arith.andi {f}, {c255} : i32"));
        let z = self.def(format!("arith.cmpi eq, {f}, {c0} : i32"));
        let e = self.def(format!("arith.subi {f}, {c127} : i32"));
        let e = self.def(format!("arith.select {z}, {cm127}, {e} : i32"));
        let k = self.def(format!("arith.addi {e}, {ck} : i32"));
        let k = self.def(format!("arith.extui {k} : i32 to i64"));
        let k = self.def(format!("arith.shli {k}, {c52} : i64"));
        let k = self.def(format!("arith.ori {k}, {chalf} : i64"));
        self.def(format!("arith.bitcast {k} : i64 to f64"))
    }

    /// `v` on `sigma`'s grid, as an `f64`: `(v + sigma) - sigma`.
    fn binned_term(&mut self, v: &str, sigma: &str) -> String {
        let w = self.def(format!("arith.extf {v} : f32 to f64"));
        let h = self.def(format!("arith.addf {w}, {sigma} : f64"));
        self.def(format!("arith.subf {h}, {sigma} : f64"))
    }

    /// The fold of `x` along its last axis at `idx` (the other indices),
    /// `n` long, in `r`'s order `q`: one `f32`.
    fn fold_last(&mut self, r: Red, q: SumOrder, x: NodeId, idx: &[String], n: &str) -> String {
        let z = self.index(0);
        let at = |e: &mut Self, j: &str| {
            let mut xi = idx.to_vec();
            xi.push(j.to_string());
            e.val(x, &xi)
        };
        let zero = self.constant("0x00000000 : f32".into());
        let zero64 = self.constant("0x0000000000000000 : f64".into());
        match (r, q) {
            (Red::Max, _) | (Red::Sum, SumOrder::Sequential) => {
                let init = match r {
                    Red::Sum => zero,
                    Red::Max => self.constant("0xff800000 : f32".into()),
                };
                self.for_iter(&z, n, 1, &[(init, "f32")], |e, j, a| {
                    let v = at(e, j);
                    vec![e.fold(r, &a[0], &v)]
                })
                .remove(0)
            }
            (Red::Sum, SumOrder::Wide) => {
                let s = self
                    .for_iter(&z, n, 1, &[(zero64, "f64")], |e, j, a| {
                        let v = at(e, j);
                        let w = e.def(format!("arith.extf {v} : f32 to f64"));
                        vec![e.def(format!("arith.addf {}, {w} : f64", a[0]))]
                    })
                    .remove(0);
                self.def(format!("arith.truncf {s} : f64 to f32"))
            }
            (Red::Sum, SumOrder::Neumaier) => {
                let sc = self.for_iter(
                    &z,
                    n,
                    1,
                    &[(zero.clone(), "f32"), (zero, "f32")],
                    |e, j, a| {
                        let v = at(e, j);
                        let (s, c) = e.neumaier_step(&a[0], &a[1], &v);
                        vec![s, c]
                    },
                );
                self.neumaier_end(&sc[0], &sc[1])
            }
            (Red::Sum, SumOrder::Lanes8) => {
                let c8 = self.index(8);
                let rem = self.def(format!("arith.remui {n}, {c8} : index"));
                let n8 = self.def(format!("arith.subi {n}, {rem} : index"));
                let inits: Vec<(String, &str)> = (0..8).map(|_| (zero.clone(), "f32")).collect();
                let mut lanes = self.for_iter(&z, &n8, 8, &inits, |e, j, a| {
                    (0..8)
                        .map(|k| {
                            let ck = e.index(k);
                            let jk = e.def(format!("arith.addi {j}, {ck} : index"));
                            let v = at(e, &jk);
                            e.def(format!("arith.addf {}, {v} : f32", a[k]))
                        })
                        .collect()
                });
                for (k, lane) in lanes.iter_mut().enumerate().take(7) {
                    let ck = self.index(k);
                    let jk = self.def(format!("arith.addi {n8}, {ck} : index"));
                    let c = self.def(format!("arith.cmpi ult, {jk}, {n} : index"));
                    let cur = lane.clone();
                    *lane = self.if_else(
                        &c,
                        "f32",
                        |e| {
                            let v = at(e, &jk);
                            e.def(format!("arith.addf {cur}, {v} : f32"))
                        },
                        |_| cur.clone(),
                    );
                }
                self.tree8(&lanes)
            }
            (Red::Sum, SumOrder::Binned) => {
                let m = self
                    .for_iter(&z, n, 1, &[(zero.clone(), "f32")], |e, j, a| {
                        let v = at(e, j);
                        vec![e.absmax_step(&a[0], &v)]
                    })
                    .remove(0);
                let inf = self.constant("0x7f800000 : f32".into());
                // Infinite or NaN: the plain loop.
                let is_inf = self.def(format!("arith.cmpf uge, {m}, {inf} : f32"));
                let cap = self.index(1 << BINNED_HEADROOM);
                self.if_else(
                    &is_inf,
                    "f32",
                    |e| {
                        e.for_iter(&z, n, 1, &[(zero.clone(), "f32")], |e, j, a| {
                            let v = at(e, j);
                            vec![e.def(format!("arith.addf {}, {v} : f32", a[0]))]
                        })
                        .remove(0)
                    },
                    |e| {
                        let sigma = e.binned_shift(&m);
                        let small = e.def(format!("arith.cmpi ult, {n}, {cap} : index"));
                        // Fewer than 2^HEADROOM grid values add exactly in any
                        // order, so the compiler may reorder (and vectorize)
                        // the additions; otherwise they stay in index order.
                        let s = e.if_else(
                            &small,
                            "f64",
                            |e| {
                                e.for_iter(&z, n, 1, &[(zero64.clone(), "f64")], |e, j, a| {
                                    let v = at(e, j);
                                    let t = e.binned_term(&v, &sigma);
                                    vec![e.def(format!(
                                        "arith.addf {}, {t} fastmath<reassoc> : f64",
                                        a[0]
                                    ))]
                                })
                                .remove(0)
                            },
                            |e| {
                                e.for_iter(&z, n, 1, &[(zero64.clone(), "f64")], |e, j, a| {
                                    let v = at(e, j);
                                    let t = e.binned_term(&v, &sigma);
                                    vec![e.def(format!("arith.addf {}, {t} : f64", a[0]))]
                                })
                                .remove(0)
                            },
                        );
                        e.def(format!("arith.truncf {s} : f64 to f32"))
                    },
                )
            }
            (Red::Sum, SumOrder::Pairwise) => unreachable!("refused by lower"),
        }
    }

    /// `((s0+s1)+(s2+s3))+((s4+s5)+(s6+s7))`.
    fn tree8(&mut self, s: &[String]) -> String {
        let add = |e: &mut Self, a: &str, b: &str| e.def(format!("arith.addf {a}, {b} : f32"));
        let a = add(self, &s[0], &s[1]);
        let b = add(self, &s[2], &s[3]);
        let c = add(self, &s[4], &s[5]);
        let d = add(self, &s[6], &s[7]);
        let ab = add(self, &a, &b);
        let cd = add(self, &c, &d);
        add(self, &ab, &cd)
    }

    /// Open loops over `id`'s indices after `fixed`, call `f` with the
    /// buffer index, and close them.
    fn each_out(&mut self, id: NodeId, fixed: &[String], mut f: impl FnMut(&mut Self, &[String])) {
        let osz = self.sizes(id);
        let mut idx = fixed.to_vec();
        let mut opened = 0;
        for s in &osz[fixed.len()..] {
            idx.push(self.open(s));
            opened += 1;
        }
        let bi = self.buf_index(id, &idx).to_vec();
        f(self, &bi);
        for _ in 0..opened {
            self.close();
        }
    }

    /// Open loops over `x`'s indices in order (its leading indices from
    /// `fixed`), call `f` with the reduction's buffer index, the index
    /// along `axis` and the value, and close them.
    fn each_in(
        &mut self,
        id: NodeId,
        x: NodeId,
        axis: usize,
        fixed: &[String],
        mut f: impl FnMut(&mut Self, &[String], &str, &str),
    ) {
        let xsz = self.sizes(x);
        let mut xi = Vec::with_capacity(xsz.len());
        let mut opened = 0;
        for (k, size) in xsz.iter().enumerate() {
            let ko = if k > axis { k - 1 } else { k };
            if k != axis && ko < fixed.len() {
                xi.push(fixed[ko].clone());
            } else {
                xi.push(self.open(size));
                opened += 1;
            }
        }
        let mut oi = xi.clone();
        let j = oi.remove(axis);
        let bi = self.buf_index(id, &oi).to_vec();
        let v = self.val(x, &xi);
        f(self, &bi, &j, &v);
        for _ in 0..opened {
            self.close();
        }
    }

    /// Fill reduction `id`'s buffer, with its leading indices `fixed`.
    fn reduce(&mut self, id: NodeId, fixed: &[String]) {
        let g = self.g;
        let Op::Reduce(r, x, axis, q) = g.node(id).op else {
            unreachable!()
        };
        let (b, rank) = (self.bufs[&id].clone(), g.node(id).dims.len());
        let bt = memref(DType::F32, rank - if self.row[id] { 1 } else { 0 });
        let xsz = self.sizes(x);
        if axis + 1 == xsz.len() {
            // The folded axis is the last: running values per element.
            let n = xsz[axis].clone();
            let osz = self.sizes(id);
            let mut idx = fixed.to_vec();
            let mut opened = 0;
            for s in &osz[fixed.len()..] {
                idx.push(self.open(s));
                opened += 1;
            }
            let res = self.fold_last(r, q, x, &idx, &n);
            let bi = self.buf_index(id, &idx).join(", ");
            self.line(&format!("memref.store {res}, {b}[{bi}] : {bt}"));
            for _ in 0..opened {
                self.close();
            }
            return;
        }
        // Start every element, then fold in the input's index order, with
        // the order's state in extra buffers.
        let extra = self.extra.get(&id).cloned().unwrap_or_default();
        let zero = self.constant("0x00000000 : f32".into());
        let zero64 = self.constant("0x0000000000000000 : f64".into());
        let init = match r {
            Red::Sum => zero.clone(),
            Red::Max => self.constant("0xff800000 : f32".into()),
        };
        let load = |e: &mut Self, (buf, t): &(String, String), bi: &[String]| {
            e.def(format!("memref.load {buf}[{}] : {t}", bi.join(", ")))
        };
        let store = |e: &mut Self, v: &str, (buf, t): &(String, String), bi: &[String]| {
            e.line(&format!("memref.store {v}, {buf}[{}] : {t}", bi.join(", ")));
        };
        let main = (b.clone(), bt.clone());
        let elem_ty = |t: &str| if t.ends_with("f64>") { "f64" } else { "f32" };
        // Initial values.
        self.each_out(id, fixed, |e, bi| {
            store(e, &init, &main, bi);
            for slot in &extra {
                if slot.1.matches("?x").count() > bi.len() {
                    for k in 0..8 {
                        let mut li = bi.to_vec();
                        li.push(e.index(k));
                        store(e, &zero, slot, &li);
                    }
                } else {
                    let z = if elem_ty(&slot.1) == "f64" {
                        &zero64
                    } else {
                        &zero
                    };
                    store(e, z, slot, bi);
                }
            }
        });
        match (r, q) {
            (Red::Max, _) | (Red::Sum, SumOrder::Sequential) => {
                self.each_in(id, x, axis, fixed, |e, bi, _, v| {
                    let a = load(e, &main, bi);
                    let next = e.fold(r, &a, v);
                    store(e, &next, &main, bi);
                });
            }
            (Red::Sum, SumOrder::Wide) => {
                self.each_in(id, x, axis, fixed, |e, bi, _, v| {
                    let a = load(e, &extra[0], bi);
                    let w = e.def(format!("arith.extf {v} : f32 to f64"));
                    let next = e.def(format!("arith.addf {a}, {w} : f64"));
                    store(e, &next, &extra[0], bi);
                });
                self.each_out(id, fixed, |e, bi| {
                    let s = load(e, &extra[0], bi);
                    let f = e.def(format!("arith.truncf {s} : f64 to f32"));
                    store(e, &f, &main, bi);
                });
            }
            (Red::Sum, SumOrder::Neumaier) => {
                self.each_in(id, x, axis, fixed, |e, bi, _, v| {
                    let s = load(e, &extra[0], bi);
                    let c = load(e, &extra[1], bi);
                    let (s, c) = e.neumaier_step(&s, &c, v);
                    store(e, &s, &extra[0], bi);
                    store(e, &c, &extra[1], bi);
                });
                self.each_out(id, fixed, |e, bi| {
                    let s = load(e, &extra[0], bi);
                    let c = load(e, &extra[1], bi);
                    let f = e.neumaier_end(&s, &c);
                    store(e, &f, &main, bi);
                });
            }
            (Red::Sum, SumOrder::Lanes8) => {
                self.each_in(id, x, axis, fixed, |e, bi, j, v| {
                    let c8 = e.index(8);
                    let lane = e.def(format!("arith.remui {j}, {c8} : index"));
                    let mut li = bi.to_vec();
                    li.push(lane);
                    let a = load(e, &extra[0], &li);
                    let next = e.def(format!("arith.addf {a}, {v} : f32"));
                    store(e, &next, &extra[0], &li);
                });
                self.each_out(id, fixed, |e, bi| {
                    let lanes: Vec<String> = (0..8)
                        .map(|k| {
                            let mut li = bi.to_vec();
                            li.push(e.index(k));
                            load(e, &extra[0], &li)
                        })
                        .collect();
                    let f = e.tree8(&lanes);
                    store(e, &f, &main, bi);
                });
            }
            (Red::Sum, SumOrder::Binned) => {
                // The largest magnitude first, then the plain sum (kept for
                // an infinite one) and the grid sum together.
                self.each_in(id, x, axis, fixed, |e, bi, _, v| {
                    let m = load(e, &extra[0], bi);
                    let next = e.absmax_step(&m, v);
                    store(e, &next, &extra[0], bi);
                });
                self.each_in(id, x, axis, fixed, |e, bi, _, v| {
                    let a = load(e, &main, bi);
                    let next = e.def(format!("arith.addf {a}, {v} : f32"));
                    store(e, &next, &main, bi);
                    let m = load(e, &extra[0], bi);
                    let sigma = e.binned_shift(&m);
                    let t = e.binned_term(v, &sigma);
                    let s = load(e, &extra[1], bi);
                    let s = e.def(format!("arith.addf {s}, {t} : f64"));
                    store(e, &s, &extra[1], bi);
                });
                self.each_out(id, fixed, |e, bi| {
                    let m = load(e, &extra[0], bi);
                    let inf = e.constant("0x7f800000 : f32".into());
                    let is_inf = e.def(format!("arith.cmpf uge, {m}, {inf} : f32"));
                    let plain = load(e, &main, bi);
                    let s = load(e, &extra[1], bi);
                    let f = e.def(format!("arith.truncf {s} : f64 to f32"));
                    let f = e.def(format!("arith.select {is_inf}, {plain}, {f} : f32"));
                    store(e, &f, &main, bi);
                });
            }
            (Red::Sum, SumOrder::Pairwise) => unreachable!("refused by lower"),
        }
    }

    /// Store output `id` into argument `arg`, with its leading indices
    /// `fixed`.
    fn store(&mut self, id: NodeId, arg: &str, fixed: &[String]) {
        let osz = self.sizes(id);
        let mut idx = fixed.to_vec();
        let mut opened = 0;
        for s in &osz[fixed.len()..] {
            idx.push(self.open(s));
            opened += 1;
        }
        let v = self.val(id, &idx);
        let n = self.g.node(id);
        let t = memref(n.dtype, n.dims.len());
        self.line(&format!(
            "memref.store {v}, {arg}[{}] : {t}",
            idx.join(", ")
        ));
        for _ in 0..opened {
            self.close();
        }
    }
}

/// Lower `g` to one MLIR function. Row fusion is used when the graph
/// allows it and `fuse` is set.
pub fn lower(g: &OpGraph, fuse: bool) -> Result<Kernel, LowerError> {
    if g.outputs().is_empty() {
        return Err(LowerError::Invalid("no outputs".into()));
    }
    let g = pushdown(g)?;
    let seen = g.reachable();
    for (i, n) in g.nodes().iter().enumerate() {
        if let (true, Op::Reduce(_, _, _, SumOrder::Pairwise)) = (seen[i], &n.op) {
            return Err(LowerError::Unsupported("a pairwise sum".into()));
        }
        if let (true, Op::Gather(_, ids)) = (seen[i], &n.op)
            && sliced_input(&g, *ids).is_none()
        {
            return Err(LowerError::Unsupported(
                "a gather whose ids are computed".into(),
            ));
        }
    }
    let fusion = if fuse { rows(&g, &seen) } else { None };
    let inputs = g.inputs();
    let outputs = g.outputs().to_vec();
    let mut e = Emitter {
        g: &g,
        entry: String::new(),
        body: String::new(),
        depth: 0,
        next: 0,
        consts: HashMap::new(),
        scopes: vec![HashMap::new()],
        syms: BTreeMap::new(),
        args: HashMap::new(),
        bufs: HashMap::new(),
        extra: HashMap::new(),
        row: fusion
            .as_ref()
            .map(|f| f.1.clone())
            .unwrap_or_else(|| vec![false; g.nodes().len()]),
    };
    let mut params = Vec::new();
    for (k, &id) in inputs.iter().enumerate() {
        let n = g.node(id);
        let a = format!("%in{k}");
        params.push(format!("{a}: {}", memref(n.dtype, n.dims.len())));
        e.args.insert(id, a.clone());
        for (axis, d) in n.dims.iter().enumerate() {
            if let Dim::Sym(s) = d
                && !e.syms.contains_key(s)
            {
                let c = e.index(axis);
                let v = format!("%s{}", e.syms.len());
                let t = memref(n.dtype, n.dims.len());
                let _ = writeln!(e.entry, "    {v} = memref.dim {a}, {c} : {t}");
                e.syms.insert(s.clone(), v);
            }
        }
    }
    for (k, (_, id)) in outputs.iter().enumerate() {
        let n = g.node(*id);
        params.push(format!("%out{k}: {}", memref(n.dtype, n.dims.len())));
    }
    // Buffers for every reduction, in node order (operands first).
    let reductions: Vec<NodeId> = (0..g.nodes().len())
        .filter(|&i| seen[i] && matches!(g.node(i).op, Op::Reduce(..)))
        .collect();
    let mut frees = Vec::new();
    for &id in &reductions {
        let skip = usize::from(e.row[id]);
        let dims = g.node(id).dims[skip..].to_vec();
        let sz: Vec<String> = dims.iter().map(|d| e.size(d)).collect();
        let t = memref(DType::F32, dims.len());
        let b = e.def(format!("memref.alloc({}) : {t}", sz.join(", ")));
        frees.push(format!("memref.dealloc {b} : {t}"));
        e.bufs.insert(id, b);
        let Op::Reduce(_, x, axis, q) = g.node(id).op else {
            unreachable!()
        };
        if axis + 1 == g.node(x).dims.len() {
            continue;
        }
        // A sum folded along an inner axis keeps its order's state per
        // element.
        let mut extra = Vec::new();
        let kinds: &[(&str, bool)] = match q {
            SumOrder::Sequential | SumOrder::Pairwise => &[],
            SumOrder::Wide => &[("f64", false)],
            SumOrder::Neumaier => &[("f32", false), ("f32", false)],
            SumOrder::Lanes8 => &[("f32", true)],
            SumOrder::Binned => &[("f32", false), ("f64", false)],
        };
        for &(ty, lanes) in kinds {
            let mut sz = sz.clone();
            if lanes {
                sz.push(e.index(8));
            }
            let t = format!("memref<{}{ty}>", "?x".repeat(sz.len()));
            let b = e.def(format!("memref.alloc({}) : {t}", sz.join(", ")));
            frees.push(format!("memref.dealloc {b} : {t}"));
            extra.push((b, t));
        }
        e.extra.insert(id, extra);
    }
    match &fusion {
        Some((s, row)) => {
            for &id in reductions.iter().filter(|&&id| !row[id]) {
                e.reduce(id, &[]);
            }
            let size = e.syms[s].clone();
            let n = e.open(&size);
            for &id in reductions.iter().filter(|&&id| row[id]) {
                e.reduce(id, std::slice::from_ref(&n));
            }
            for (k, (_, id)) in outputs.iter().enumerate() {
                e.store(*id, &format!("%out{k}"), std::slice::from_ref(&n));
            }
            e.close();
        }
        None => {
            for &id in &reductions {
                e.reduce(id, &[]);
            }
            for (k, (_, id)) in outputs.iter().enumerate() {
                e.store(*id, &format!("%out{k}"), &[]);
            }
        }
    }
    for f in frees {
        e.line(&f);
    }
    e.line("return");
    let mlir = format!(
        "// ikam op graph {}\nmodule {{\n  func.func @{FUNC}({}) attributes {{llvm.emit_c_interface}} {{\n{}{}  }}\n}}\n",
        g.id(),
        params.join(", "),
        e.entry,
        e.body
    );
    Ok(Kernel {
        mlir,
        fused: fusion.is_some(),
        inputs,
        outputs,
        graph: g.clone(),
    })
}
