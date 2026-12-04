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
//!
//! Checks (E679): a per-node check reruns each step on the values its step
//! recorded as inputs, so steps can be checked apart. The nodes whose work
//! reaches `check_min_work` run on up to `check_threads` threads, the rest
//! in order, and each is compared with its record as when checked one at a
//! time; the first node in order whose bits differ is the one reported.
//!
//! Whole-graph checks in parts (E680): a whole graph's first run that
//! splits into parts of about `check_min_work` each also files the values
//! at the cuts between them, in one parts record named by a note on the
//! graph's own step, so a run still files one step ref; its check then
//! runs every part at once, each from the recorded values it reads, and
//! compares each cut and the outputs with their records.
//!
//! Known values (E681): a whole graph's inputs and outputs, once hashed,
//! are kept with their ids for the store handle that hashed them, and a
//! value that matches one of its handle's bit for bit takes its id without
//! being hashed again (`known_bytes`), so a rerun or a check of a small
//! graph pays a compare for each value, not a hash.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ikam_kernel::spec::{self, Key, Local, Origin, Spec, Ty, Value};
use ikam_kernel::stepcache::{StepKey, StepKind};
use ikam_kernel::{Arg, Check, Db, Id, MemStore, Repo, Run, Store, func};

use crate::bounds::{Report, coverage};
use crate::eval::{Arith, Env, apply, apply_with, eval_kept, last_readers, with_args};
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
    /// The threads a per-node check runs its heavy nodes on, each from the
    /// values its step recorded as inputs (E679): 0, the default, is every
    /// core the machine offers; 1 checks one node at a time, in order.
    pub check_threads: usize,
    /// The least work, in multiply-adds as the inputs' shapes give it, for
    /// a node to be checked on a thread of its own (E679, E680; default 2^18, a
    /// product of two 64 by 64 matrices). A check with fewer than two
    /// such nodes runs one node at a time.
    pub check_min_work: u64,
    /// Whether a whole graph's first run that splits into two or more parts
    /// of `check_min_work` files the values at the cuts between them, so
    /// that its checks run the parts at once (E680; on by default). The
    /// cost is one more object, holding the cut values, on such a run.
    pub check_parts: bool,
    /// The most a whole graph's first run may spend filing its cut values,
    /// in percent of the graph's work, each value priced at
    /// `check_parts_price` an element; fewer parts are tried when the cuts
    /// cost more, and none when even two do (E680; default 10).
    pub check_parts_percent: u32,
    /// What filing one element of a cut value costs, in multiply-adds
    /// (E680; default 16: stored as is on a disk store, about 20 on
    /// `FsStore`, 8 on the pack store, 4 in memory; compressed, about 45
    /// more). A node read across a cut that reads only inputs and
    /// constants, and costs less to compute than to file, is computed
    /// again by the part that reads it instead of filed.
    pub check_parts_price: u64,
    /// File cut values as they are, uncompressed (the kernel's
    /// `raw_hot_writes`, E680; default on): a cut costs its copy into the
    /// store, and its bytes stay as they are until the cold pass or a
    /// repack. Off, cut values are compressed as other step values are.
    pub check_parts_raw: bool,
    /// Store step values as they are, uncompressed (the kernel's
    /// `raw_hot_writes`, E683; default on): a first run's values cost their
    /// copy into the store instead of their compression (a 128 KB value:
    /// about 15 us against 750 us in memory), and a per-node check reads
    /// the values its steps recorded as inputs without decompressing or
    /// hashing them, each compared bit for bit with the value the check
    /// computes for its node before any node it fed is judged. The cost is
    /// room: values are not compressed or matched against similar ones
    /// until the cold pass or a repack does it, so a store holds more
    /// bytes meanwhile (1.0 to 3.6 times as many in E683's benchmark, most
    /// where values are alike). Off, values are compressed as they are
    /// written.
    pub raw_values: bool,
    /// What an element of an op's output costs a check, in multiply-adds
    /// of a product, for the ops that cost more than reading and writing
    /// it (E683): words `op=price` apart by spaces, the ops by their names
    /// in a graph's encoding (default `tanh=90 exp=51 ln=42 sin=35 cos=35
    /// sqrt=13`, as `pinned` arithmetic took on a 4-core Xeon against its
    /// 128 by 128 product). An op not named costs the elements it reads or
    /// writes, whichever are more. A check plans its threads and a first
    /// run its parts by these costs, so a node of `tanh` over 16,384
    /// elements, about two thirds of that product, is run on a thread of
    /// its own as the product is.
    pub op_prices: String,
    /// The most bytes of values a process keeps with their ids (E681;
    /// default 32 MiB, 0 for none): a whole graph's inputs and outputs, once
    /// hashed, are kept, and a value that matches a kept one bit for bit,
    /// shape and data, takes its id with a compare in place of a hash
    /// (about ten times cheaper); one still not here is stored. Values are
    /// kept for the store handle that hashed them, so a repo matches only
    /// its own. Past the limit every kept value is dropped at once, and a
    /// value of more than a quarter of it is not kept.
    pub known_bytes: u64,
}

/// `StepOptions::op_prices` by default (E683).
const OP_PRICES: &str = "tanh=90 exp=51 ln=42 sin=35 cos=35 sqrt=13";

