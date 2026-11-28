//! Incremental and pruned evaluation (E457; the Newton-CG and
//! continuation default, opt-in for `eval` and plans).
//!
//! - [`depends`]: which inputs each node reads, through any path, as a bit
//!   per input name (the 64th bit stands for every name past the 63rd, so
//!   a graph with more names is treated conservatively, never wrongly).
//! - [`needed`]: which outputs need each node.
//! - [`optimize`]: graph passes that keep every output's bits: dead nodes
//!   removed (nodes no output reads, such as the adjoints `grad` makes for
//!   constant arguments), common subexpressions merged (the same op over
//!   the same arguments; `Add` and `Mul` with their arguments in either
//!   order, which IEEE arithmetic gives the same bits for), and nodes that
//!   read no input folded into constants with the pinned kernels. Input
//!   nodes are kept (one per name), so the same inputs can be set; `Within`
//!   nodes are kept and never folded, as bounded checks read them.
//! - [`Incremental`]: the interpreter with the values of the last
//!   evaluation kept: an evaluation compares each input with the one before
//!   (shape and bits) and re-runs only the nodes that depend on an input
//!   that changed, and only the nodes the asked-for outputs need. Every
//!   value it returns has the bits a full `eval` would give, since a node
//!   not re-run kept the value it had for the same arguments.

use std::collections::HashMap;

use crate::eval::{Arith, Env, apply_with};
use crate::ir::{Graph, Op, OpNode, V};
use crate::{Error, Tensor};

/// The bit for input name `i` (names past the 63rd share the last bit).
pub fn bit(i: usize) -> u64 {
    1u64 << i.min(63)
}

/// Every node's input dependence: bit `k` set when the node reads the
/// `k`-th name of `g.input_names()` through some path.
pub fn depends(g: &Graph) -> (Vec<String>, Vec<u64>) {
    let names = g.input_names();
    let mut deps = Vec::with_capacity(g.nodes.len());
    for n in &g.nodes {
        let d = match &n.op {
            Op::Input(name) => bit(names.iter().position(|m| m == name).unwrap()),
            _ => n.args.iter().fold(0, |m, a| m | deps[*a]),
        };
        deps.push(d);
    }
    (names, deps)
}

/// For every node, bit `k` set when output `k` needs it (outputs past the
/// 63rd share the last bit).
pub fn needed(g: &Graph) -> Vec<u64> {
    let mut need = vec![0u64; g.nodes.len()];
    for (k, o) in g.outputs.iter().enumerate() {
        need[*o] |= bit(k);
    }
    for i in (0..g.nodes.len()).rev() {
        if need[i] == 0 {
            continue;
        }
        for a in &g.nodes[i].args {
            need[*a] |= need[i];
        }
    }
    need
}

/// Which passes [`optimize`] runs.
#[derive(Clone, Copy, Debug)]
pub struct Passes {
    pub dead: bool,
    pub merge: bool,
    pub fold: bool,
}

impl Passes {
    pub const ALL: Passes = Passes { dead: true, merge: true, fold: true };
}

/// Counts from [`optimize`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassStats {
    pub before: usize,
    pub dead: usize,
    pub merged: usize,
    pub folded: usize,
    pub after: usize,
}

/// `g` with the chosen passes applied; its outputs have the same bits as
/// `g`'s under pinned evaluation, in the same order.
pub fn optimize(g: &Graph, passes: Passes) -> Result<(Graph, PassStats), Error> {
    let mut stats = PassStats { before: g.nodes.len(), ..PassStats::default() };
    let live: Vec<bool> = if passes.dead {
        needed(g).iter().zip(&g.nodes).map(|(n, node)| *n != 0 || matches!(node.op, Op::Input(_))).collect()
    } else {
        vec![true; g.nodes.len()]
    };
    let mut out = Graph::new();
    let mut map: Vec<V> = vec![usize::MAX; g.nodes.len()];
    let mut seen: HashMap<(Vec<u8>, Vec<V>), V> = HashMap::new();
    let env = Env::new();
    for (i, n) in g.nodes.iter().enumerate() {
        if !live[i] {
            stats.dead += 1;
            continue;
        }
        let mut args: Vec<V> = n.args.iter().map(|a| map[*a]).collect();
        let mut op = n.op.clone();
        let foldable = passes.fold
            && !matches!(op, Op::Input(_) | Op::Const(_) | Op::Within { .. })
            && args.iter().all(|a| matches!(out.nodes[*a].op, Op::Const(_)));
        if foldable {
            let vals: Vec<&Tensor> = args
                .iter()
                .map(|a| match &out.nodes[*a].op {
                    Op::Const(t) => t,
                    _ => unreachable!(),
                })
                .collect();
            op = Op::Const(apply_with(&op, &vals, &env, Arith::Pinned)?);
            args.clear();
            stats.folded += 1;
        }
        if passes.merge {
            if matches!(op, Op::Add | Op::Mul) && args.len() == 2 && args[0] > args[1] {
                args.swap(0, 1);
            }
            let k = (op.encode(), args.clone());
            if let Some(&j) = seen.get(&k) {
                map[i] = j;
                stats.merged += 1;
                continue;
            }
            map[i] = out.nodes.len();
            seen.insert(k, map[i]);
        } else {
            map[i] = out.nodes.len();
        }
        out.nodes.push(OpNode { op, args });
    }
    // Folding may leave constants that only folded nodes read.
    out.outputs = g.outputs.iter().map(|o| map[*o]).collect();
    if passes.dead {
        let need = needed(&out);
        let keep: Vec<bool> =
            need.iter().zip(&out.nodes).map(|(n, node)| *n != 0 || matches!(node.op, Op::Input(_))).collect();
        if keep.iter().any(|k| !k) {
            let mut m2 = vec![usize::MAX; out.nodes.len()];
            let mut g2 = Graph::new();
            for (i, n) in out.nodes.iter().enumerate() {
                if !keep[i] {
                    stats.dead += 1;
                    continue;
                }
                m2[i] = g2.nodes.len();
                g2.nodes.push(OpNode { op: n.op.clone(), args: n.args.iter().map(|a| m2[*a]).collect() });
            }
            g2.outputs = out.outputs.iter().map(|o| m2[*o]).collect();
            out = g2;
        }
    }
    stats.after = out.nodes.len();
    Ok((out, stats))
}

