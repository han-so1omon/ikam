//! The op vocabulary of a pure subgraph and its graphs (E468).
//!
//! A value is an array of `f32`, `i32` or booleans with a static rank and
//! named sizes ([`Dim::Sym`], bound when the graph runs) or fixed ones
//! ([`Dim::Lit`]). Ops are elementwise (with a broadcast rule, below),
//! reductions over one axis, a gather of table rows and a slice. A graph is
//! built through [`OpGraph::add`], which checks every op and interns it, so
//! the same op on the same operands is one node.
//!
//! The reference order: a reduction folds its axis in index order, from
//! `+0.0` for a sum and `-inf` for a max, one operation at a time; `max`
//! and `min` are `a > b ? a : b` and `a < b ? a : b`. A sum may name
//! another order ([`SumOrder`], E469; `order=` in its parameters, absent for
//! the plain loop), which is then its reference. Every way of running
//! a graph (the evaluator, a compiled kernel) gives these bits; an
//! implementation that does not is another function.
//!
//! Broadcasting: an elementwise op's result has the shape of its operand of
//! highest rank. Every other operand has that shape, is a scalar, or is a
//! *prefix* (`[N]` against `[N, D]`: one value a row) or a *suffix* (`[D]`
//! against `[N, D]`: the same vector for every row) of it. An operand that
//! is both is refused as ambiguous.

use std::collections::HashMap;

use super::LowerError;
use crate::sum_order::SumOrder;
use crate::{Edge, Node as GNode, Target, node_key};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DType {
    F32,
    I32,
    Bool,
}

impl DType {
    pub fn name(self) -> &'static str {
        match self {
            DType::F32 => "f32",
            DType::I32 => "i32",
            DType::Bool => "bool",
        }
    }
    fn parse(s: &str) -> Result<Self, LowerError> {
        match s {
            "f32" => Ok(DType::F32),
            "i32" => Ok(DType::I32),
            _ => Err(invalid(format!("dtype {s:?}"))),
        }
    }
}

/// A size: named (bound from the inputs when the graph runs) or fixed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Dim {
    Sym(String),
    Lit(usize),
}

impl Dim {
    fn text(&self) -> String {
        match self {
            Dim::Sym(s) => s.clone(),
            Dim::Lit(n) => n.to_string(),
        }
    }
}

