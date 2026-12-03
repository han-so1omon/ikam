//! Stored evaluation on the kernel's step layer (E670, an option; the memo
//! log stays the default). Where `memo` logs `value = op(argument ids)` in
//! a database of its own, here every op is a recorded step of the
//! kernel's platform-keyed step cache (E428, E441, E443):
//!
//! - **kind:** `StepKind::Recorded`: compute runs the op (pinned floats,
//!   so the same bits everywhere) and the kernel keeps its output; a rerun
//!   is a check (`Repo::rerun`).
//! - **function:** the op's encoding stored as content, so a constant's
//!   value and a slice's bounds are part of the step; **arguments:** the
//!   argument values' content ids. An input is content, not a step.
//! - **platform and salt:** [`StepOptions`]; a result filed under one
//!   platform is a miss under another, so two machines' bits sit side by
//!   side, and a new salt disowns every earlier result.
//! - **bounds:** an `Op::Within` node's step names a check step,
//!   `within-f64` over the tensors with their headers skipped, so a rerun
//!   that moved is judged by a verdict stored as a derivation.
//! - **provenance:** each value's step is a `Run` record that
//!   `Repo::lineage` walks back to the inputs, and its ref keeps it live
//!   through gc and repack.
//!
//! A whole stored graph is one step too ([`eval_graph_steps`]): function
//! the graph's id, arguments its inputs in name order, output the list of
//! output ids. [`Records`] chooses between the memo and steps, from code
//! or from a build spec ([`Records::from_spec`]).

use std::collections::HashMap;

use ikam_kernel::spec::{self, Key, Local, Origin, Spec, Ty, Value};
use ikam_kernel::stepcache::{StepKey, StepKind};
use ikam_kernel::{Arg, Check, Db, Id, MemStore, Repo, Store, func};

use crate::bounds::{Report, coverage};
use crate::eval::{Arith, Env, apply, apply_with, eval};
use crate::ir::{Graph, Op};
use crate::memo::{self, Stats, get};
use crate::{Error, Tensor};

/// How results are filed in the step cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOptions {
    /// The platform tag (default `pinned`: compute's arithmetic gives the
    /// same bits on every platform, so one tag serves them all).
    pub platform: String,
    /// Change it to disown every earlier result (default empty).
    pub salt: String,
}

impl Default for StepOptions {
    fn default() -> StepOptions {
        StepOptions { platform: "pinned".into(), salt: String::new() }
    }
}

impl StepOptions {
    fn key(&self, func: Id, args: Vec<Arg>) -> StepKey {
        StepKey::new(func, args, StepKind::Recorded, &self.platform).with_salt(&self.salt)
    }
}

/// Where stored evaluation keeps its records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Records {
    /// compute's own log in a database (`memo`, E431): the default.
    #[default]
    Memo,
    /// The kernel's step cache: one recorded step per op (E670).
    Steps(StepOptions),
}

/// The build-spec keys [`Records::from_spec`] reads.
pub const KEYS: &[Key] = &[
    Key {
        name: "compute.records",
        ty: Ty::Word(&["memo", "steps"]),
        default: "memo",
        doc: "where stored evaluation keeps its records: compute's memo log, or kernel steps",
        since: "E670",
    },
    Key {
        name: "compute.steps.platform",
        ty: Ty::Str,
        default: "\"pinned\"",
        doc: "the platform tag results are filed under (steps only)",
        since: "E670",
    },
    Key {
        name: "compute.steps.salt",
        ty: Ty::Str,
        default: "\"\"",
        doc: "a salt in every step's key; a new one disowns earlier results (steps only)",
        since: "E670",
    },
];

impl Records {
    /// Read a `kind: Build` spec setting [`KEYS`]; an empty spec is the memo.
    pub fn from_spec(text: &str) -> Result<Records, Error> {
        let mut scratch = Repo::new(MemStore::default());
        let lock = spec::lock(&mut scratch, text, Origin::Store, KEYS, &mut Local)?;
        let entries = Spec::parse(&lock.text)?.entries;
        let text_of = |k: &str, d: &str| match entries.get(k) {
            Some(Value::Str(s)) => s.clone(),
            _ => d.to_string(),
        };
        Ok(match entries.get("compute.records") {
            Some(Value::Word(w)) if w == "steps" => Records::Steps(StepOptions {
                platform: text_of("compute.steps.platform", "pinned"),
                salt: text_of("compute.steps.salt", ""),
            }),
            _ => Records::Memo,
        })
    }
}

