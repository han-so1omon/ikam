//! Stored evaluation on the kernel's step layer (E670; the default since
//! E671, with the memo log selectable by `compute.records: memo`). Where
//! `memo` logs `value = op(argument ids)` in a database of its own, here
//! every op is a recorded step of the kernel's platform-keyed step cache
//! (E428, E441, E443):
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
//!
//! Speed (E671, E672; each a [`StepOptions`] field and a build-spec key):
//! a run's step refs wait in a kernel step batch and are written together,
//! with one round of syncs, when the run ends (`batch`); step values are
//! stored as they are, compressed, without the content planner's search
//! for slices and templates, which the cold pass and repack still do
//! (`plain_writes`, E261); a miss files its step without a second lookup,
//! and a checked rerun that gives the recorded bits writes nothing. A
//! repo handle keeps the step lookups it made (E673, `Repo::step_keep`).
//! Each value is encoded once, into a buffer the store hashes it in, and
//! no value is copied to be read; a whole graph's input names are kept by
//! its id (E674).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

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
    /// Write a run's step refs together when it ends, with one round of
    /// syncs (default on, E671), which the objects it writes join on a
    /// store that syncs each object (E674). Off, each step's ref is
    /// written, and synced, as the step is filed.
    pub batch: bool,
    /// Store step values without the content planner's search (the
    /// kernel's `plain_hot_writes` while a run writes, E261; default on,
    /// E672). Off, each value is planned as any content is.
    pub plain_writes: bool,
    /// Let a run's step refs wait for the store's next sync, ref move or
    /// close where the store keeps them in order without one (the kernel's
    /// `step_sync_later`, E677; default on). On the pack store's ref log a
    /// run then makes nothing durable itself: a crash before the store's
    /// next sync loses its step refs, and their results are computed
    /// again. Every other store syncs as when off.
    pub sync_later: bool,
}

impl Default for StepOptions {
    fn default() -> StepOptions {
        StepOptions { platform: "pinned".into(), salt: String::new(), batch: true, plain_writes: true, sync_later: true }
    }
}

impl StepOptions {
    fn key(&self, func: Id, args: Vec<Arg>) -> StepKey {
        StepKey::new(func, args, StepKind::Recorded, &self.platform).with_salt(&self.salt)
    }

    /// Run `f` with these options' batch and writes, putting the repo's
    /// writes back as they were after.
    fn run<S: Store, T>(&self, repo: &mut Repo<S>, f: impl FnOnce(&mut Repo<S>) -> Result<T, Error>) -> Result<T, Error> {
        let kept = (repo.plain_hot_writes, repo.step_sync_later);
        repo.plain_hot_writes |= self.plain_writes;
        repo.step_sync_later |= self.sync_later;
        let out = if self.batch { repo.step_batch(f) } else { f(repo) };
        (repo.plain_hot_writes, repo.step_sync_later) = kept;
        out
    }
}

/// Where stored evaluation keeps its records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Records {
    /// compute's own log in a database (`memo`, E431).
    Memo,
    /// The kernel's step cache: one recorded step per op (E670); the
    /// default (E671).
    Steps(StepOptions),
}

impl Default for Records {
    fn default() -> Records {
        Records::Steps(StepOptions::default())
    }
}

