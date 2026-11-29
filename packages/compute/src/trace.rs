//! Stored incremental evaluation (E458, opt-in): one trace per run.
//!
//! `memo::eval_stored` (E431) logs one record per node, so a rerun costs a
//! lookup per node, and `memo::eval_graph_stored` logs one record per
//! (graph, inputs), so a rerun after any input change computes everything
//! again. A trace is content: the graph's id, what it keeps, each input's
//! name and content id, and the value ids of the nodes it keeps, in node
//! order. A run of [`eval_traced`]:
//!
//! - files the trace under the exact key of (graph, keep, inputs), so a
//!   rerun with the same inputs costs one lookup and one read (the trace
//!   lists its outputs' ids);
//! - otherwise starts from the graph's latest trace: a node that reads no
//!   input whose id changed (`incr::depends`) is not computed, and only the
//!   nodes downstream of a changed input are, reading the values they need
//!   (kept values of the base trace) from the store;
//! - stores the kept values as content (equal values dedup), the trace, and
//!   two records in one append: the exact key and the graph's latest trace.
//!
//! What is kept ([`Keep`]): `All` stores every node's value and lists every
//! id, as `eval_stored` does (each value has provenance; a check compares
//! every node). `Cut` stores and lists only the outputs and the nodes a
//! later run may have to read: a node read by one that depends on an input
//! it does not depend on itself (the cut between input dependence sets).
//! Constants are never read from the store (their value is in the graph),
//! so a constant is kept only as an output, and a cheap op over inputs and
//! constants alone is computed again where it is needed, not kept. Whatever inputs change next,
//! every value a computed node needs is a constant, an input, a node
//! computed in the same run, a kept node of the base, or one computed
//! again from inputs and constants, so `Cut` reuses as
//! much as `All` while storing far less.
//!
//! With `check`, every node is computed again and every kept node compared
//! with the exact key's trace; one of other bits fails with
//! `Error::Nondeterministic`, as `eval_stored`'s check does. A base whose
//! needed values are not all here (a records share carries record bytes
//! only) is not used: the run computes everything.

use std::collections::HashMap;

use ikam_kernel::{Db, Event, Form, Id, Repo, Store};

use crate::eval::{Env, apply};
use crate::incr::{bit, depends};
use crate::ir::{Graph, Op};
use crate::memo::{MEMO_PREFIX, get};
use crate::{Error, Tensor};

const MAGIC: &[u8; 5] = b"ikTr1";

/// Which values a trace stores and lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keep {
    /// Every node.
    #[default]
    All,
    /// The outputs and the nodes on a cut between input dependence sets.
    Cut,
}

impl Keep {
    fn tag(self) -> u8 {
        match self {
            Keep::All => 0,
            Keep::Cut => 1,
        }
    }
}

/// The nodes `Cut` computes again where they are needed instead of
/// storing them: elementwise or reshaping ops over inputs, constants and
/// other such nodes (as a forcing's amplitude times a constant shape is),
/// which cost about what reading their values would.
fn rebuilt(g: &Graph) -> Vec<bool> {
    let mut r = vec![false; g.nodes.len()];
    for (i, n) in g.nodes.iter().enumerate() {
        r[i] = matches!(
            n.op,
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Max | Op::Gt | Op::Neg | Op::Fill { .. } | Op::Reshape { .. }
        ) && n.args.iter().all(|a| r[*a] || matches!(g.nodes[*a].op, Op::Input(_) | Op::Const(_)));
    }
    r
}

/// The value of a node `rebuilt` marks, from the inputs and constants it
/// reads (through other such nodes, each computed once).
fn rebuild(
    g: &Graph,
    i: usize,
    rb: &[bool],
    vals: &mut [Option<Tensor>],
    env: &Env,
    n: &mut usize,
) -> Result<Tensor, Error> {
    for a in &g.nodes[i].args {
        if vals[*a].is_none() {
            let v = match &g.nodes[*a].op {
                Op::Const(t) => t.clone(),
                _ if rb[*a] => rebuild(g, *a, rb, vals, env, n)?,
                _ => return Err(Error::Decode("trace: a needed value was not kept")),
            };
            vals[*a] = Some(v);
        }
    }
    *n += 1;
    let args: Vec<&Tensor> = g.nodes[i].args.iter().map(|a| vals[*a].as_ref().unwrap()).collect();
    apply(&g.nodes[i].op, &args, env)
}