/// Counts from an [`Incremental`] evaluator, summed over its evaluations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncrStats {
    pub evals: usize,
    /// Nodes run.
    pub ran: usize,
    /// Nodes an evaluation needed and kept from before.
    pub kept: usize,
}

/// The interpreter keeping the last evaluation's values (see the module).
pub struct Incremental {
    g: Graph,
    names: Vec<String>,
    deps: Vec<u64>,
    need: Vec<u64>,
    last: Vec<Option<Tensor>>,
    vals: Vec<Option<Tensor>>,
    arith: Option<Arith>,
    pub stats: IncrStats,
}

fn same(a: &Tensor, b: &Tensor) -> bool {
    a.shape == b.shape
        && a.data.len() == b.data.len()
        && a.data.iter().zip(&b.data).all(|(x, y)| x.to_bits() == y.to_bits())
}

impl Incremental {
    pub fn new(g: &Graph) -> Incremental {
        let (names, deps) = depends(g);
        Incremental {
            need: needed(g),
            last: vec![None; names.len()],
            vals: vec![None; g.nodes.len()],
            names,
            deps,
            g: g.clone(),
            arith: None,
            stats: IncrStats::default(),
        }
    }

    pub fn graph(&self) -> &Graph {
        &self.g
    }

    /// Every output, as `eval_with` gives them.
    pub fn eval_with(&mut self, env: &Env, arith: Arith) -> Result<Vec<Tensor>, Error> {
        let all: Vec<usize> = (0..self.g.outputs.len()).collect();
        self.outputs_with(env, arith, &all)
    }

    /// The outputs at positions `which` (in that order), as `eval_with`
    /// gives them, running only the nodes they need that are not current.
    pub fn outputs_with(&mut self, env: &Env, arith: Arith, which: &[usize]) -> Result<Vec<Tensor>, Error> {
        if self.arith != Some(arith) {
            self.vals.iter_mut().for_each(|v| *v = None);
            self.arith = Some(arith);
        }
        let mut changed = 0u64;
        // An input missing here is an error only if an asked-for output
        // reads it (its Input node then fails as in `eval`).
        for (k, name) in self.names.iter().enumerate() {
            match (env.get(name), &self.last[k]) {
                (Some(t), Some(l)) if same(l, t) => {}
                (None, None) => {}
                (t, _) => {
                    changed |= bit(k);
                    self.last[k] = t.cloned();
                }
            }
        }
        if changed != 0 {
            for (v, d) in self.vals.iter_mut().zip(&self.deps) {
                if d & changed != 0 {
                    *v = None;
                }
            }
        }
        let want = which.iter().fold(0u64, |m, k| m | bit(*k));
        self.stats.evals += 1;
        for i in 0..self.g.nodes.len() {
            if self.need[i] & want == 0 {
                continue;
            }
            if self.vals[i].is_some() {
                self.stats.kept += 1;
                continue;
            }
            let n = &self.g.nodes[i];
            let v = {
                let args: Vec<&Tensor> = n.args.iter().map(|a| self.vals[*a].as_ref().unwrap()).collect();
                apply_with(&n.op, &args, env, arith).map_err(|e| match e {
                    Error::Shape(m) => Error::Shape(format!("node {i}: {m}")),
                    e => e,
                })?
            };
            self.vals[i] = Some(v);
            self.stats.ran += 1;
        }
        Ok(which.iter().map(|k| self.vals[self.g.outputs[*k]].clone().unwrap()).collect())
    }
}