/// Sizes from text: `"N,L,64"`.
pub fn dims(spec: &str) -> Vec<Dim> {
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| match s.trim().parse() {
            Ok(n) => Dim::Lit(n),
            Err(_) => Dim::Sym(s.trim().to_string()),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Un {
    Neg,
    Abs,
    Sqrt,
    /// Not correctly rounded: the platform's `expf`.
    Exp,
    /// Not correctly rounded: the platform's `logf`.
    Log,
    /// From `i32` (round to nearest) or a boolean (1 or 0).
    ToF32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bin {
    Add,
    Sub,
    Mul,
    Div,
    /// `a > b ? a : b`.
    Max,
    /// `a < b ? a : b`.
    Min,
}

/// Comparisons: ordered (false with a NaN) except `Ne`, which is true with
/// a NaN (as Rust's `!=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Red {
    Sum,
    Max,
}

pub type NodeId = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    Input {
        name: String,
        dtype: DType,
        dims: Vec<Dim>,
    },
    /// A scalar `f32`, by its bits.
    ConstF(u32),
    ConstI(i32),
    Unary(Un, NodeId),
    Binary(Bin, NodeId, NodeId),
    Compare(Cmp, NodeId, NodeId),
    /// `cond ? a : b`, elementwise.
    Select(NodeId, NodeId, NodeId),
    /// Fold one axis away: a max in index order, a sum in its order.
    Reduce(Red, NodeId, usize, SumOrder),
    /// `table[ids[i..]][j..]`: the result's shape is the ids' then the
    /// table's after its first axis. An id outside the table is an error.
    Gather(NodeId, NodeId),
    /// `x` along `axis` from `start`, `len` long.
    Slice(NodeId, usize, usize, usize),
}

impl Op {
    pub fn operands(&self) -> Vec<NodeId> {
        match *self {
            Op::Input { .. } | Op::ConstF(_) | Op::ConstI(_) => vec![],
            Op::Unary(_, a) | Op::Reduce(_, a, ..) | Op::Slice(a, ..) => vec![a],
            Op::Binary(_, a, b) | Op::Compare(_, a, b) | Op::Gather(a, b) => vec![a, b],
            Op::Select(c, a, b) => vec![c, a, b],
        }
    }

    fn with_operands(&self, o: &[NodeId]) -> Op {
        match self.clone() {
            Op::Unary(u, _) => Op::Unary(u, o[0]),
            Op::Reduce(r, _, a, q) => Op::Reduce(r, o[0], a, q),
            Op::Slice(_, a, s, l) => Op::Slice(o[0], a, s, l),
            Op::Binary(b, ..) => Op::Binary(b, o[0], o[1]),
            Op::Compare(c, ..) => Op::Compare(c, o[0], o[1]),
            Op::Gather(..) => Op::Gather(o[0], o[1]),
            Op::Select(..) => Op::Select(o[0], o[1], o[2]),
            op => op,
        }
    }

    /// The op's name and parameters (`key=value` lines, sorted), as a
    /// spec stores them.
    pub fn text(&self) -> (&'static str, String) {
        let kv = |v: &[(&str, String)]| {
            let mut v: Vec<String> = v.iter().map(|(k, x)| format!("{k}={x}")).collect();
            v.sort();
            v.join("\n")
        };
        match self {
            Op::Input { name, dtype, dims } => (
                "input",
                kv(&[
                    ("name", name.clone()),
                    ("dtype", dtype.name().into()),
                    (
                        "dims",
                        dims.iter().map(Dim::text).collect::<Vec<_>>().join(","),
                    ),
                ]),
            ),
            Op::ConstF(b) => ("const", kv(&[("f32", format!("{b:#010x}"))])),
            Op::ConstI(v) => ("const", kv(&[("i32", v.to_string())])),
            Op::Unary(u, _) => (
                match u {
                    Un::Neg => "neg",
                    Un::Abs => "abs",
                    Un::Sqrt => "sqrt",
                    Un::Exp => "exp",
                    Un::Log => "log",
                    Un::ToF32 => "to_f32",
                },
                String::new(),
            ),
            Op::Binary(b, ..) => (
                match b {
                    Bin::Add => "add",
                    Bin::Sub => "sub",
                    Bin::Mul => "mul",
                    Bin::Div => "div",
                    Bin::Max => "max",
                    Bin::Min => "min",
                },
                String::new(),
            ),
            Op::Compare(c, ..) => (
                match c {
                    Cmp::Eq => "eq",
                    Cmp::Ne => "ne",
                    Cmp::Lt => "lt",
                    Cmp::Le => "le",
                    Cmp::Gt => "gt",
                    Cmp::Ge => "ge",
                },
                String::new(),
            ),
            Op::Select(..) => ("select", String::new()),
            Op::Reduce(r, _, a, q) => (
                match r {
                    Red::Sum => "sum",
                    Red::Max => "reduce_max",
                },
                if *q == SumOrder::Sequential {
                    kv(&[("axis", a.to_string())])
                } else {
                    kv(&[("axis", a.to_string()), ("order", q.name().into())])
                },
            ),
            Op::Gather(..) => ("gather", String::new()),
            Op::Slice(_, a, s, l) => (
                "slice",
                kv(&[
                    ("axis", a.to_string()),
                    ("start", s.to_string()),
                    ("len", l.to_string()),
                ]),
            ),
        }
    }

    fn parse(name: &str, params: &str, o: &[NodeId]) -> Result<Op, LowerError> {
        let p: HashMap<&str, &str> = params.lines().filter_map(|l| l.split_once('=')).collect();
        let get = |k: &str| {
            p.get(k)
                .copied()
                .ok_or_else(|| invalid(format!("{name}: no {k}")))
        };
        let num = |k: &str| -> Result<usize, LowerError> {
            get(k)?.parse().map_err(|_| invalid(format!("{name}: {k}")))
        };
        let need = |n: usize| {
            if o.len() == n {
                Ok(())
            } else {
                Err(invalid(format!("{name}: {} operands", o.len())))
            }
        };
        let un = |u| need(1).map(|_| Op::Unary(u, o[0]));
        let bin = |b| need(2).map(|_| Op::Binary(b, o[0], o[1]));
        let cmp = |c| need(2).map(|_| Op::Compare(c, o[0], o[1]));
        Ok(match name {
            "input" => {
                need(0)?;
                Op::Input {
                    name: get("name")?.into(),
                    dtype: DType::parse(get("dtype")?)?,
                    dims: dims(get("dims")?),
                }
            }
            "const" => {
                need(0)?;
                if let Ok(b) = get("f32") {
                    let b = b.strip_prefix("0x").unwrap_or(b);
                    Op::ConstF(u32::from_str_radix(b, 16).map_err(|_| invalid("const: f32"))?)
                } else {
                    Op::ConstI(get("i32")?.parse().map_err(|_| invalid("const: i32"))?)
                }
            }
            "neg" => un(Un::Neg)?,
            "abs" => un(Un::Abs)?,
            "sqrt" => un(Un::Sqrt)?,
            "exp" => un(Un::Exp)?,
            "log" => un(Un::Log)?,
            "to_f32" => un(Un::ToF32)?,
            "add" => bin(Bin::Add)?,
            "sub" => bin(Bin::Sub)?,
            "mul" => bin(Bin::Mul)?,
            "div" => bin(Bin::Div)?,
            "max" => bin(Bin::Max)?,
            "min" => bin(Bin::Min)?,
            "eq" => cmp(Cmp::Eq)?,
            "ne" => cmp(Cmp::Ne)?,
            "lt" => cmp(Cmp::Lt)?,
            "le" => cmp(Cmp::Le)?,
            "gt" => cmp(Cmp::Gt)?,
            "ge" => cmp(Cmp::Ge)?,
            "select" => need(3).map(|_| Op::Select(o[0], o[1], o[2]))?,
            "sum" => need(1).map(|_| Op::Reduce(Red::Sum, o[0], 0, SumOrder::Sequential))?,
            "reduce_max" => need(1).map(|_| Op::Reduce(Red::Max, o[0], 0, SumOrder::Sequential))?,
            "gather" => need(2).map(|_| Op::Gather(o[0], o[1]))?,
            "slice" => {
                need(1)?;
                Op::Slice(o[0], num("axis")?, num("start")?, num("len")?)
            }
            k => return Err(invalid(format!("unknown op {k:?}"))),
        })
        .and_then(|op| match op {
            Op::Reduce(r, x, ..) => {
                let q = match p.get("order") {
                    None => SumOrder::Sequential,
                    Some(o) => SumOrder::parse(o)
                        .filter(|q| *q != SumOrder::Sequential)
                        .ok_or_else(|| invalid(format!("{name}: order {o:?}")))?,
                };
                Ok(Op::Reduce(r, x, num("axis")?, q))
            }
            op => Ok(op),
        })
    }
}

/// How an operand of an elementwise op lines up with its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bcast {
    Same,
    Scalar,
    /// The result's leading axes.
    Prefix,
    /// The result's trailing axes.
    Suffix,
}

