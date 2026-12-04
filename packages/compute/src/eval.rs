//! Evaluation in memory: each op over tensors with pinned arithmetic, so
//! the same graph and inputs give the same bits everywhere.
//!
//! [`Arith::Host`] (E442) is another arithmetic for the same graph, a
//! stand-in for another platform or build: the host's math library,
//! fused multiply-add and sums reordered into 8 lanes. It exists to
//! measure and check bounds on nondeterminism; `eval` and `eval_all`
//! stay pinned.

use std::collections::BTreeMap;

use crate::ir::{Graph, Op};
use crate::pinned::{self, canon};
use crate::{Error, Tensor};

/// Inputs by name.
pub type Env = BTreeMap<String, Tensor>;

/// Float arithmetic for an evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Arith {
    /// The pinned rules (`pinned`): the same bits on every platform.
    #[default]
    Pinned,
    /// A stand-in for another platform or build (E409's modes at once):
    /// `exp`, `ln`, `sin`, `cos`, `tanh` and `sqrt` from the host's math
    /// library (`f64` methods, not `libm`), every multiply-add in a
    /// matrix product fused (`dot_host`), and sums kept in 8 lanes added
    /// pairwise at the end (`sum_lanes8`), as a vectorized build reorders
    /// them. NaN stays canonical.
    Host,
}

/// Every node's value.
pub fn eval_all(g: &Graph, env: &Env) -> Result<Vec<Tensor>, Error> {
    eval_all_with(g, env, Arith::Pinned)
}

/// Every node's value with the given arithmetic.
pub fn eval_all_with(g: &Graph, env: &Env, arith: Arith) -> Result<Vec<Tensor>, Error> {
    let mut vals: Vec<Tensor> = Vec::with_capacity(g.nodes.len());
    for (i, n) in g.nodes.iter().enumerate() {
        let v = with_args(&n.args, |a| Some(&vals[a]), |args| apply_with(&n.op, args, env, arith))
            .expect("every argument is computed before its node")
            .map_err(|e| shape_at(i, e))?;
        vals.push(v);
    }
    Ok(vals)
}

fn shape_at(i: usize, e: Error) -> Error {
    match e {
        Error::Shape(m) => Error::Shape(format!("node {i}: {m}")),
        e => e,
    }
}

/// Each node's last reader: the last node that reads its value, the node
/// itself when none does, or `usize::MAX` for the graph's outputs and the
/// nodes in `keep` (E680; the `last` of [`eval_kept`]).
pub fn last_readers(g: &Graph, keep: &[usize]) -> Vec<usize> {
    let mut last: Vec<usize> = (0..g.nodes.len()).collect();
    for (i, n) in g.nodes.iter().enumerate() {
        for a in &n.args {
            last[*a] = i;
        }
    }
    for k in g.outputs.iter().chain(keep) {
        last[*k] = usize::MAX;
    }
    last
}

/// The values of the nodes whose last reader (`last`, from
/// [`last_readers`]) is `usize::MAX`, the graph's outputs among them;
/// every other value is dropped once the last node that reads it has run
/// (E680), so a long graph's working set stays small and its memory is
/// used again while it is hot, with the same bits as `eval_all`.
pub fn eval_kept(g: &Graph, env: &Env, arith: Arith, last: &[usize]) -> Result<Vec<Option<Tensor>>, Error> {
    let mut vals: Vec<Option<Tensor>> = (0..g.nodes.len()).map(|_| None).collect();
    let konst = |a: usize| match &g.nodes[a].op {
        Op::Const(t) => Some(t),
        _ => None,
    };
    for (i, n) in g.nodes.iter().enumerate() {
        // A constant is read from the graph where it is used, not copied,
        // unless it is kept.
        if let Op::Const(t) = &n.op {
            if last[i] == usize::MAX {
                vals[i] = Some(t.clone());
            }
            continue;
        }
        let v = with_args(&n.args, |a| vals[a].as_ref().or_else(|| konst(a)), |args| apply_with(&n.op, args, env, arith))
            .expect("every argument is computed before its node and kept until its last reader")
            .map_err(|e| shape_at(i, e))?;
        for a in &n.args {
            if last[*a] == i {
                vals[*a] = None;
            }
        }
        if last[i] != i {
            vals[i] = Some(v);
        }
    }
    Ok(vals)
}