/// `memo::eval_stored` or [`eval_steps`], as `records` says. Steps keep no
/// database, so `db` comes back unchanged with them.
pub fn eval_recorded<S: Store>(
    repo: &mut Repo<S>,
    db: &Db,
    g: &Graph,
    env: &Env,
    check: bool,
    records: &Records,
) -> Result<(Vec<Id>, Db, Stats), Error> {
    match records {
        Records::Memo => memo::eval_stored(repo, db, g, env, check),
        Records::Steps(o) => eval_steps(repo, g, env, check, o).map(|(ids, s)| (ids, *db, s)),
    }
}

/// `memo::eval_graph_stored` or [`eval_graph_steps`], as `records` says.
pub fn eval_graph_recorded<S: Store>(
    repo: &mut Repo<S>,
    db: &Db,
    g: &Graph,
    graph: &Id,
    env: &Env,
    check: bool,
    records: &Records,
) -> Result<(Vec<Id>, Db, bool), Error> {
    match records {
        Records::Memo => memo::eval_graph_stored(repo, db, g, graph, env, check),
        Records::Steps(o) => eval_graph_steps(repo, g, graph, env, check, o).map(|(ids, hit)| (ids, *db, hit)),
    }
}

/// The function of an op's step: its encoding as content.
fn op_bytes(op: &Op) -> Vec<u8> {
    [b"ikam-compute op 1\n".as_slice(), &op.encode()].concat()
}

/// A Within node's check step: `within-f64` past the tensor's header.
fn check_of<S: Store>(repo: &mut Repo<S>, op: &Op, out: &Tensor) -> Result<Option<Check>, Error> {
    let Op::Within { ulp, abs, rel, .. } = op else {
        return Ok(None);
    };
    let skip = 6 + 8 * out.shape.len();
    let spec = format!("skip={skip} ulp={ulp} abs={abs:e} rel={rel:e}");
    let spec = repo.put_content(spec.as_bytes())?.id;
    Ok(Some(Check { func: func::within_f64(), args: vec![Arg::Whole(spec)] }))
}

fn put_tensor<S: Store>(repo: &mut Repo<S>, t: &Tensor, cache: &mut HashMap<Id, Tensor>) -> Result<Id, Error> {
    let id = repo.put_content(&t.encode())?.id;
    cache.insert(id, t.clone());
    Ok(id)
}

/// Evaluate `g` with every op a recorded step. Returns the outputs' ids
/// and counts (`dedup` is not counted). With `check`, every op runs again
/// and the kernel compares it with its record (`Repo::rerun`): other bits
/// are `Error::Nondeterministic`.
pub fn eval_steps<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    check: bool,
    opts: &StepOptions,
) -> Result<(Vec<Id>, Stats), Error> {
    let mut ids: Vec<Id> = Vec::with_capacity(g.nodes.len());
    let mut cache: HashMap<Id, Tensor> = HashMap::new();
    let mut stats = Stats::default();
    for n in &g.nodes {
        if let Op::Input(name) = &n.op {
            let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
            ids.push(put_tensor(repo, t, &mut cache)?);
            continue;
        }
        let fbytes = op_bytes(&n.op);
        let fid = Id::of_content(&fbytes);
        let key = opts.key(fid, n.args.iter().map(|a| Arg::Whole(ids[*a])).collect());
        let found = repo.step_cache_get(&key)?;
        if let Some((_, run)) = &found
            && !check
            && repo.has_content(&run.output)?
        {
            stats.hits += 1;
            ids.push(run.output);
            continue;
        }
        let vals: Vec<Tensor> = n.args.iter().map(|a| get(repo, &ids[*a], &mut cache)).collect::<Result<_, _>>()?;
        let refs: Vec<&Tensor> = vals.iter().collect();
        let out = apply(&n.op, &refs, env)?;
        let bytes = out.encode();
        let id = match found {
            // A check, or a record whose output is not here.
            Some((record, _)) => {
                let r = repo.rerun(&record, Some(&bytes))?;
                if !r.same {
                    return Err(Error::Nondeterministic { key: key.ref_name()?, recorded: r.first, now: r.now });
                }
                stats.hits += 1;
                r.now
            }
            None => {
                if !repo.has_content(&fid)? {
                    repo.put_content(&fbytes)?;
                }
                let check = check_of(repo, &n.op, &out)?;
                stats.misses += 1;
                repo.step_cached(&key, check, Some(&mut || Ok(bytes.clone())))?.output
            }
        };
        cache.insert(id, out);
        ids.push(id);
    }
    Ok((g.outputs.iter().map(|o| ids[*o]).collect(), stats))
}

fn ids_of(bytes: &[u8]) -> Vec<Id> {
    bytes.chunks_exact(32).map(|c| Id::from_bytes(c.try_into().unwrap())).collect()
}