/// Which nodes a trace of `g` keeps (`deps` from `incr::depends`).
pub fn kept(g: &Graph, deps: &[u64], keep: Keep) -> Vec<bool> {
    let mut k = vec![keep == Keep::All; g.nodes.len()];
    if keep == Keep::Cut {
        let rb = rebuilt(g);
        for n in &g.nodes {
            let dn = n.args.iter().fold(0, |m, a| m | deps[*a]);
            for a in &n.args {
                if !matches!(g.nodes[*a].op, Op::Const(_)) && !rb[*a] && dn & !deps[*a] != 0 {
                    k[*a] = true;
                }
            }
        }
        for o in &g.outputs {
            k[*o] = true;
        }
    }
    // An input's id is in the trace's input list.
    for (i, n) in g.nodes.iter().enumerate() {
        if matches!(n.op, Op::Input(_)) {
            k[i] = false;
        }
    }
    k
}

/// A run's trace: the graph, what it keeps, its inputs, its outputs' ids
/// (so an exact rerun needs no analysis of the graph) and the kept nodes'
/// value ids in node order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    pub graph: Id,
    pub keep: Keep,
    pub inputs: Vec<(String, Id)>,
    pub outputs: Vec<Id>,
    pub nodes: Vec<Id>,
}

impl Trace {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(self.graph.as_bytes());
        out.push(self.keep.tag());
        out.extend_from_slice(&(self.inputs.len() as u32).to_le_bytes());
        for (name, id) in &self.inputs {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        for ids in [&self.outputs, &self.nodes] {
            out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
            for id in ids {
                out.extend_from_slice(id.as_bytes());
            }
        }
        out
    }

    pub fn decode(b: &[u8]) -> Result<Trace, Error> {
        let bad = || Error::Decode("trace");
        let mut at = 0usize;
        let mut take = |n: usize| -> Result<&[u8], Error> {
            let s = b.get(at..at + n).ok_or_else(bad)?;
            at += n;
            Ok(s)
        };
        if take(5)? != MAGIC {
            return Err(bad());
        }
        let id = |s: &[u8]| Id::from_bytes(s.try_into().unwrap());
        let u32_ = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap()) as usize;
        let graph = id(take(32)?);
        let keep = match take(1)?[0] {
            0 => Keep::All,
            1 => Keep::Cut,
            _ => return Err(bad()),
        };
        let ni = u32_(take(4)?);
        let mut inputs = Vec::with_capacity(ni.min(1024));
        for _ in 0..ni {
            let l = u32_(take(4)?);
            let name = String::from_utf8(take(l)?.to_vec()).map_err(|_| bad())?;
            inputs.push((name, id(take(32)?)));
        }
        let mut lists = [Vec::new(), Vec::new()];
        for list in &mut lists {
            let n = u32_(take(4)?);
            list.reserve(n.min(1 << 20));
            for _ in 0..n {
                list.push(id(take(32)?));
            }
        }
        if at != b.len() {
            return Err(bad());
        }
        let [outputs, nodes] = lists;
        Ok(Trace { graph, keep, inputs, outputs, nodes })
    }
}

/// The exact key of a traced run: the graph and what it keeps over its
/// inputs' contents.
pub fn trace_key(graph: &Id, keep: Keep, inputs: &[(String, Id)]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"ikam-compute/trace/1\0");
    h.update(graph.as_bytes());
    h.update(&[keep.tag()]);
    for (name, id) in inputs {
        h.update(&(name.len() as u64).to_le_bytes());
        h.update(name.as_bytes());
        h.update(id.as_bytes());
    }
    format!("{MEMO_PREFIX}t/{}", h.finalize().to_hex())
}