impl Default for StepOptions {
    fn default() -> StepOptions {
        StepOptions {
            platform: "pinned".into(),
            salt: String::new(),
            batch: true,
            plain_writes: true,
            sync_later: true,
            check_threads: 0,
            check_min_work: 1 << 18,
            check_parts: true,
            check_parts_percent: 10,
            check_parts_price: 16,
            check_parts_raw: true,
            raw_values: true,
            op_prices: OP_PRICES.into(),
            known_bytes: 32 << 20,
        }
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
    Key {
        name: "compute.steps.check_threads",
        ty: Ty::Int,
        default: "0",
        doc: "threads a per-node check runs its heavy nodes on, each from the values its step recorded as inputs; 0 is every core, 1 one node at a time (steps only)",
        since: "E679",
    },
    Key {
        name: "compute.steps.check_min_work",
        ty: Ty::Int,
        default: "262144",
        doc: "the least work (multiply-adds) for a node to be checked on a thread of its own (steps only)",
        since: "E679",
    },
    Key {
        name: "compute.steps.check_parts",
        ty: Ty::Bool,
        default: "true",
        doc: "a whole graph's first run that splits into parts files the values at its cuts, so its checks run the parts at once (steps only)",
        since: "E680",
    },
    Key {
        name: "compute.steps.check_parts_percent",
        ty: Ty::Int,
        default: "10",
        doc: "the most a whole graph's first run may spend filing its cut values, in percent of the graph's work (steps only)",
        since: "E680",
    },
    Key {
        name: "compute.steps.check_parts_price",
        ty: Ty::Int,
        default: "16",
        doc: "what filing one element of a cut value costs, in multiply-adds (steps only)",
        since: "E680",
    },
    Key {
        name: "compute.steps.check_parts_raw",
        ty: Ty::Bool,
        default: "true",
        doc: "cut values are filed uncompressed, left for the cold pass or a repack to compress (steps only)",
        since: "E680",
    },
    Key {
        name: "compute.steps.raw_values",
        ty: Ty::Bool,
        default: "true",
        doc: "step values are stored uncompressed, left for the cold pass or a repack to compress, and a per-node check reads them without hashing, comparing each with the value it computes (steps only)",
        since: "E683",
    },
    Key {
        name: "compute.steps.op_prices",
        ty: Ty::Str,
        default: "tanh=90 exp=51 ln=42 sin=35 cos=35 sqrt=13",
        doc: "what an element of an op's output costs a check, in multiply-adds of a product, as op=price words; ops not named cost the elements they read or write (steps only)",
        since: "E683",
    },
    Key {
        name: "compute.steps.known_bytes",
        ty: Ty::Int,
        default: "33554432",
        doc: "the most bytes of a whole graph's inputs and outputs a process keeps with their ids, so a value that matches one bit for bit is not hashed again; 0 keeps none (steps only)",
        since: "E681",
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
        let int = |k: &str, d: u64| match entries.get(k) {
            Some(Value::Num(n)) if *n >= 0.0 => *n as u64,
            _ => d,
        };
        Ok(match entries.get("compute.records") {
            Some(Value::Word(w)) if w == "memo" => Records::Memo,
            _ => Records::Steps(StepOptions {
                platform: text_of("compute.steps.platform", "pinned"),
                salt: text_of("compute.steps.salt", ""),
                batch: on("compute.steps.batch"),
                plain_writes: on("compute.steps.plain_writes"),
                sync_later: on("compute.steps.sync_later"),
                check_threads: int("compute.steps.check_threads", 0) as usize,
                check_min_work: int("compute.steps.check_min_work", 1 << 18),
                check_parts: on("compute.steps.check_parts"),
                check_parts_percent: int("compute.steps.check_parts_percent", 10) as u32,
                check_parts_price: int("compute.steps.check_parts_price", 16),
                check_parts_raw: on("compute.steps.check_parts_raw"),
                raw_values: on("compute.steps.raw_values"),
                op_prices: text_of("compute.steps.op_prices", OP_PRICES),
                known_bytes: int("compute.steps.known_bytes", 32 << 20),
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

/// Store a value, encoded where the store hashes it (E674), as it is when
/// `raw_values` says so (E683).
fn put_tensor<S: Store>(repo: &mut Repo<S>, t: &Tensor, opts: &StepOptions) -> Result<Id, Error> {
    let raw = repo.raw_hot_writes;
    repo.raw_hot_writes |= opts.raw_values;
    let put = repo.put_content_written(|b| t.encode_into(b));
    repo.raw_hot_writes = raw;
    Ok(put?.id)
}

/// A value's id, without storing it (E674).
fn id_of(t: &Tensor) -> Id {
    Id::of_content_written(|b| t.encode_into(b))
}

/// Store a value as [`put_tensor`] does, taking its id from the known
/// values when one matches it bit for bit (E681): equal shape and data bits
/// encode to the same bytes, so the id is the one a hash would give. The
/// value is stored again only when it is not here (after a gc). A value
/// hashed here becomes known. Values are kept for the store handle that
/// hashed them, so one repo's speed never tells it what another in the
/// process hashed. Only the store is asked whether it holds the bytes: a
/// repo's ledger, built on its first use by reading every object, would
/// cost a fresh repo more than the hash.
fn put_known<S: Store>(repo: &mut Repo<S>, t: &Tensor, opts: &StepOptions) -> Result<Id, Error> {
    let cap = opts.known_bytes;
    if cap == 0 {
        return put_tensor(repo, t, opts);
    }
    let key = (std::ptr::from_ref(repo.store()).addr(), known_mark(t));
    if let Some(id) = known(key, t)
        && repo.store().has(&id)
    {
        return Ok(id);
    }
    let id = put_tensor(repo, t, opts)?;
    know(key, t, id, cap);
    Ok(id)
}

/// The known values (E681): by the store handle that hashed them and a
/// mark of their bits, each value with its id, and the bytes of data kept.
struct Known {
    by: HashMap<(usize, u64), Vec<(Tensor, Id)>>,
    bytes: u64,
}

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

/// A mark of a value's shape and every data bit, in four lanes so it runs
/// at about an element a cycle; marks only pick the values to compare.
fn known_mark(t: &Tensor) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = [t.data.len() as u64, t.shape.len() as u64, 1, 2];
    let mut quads = t.data.chunks_exact(4);
    for q in &mut quads {
        for l in 0..4 {
            h[l] = (h[l] ^ q[l].to_bits()).wrapping_mul(K);
        }
    }
    for (l, v) in quads.remainder().iter().enumerate() {
        h[l] = (h[l] ^ v.to_bits()).wrapping_mul(K);
    }
    for (l, d) in t.shape.iter().enumerate() {
        h[l % 4] = (h[l % 4] ^ *d as u64).wrapping_mul(K);
    }
    (h[0] ^ h[1].rotate_left(16) ^ h[2].rotate_left(32) ^ h[3].rotate_left(48)).wrapping_mul(K)
}

/// Whether two values have the same shape and the same data bits.
fn same_bits(a: &Tensor, b: &Tensor) -> bool {
    a.shape == b.shape
        && a.data.len() == b.data.len()
        && a.data.chunks(64).zip(b.data.chunks(64)).all(|(x, y)| {
            x.iter().zip(y).fold(0u64, |d, (p, q)| d | (p.to_bits() ^ q.to_bits())) == 0
        })
}

/// The id of a known value matching `t` bit for bit.
fn known(key: (usize, u64), t: &Tensor) -> Option<Id> {
    let kept = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    kept.as_ref()?.by.get(&key)?.iter().find(|(k, _)| same_bits(k, t)).map(|(_, id)| *id)
}

/// Keep `t` with its id, within `cap` bytes of data.
fn know(key: (usize, u64), t: &Tensor, id: Id, cap: u64) {
    let size = 8 * t.data.len() as u64;
    if size > cap / 4 {
        return;
    }
    let mut kept = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_with(|| Known { by: HashMap::new(), bytes: 0 });
    if kept.bytes + size > cap {
        kept.by.clear();
        kept.bytes = 0;
    }
    let same = kept.by.entry(key).or_default();
    if same.iter().any(|(_, k)| *k == id) {
        return;
    }
    // A few values to a mark at most: a mark shared more is a sweep of
    // values alike in every bit the mark folds, and a compare each costs
    // more than it saves.
    if same.len() >= 4 {
        let gone: u64 = same.iter().map(|(v, _)| 8 * v.data.len() as u64).sum();
        same.clear();
        kept.bytes -= gone;
    }
    same.push((t.clone(), id));
    kept.bytes += size;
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
    if check && let Some(out) = check_apart(repo, g, env, opts)? {
        return Ok(out);
    }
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
            let id = put_tensor(repo, t, opts)?;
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
        let id = put_tensor(repo, &out, opts)?;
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

/// A node's work in multiply-adds, from its inputs' and output's shapes:
/// a product's rows by inner by columns, an op `prices` names its output's
/// elements at its price (E683), any other op the larger of what it reads
/// and what it writes.
fn work(op: &Op, args: &[usize], shapes: &[Vec<usize>], out: usize, prices: &Prices) -> u64 {
    let n = |i: usize| shapes[i].iter().map(|d| *d as u64).product::<u64>();
    match op {
        Op::MatMul if args.len() == 2 => n(args[0]) * shapes[args[1]].last().map_or(1, |c| *c as u64),
        _ => {
            let moved = args.iter().map(|a| n(*a)).sum::<u64>().max(n(out));
            prices.of(op).map_or(moved, |p| moved.max(n(out).saturating_mul(p)))
        }
    }
}

/// `StepOptions::op_prices` read (E683): each named op's price.
struct Prices(Vec<(&'static str, u64)>);

impl Prices {
    fn of_options(opts: &StepOptions) -> Prices {
        Prices(
            (opts.op_prices.split_whitespace())
                .filter_map(|w| {
                    let (op, price) = w.split_once('=')?;
                    let price: u64 = price.parse().ok()?;
                    PRICED.iter().find(|n| **n == op).map(|n| (*n, price))
                })
                .collect(),
        )
    }

    fn of(&self, op: &Op) -> Option<u64> {
        let name = match op {
            Op::Exp => "exp",
            Op::Ln => "ln",
            Op::Sin => "sin",
            Op::Cos => "cos",
            Op::Tanh => "tanh",
            Op::Sqrt => "sqrt",
            Op::Div => "div",
            Op::Cumsum => "cumsum",
            Op::RevCumsum => "revcumsum",
            Op::Sum => "sum",
            Op::Transpose => "transpose",
            _ => return None,
        };
        self.0.iter().rev().find(|(n, _)| *n == name).map(|(_, p)| *p)
    }
}

/// The ops `StepOptions::op_prices` may price: those whose cost is their
/// output's elements (a product's is its multiply-adds).
const PRICED: [&str; 11] = ["exp", "ln", "sin", "cos", "tanh", "sqrt", "div", "cumsum", "revcumsum", "sum", "transpose"];

/// The threads a check with `check_threads` 0 runs on: every core the
/// machine offers, asked once (the answer reads files on Linux).
fn cores() -> usize {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// The threads a check runs on: `check_threads`, or every core for 0.
fn threads(opts: &StepOptions) -> usize {
    match opts.check_threads {
        0 => cores(),
        n => n,
    }
}

/// A node computed on a check's thread: its value and the value's id.
type Ran = Result<(Tensor, Id), Error>;

/// A per-node check with its heavy nodes run apart (E679). Every node's
/// step is found first, under the outputs the steps recorded; the nodes
/// whose work reaches `check_min_work` are then computed on threads, each
/// from the values its step recorded as inputs, and every node is
/// compared with its record in order, the rest computed there as in the
/// check one at a time. A node upstream whose bits differ is reported at
/// its own place before any node that read it, as one at a time. `None`
/// (the check runs one node at a time) with one thread, with fewer than
/// two heavy nodes, or when a node has no step or its output is not here.
fn check_apart<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    env: &Env,
    opts: &StepOptions,
) -> Result<Option<(Vec<Id>, Stats)>, Error> {
    let threads = threads(opts);
    if threads < 2 {
        return Ok(None);
    }
    let inputs: BTreeMap<String, Vec<usize>> = env.iter().map(|(k, t)| (k.clone(), t.shape.clone())).collect();
    let Ok(shapes) = g.shapes(&inputs) else {
        return Ok(None);
    };
    let prices = Prices::of_options(opts);
    let heavy: Vec<(usize, u64)> = (g.nodes.iter().enumerate())
        .filter(|(_, n)| !matches!(n.op, Op::Input(_) | Op::Const(_)))
        .map(|(i, n)| (i, work(&n.op, &n.args, &shapes, i, &prices)))
        .filter(|(_, w)| *w >= opts.check_min_work)
        .collect();
    if heavy.len() < 2 {
        return Ok(None);
    }
    // Every step, under the recorded outputs.
    let mut ids: Vec<Id> = Vec::with_capacity(g.nodes.len());
    let mut records: Vec<Option<(Id, StepKey)>> = Vec::with_capacity(g.nodes.len());
    let mut cache: HashMap<Id, Cow<'_, Tensor>> = HashMap::new();
    for n in &g.nodes {
        if let Op::Input(name) = &n.op {
            let t = env.get(name).ok_or_else(|| Error::MissingInput(name.clone()))?;
            let id = put_tensor(repo, t, opts)?;
            cache.entry(id).or_insert(Cow::Borrowed(t));
            ids.push(id);
            records.push(None);
            continue;
        }
        let key = opts.key(Id::of_content(&op_bytes(&n.op)), n.args.iter().map(|a| Arg::Whole(ids[*a])).collect());
        let Some((record, run)) = repo.step_cache_get(&key)? else {
            return Ok(None);
        };
        if !repo.has_content(&run.output)? {
            return Ok(None);
        }
        ids.push(run.output);
        records.push(Some((record, key)));
    }
    // The heavy nodes' inputs, as their steps recorded them. A value
    // stored as it is (`raw_values`) is read without its hash (E683): it is
    // compared bit for bit below with the value this check computes for
    // its node, which comes before every node that read it.
    let mut unhashed: HashSet<Id> = HashSet::new();
    for (i, _) in &heavy {
        for a in &g.nodes[*i].args {
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(ids[*a]) {
                let bytes = match repo.read_unhashed(&ids[*a])? {
                    Some(b) => {
                        unhashed.insert(ids[*a]);
                        b
                    }
                    None => repo.read_content(&ids[*a])?,
                };
                e.insert(Cow::Owned(Tensor::decode(&bytes)?));
            }
        }
    }
    // The heaviest first, each to the least loaded thread.
    let mut by_work = heavy.clone();
    by_work.sort_by_key(|b| std::cmp::Reverse(b.1));
    let mut buckets: Vec<(u64, Vec<usize>)> = vec![(0, Vec::new()); threads.min(heavy.len())];
    for (i, w) in by_work {
        let b = buckets.iter_mut().min_by_key(|b| b.0).expect("a thread");
        b.0 += w;
        b.1.push(i);
    }
    // The first bucket runs on the calling thread (E683), the rest on
    // threads of their own.
    let ran: Vec<(usize, Ran)> = std::thread::scope(|s| {
        let (cache, ids) = (&cache, &ids);
        let run = move |nodes: &[usize]| {
            (nodes.iter())
                .map(|&i| {
                    let n = &g.nodes[i];
                    let refs: Vec<&Tensor> = n.args.iter().map(|a| cache[&ids[*a]].as_ref()).collect();
                    (
                        i,
                        apply(&n.op, &refs, env).map(|out| {
                            let id = id_of(&out);
                            (out, id)
                        }),
                    )
                })
                .collect::<Vec<_>>()
        };
        let handles: Vec<_> = buckets[1..].iter().map(|(_, nodes)| s.spawn(move || run(nodes))).collect();
        let mut all = run(&buckets[0].1);
        all.extend(handles.into_iter().flat_map(|h| h.join().expect("a check thread")));
        all
    });
    let mut ran: HashMap<usize, Ran> = ran.into_iter().collect();
    // Every node in order, compared with its record.
    let mut stats = Stats::default();
    for (i, n) in g.nodes.iter().enumerate() {
        let Some((record, key)) = &records[i] else {
            continue;
        };
        let (out, id) = match ran.remove(&i) {
            Some(r) => r?,
            None => {
                let refs: Vec<&Tensor> = n.args.iter().map(|a| cache[&ids[*a]].as_ref()).collect();
                let out = apply(&n.op, &refs, env)?;
                let id = id_of(&out);
                (out, id)
            }
        };
        if id != ids[i] {
            let r = repo.rerun(record, Some(&out.encode()))?;
            return Err(Error::Nondeterministic { key: key.ref_name()?, recorded: r.first, now: r.now });
        }
        // A value read without its hash that is not the one computed here:
        // the nodes that read it are judged one at a time instead.
        if unhashed.contains(&id) && !same_bits(&cache[&id], &out) {
            return Ok(None);
        }
        stats.hits += 1;
        cache.insert(id, Cow::Owned(out));
    }
    Ok(Some((g.outputs.iter().map(|o| ids[*o]).collect(), stats)))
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
        args.push(Arg::Whole(put_known(repo, t, opts)?));
    }
    let key = opts.key(*graph, args.clone());
    let found = repo.step_cache_get(&key)?;
    if let Some((_, run)) = &found
        && check
        && let Some(ids) = check_parts(repo, g, graph, env, opts, run)?
    {
        return Ok((ids, true));
    }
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
    // Only the outputs and, on a first run cut into parts, the values at
    // the cuts are kept; every other value goes once its last reader has
    // run (E680).
    let parted = found.is_none() && opts.check_parts && threads(opts) >= 2;
    let plan = plan(g, graph, env, opts, parted);
    let vals = eval_kept(g, env, Arith::Pinned, &plan.last)?;
    let kept = |i: usize| vals[i].as_ref().expect("outputs and cuts are kept");
    let mut ids = Vec::new();
    for o in &g.outputs {
        ids.push(put_known(repo, kept(*o), opts)?);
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
            // The parts go on the step's own record, so a run files one
            // ref (E680).
            let notes = match &plan.parts {
                Some(parts) => vec![(PARTS_NOTE.to_string(), file_parts(repo, parts, kept, opts)?.to_hex())],
                None => Vec::new(),
            };
            let run = repo.step_put_noted(&key, None, &list, &notes)?;
            kept_list(&run.output, Some(&ids));
            Ok((ids, false))
        }
    }
}

/// A whole graph cut into parts (E680): `bounds` are the node indices the
/// parts start at, then the node count; `cuts` the nodes read by a later
/// part than their own, whose values are filed.
struct Parts {
    bounds: Vec<usize>,
    cuts: Vec<usize>,
}

/// A stored graph's plan for a whole-graph run (E680): the parts a check
/// would run, if any, and each node's last reader with the outputs and
/// the cuts kept (`eval::last_readers`).
struct Plan {
    parts: Option<Parts>,
    last: Vec<usize>,
}

type PlanKey = (Id, Vec<Vec<usize>>, usize, u64, u32, u64, String);

/// The plan for `g` (stored as `graph`) over `env`'s shapes, with parts
/// when `parted`. Plans are kept by the graph's id and, with parts, its
/// inputs' shapes and the options they rest on, so a sweep plans once (at
/// most 256 plans).
fn plan(g: &Graph, graph: &Id, env: &Env, opts: &StepOptions, parted: bool) -> Arc<Plan> {
    static KEPT: Mutex<Option<HashMap<PlanKey, Arc<Plan>>>> = Mutex::new(None);
    let key: PlanKey = match parted {
        true => (
            *graph,
            input_names(g, graph).iter().map(|n| env.get(n).map_or(Vec::new(), |t| t.shape.clone())).collect(),
            threads(opts),
            opts.check_min_work,
            opts.check_parts_percent,
            opts.check_parts_price,
            opts.op_prices.clone(),
        ),
        false => (*graph, Vec::new(), 0, 0, 0, 0, String::new()),
    };
    if let Some(p) = KEPT.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(&key) {
        return p.clone();
    }
    let parts = match parted {
        true => sizes(g, env).and_then(|s| plan_parts(g, &s, opts)),
        false => None,
    };
    let last = last_readers(g, parts.as_ref().map_or(&[], |p| &p.cuts));
    let plan = Arc::new(Plan { parts, last });
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_with(HashMap::new);
    if kept.len() >= 256 {
        kept.clear();
    }
    kept.insert(key, plan.clone());
    plan
}

/// A value's size as a plan needs it: its element count, its rank, and
/// its two dimensions when it has two.
#[derive(Clone, Copy)]
struct Size {
    len: u64,
    rank: usize,
    dims: [u64; 2],
}

impl Size {
    fn of(shape: &[usize]) -> Size {
        let d = |i: usize| shape.get(i).map_or(1, |d| *d as u64);
        Size { len: shape.iter().product::<usize>() as u64, rank: shape.len(), dims: [d(0), d(1)] }
    }

    fn flat(len: u64) -> Size {
        Size { len, rank: 1, dims: [len, 1] }
    }
}

/// Every node's size over `env`, by `Graph::shapes`'s rules without its
/// checks or a vector a node; `None` for a missing input. A graph whose
/// shapes do not fit fails in the evaluation that follows.
fn sizes(g: &Graph, env: &Env) -> Option<Vec<Size>> {
    let mut out: Vec<Size> = Vec::with_capacity(g.nodes.len());
    for n in &g.nodes {
        let a = |k: usize| n.args.get(k).map_or(Size::flat(0), |i| out[*i]);
        let s = match &n.op {
            Op::Input(name) => Size::of(&env.get(name)?.shape),
            Op::Const(t) => Size::of(&t.shape),
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Max | Op::Gt => match a(0).rank {
                0 => a(1),
                _ => a(0),
            },
            Op::Neg
            | Op::Exp
            | Op::Ln
            | Op::Sin
            | Op::Cos
            | Op::Tanh
            | Op::Sqrt
            | Op::Within { .. }
            | Op::Cumsum
            | Op::RevCumsum => a(0),
            Op::Sum => Size::of(&[]),
            Op::Slice { len, .. } => Size::flat(*len as u64),
            Op::Pad { total, .. } => Size::flat(*total as u64),
            Op::Concat => Size::flat(n.args.iter().map(|i| out[*i].len).sum()),
            Op::Fill { shape } | Op::Reshape { shape } => Size::of(shape),
            Op::MatMul => {
                let (r, c) = (a(0).dims[0], a(1).dims[1]);
                Size { len: r * c, rank: 2, dims: [r, c] }
            }
            Op::Transpose => {
                let [r, c] = a(0).dims;
                Size { len: r * c, rank: 2, dims: [c, r] }
            }
        };
        out.push(s);
    }
    Some(out)
}

/// A node's cost to a check, in multiply-adds, from the sizes: E679's
/// work, with an op `prices` names at its price (E683), and 128 for the op
/// itself (a chain of small ops costs about that a node); inputs and
/// constants cost nothing and are never cut.
fn cost(g: &Graph, sizes: &[Size], i: usize, prices: &Prices) -> u64 {
    let n = &g.nodes[i];
    match &n.op {
        Op::Input(_) | Op::Const(_) => 0,
        Op::MatMul if n.args.len() == 2 => sizes[n.args[0]].len * sizes[n.args[1]].dims[1] + 128,
        op => {
            let moved = n.args.iter().map(|a| sizes[*a].len).sum::<u64>().max(sizes[i].len);
            prices.of(op).map_or(moved, |p| moved.max(sizes[i].len.saturating_mul(p))) + 128
        }
    }
}

/// The parts a whole graph's check would run at once, from the nodes'
/// sizes: up to as many as the check's threads, each of about
/// `check_min_work` or more. For each count of parts the cuts keep the
/// costliest part as cheap as that count can (E683); the count kept is the
/// one whose costliest part and `check_min_work` for each part cost least,
/// so a part that would shorten the check by less than a thread is worth
/// is not cut. A value a later part reads is a cut, unless it reads only
/// inputs and constants and costs less to compute than to file (`again`):
/// that part computes it again. Counts whose cuts would cost more to file
/// than `check_parts_percent` of the work, at `check_parts_price` an
/// element, are not taken; `None` when no count of two or more is.
fn plan_parts(g: &Graph, sizes: &[Size], opts: &StepOptions) -> Option<Parts> {
    let n = g.nodes.len();
    let prices = Prices::of_options(opts);
    let costs: Vec<u64> = (0..n).map(|i| cost(g, sizes, i, &prices)).collect();
    let price = opts.check_parts_price;
    let cheap: Vec<bool> = (0..n)
        .map(|i| costs[i] != 0 && again(g, i) && costs[i] < price.saturating_mul(sizes[i].len))
        .collect();
    let total: u64 = costs.iter().sum();
    let most = (total / opts.check_min_work.max(1)).min(threads(opts) as u64) as usize;
    let budget = total / 100 * opts.check_parts_percent as u64;
    let mut tried: Vec<(u64, Vec<usize>)> = Vec::new();
    for parts in 2..=most {
        let (top, bounds) = split(&costs, parts);
        if bounds.len() >= 3 && !tried.iter().any(|(_, b)| *b == bounds) {
            let count = bounds.len() as u64 - 1;
            tried.push((top.saturating_add(count.saturating_mul(opts.check_min_work)), bounds));
        }
    }
    // Cheapest first; of two that cost the same, fewer parts.
    tried.sort_by_key(|(score, bounds)| (*score, bounds.len()));
    for (_, bounds) in tried {
        let mut cuts: Vec<usize> = Vec::new();
        for w in bounds.windows(2).skip(1) {
            for i in w[0]..w[1] {
                cuts.extend(g.nodes[i].args.iter().filter(|a| costs[**a] != 0 && !cheap[**a] && **a < w[0]));
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        if cuts.iter().map(|c| price.saturating_mul(sizes[*c].len)).sum::<u64>() <= budget {
            return Some(Parts { bounds, cuts });
        }
    }
    None
}

/// Bounds that cut `costs` into at most `parts` runs in order, the
/// costliest as cheap as `parts` runs can make it, with that cost: each run
/// is filled while it stays within the least limit that needs no more runs
/// (found by halving).
fn split(costs: &[u64], parts: usize) -> (u64, Vec<usize>) {
    let fill = |limit: u64| {
        let mut bounds = vec![0];
        let mut acc = 0u64;
        for (i, &c) in costs.iter().enumerate() {
            if acc > 0 && acc.saturating_add(c) > limit {
                bounds.push(i);
                acc = 0;
            }
            acc = acc.saturating_add(c);
        }
        bounds.push(costs.len());
        bounds
    };
    let (mut lo, mut hi) = (costs.iter().copied().max().unwrap_or(0), costs.iter().sum::<u64>());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fill(mid).len() - 1 <= parts {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    (lo, fill(lo))
}

/// Whether node `i` reads only inputs and constants, so a part can
/// compute it again from the run's own inputs.
fn again(g: &Graph, i: usize) -> bool {
    let leaf = |a: &usize| matches!(g.nodes[*a].op, Op::Input(_) | Op::Const(_));
    !leaf(&i) && g.nodes[i].args.iter().all(leaf)
}

/// The note on a whole graph's record that names its parts (E680).
const PARTS_NOTE: &str = "compute.parts";

/// The head of a parts record.
const PARTS_HEAD: &[u8] = b"ikam-compute parts 1\n";

/// Files the parts record and returns its id: a head, the bounds (a
/// count, then each, u32 little-endian), then each cut's node index, its
/// value's length (u32) and the value, so a run files one object for its
/// parts. The record is named by a note on the whole graph's step, which
/// gc does not follow, so after a gc that drops it a check runs in order.
fn file_parts<'a, S: Store>(
    repo: &mut Repo<S>,
    parts: &Parts,
    kept: impl Fn(usize) -> &'a Tensor,
    opts: &StepOptions,
) -> Result<Id, Error> {
    let mut bytes = PARTS_HEAD.to_vec();
    bytes.extend((parts.bounds.len() as u32).to_le_bytes());
    for b in &parts.bounds {
        bytes.extend((*b as u32).to_le_bytes());
    }
    for c in &parts.cuts {
        bytes.extend((*c as u32).to_le_bytes());
        let at = bytes.len();
        bytes.extend([0; 4]);
        kept(*c).encode_into(&mut bytes);
        let len = (bytes.len() - at - 4) as u32;
        bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
    let raw = repo.raw_hot_writes;
    repo.raw_hot_writes |= opts.check_parts_raw;
    let id = repo.put_content(&bytes).map(|w| w.id);
    repo.raw_hot_writes = raw;
    Ok(id?)
}

/// Each cut's node and where its value's bytes lie in a parts record.
type CutBytes = Vec<(usize, std::ops::Range<usize>)>;

/// A parts record's bounds and cuts (each node and where its value's bytes
/// lie in the record), or `None` when they do not fit a graph of `n`
/// nodes.
fn read_parts(bytes: &[u8], n: usize) -> Option<(Vec<usize>, CutBytes)> {
    let u = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap()) as usize;
    let mut at = PARTS_HEAD.len();
    if !bytes.starts_with(PARTS_HEAD) {
        return None;
    }
    let k = u(bytes.get(at..at + 4)?);
    let bounds: Vec<usize> = bytes.get(at + 4..at + 4 + 4 * k)?.chunks_exact(4).map(u).collect();
    if k < 3 || bounds[0] != 0 || bounds[k - 1] != n || bounds.windows(2).any(|w| w[0] >= w[1]) {
        return None;
    }
    at += 4 + 4 * k;
    let mut cuts: CutBytes = Vec::new();
    while at < bytes.len() {
        let (i, len) = (u(bytes.get(at..at + 4)?), u(bytes.get(at + 4..at + 8)?));
        if i >= n || cuts.last().is_some_and(|c| c.0 >= i) || bytes.len() - (at + 8) < len {
            return None;
        }
        cuts.push((i, at + 8..at + 8 + len));
        at += 8 + len;
    }
    Some((bounds, cuts))
}

/// A whole graph's check in parts (E680): every part at once, each from
/// the recorded values it reads at the cuts, each cut compared with its
/// record and the outputs with the step's list. A cut read before its own
/// part checked it is checked there, so every value a part read is the one
/// a check in order computes; so the record is read without hashing it
/// while it is stored as it is (E683): bytes of another content can only
/// send the check in order. The threads start while this one reads the
/// record, and each part decodes the cuts it reads (E683). `None` (the
/// check runs the graph in order) with one thread, options that would cut
/// the graph into no parts (so a small graph's check reads no parts
/// record), no note naming one, a record not here (gc does not follow
/// notes), or any difference or error, which the check in order then
/// reports as before.
fn check_parts<S: Store>(
    repo: &mut Repo<S>,
    g: &Graph,
    graph: &Id,
    env: &Env,
    opts: &StepOptions,
    run: &Run,
) -> Result<Option<Vec<Id>>, Error> {
    let threads = threads(opts);
    let Some(rec) = run.note(PARTS_NOTE).and_then(|h| h.parse::<Id>().ok()) else {
        return Ok(None);
    };
    let planned = plan(g, graph, env, opts, true);
    let Some(parts) = planned.parts.as_ref().filter(|_| threads >= 2) else {
        return Ok(None);
    };
    let workers = threads.min(parts.bounds.len() - 1);
    let plan = plan(g, graph, env, opts, false);
    let last = &plan.last;
    let leaf = |a: usize| match &g.nodes[a].op {
        Op::Input(name) => env.get(name),
        Op::Const(t) => Some(t),
        _ => None,
    };
    // The record's bytes, its bounds and where each cut's value lies in
    // it, set once by this thread (`None` for no usable record).
    type Got = (Vec<u8>, Vec<usize>, CutBytes);
    let got: std::sync::OnceLock<Option<Got>> = std::sync::OnceLock::new();
    // Worker `w` runs parts w, w + workers, ...; worker 0 on this thread.
    let work = |w: usize| -> Option<Vec<(usize, Tensor)>> {
        let (bytes, bounds, recorded) = got.wait().as_ref()?;
        let value = |k: usize| Tensor::decode(&bytes[recorded[k].1.clone()]).ok();
        let at = |a: usize| recorded.binary_search_by_key(&a, |c| c.0).ok();
        let chunks: Vec<(usize, usize)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
        let mut outs = Vec::new();
        for &(start, end) in chunks.iter().skip(w).step_by(workers) {
            // What this part reads from an earlier one: a cut's recorded
            // value, or one computed again from the inputs (`again`), or
            // the check runs in order.
            let mut read: Vec<(usize, Tensor)> = Vec::new();
            for i in start..end {
                for &a in &g.nodes[i].args {
                    if a < start && leaf(a).is_none() && !read.iter().any(|(k, _)| *k == a) {
                        let v = match at(a) {
                            Some(k) => value(k)?,
                            None if again(g, a) => {
                                let n = &g.nodes[a];
                                with_args(&n.args, leaf, |args| apply(&n.op, args, env))?.ok()?
                            }
                            None => return None,
                        };
                        read.push((a, v));
                    }
                }
            }
            // The cuts in this part, each compared with its record where
            // it is computed; inputs and constants are read where used.
            let (first, past) =
                (recorded.partition_point(|c| c.0 < start), recorded.partition_point(|c| c.0 < end));
            let mut next = first;
            let mut local: Vec<Option<Tensor>> = vec![None; end - start];
            for i in start..end {
                let n = &g.nodes[i];
                if matches!(n.op, Op::Input(_) | Op::Const(_)) {
                    continue;
                }
                let get = |a: usize| match a >= start {
                    true => local[a - start].as_ref().or_else(|| leaf(a)),
                    false => leaf(a).or_else(|| read.iter().find(|(k, _)| *k == a).map(|(_, v)| v)),
                };
                let out = with_args(&n.args, get, |args| apply(&n.op, args, env))?.ok()?;
                if next < past && recorded[next].0 == i {
                    // Equal bits encode to the recorded bytes; a NaN of
                    // another payload checks in order.
                    if !same_bits(&out, &value(next)?) {
                        return None;
                    }
                    next += 1;
                }
                for a in n.args.iter().filter(|a| **a >= start && last[**a] == i) {
                    local[*a - start] = None;
                }
                if last[i] != i {
                    local[i - start] = Some(out);
                }
            }
            if next != past {
                return None;
            }
            for &o in g.outputs.iter().filter(|o| (start..end).contains(*o)) {
                if let Some(t) = local[o - start].take() {
                    outs.push((o, t));
                }
            }
        }
        Some(outs)
    };
    let (ran, read) = std::thread::scope(|s| {
        let work = &work;
        let handles: Vec<_> = (1..workers).map(|w| s.spawn(move || work(w))).collect();
        // Set however the read ends, so no worker waits for ever.
        struct Set<'a, T>(&'a std::sync::OnceLock<Option<T>>);
        impl<T> Drop for Set<'_, T> {
            fn drop(&mut self) {
                let _ = self.0.set(None);
            }
        }
        let set = Set(&got);
        let read = (|| -> Result<(), Error> {
            let bytes = match repo.read_unhashed(&rec)? {
                Some(bytes) => bytes,
                None if repo.has_content(&rec)? => repo.read_content(&rec)?,
                None => return Ok(()),
            };
            if let Some((bounds, cuts)) = read_parts(&bytes, g.nodes.len()) {
                let _ = got.set(Some((bytes, bounds, cuts)));
            }
            Ok(())
        })();
        drop(set);
        let mut all = work(0);
        for h in handles {
            let r = h.join().expect("a check thread");
            all = all.zip(r).map(|(mut a, b)| {
                a.extend(b);
                a
            });
        }
        (all, read)
    });
    read?;
    let Some(ran) = ran else {
        return Ok(None);
    };
    let ran: HashMap<usize, Tensor> = ran.into_iter().collect();
    let mut ids = Vec::with_capacity(g.outputs.len());
    for o in &g.outputs {
        let t = match &g.nodes[*o].op {
            Op::Input(name) => env.get(name),
            Op::Const(t) => Some(t),
            _ => ran.get(o),
        };
        let Some(t) = t else {
            return Ok(None);
        };
        ids.push(put_known(repo, t, opts)?);
    }
    let bytes: Vec<u8> = ids.iter().flat_map(|i| i.as_bytes().to_vec()).collect();
    let lid = Id::of_content(&bytes);
    if lid != run.output {
        return Ok(None);
    }
    if !repo.has_content(&lid)? {
        repo.put_content(&bytes)?;
    }
    kept_list(&lid, Some(&ids));
    Ok(Some(ids))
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
