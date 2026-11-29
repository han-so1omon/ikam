//! The reference evaluator (E468): every node materialized, op by op, in
//! the reference order (see [`super::ir`]). A compiled kernel for a graph
//! must give these bits.

use std::collections::HashMap;

use super::LowerError;
use super::ir::{Bcast, Bin, Cmp, DType, Dim, NodeId, Op, OpGraph, Red, Un, bcast};

/// Borrowed input data.
#[derive(Clone, Copy, Debug)]
pub enum View<'a> {
    F32(&'a [f32]),
    I32(&'a [i32]),
}

/// An input: its sizes and data (row-major).
#[derive(Clone, Debug)]
pub struct ArrayRef<'a> {
    pub dims: Vec<usize>,
    pub data: View<'a>,
}

impl<'a> ArrayRef<'a> {
    pub fn f32(dims: &[usize], data: &'a [f32]) -> Self {
        ArrayRef {
            dims: dims.to_vec(),
            data: View::F32(data),
        }
    }
    pub fn i32(dims: &[usize], data: &'a [i32]) -> Self {
        ArrayRef {
            dims: dims.to_vec(),
            data: View::I32(data),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    F32(Vec<f32>),
    I32(Vec<i32>),
    Bool(Vec<bool>),
}

/// An owned result.
#[derive(Clone, Debug, PartialEq)]
pub struct Array {
    pub dims: Vec<usize>,
    pub data: Data,
}

impl Array {
    pub fn f32s(&self) -> Option<&[f32]> {
        match &self.data {
            Data::F32(v) => Some(v),
            _ => None,
        }
    }
}

pub type Inputs<'a> = HashMap<&'a str, ArrayRef<'a>>;

/// The sizes of `dims` under `b`.
pub fn sizes(dims: &[Dim], b: &HashMap<String, usize>) -> Vec<usize> {
    dims.iter()
        .map(|d| match d {
            Dim::Lit(n) => *n,
            Dim::Sym(s) => b[s],
        })
        .collect()
}

/// Bind every named size from the inputs, and check each input's type and
/// length, every fixed size and every slice's bounds.
pub fn bind(g: &OpGraph, inputs: &Inputs) -> Result<HashMap<String, usize>, LowerError> {
    let shape = LowerError::Shape;
    let mut b = HashMap::new();
    for id in g.inputs() {
        let Op::Input { name, dtype, dims } = &g.node(id).op else {
            continue;
        };
        let a = inputs
            .get(name.as_str())
            .ok_or_else(|| shape(format!("no input {name}")))?;
        let len = match (dtype, a.data) {
            (DType::F32, View::F32(v)) => v.len(),
            (DType::I32, View::I32(v)) => v.len(),
            _ => return Err(shape(format!("{name}: not {}", dtype.name()))),
        };
        if a.dims.len() != dims.len() || a.dims.iter().product::<usize>() != len {
            return Err(shape(format!("{name}: {:?} for {dims:?}", a.dims)));
        }
        for (d, &n) in dims.iter().zip(&a.dims) {
            match d {
                Dim::Lit(m) if *m != n => return Err(shape(format!("{name}: {n} for {m}"))),
                Dim::Sym(s) => match b.insert(s.clone(), n) {
                    Some(m) if m != n => return Err(shape(format!("{s}: {m} and {n}"))),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    let seen = g.reachable();
    for (i, n) in g.nodes().iter().enumerate() {
        if let (true, Op::Slice(x, axis, start, len)) = (seen[i], &n.op) {
            let size = sizes(&g.node(*x).dims, &b)[*axis];
            if start + len > size {
                return Err(shape(format!("slice {start}+{len} of {size}")));
            }
        }
    }
    Ok(b)
}

fn strides(d: &[usize]) -> Vec<usize> {
    let mut s = vec![1; d.len()];
    for i in (0..d.len().saturating_sub(1)).rev() {
        s[i] = s[i + 1] * d[i + 1];
    }
    s
}

/// Flat index of an operand at the result's multi-index `idx`.
fn at(m: Bcast, idx: &[usize], xs: &[usize]) -> usize {
    let idx = match m {
        Bcast::Scalar => &idx[..0],
        Bcast::Same | Bcast::Prefix => &idx[..xs.len()],
        Bcast::Suffix => &idx[idx.len() - xs.len()..],
    };
    idx.iter().zip(xs).map(|(i, s)| i * s).sum()
}

/// Call `f` with every multi-index of `d`, in row-major order.
fn walk(d: &[usize], mut f: impl FnMut(&[usize])) {
    if d.contains(&0) {
        return;
    }
    let mut idx = vec![0; d.len()];
    loop {
        f(&idx);
        let mut k = d.len();
        loop {
            if k == 0 {
                return;
            }
            k -= 1;
            idx[k] += 1;
            if idx[k] < d[k] {
                break;
            }
            idx[k] = 0;
        }
    }
}

enum Val<'a> {
    F32(std::borrow::Cow<'a, [f32]>),
    I32(std::borrow::Cow<'a, [i32]>),
    Bool(Vec<bool>),
}

impl Val<'_> {
    fn f(&self) -> &[f32] {
        match self {
            Val::F32(v) => v,
            _ => unreachable!("checked when the graph was built"),
        }
    }
    fn i(&self) -> &[i32] {
        match self {
            Val::I32(v) => v,
            _ => unreachable!("checked when the graph was built"),
        }
    }
    fn b(&self) -> &[bool] {
        match self {
            Val::Bool(v) => v,
            _ => unreachable!("checked when the graph was built"),
        }
    }
}

pub(crate) fn max(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

pub(crate) fn min(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

fn cmp<T: PartialOrd>(c: Cmp, a: T, b: T) -> bool {
    match c {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::Lt => a < b,
        Cmp::Le => a <= b,
        Cmp::Gt => a > b,
        Cmp::Ge => a >= b,
    }
}

/// Run `g` on `inputs`: every output, by name.
pub fn eval(g: &OpGraph, inputs: &Inputs) -> Result<HashMap<String, Array>, LowerError> {
    let b = bind(g, inputs)?;
    let seen = g.reachable();
    let mut vals: Vec<Option<Val>> = (0..g.nodes().len()).map(|_| None).collect();
    for (i, n) in g.nodes().iter().enumerate() {
        if !seen[i] {
            continue;
        }
        let od = sizes(&n.dims, &b);
        let total: usize = od.iter().product();
        let get = |o: NodeId| vals[o].as_ref().unwrap();
        let operand = |o: NodeId| {
            let m = bcast(&n.dims, &g.node(o).dims).unwrap();
            (m, strides(&sizes(&g.node(o).dims, &b)))
        };
        let v = match &n.op {
            Op::Input { name, .. } => match inputs[name.as_str()].data {
                View::F32(v) => Val::F32(v.into()),
                View::I32(v) => Val::I32(v.into()),
            },
            Op::ConstF(bits) => Val::F32(vec![f32::from_bits(*bits)].into()),
            Op::ConstI(v) => Val::I32(vec![*v].into()),
            Op::Unary(u, x) => {
                let xv = get(*x);
                Val::F32(match (u, xv) {
                    (Un::ToF32, Val::I32(v)) => v.iter().map(|&a| a as f32).collect(),
                    (Un::ToF32, Val::Bool(v)) => v.iter().map(|&a| a as u8 as f32).collect(),
                    _ => xv
                        .f()
                        .iter()
                        .map(|&a| match u {
                            Un::Neg => -a,
                            Un::Abs => a.abs(),
                            Un::Sqrt => a.sqrt(),
                            Un::Exp => a.exp(),
                            Un::Log => a.ln(),
                            Un::ToF32 => unreachable!(),
                        })
                        .collect(),
                })
            }
            Op::Binary(op, x, y) => {
                let ((mx, sx), (my, sy)) = (operand(*x), operand(*y));
                let (xv, yv) = (get(*x).f(), get(*y).f());
                let mut out = Vec::with_capacity(total);
                walk(&od, |idx| {
                    let (a, c) = (xv[at(mx, idx, &sx)], yv[at(my, idx, &sy)]);
                    out.push(match op {
                        Bin::Add => a + c,
                        Bin::Sub => a - c,
                        Bin::Mul => a * c,
                        Bin::Div => a / c,
                        Bin::Max => max(a, c),
                        Bin::Min => min(a, c),
                    });
                });
                Val::F32(out.into())
            }
            Op::Compare(c, x, y) => {
                let ((mx, sx), (my, sy)) = (operand(*x), operand(*y));
                let mut out = Vec::with_capacity(total);
                match (get(*x), get(*y)) {
                    (Val::F32(xv), Val::F32(yv)) => walk(&od, |idx| {
                        out.push(cmp(*c, xv[at(mx, idx, &sx)], yv[at(my, idx, &sy)]))
                    }),
                    (xv, yv) => {
                        let (xv, yv) = (xv.i(), yv.i());
                        walk(&od, |idx| {
                            out.push(cmp(*c, xv[at(mx, idx, &sx)], yv[at(my, idx, &sy)]))
                        })
                    }
                }
                Val::Bool(out)
            }
            Op::Select(c, x, y) => {
                let ((mc, sc), (mx, sx), (my, sy)) = (operand(*c), operand(*x), operand(*y));
                let cv = get(*c).b();
                match (get(*x), get(*y)) {
                    (Val::F32(xv), Val::F32(yv)) => {
                        let mut out = Vec::with_capacity(total);
                        walk(&od, |idx| {
                            out.push(if cv[at(mc, idx, &sc)] {
                                xv[at(mx, idx, &sx)]
                            } else {
                                yv[at(my, idx, &sy)]
                            })
                        });
                        Val::F32(out.into())
                    }
                    (xv, yv) => {
                        let (xv, yv) = (xv.i(), yv.i());
                        let mut out = Vec::with_capacity(total);
                        walk(&od, |idx| {
                            out.push(if cv[at(mc, idx, &sc)] {
                                xv[at(mx, idx, &sx)]
                            } else {
                                yv[at(my, idx, &sy)]
                            })
                        });
                        Val::I32(out.into())
                    }
                }
            }
            Op::Reduce(r, x, axis) => {
                let xd = sizes(&g.node(*x).dims, &b);
                let xs = strides(&xd);
                let xv = get(*x).f();
                let mut out = Vec::with_capacity(total);
                walk(&od, |idx| {
                    let base: usize = idx
                        .iter()
                        .enumerate()
                        .map(|(k, &i)| i * xs[if k < *axis { k } else { k + 1 }])
                        .sum();
                    let mut acc = match r {
                        Red::Sum => 0.0f32,
                        Red::Max => f32::NEG_INFINITY,
                    };
                    for j in 0..xd[*axis] {
                        let v = xv[base + j * xs[*axis]];
                        acc = match r {
                            Red::Sum => acc + v,
                            Red::Max => {
                                if v > acc {
                                    v
                                } else {
                                    acc
                                }
                            }
                        };
                    }
                    out.push(acc);
                });
                Val::F32(out.into())
            }
            Op::Gather(t, ids) => {
                let td = sizes(&g.node(*t).dims, &b);
                let ts = strides(&td);
                let ir = g.node(*ids).dims.len();
                let is = strides(&sizes(&g.node(*ids).dims, &b));
                let iv = get(*ids).i();
                let mut flat = Vec::with_capacity(total);
                let mut bad = None;
                walk(&od, |idx| {
                    let id = iv[idx[..ir].iter().zip(&is).map(|(i, s)| i * s).sum::<usize>()];
                    if id < 0 || id as usize >= td[0] {
                        bad.get_or_insert(id);
                        flat.push(0);
                        return;
                    }
                    let rest: usize = idx[ir..].iter().zip(&ts[1..]).map(|(i, s)| i * s).sum();
                    flat.push(id as usize * ts[0] + rest);
                });
                if let Some(id) = bad {
                    return Err(LowerError::Shape(format!("gather: id {id} of {}", td[0])));
                }
                match get(*t) {
                    Val::F32(tv) => Val::F32(flat.iter().map(|&k| tv[k]).collect()),
                    tv => Val::I32(flat.iter().map(|&k| tv.i()[k]).collect()),
                }
            }
            Op::Slice(x, axis, start, _) => {
                let xs = strides(&sizes(&g.node(*x).dims, &b));
                let mut flat = Vec::with_capacity(total);
                walk(&od, |idx| {
                    let k: usize = idx.iter().zip(&xs).map(|(i, s)| i * s).sum();
                    flat.push(k + start * xs[*axis]);
                });
                match get(*x) {
                    Val::F32(v) => Val::F32(flat.iter().map(|&k| v[k]).collect()),
                    Val::I32(v) => Val::I32(flat.iter().map(|&k| v[k]).collect()),
                    Val::Bool(v) => Val::Bool(flat.iter().map(|&k| v[k]).collect()),
                }
            }
        };
        vals[i] = Some(v);
    }
    let mut out = HashMap::new();
    for (name, id) in g.outputs() {
        let dims = sizes(&g.node(*id).dims, &b);
        let data = match vals[*id].as_ref().unwrap() {
            Val::F32(v) => Data::F32(v.to_vec()),
            Val::I32(v) => Data::I32(v.to_vec()),
            Val::Bool(v) => Data::Bool(v.clone()),
        };
        out.insert(name.clone(), Array { dims, data });
    }
    Ok(out)
}