/// The key of a graph's latest trace of a kind.
pub fn latest_key(graph: &Id, keep: Keep) -> String {
    format!("{MEMO_PREFIX}t-latest/{}/{}", graph.to_hex(), keep.tag())
}

/// What a traced run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceStats {
    /// The exact key's trace was reused: nothing computed.
    pub hit: bool,
    /// The run started from the graph's latest trace.
    pub based: bool,
    pub computed: usize,
    /// Values not kept by `Cut` that a computed node needed, computed
    /// again from inputs and constants (not in `computed`).
    pub rebuilt: usize,
    /// Nodes not computed (their values, where kept, from the base).
    pub reused: usize,
    /// Values read from the store (kept values of the base that a computed
    /// node needed).
    pub read: usize,
    /// Values put (kept nodes computed in this run).
    pub stored: usize,
    /// Of those, values that were content already.
    pub dedup: usize,
    /// Ids the trace lists.
    pub listed: usize,
}

fn read_trace<S: Store>(repo: &Repo<S>, db: &Db, key: &str) -> Result<Option<(Id, Trace)>, Error> {
    match repo.db_get(db, key)? {
        Some(b) if b.len() == 32 => {
            let id = Id::from_bytes(b.try_into().unwrap());
            if !repo.has_content(&id)? {
                return Ok(None);
            }
            Ok(Some((id, Trace::decode(&repo.read_content(&id)?)?)))
        }
        _ => Ok(None),
    }
}