/// `f` over the tensors `get` gives for `args`, on the stack for up to
/// three arguments (E680: no allocation a node); `None` when `get` has
/// no tensor for one of them.
pub fn with_args<'a, R>(
    args: &[usize],
    get: impl Fn(usize) -> Option<&'a Tensor>,
    f: impl FnOnce(&[&'a Tensor]) -> R,
) -> Option<R> {
    Some(match *args {
        [] => f(&[]),
        [a] => f(&[get(a)?]),
        [a, b] => f(&[get(a)?, get(b)?]),
        [a, b, c] => f(&[get(a)?, get(b)?, get(c)?]),
        _ => f(&args.iter().map(|a| get(*a)).collect::<Option<Vec<_>>>()?),
    })
}

/// The graph's outputs.
pub fn eval(g: &Graph, env: &Env) -> Result<Vec<Tensor>, Error> {
    eval_with(g, env, Arith::Pinned)
}

/// The graph's outputs with the given arithmetic.
pub fn eval_with(g: &Graph, env: &Env, arith: Arith) -> Result<Vec<Tensor>, Error> {
    let vals = eval_all_with(g, env, arith)?;
    Ok(g.outputs.iter().map(|o| vals[*o].clone()).collect())
}

/// Sum in 8 lanes (element i into lane i mod 8), the lanes added
/// pairwise: E409's `lanes8`.
pub fn sum_lanes8(xs: &[f64]) -> f64 {
    let mut l = [0.0f64; 8];
    for (i, x) in xs.iter().enumerate() {
        l[i % 8] += x;
    }
    canon(((l[0] + l[1]) + (l[2] + l[3])) + ((l[4] + l[5]) + (l[6] + l[7])))
}

/// Sum of products with every multiply-add fused: one chain for fewer
/// than 16 terms (as a scalar build with FMA), else 8 lanes of chains
/// added pairwise (a vectorized build with FMA).
pub fn dot_host(a: &[f64], b: &[f64]) -> f64 {
    if a.len() < 16 {
        let mut s = 0.0f64;
        for (x, y) in a.iter().zip(b) {
            s = x.mul_add(*y, s);
        }
        return canon(s);
    }
    let mut l = [0.0f64; 8];
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        l[i % 8] = x.mul_add(*y, l[i % 8]);
    }
    canon(((l[0] + l[1]) + (l[2] + l[3])) + ((l[4] + l[5]) + (l[6] + l[7])))
}

fn host_unary(op: &Op) -> Option<fn(f64) -> f64> {
    Some(match op {
        Op::Exp => f64::exp,
        Op::Ln => f64::ln,
        Op::Sin => f64::sin,
        Op::Cos => f64::cos,
        Op::Tanh => f64::tanh,
        Op::Sqrt => f64::sqrt,
        _ => return None,
    })
}

fn map(a: &Tensor, mut f: impl FnMut(f64) -> f64) -> Tensor {
    Tensor { shape: a.shape.clone(), data: a.data.iter().map(|x| canon(f(*x))).collect() }
}

fn zip(a: &Tensor, b: &Tensor, f: impl Fn(f64, f64) -> f64) -> Result<Tensor, Error> {
    let data: Vec<f64> = match (a.is_scalar(), b.is_scalar()) {
        (true, _) => b.data.iter().map(|y| canon(f(a.data[0], *y))).collect(),
        (_, true) => a.data.iter().map(|x| canon(f(*x, b.data[0]))).collect(),
        _ if a.shape == b.shape => a.data.iter().zip(&b.data).map(|(x, y)| canon(f(*x, *y))).collect(),
        _ => return Err(Error::Shape(format!("{:?} vs {:?}", a.shape, b.shape))),
    };
    let shape = if a.is_scalar() { b.shape.clone() } else { a.shape.clone() };
    Ok(Tensor { shape, data })
}