/// How `x` lines up with a result of shape `out` (None: it does not, or
/// ambiguously).
pub fn bcast(out: &[Dim], x: &[Dim]) -> Option<Bcast> {
    if x == out {
        return Some(Bcast::Same);
    }
    if x.is_empty() {
        return Some(Bcast::Scalar);
    }
    if x.len() >= out.len() {
        return None;
    }
    let pre = out[..x.len()] == *x;
    let suf = out[out.len() - x.len()..] == *x;
    match (pre, suf) {
        (true, false) => Some(Bcast::Prefix),
        (false, true) => Some(Bcast::Suffix),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub op: Op,
    pub dtype: DType,
    pub dims: Vec<Dim>,
    hash: [u8; 32],
}

/// A graph of pure ops with named outputs.
#[derive(Clone, Debug, Default)]
pub struct OpGraph {
    nodes: Vec<Node>,
    intern: HashMap<Op, NodeId>,
    names: HashMap<String, NodeId>,
    outputs: Vec<(String, NodeId)>,
}

pub(crate) fn invalid(msg: impl Into<String>) -> LowerError {
    LowerError::Invalid(msg.into())
}

fn ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const MAX_RANK: usize = 4;

impl OpGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Outputs, by name.
    pub fn outputs(&self) -> &[(String, NodeId)] {
        &self.outputs
    }

    fn get(&self, id: NodeId) -> Result<&Node, LowerError> {
        self.nodes
            .get(id)
            .ok_or_else(|| invalid(format!("no node {id}")))
    }

    /// The result's shape over elementwise operands.
    fn elementwise(&self, ops: &[NodeId]) -> Result<Vec<Dim>, LowerError> {
        let mut out: &[Dim] = &[];
        for &o in ops {
            let d = &self.get(o)?.dims;
            if d.len() > out.len() {
                out = d;
            }
        }
        for &o in ops {
            if bcast(out, &self.get(o)?.dims).is_none() {
                return Err(LowerError::Shape(format!(
                    "{:?} does not broadcast to {out:?}",
                    self.nodes[o].dims
                )));
            }
        }
        Ok(out.to_vec())
    }

    fn infer(&self, op: &Op) -> Result<(DType, Vec<Dim>), LowerError> {
        let ty = |id: NodeId| self.get(id).map(|n| n.dtype);
        let shape = |m: String| LowerError::Shape(m);
        Ok(match op {
            Op::Input { name, dtype, dims } => {
                if !ident(name) {
                    return Err(invalid(format!("input name {name:?}")));
                }
                if *dtype == DType::Bool {
                    return Err(invalid("a boolean input"));
                }
                if dims.len() > MAX_RANK {
                    return Err(shape(format!("{name}: rank {}", dims.len())));
                }
                for d in dims {
                    match d {
                        Dim::Sym(s) if !ident(s) => return Err(invalid(format!("size {s:?}"))),
                        Dim::Lit(0) => return Err(shape(format!("{name}: a size of 0"))),
                        _ => {}
                    }
                }
                if let Some(&other) = self.names.get(name)
                    && self.nodes[other].op != *op
                {
                    return Err(invalid(format!("two inputs named {name}")));
                }
                (*dtype, dims.clone())
            }
            Op::ConstF(_) => (DType::F32, vec![]),
            Op::ConstI(_) => (DType::I32, vec![]),
            Op::Unary(u, x) => {
                let t = ty(*x)?;
                let ok = match u {
                    Un::ToF32 => t != DType::F32,
                    _ => t == DType::F32,
                };
                if !ok {
                    return Err(invalid(format!("{u:?} of {}", t.name())));
                }
                (DType::F32, self.nodes[*x].dims.clone())
            }
            Op::Binary(b, x, y) => {
                if ty(*x)? != DType::F32 || ty(*y)? != DType::F32 {
                    return Err(invalid(format!("{b:?} takes f32")));
                }
                (DType::F32, self.elementwise(&[*x, *y])?)
            }
            Op::Compare(c, x, y) => {
                let t = ty(*x)?;
                if t != ty(*y)? || t == DType::Bool {
                    return Err(invalid(format!(
                        "{c:?} of {} and {}",
                        t.name(),
                        ty(*y)?.name()
                    )));
                }
                (DType::Bool, self.elementwise(&[*x, *y])?)
            }
            Op::Select(c, x, y) => {
                let t = ty(*x)?;
                if ty(*c)? != DType::Bool || t != ty(*y)? || t == DType::Bool {
                    return Err(invalid("select takes a boolean and two values of one type"));
                }
                (t, self.elementwise(&[*c, *x, *y])?)
            }
            Op::Reduce(r, x, axis, q) => {
                if *r == Red::Max && *q != SumOrder::Sequential {
                    return Err(invalid("a max has no order"));
                }
                let n = self.get(*x)?;
                if n.dtype != DType::F32 {
                    return Err(invalid(format!("{r:?} of {}", n.dtype.name())));
                }
                if *axis >= n.dims.len() {
                    return Err(shape(format!("{r:?} over axis {axis} of {:?}", n.dims)));
                }
                let mut d = n.dims.clone();
                d.remove(*axis);
                (DType::F32, d)
            }
            Op::Gather(t, ids) => {
                let (tn, idn) = (self.get(*t)?, self.get(*ids)?);
                if idn.dtype != DType::I32 || tn.dtype == DType::Bool || tn.dims.is_empty() {
                    return Err(invalid("gather takes a table and i32 ids"));
                }
                let mut d = idn.dims.clone();
                d.extend_from_slice(&tn.dims[1..]);
                if d.len() > MAX_RANK {
                    return Err(shape(format!("gather: rank {}", d.len())));
                }
                (tn.dtype, d)
            }
            Op::Slice(x, axis, start, len) => {
                let n = self.get(*x)?;
                if *axis >= n.dims.len() || *len == 0 {
                    return Err(shape(format!("slice of {:?} at axis {axis}", n.dims)));
                }
                if let Dim::Lit(size) = n.dims[*axis]
                    && start + len > size
                {
                    return Err(shape(format!("slice {start}+{len} of {size}")));
                }
                let mut d = n.dims.clone();
                d[*axis] = Dim::Lit(*len);
                (n.dtype, d)
            }
        })
    }

    /// Add an op (checked; the same op on the same operands is the same
    /// node).
    pub fn add(&mut self, op: Op) -> Result<NodeId, LowerError> {
        if let Some(&id) = self.intern.get(&op) {
            return Ok(id);
        }
        let (dtype, dims) = self.infer(&op)?;
        let (name, params) = op.text();
        let mut h = blake3::Hasher::new();
        h.update(b"ikam-op/1\0");
        for part in [name.as_bytes(), params.as_bytes()] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part);
        }
        for o in op.operands() {
            h.update(&self.nodes[o].hash);
        }
        let id = self.nodes.len();
        if let Op::Input { name, .. } = &op {
            self.names.insert(name.clone(), id);
        }
        self.nodes.push(Node {
            op: op.clone(),
            dtype,
            dims,
            hash: *h.finalize().as_bytes(),
        });
        self.intern.insert(op, id);
        Ok(id)
    }

    pub fn input(&mut self, name: &str, dtype: DType, d: &str) -> Result<NodeId, LowerError> {
        self.add(Op::Input {
            name: name.into(),
            dtype,
            dims: dims(d),
        })
    }

    pub fn constf(&mut self, v: f32) -> NodeId {
        self.add(Op::ConstF(v.to_bits())).unwrap()
    }

    pub fn consti(&mut self, v: i32) -> NodeId {
        self.add(Op::ConstI(v)).unwrap()
    }

    pub fn unary(&mut self, u: Un, x: NodeId) -> Result<NodeId, LowerError> {
        self.add(Op::Unary(u, x))
    }

    pub fn binary(&mut self, b: Bin, x: NodeId, y: NodeId) -> Result<NodeId, LowerError> {
        self.add(Op::Binary(b, x, y))
    }

    pub fn compare(&mut self, c: Cmp, x: NodeId, y: NodeId) -> Result<NodeId, LowerError> {
        self.add(Op::Compare(c, x, y))
    }

    pub fn select(&mut self, c: NodeId, x: NodeId, y: NodeId) -> Result<NodeId, LowerError> {
        self.add(Op::Select(c, x, y))
    }

    pub fn reduce(&mut self, r: Red, x: NodeId, axis: usize) -> Result<NodeId, LowerError> {
        self.add(Op::Reduce(r, x, axis, SumOrder::Sequential))
    }

    /// A sum over `axis` in order `q` (E469).
    pub fn sum_in(&mut self, q: SumOrder, x: NodeId, axis: usize) -> Result<NodeId, LowerError> {
        self.add(Op::Reduce(Red::Sum, x, axis, q))
    }

    pub fn gather(&mut self, table: NodeId, ids: NodeId) -> Result<NodeId, LowerError> {
        self.add(Op::Gather(table, ids))
    }

    pub fn slice(
        &mut self,
        x: NodeId,
        axis: usize,
        start: usize,
        len: usize,
    ) -> Result<NodeId, LowerError> {
        self.add(Op::Slice(x, axis, start, len))
    }

    /// Name a node as an output (an f32 or i32 value of rank 1 or more).
    pub fn output(&mut self, name: &str, id: NodeId) -> Result<(), LowerError> {
        let n = self.get(id)?;
        if !ident(name) || self.outputs.iter().any(|(o, _)| o == name) {
            return Err(invalid(format!("output name {name:?}")));
        }
        if n.dtype == DType::Bool || n.dims.is_empty() {
            return Err(invalid(format!("output {name}: a boolean or a scalar")));
        }
        self.outputs.push((name.into(), id));
        self.outputs.sort();
        Ok(())
    }

    /// Which nodes the outputs need.
    pub fn reachable(&self) -> Vec<bool> {
        let mut seen = vec![false; self.nodes.len()];
        let mut stack: Vec<NodeId> = self.outputs.iter().map(|o| o.1).collect();
        while let Some(n) = stack.pop() {
            if !std::mem::replace(&mut seen[n], true) {
                stack.extend(self.nodes[n].op.operands());
            }
        }
        seen
    }

    /// The inputs the outputs need, by name.
    pub fn inputs(&self) -> Vec<NodeId> {
        let seen = self.reachable();
        let mut v: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&i| seen[i] && matches!(self.nodes[i].op, Op::Input { .. }))
            .collect();
        v.sort_by(|&a, &b| self.input_name(a).cmp(self.input_name(b)));
        v
    }

    pub fn input_name(&self, id: NodeId) -> &str {
        match &self.nodes[id].op {
            Op::Input { name, .. } => name,
            _ => "",
        }
    }

    /// True when every op it needs is correctly rounded, so its bits are
    /// the same on any IEEE platform (no `exp` or `log`).
    pub fn exact(&self) -> bool {
        let seen = self.reachable();
        !self
            .nodes
            .iter()
            .enumerate()
            .any(|(i, n)| seen[i] && matches!(n.op, Op::Unary(Un::Exp, _) | Op::Unary(Un::Log, _)))
    }

    /// The graph's id (hex): a BLAKE3 over its outputs' names and the
    /// structural hashes of their nodes, so it does not depend on the order
    /// the graph was built in or how it is stored.
    pub fn id(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"ikam-opgraph/1\0");
        for (name, n) in &self.outputs {
            h.update(&(name.len() as u64).to_le_bytes());
            h.update(name.as_bytes());
            h.update(&self.nodes[*n].hash);
        }
        h.finalize().to_hex().to_string()
    }

    /// Rebuild with `f` applied to every node the outputs need, in order:
    /// `f(graph so far, node, its operands in the new graph)` gives the new
    /// node.
    pub fn rebuild(
        &self,
        mut f: impl FnMut(&mut OpGraph, &Node, &[NodeId]) -> Result<NodeId, LowerError>,
    ) -> Result<OpGraph, LowerError> {
        let seen = self.reachable();
        let mut map = vec![usize::MAX; self.nodes.len()];
        let mut g = OpGraph::new();
        for (i, n) in self.nodes.iter().enumerate() {
            if seen[i] {
                let o: Vec<NodeId> = n.op.operands().iter().map(|&o| map[o]).collect();
                map[i] = f(&mut g, n, &o)?;
            }
        }
        for (name, n) in &self.outputs {
            g.output(name, map[*n])?;
        }
        Ok(g)
    }

    /// The same node with new operands, in this graph.
    pub fn readd(&mut self, n: &Node, operands: &[NodeId]) -> Result<NodeId, LowerError> {
        self.add(n.op.with_operands(operands))
    }

    /// The graph as ikam graph nodes: `NNN op` with its parameters inline
    /// and edges `a`, `b`, `c` to its operands, and `out NAME` with an edge
    /// `of` to the node it names.
    pub fn spec(&self) -> Vec<GNode> {
        let seen = self.reachable();
        let mut label = vec![String::new(); self.nodes.len()];
        let mut out = Vec::new();
        let mut k = 0;
        for (i, n) in self.nodes.iter().enumerate() {
            if !seen[i] {
                continue;
            }
            let (name, params) = n.op.text();
            label[i] = format!("{k:03} {name}");
            k += 1;
            let edges =
                n.op.operands()
                    .iter()
                    .zip(["a", "b", "c"])
                    .map(|(&o, e)| Edge {
                        to: node_key(&label[o]),
                        label: e.into(),
                    })
                    .collect();
            out.push(GNode {
                label: label[i].clone(),
                target: Target::Inline(params.into_bytes()),
                edges,
            });
        }
        for (name, n) in &self.outputs {
            out.push(GNode {
                label: format!("out {name}"),
                target: Target::Inline(Vec::new()),
                edges: vec![Edge {
                    to: node_key(&label[*n]),
                    label: "of".into(),
                }],
            });
        }
        out
    }

    /// A graph from its spec (every op checked again).
    pub fn from_spec(nodes: &[GNode]) -> Result<OpGraph, LowerError> {
        let mut nodes: Vec<&GNode> = nodes.iter().collect();
        nodes.sort_by(|a, b| a.label.cmp(&b.label));
        let mut by_key: HashMap<[u8; 8], NodeId> = HashMap::new();
        let mut g = OpGraph::new();
        let text = |n: &GNode| match &n.target {
            Target::Inline(b) => String::from_utf8(b.clone()).map_err(|_| invalid("params")),
            _ => Err(invalid(format!("{}: no parameters", n.label))),
        };
        for n in nodes.iter().filter(|n| !n.label.starts_with("out ")) {
            let (_, name) = n
                .label
                .split_once(' ')
                .ok_or_else(|| invalid(format!("label {:?}", n.label)))?;
            // A repo stores a node's edges sorted (by target, then label),
            // so the operands' order is the labels'.
            let mut edges: Vec<&Edge> = n.edges.iter().collect();
            edges.sort_by(|a, b| a.label.cmp(&b.label));
            if edges.len() > 3 {
                return Err(invalid(format!("{}: {} edges", n.label, edges.len())));
            }
            let mut o = Vec::new();
            for (e, want) in edges.into_iter().zip(["a", "b", "c"]) {
                if e.label != want {
                    return Err(invalid(format!("{}: edge {:?}", n.label, e.label)));
                }
                // Operands come before the node: a cycle cannot be built.
                o.push(
                    *by_key
                        .get(&e.to)
                        .ok_or_else(|| invalid(format!("{}: operand not found", n.label)))?,
                );
            }
            let id = g.add(Op::parse(name, &text(n)?, &o)?)?;
            if g.nodes[id].op.text().1 != text(n)? {
                return Err(invalid(format!("{}: parameters not canonical", n.label)));
            }
            by_key.insert(node_key(&n.label), id);
        }
        for n in nodes.iter().filter(|n| n.label.starts_with("out ")) {
            let [e] = n.edges.as_slice() else {
                return Err(invalid(format!("{}: one edge", n.label)));
            };
            let id = *by_key
                .get(&e.to)
                .filter(|_| e.label == "of")
                .ok_or_else(|| invalid(format!("{}: node not found", n.label)))?;
            g.output(&n.label[4..], id)?;
        }
        Ok(g)
    }
}