/// Evaluate a stored graph (`graph` is its id from `Graph::put`) against
/// its traces (see the module). Returns the output ids, the database, the
/// new trace's id and what the run did.
pub fn eval_traced<S: Store>(
    repo: &mut Repo<S>,
    db: &Db,
    g: &Graph,
    graph: &Id,
    env: &Env,
    keep: Keep,
    check: bool,
) -> Result<(Vec<Id>, Db, Id, TraceStats), Error> {
    let mut stats = TraceStats::default();
    let mut cache: HashMap<Id, Tensor> = HashMap::new();
    let names = g.input_names();
    let mut inputs = Vec::with_capacity(names.len());
    for name in &names {
        let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
        inputs.push((name.clone(), repo.put_content(&t.encode())?.id));
    }
    let key = trace_key(graph, keep, &inputs);
    let fits = |t: &Trace| {
        t.graph == *graph && t.keep == keep && t.inputs.len() == names.len() && t.outputs.len() == g.outputs.len()
    };
    let exact = read_trace(repo, db, &key)?.filter(|(_, t)| fits(t));
    // An exact rerun: one lookup and one read, no analysis of the graph.
    if let Some((tid, t)) = &exact
        && !check
        && t.outputs.iter().map(|i| repo.has_content(i)).collect::<Result<Vec<_>, _>>()?.into_iter().all(|h| h)
    {
        stats.hit = true;
        stats.listed = t.nodes.len();
        return Ok((t.outputs.clone(), *db, *tid, stats));
    }
    let (_, deps) = depends(g);
    let kept = kept(g, &deps, keep);
    let rb = rebuilt(g);
    // Each kept node's place in a trace's list.
    let mut slot = vec![usize::MAX; g.nodes.len()];
    let mut nk = 0;
    for (i, k) in kept.iter().enumerate() {
        if *k {
            slot[i] = nk;
            nk += 1;
        }
    }
    let fits = |t: &Trace| fits(t) && t.nodes.len() == nk;
    let exact = exact.filter(|(_, t)| fits(t));
    let input_id = |name: &str| inputs[names.iter().position(|m| m == name).unwrap()].1;
    // The base: the graph's latest trace of this kind.
    let base = if check { None } else { read_trace(repo, db, &latest_key(graph, keep))?.map(|(_, t)| t).filter(fits) };
    let changed = match &base {
        Some(b) => names
            .iter()
            .enumerate()
            .filter(|(k, n)| b.inputs[*k].0 != **n || b.inputs[*k].1 != inputs[*k].1)
            .fold(0u64, |m, (k, _)| m | bit(k)),
        None => u64::MAX,
    };
    let reused = |i: usize| !matches!(g.nodes[i].op, Op::Input(_)) && deps[i] & changed == 0;
    // Use the base only if the kept values a run needs from it (outputs,
    // and arguments of nodes computed again) are all here.
    let base = match base {
        Some(b) => {
            let mut need = vec![false; g.nodes.len()];
            for o in &g.outputs {
                need[*o] = true;
            }
            for (j, n) in g.nodes.iter().enumerate() {
                if !reused(j) {
                    for a in &n.args {
                        need[*a] = true;
                    }
                }
            }
            let mut ok = true;
            for i in 0..g.nodes.len() {
                if need[i] && reused(i) && kept[i] && !repo.has_content(&b.nodes[slot[i]])? {
                    ok = false;
                    break;
                }
            }
            ok.then_some(b)
        }
        None => None,
    };
    stats.based = base.is_some();
    let mut ids: Vec<Option<Id>> = vec![None; g.nodes.len()];
    let mut vals: Vec<Option<Tensor>> = vec![None; g.nodes.len()];
    for (i, n) in g.nodes.iter().enumerate() {
        if let Op::Input(name) = &n.op {
            ids[i] = Some(input_id(name));
            vals[i] = Some(env[name].clone());
            continue;
        }
        if let Some(b) = &base
            && reused(i)
        {
            if kept[i] {
                ids[i] = Some(b.nodes[slot[i]]);
            }
            stats.reused += 1;
            continue;
        }
        for a in &n.args {
            if vals[*a].is_none() {
                let v = match (&g.nodes[*a].op, ids[*a]) {
                    (Op::Const(t), _) => t.clone(),
                    (_, Some(id)) => {
                        stats.read += 1;
                        get(repo, &id, &mut cache)?
                    }
                    (_, None) if keep == Keep::Cut && rb[*a] => {
                        rebuild(g, *a, &rb, &mut vals, env, &mut stats.rebuilt)?
                    }
                    _ => return Err(Error::Decode("trace: a needed value was not kept")),
                };
                vals[*a] = Some(v);
            }
        }
        let out = {
            let args: Vec<&Tensor> = n.args.iter().map(|a| vals[*a].as_ref().unwrap()).collect();
            apply(&n.op, &args, env)?
        };
        stats.computed += 1;
        if kept[i] {
            let put = repo.put_content(&out.encode())?;
            stats.stored += 1;
            stats.dedup += matches!(put.form, Form::Existing) as usize;
            if let Some((_, t)) = &exact
                && t.nodes[slot[i]] != put.id
            {
                return Err(Error::Nondeterministic {
                    key: format!("{key}#{i}"),
                    recorded: t.nodes[slot[i]],
                    now: put.id,
                });
            }
            ids[i] = Some(put.id);
        }
        vals[i] = Some(out);
    }
    let outs: Vec<Id> = g
        .outputs
        .iter()
        .map(|o| match &g.nodes[*o].op {
            Op::Input(name) => input_id(name),
            _ => ids[*o].unwrap(),
        })
        .collect();
    if let Some((_, t)) = &exact
        && let Some(k) = (0..outs.len()).find(|k| t.outputs[*k] != outs[*k])
    {
        return Err(Error::Nondeterministic { key: format!("{key}#out{k}"), recorded: t.outputs[k], now: outs[k] });
    }
    let trace = Trace {
        graph: *graph,
        keep,
        inputs: inputs.clone(),
        outputs: outs.clone(),
        nodes: (0..g.nodes.len()).filter(|i| kept[*i]).map(|i| ids[i].unwrap()).collect(),
    };
    stats.listed = trace.nodes.len();
    let tid = repo.put_content(&trace.encode())?.id;
    let head = repo.db_head(&db.log)?;
    let latest = latest_key(graph, keep);
    let db = repo.db_append(
        db,
        &[
            Event::upsert(&key, tid.as_bytes(), &key),
            Event::upsert(&latest, tid.as_bytes(), &format!("{latest}@{head}")),
        ],
    )?;
    Ok((outs, db, tid, stats))
}