/// The build-spec keys [`Records::from_spec`] reads.
pub const KEYS: &[Key] = &[
    Key {
        name: "compute.records",
        ty: Ty::Word(&["memo", "steps"]),
        default: "steps",
        doc: "where stored evaluation keeps its records: kernel steps (the default since E671), or compute's memo log",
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
    Key {
        name: "compute.steps.batch",
        ty: Ty::Bool,
        default: "true",
        doc: "write a run's step refs and objects together, with one round of syncs, when it ends (steps only)",
        since: "E671",
    },
    Key {
        name: "compute.steps.plain_writes",
        ty: Ty::Bool,
        default: "true",
        doc: "store step values without the content planner's search; repack still finds sharing (steps only)",
        since: "E672",
    },
    Key {
        name: "compute.steps.sync_later",
        ty: Ty::Bool,
        default: "true",
        doc: "on a store that keeps refs in order without a sync (the pack store's ref log), a run's step refs wait for its next sync; a crash before then loses them and their results are computed again (steps only)",
        since: "E677",
    },
];

impl Records {
    /// Read a `kind: Build` spec setting [`KEYS`]; an empty spec is steps
    /// with their defaults.
    pub fn from_spec(text: &str) -> Result<Records, Error> {
        let mut scratch = Repo::new(MemStore::default());
        let lock = spec::lock(&mut scratch, text, Origin::Store, KEYS, &mut Local)?;
        let entries = Spec::parse(&lock.text)?.entries;
        let text_of = |k: &str, d: &str| match entries.get(k) {
            Some(Value::Str(s)) => s.clone(),
            _ => d.to_string(),
        };
        let on = |k: &str| !matches!(entries.get(k), Some(Value::Bool(false)));
        Ok(match entries.get("compute.records") {
            Some(Value::Word(w)) if w == "memo" => Records::Memo,
            _ => Records::Steps(StepOptions {
                platform: text_of("compute.steps.platform", "pinned"),
                salt: text_of("compute.steps.salt", ""),
                batch: on("compute.steps.batch"),
                plain_writes: on("compute.steps.plain_writes"),
                sync_later: on("compute.steps.sync_later"),
            }),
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

/// Store a value, encoded where the store hashes it (E674).
fn put_tensor<S: Store>(repo: &mut Repo<S>, t: &Tensor) -> Result<Id, Error> {
    Ok(repo.put_content_written(|b| t.encode_into(b))?.id)
}

/// A value's id, without storing it (E674).
fn id_of(t: &Tensor) -> Id {
    Id::of_content_written(|b| t.encode_into(b))
}

/// A stored graph's input names, kept by its id (E674): the same id is
/// the same graph, so a rerun skips the scan of its nodes (25,011 on
/// E458's chain). At most 256 graphs are kept.
fn input_names(g: &Graph, graph: &Id) -> Arc<Vec<String>> {
    static KEPT: Mutex<Option<HashMap<Id, Arc<Vec<String>>>>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_with(HashMap::new);
    if let Some(names) = kept.get(graph) {
        return names.clone();
    }
    if kept.len() >= 256 {
        kept.clear();
    }
    let names = Arc::new(g.input_names());
    kept.insert(*graph, names.clone());
    names
}

/// Evaluate `g` with every op a recorded step. Returns the outputs' ids
/// and counts (`dedup` is not counted). With `check`, every op runs again
/// and is compared with its record; other bits are
/// `Error::Nondeterministic`, after the kernel's rerun (`Repo::rerun`) has
/// kept them.
pub fn eval_steps<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    check: bool,
    opts: &StepOptions,
) -> Result<(Vec<Id>, Stats), Error> {
    opts.run(repo, |repo| eval_steps_in(repo, g, env, check, opts))
}

fn eval_steps_in<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    check: bool,
    opts: &StepOptions,
) -> Result<(Vec<Id>, Stats), Error> {
    let mut ids: Vec<Id> = Vec::with_capacity(g.nodes.len());
    // The values in hand, by id: inputs borrowed from `env` and computed
    // values owned, so no value is copied to be read (E674).
    let mut cache: HashMap<Id, Cow<'_, Tensor>> = HashMap::new();
    // Op encodings already stored this run (a chain repeats a few ops).
    let mut funcs: HashSet<Id> = HashSet::new();
    let mut stats = Stats::default();
    for n in &g.nodes {
        if let Op::Input(name) = &n.op {
            let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
            let id = put_tensor(repo, t)?;
            cache.entry(id).or_insert(Cow::Borrowed(t));
            ids.push(id);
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
        for a in &n.args {
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(ids[*a]) {
                e.insert(Cow::Owned(Tensor::decode(&repo.read_content(&ids[*a])?)?));
            }
        }
        let refs: Vec<&Tensor> = n.args.iter().map(|a| cache[&ids[*a]].as_ref()).collect();
        let out = apply(&n.op, &refs, env)?;
        // Stored at once: the recorded bits are here already (nothing is
        // written), and a missing value is written as it is hashed.
        let id = put_tensor(repo, &out)?;
        let id = match found {
            // A check, or a record whose output is not here.
            Some((record, run)) => {
                if id != run.output {
                    let r = repo.rerun(&record, Some(&out.encode()))?;
                    return Err(Error::Nondeterministic { key: key.ref_name()?, recorded: r.first, now: r.now });
                }
                stats.hits += 1;
                id
            }
            None => {
                if funcs.insert(fid) {
                    repo.put_content(&fbytes)?;
                }
                let check = check_of(repo, &n.op, &out)?;
                stats.misses += 1;
                repo.step_put_stored(&key, check, id)?.output
            }
        };
        cache.insert(id, Cow::Owned(out));
        ids.push(id);
    }
    Ok((g.outputs.iter().map(|o| ids[*o]).collect(), stats))
}

fn ids_of(bytes: &[u8]) -> Vec<Id> {
    bytes.chunks_exact(32).map(|c| Id::from_bytes(c.try_into().unwrap())).collect()
}

/// A whole graph's output lists, decoded and kept by the list's id (E675):
/// a list is content, so the same id lists the same outputs in any repo,
/// and an exact rerun that finds its list kept reads no content, only
/// checks that each output is here. At most 4,096 lists are kept; past
/// that all are dropped at once.
fn kept_list(list: &Id, keep: Option<&[Id]>) -> Option<Arc<Vec<Id>>> {
    static KEPT: Mutex<Option<HashMap<Id, Arc<Vec<Id>>>>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_with(HashMap::new);
    match keep {
        None => kept.get(list).cloned(),
        Some(ids) => {
            if kept.len() >= 4096 {
                kept.clear();
            }
            let ids = Arc::new(ids.to_vec());
            kept.insert(*list, ids.clone());
            Some(ids)
        }
    }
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
    opts.run(repo, |repo| eval_graph_steps_in(repo, g, graph, env, check, opts))
}

fn eval_graph_steps_in<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    graph: &Id,
    env: &Env,
    check: bool,
    opts: &StepOptions,
) -> Result<(Vec<Id>, bool), Error> {
    let mut args = Vec::new();
    for name in input_names(g, graph).iter() {
        let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
        args.push(Arg::Whole(put_tensor(repo, t)?));
    }
    let key = opts.key(*graph, args);
    let found = repo.step_cache_get(&key)?;
    if let Some((_, run)) = &found
        && !check
    {
        let ids = match kept_list(&run.output, None) {
            Some(ids) => Some(ids),
            None if repo.has_content(&run.output)? => kept_list(&run.output, Some(&ids_of(&repo.read_content(&run.output)?))),
            None => None,
        };
        if let Some(ids) = ids
            && ids.iter().map(|i| repo.has_content(i)).collect::<Result<Vec<_>, _>>()?.into_iter().all(|h| h)
        {
            return Ok((ids.to_vec(), true));
        }
    }
    let mut ids = Vec::new();
    for t in eval(g, env)? {
        ids.push(put_tensor(repo, &t)?);
    }
    let list: Vec<u8> = ids.iter().flat_map(|i| i.as_bytes().to_vec()).collect();
    match found {
        Some((record, run)) => {
            let lid = Id::of_content(&list);
            if lid != run.output {
                let r = repo.rerun(&record, Some(&list))?;
                let rec = ids_of(&repo.read_content(&r.first)?);
                let i = rec.iter().zip(&ids).position(|(a, b)| a != b).unwrap_or(0);
                let recorded = rec.get(i).copied().unwrap_or(r.first);
                return Err(Error::Nondeterministic { key: key.ref_name()?, recorded, now: ids[i] });
            }
            if !repo.has_content(&lid)? {
                repo.put_content(&list)?;
            }
            kept_list(&lid, Some(&ids));
            Ok((ids, true))
        }
        None => {
            let run = repo.step_put(&key, None, &list)?;
            kept_list(&run.output, Some(&ids));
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
    opts.run(repo, |repo| check_steps_bounded_in(repo, g, env, arith, opts))
}

fn check_steps_bounded_in<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    arith: Arith,
    opts: &StepOptions,
) -> Result<StepReport, Error> {
    let covered = coverage(g);
    let mut rec: Vec<Id> = Vec::with_capacity(g.nodes.len());
    let mut now: Vec<Cow<'_, Tensor>> = Vec::with_capacity(g.nodes.len());
    let mut cache: HashMap<Id, Tensor> = HashMap::new();
    let mut out = StepReport::default();
    for (i, n) in g.nodes.iter().enumerate() {
        if let Op::Input(name) = &n.op {
            let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
            rec.push(id_of(t));
            now.push(Cow::Borrowed(t));
            continue;
        }
        let key = opts.key(Id::of_content(&op_bytes(&n.op)), n.args.iter().map(|a| Arg::Whole(rec[*a])).collect());
        let (record, run) = repo.step_cache_get(&key)?.ok_or_else(|| Error::NotRecorded(key.ref_name().unwrap_or_default()))?;
        let refs: Vec<&Tensor> = n.args.iter().map(|a| now[*a].as_ref()).collect();
        let v = apply_with(&n.op, &refs, env, arith)?;
        let vid = id_of(&v);
        let differs = vid != run.output;
        out.report.compared += 1;
        out.report.differing += differs as usize;
        let v = match &n.op {
            Op::Within { local, .. } => {
                let recorded = get(repo, &run.output, &mut cache)?;
                out.report.judge(i, &n.op, &recorded, &v);
                if differs {
                    out.reruns.push((i, repo.rerun(&record, Some(&v.encode()))?));
                }
                if *local { recorded } else { v }
            }
            _ if differs && !covered[i] => {
                return Err(Error::Nondeterministic { key: key.ref_name()?, recorded: run.output, now: vid });
            }
            _ => v,
        };
        rec.push(run.output);
        now.push(Cow::Owned(v));
    }
    Ok(out)
}