fn rank1(a: &Tensor) -> Result<(), Error> {
    if a.shape.len() == 1 { Ok(()) } else { Err(Error::Shape(format!("rank 1 expected, got {:?}", a.shape))) }
}

pub fn apply(op: &Op, a: &[&Tensor], env: &Env) -> Result<Tensor, Error> {
    apply_with(op, a, env, Arith::Pinned)
}

/// One op with the given arithmetic.
pub fn apply_with(op: &Op, a: &[&Tensor], env: &Env, arith: Arith) -> Result<Tensor, Error> {
    if arith == Arith::Host {
        if let Some(f) = host_unary(op) {
            return Ok(map(a[0], f));
        }
        match op {
            Op::Sum => return Ok(Tensor::scalar(sum_lanes8(&a[0].data))),
            Op::MatMul => return matmul_with(a[0], a[1], arith),
            _ => {}
        }
    }
    Ok(match op {
        Op::Input(name) => env.get(name).cloned().ok_or_else(|| Error::MissingInput(name.clone()))?,
        Op::Const(t) => t.clone(),
        Op::Add => zip(a[0], a[1], |x, y| x + y)?,
        Op::Sub => zip(a[0], a[1], |x, y| x - y)?,
        Op::Mul => zip(a[0], a[1], |x, y| x * y)?,
        Op::Div => zip(a[0], a[1], |x, y| x / y)?,
        Op::Max => zip(a[0], a[1], |x, y| if x >= y { x } else { y })?,
        Op::Gt => zip(a[0], a[1], |x, y| if x > y { 1.0 } else { 0.0 })?,
        Op::Neg => map(a[0], |x| -x),
        Op::Exp => map(a[0], pinned::exp),
        Op::Ln => map(a[0], pinned::ln),
        Op::Sin => map(a[0], pinned::sin),
        Op::Cos => map(a[0], pinned::cos),
        Op::Tanh => map(a[0], pinned::tanh),
        Op::Sqrt => map(a[0], pinned::sqrt),
        Op::Sum => Tensor::scalar(pinned::sum(&a[0].data)),
        Op::Cumsum => {
            rank1(a[0])?;
            let mut s = 0.0;
            map(a[0], |x| {
                s += x;
                s
            })
        }
        Op::RevCumsum => {
            rank1(a[0])?;
            let mut data = a[0].data.clone();
            let mut s = 0.0;
            for v in data.iter_mut().rev() {
                s += *v;
                *v = canon(s);
            }
            Tensor { shape: a[0].shape.clone(), data }
        }
        Op::Slice { start, len } => {
            rank1(a[0])?;
            let src = a[0].data.get(*start..start + len).ok_or(Error::Shape("slice outside".into()))?;
            Tensor::vector(src.to_vec())
        }
        Op::Pad { start, total } => {
            rank1(a[0])?;
            if start + a[0].data.len() > *total {
                return Err(Error::Shape("pad outside".into()));
            }
            let mut data = vec![0.0; *total];
            data[*start..start + a[0].data.len()].copy_from_slice(&a[0].data);
            Tensor::vector(data)
        }
        Op::Concat => {
            let mut data = Vec::new();
            for t in a {
                rank1(t)?;
                data.extend_from_slice(&t.data);
            }
            Tensor::vector(data)
        }
        Op::Fill { shape } => {
            if !a[0].is_scalar() {
                return Err(Error::Shape("fill takes a scalar".into()));
            }
            Tensor { shape: shape.clone(), data: vec![a[0].data[0]; shape.iter().product()] }
        }
        Op::Reshape { shape } => Tensor::new(shape.clone(), a[0].data.clone())?,
        Op::Within { .. } => a[0].clone(),
        Op::MatMul => matmul_with(a[0], a[1], Arith::Pinned)?,
        Op::Transpose => {
            let (r, c) = dims2(a[0])?;
            let mut data = vec![0.0; r * c];
            transpose_into(&a[0].data, r, c, &mut data);
            Tensor { shape: vec![c, r], data }
        }
    })
}

