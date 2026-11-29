//! Op graphs for the chains E468 lowers: the embedder's masked mean pool
//! and L2 in the plain loop's order (the pieces the embed graph's
//! sequential stages lower to), and a cosine score with a softmax.

use super::LowerError;
use super::ir::{Bin, Cmp, DType, NodeId, OpGraph, Red, Un};
use crate::sum_order::SumOrder;

/// The mean over axis 1 of `x` `[N, L, ..]`, of the positions where
/// `mask` `[N, L]` is not 0, divided by the count (at least 1): E464's
/// plain loop, which adds each kept token's row in order from `+0.0`.
/// Adding `+0.0` for a masked position is the same as skipping it, since
/// a running sum from `+0.0` is never `-0.0`.
pub fn masked_mean(g: &mut OpGraph, x: NodeId, mask: NodeId) -> Result<NodeId, LowerError> {
    masked_mean_in(g, x, mask, SumOrder::Sequential)
}

/// [`masked_mean`] with the sum in order `q` (E469); a masked position is
/// `+0.0` in that order, as in [`crate::embed_graph::OrderedMean`]. The count
/// is a sum of ones, exact in any order.
pub fn masked_mean_in(
    g: &mut OpGraph,
    x: NodeId,
    mask: NodeId,
    q: SumOrder,
) -> Result<NodeId, LowerError> {
    let zero_i = g.consti(0);
    let (zero, one) = (g.constf(0.0), g.constf(1.0));
    let kept = g.compare(Cmp::Ne, mask, zero_i)?;
    let xs = g.select(kept, x, zero)?;
    let sum = g.sum_in(q, xs, 1)?;
    let ones = g.select(kept, one, zero)?;
    let count = g.reduce(Red::Sum, ones, 1)?;
    let count = g.binary(Bin::Max, count, one)?;
    g.binary(Bin::Div, sum, count)
}

/// `v / |v|` along the last axis, when `|v| > 0` (else `v`): E464's plain
/// loop (sum of squares in order, a square root, a division).
pub fn l2(g: &mut OpGraph, v: NodeId) -> Result<NodeId, LowerError> {
    l2_in(g, v, SumOrder::Sequential)
}

/// [`l2`] with the sum of squares in order `q` (E469).
pub fn l2_in(g: &mut OpGraph, v: NodeId, q: SumOrder) -> Result<NodeId, LowerError> {
    let last = g.node(v).dims.len() - 1;
    let sq = g.binary(Bin::Mul, v, v)?;
    let ss = g.sum_in(q, sq, last)?;
    let norm = g.unary(Un::Sqrt, ss)?;
    let zero = g.constf(0.0);
    let pos = g.compare(Cmp::Gt, norm, zero)?;
    let div = g.binary(Bin::Div, v, norm)?;
    g.select(pos, div, v)
}

/// The whole embedder chain of a WordLlama-style graph: `table[ids]`,
/// masked mean, the first `width` dims, L2. Inputs `ids`, `mask` (i32
/// `[N, L]`) and `table` (f32 `[V, D]`); output `vectors` `[N, width]`.
pub fn mean_l2(dims: usize, width: usize) -> Result<OpGraph, LowerError> {
    mean_l2_in(dims, width, SumOrder::Sequential)
}

/// [`mean_l2`] with both sums in order `q` (E469).
pub fn mean_l2_in(dims: usize, width: usize, q: SumOrder) -> Result<OpGraph, LowerError> {
    let mut g = OpGraph::new();
    let ids = g.input("ids", DType::I32, "N,L")?;
    let mask = g.input("mask", DType::I32, "N,L")?;
    let table = g.input("table", DType::F32, &format!("V,{dims}"))?;
    let x = g.gather(table, ids)?;
    let mean = masked_mean_in(&mut g, x, mask, q)?;
    let cut = if width < dims {
        g.slice(mean, 1, 0, width)?
    } else {
        mean
    };
    let out = l2_in(&mut g, cut, q)?;
    g.output("vectors", out)?;
    Ok(g)
}

/// Cosine scores of rows `x` `[N, D]` against `q` `[D]`, and their softmax
/// at `temperature`: outputs `cos` and `p`, both `[N]`. The softmax's max
/// and sum run across rows, so this graph does not fuse per row, and its
/// `exp` makes it not exact (see [`OpGraph::exact`]).
pub fn cosine_softmax(temperature: f32) -> Result<OpGraph, LowerError> {
    cosine_softmax_in(temperature, SumOrder::Sequential)
}

/// [`cosine_softmax`] with every sum in order `order` (E469).
pub fn cosine_softmax_in(temperature: f32, order: SumOrder) -> Result<OpGraph, LowerError> {
    let mut g = OpGraph::new();
    let x = g.input("x", DType::F32, "N,D")?;
    let q = g.input("q", DType::F32, "D")?;
    let xq = g.binary(Bin::Mul, x, q)?;
    let dot = g.sum_in(order, xq, 1)?;
    let xx = g.binary(Bin::Mul, x, x)?;
    let xx = g.sum_in(order, xx, 1)?;
    let xn = g.unary(Un::Sqrt, xx)?;
    let qq = g.binary(Bin::Mul, q, q)?;
    let qq = g.sum_in(order, qq, 0)?;
    let qn = g.unary(Un::Sqrt, qq)?;
    let den = g.binary(Bin::Mul, xn, qn)?;
    let eps = g.constf(1e-12);
    let den = g.binary(Bin::Max, den, eps)?;
    let cos = g.binary(Bin::Div, dot, den)?;
    let t = g.constf(temperature);
    let s = g.binary(Bin::Div, cos, t)?;
    let m = g.reduce(Red::Max, s, 0)?;
    let sm = g.binary(Bin::Sub, s, m)?;
    let e = g.unary(Un::Exp, sm)?;
    let z = g.sum_in(order, e, 0)?;
    let p = g.binary(Bin::Div, e, z)?;
    g.output("cos", cos)?;
    g.output("p", p)?;
    Ok(g)
}