/// Evaluate a stored graph (`graph`, from `Graph::put`) as one recorded
/// step whose output lists the outputs' ids. Intermediate values are not
/// kept. Reused only when every output's content is here; with `check`
/// the graph runs again and the kernel compares. Returns the output ids
/// and whether a record was reused.
pub fn eval_graph_steps<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    graph: &Id,
    env: &Env,
    check: bool,
    opts: &StepOptions,
) -> Result<(Vec<Id>, bool), Error> {
    let mut cache = HashMap::new();
    let mut args = Vec::new();
    for name in g.input_names() {
        let t = env.get(&name).ok_or_else(|| Error::MissingInput(name.clone()))?;
        args.push(Arg::Whole(put_tensor(repo, t, &mut cache)?));
    }
    let key = opts.key(*graph, args);
    let found = repo.step_cache_get(&key)?;
    if let Some((_, run)) = &found
        && !check
        && repo.has_content(&run.output)?
    {
        let ids = ids_of(&repo.read_content(&run.output)?);
        if ids.iter().map(|i| repo.has_content(i)).collect::<Result<Vec<_>, _>>()?.into_iter().all(|h| h) {
            return Ok((ids, true));
        }
    }
    let mut ids = Vec::new();
    for t in eval(g, env)? {
        ids.push(put_tensor(repo, &t, &mut cache)?);
    }
    let list: Vec<u8> = ids.iter().flat_map(|i| i.as_bytes().to_vec()).collect();
    match found {
        Some((record, _)) => {
            let r = repo.rerun(&record, Some(&list))?;
            if !r.same {
                let rec = ids_of(&repo.read_content(&r.first)?);
                let i = rec.iter().zip(&ids).position(|(a, b)| a != b).unwrap_or(0);
                let recorded = rec.get(i).copied().unwrap_or(r.first);
                return Err(Error::Nondeterministic { key: key.ref_name()?, recorded, now: ids[i] });
            }
            Ok((ids, true))
        }
        None => {
            repo.step_cached(&key, None, Some(&mut || Ok(list.clone())))?;
            Ok((ids, false))
        }
    }
}

/// What a bounded check on steps found: compute's report (as
/// `memo::check_bounded` gives it) and, for each Within node whose value
/// moved, the kernel's rerun of its step with the check step's verdict.
#[derive(Clone, Debug, Default)]
pub struct StepReport {
    pub report: Report,
    pub reruns: Vec<(usize, ikam_kernel::step::Rerun)>,
}

/// `memo::check_bounded` on steps (E442's rules): every node is computed
/// again with `arith` and compared with the step of record, found under
/// the first run's key. A moved Within node is also rerun in the kernel
/// (`Repo::rerun`), which stores the new value and its check step's
/// verdict; nothing else is written. A difference outside every bound is
/// `Error::Nondeterministic`, a node never recorded `Error::NotRecorded`.
pub fn check_steps_bounded<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    arith: Arith,
    opts: &StepOptions,
) -> Result<StepReport, Error> {
    let covered = coverage(g);
    let mut rec: Vec<Id> = Vec::with_capacity(g.nodes.len());
    let mut now: Vec<Tensor> = Vec::with_capacity(g.nodes.len());
    let mut cache: HashMap<Id, Tensor> = HashMap::new();
    let mut out = StepReport::default();
    for (i, n) in g.nodes.iter().enumerate() {
        if let Op::Input(name) = &n.op {
            let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
            rec.push(Id::of_content(&t.encode()));
            now.push(t.clone());
            continue;
        }
        let key = opts.key(Id::of_content(&op_bytes(&n.op)), n.args.iter().map(|a| Arg::Whole(rec[*a])).collect());
        let (record, run) = repo.step_cache_get(&key)?.ok_or_else(|| Error::NotRecorded(key.ref_name().unwrap_or_default()))?;
        let refs: Vec<&Tensor> = n.args.iter().map(|a| &now[*a]).collect();
        let v = apply_with(&n.op, &refs, env, arith)?;
        let bytes = v.encode();
        let vid = Id::of_content(&bytes);
        let differs = vid != run.output;
        out.report.compared += 1;
        out.report.differing += differs as usize;
        let v = match &n.op {
            Op::Within { local, .. } => {
                let recorded = get(repo, &run.output, &mut cache)?;
                out.report.judge(i, &n.op, &recorded, &v);
                if differs {
                    out.reruns.push((i, repo.rerun(&record, Some(&bytes))?));
                }
                if *local { recorded } else { v }
            }
            _ if differs && !covered[i] => {
                return Err(Error::Nondeterministic { key: key.ref_name()?, recorded: run.output, now: vid });
            }
            _ => v,
        };
        rec.push(run.output);
        now.push(v);
    }
    Ok(out)
}