/// `x`, `r` rows of `c`, as `c` rows of `r` into `out`, in tiles of 16 by
/// 16 so each tile's rows stay in cache (E683; it moves bits, so any
/// order gives the same).
pub(crate) fn transpose_into(x: &[f64], r: usize, c: usize, out: &mut [f64]) {
    const T: usize = 16;
    let (x, out) = (&x[..r * c], &mut out[..r * c]);
    for i0 in (0..r).step_by(T) {
        let i1 = (i0 + T).min(r);
        for j0 in (0..c).step_by(T) {
            let j1 = (j0 + T).min(c);
            for i in i0..i1 {
                let row = &x[i * c + j0..i * c + j1];
                for (j, v) in (j0..j1).zip(row) {
                    out[j * r + i] = *v;
                }
            }
        }
    }
}

fn dims2(t: &Tensor) -> Result<(usize, usize), Error> {
    match t.shape.as_slice() {
        [r, c] => Ok((*r, *c)),
        s => Err(Error::Shape(format!("rank 2 expected, got {s:?}"))),
    }
}

/// Row by column, each dot product summed in index order (pinned) or as
/// `dot_host` (host).
fn matmul_with(a: &Tensor, b: &Tensor, arith: Arith) -> Result<Tensor, Error> {
    let (n, k) = dims2(a)?;
    let (k2, m) = dims2(b)?;
    if k != k2 {
        return Err(Error::Shape(format!("matmul {n}x{k} by {k2}x{m}")));
    }
    let mut data = vec![0.0; n * m];
    if arith == Arith::Host {
        let mut col = vec![0.0; k];
        for j in 0..m {
            for (t, c) in col.iter_mut().enumerate() {
                *c = b.data[t * m + j];
            }
            for i in 0..n {
                data[i * m + j] = dot_host(&a.data[i * k..(i + 1) * k], &col);
            }
        }
        return Ok(Tensor { shape: vec![n, m], data });
    }
    matmul_pinned(&a.data, &b.data, k, m, &mut data);
    Ok(Tensor { shape: vec![n, m], data })
}

/// `x` (rows of `k`) by `y` (`k` rows of `m`) into `out` (rows of `m`),
/// each dot product summed in index order with a rounding for each product
/// and each sum, as one at a time. Up to sixteen along a row of `y`, or
/// four rows for a last column or two, are summed at once (E682), so no sum
/// waits on the one before it and `y` is read in order, with the same bits.
pub(crate) fn matmul_pinned(x: &[f64], y: &[f64], k: usize, m: usize, out: &mut [f64]) {
    if m == 0 {
        return;
    }
    if k == 0 {
        out.fill(0.0);
        return;
    }
    let wide = m - m % 4;
    for (row, out) in x.chunks_exact(k).zip(out.chunks_exact_mut(m)) {
        let mut j = 0;
        while j + 16 <= m {
            cols::<16>(row, y, m, j, out);
            j += 16;
        }
        if j + 8 <= m {
            cols::<8>(row, y, m, j, out);
            j += 8;
        }
        if j + 4 <= m {
            cols::<4>(row, y, m, j, out);
        }
    }
    let n = x.len() / k;
    for c in wide..m {
        for r0 in (0..n).step_by(4) {
            let rows = 4.min(n - r0);
            let mut s = [0.0; 4];
            for t in 0..k {
                let b = y[t * m + c];
                for (r, sq) in s.iter_mut().enumerate().take(rows) {
                    *sq += x[(r0 + r) * k + t] * b;
                }
            }
            for (r, sq) in s.into_iter().enumerate().take(rows) {
                out[(r0 + r) * m + c] = canon(sq);
            }
        }
    }
}

/// One row of `x` by columns `j..j + W` of `y`, each summed in index order.
#[inline(always)]
fn cols<const W: usize>(row: &[f64], y: &[f64], m: usize, j: usize, out: &mut [f64]) {
    let mut s = [0.0; W];
    for (t, a) in row.iter().enumerate() {
        for (sq, b) in s.iter_mut().zip(&y[t * m + j..t * m + j + W]) {
            *sq += a * b;
        }
    }
    for (o, sq) in out[j..j + W].iter_mut().zip(s) {
        *o = canon(sq);
    }
}
