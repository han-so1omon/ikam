//! A vector index of clusters kept balanced as rows change (E532), after
//! SPFresh (Xu et al., SOSP 2023) as Kosha and turbopuffer use it: rows are
//! kept in lists by their nearest centroid, a list that grows past twice
//! `list_rows` splits in two (a balanced 2-means), one that falls under a
//! quarter of it is merged into its neighbours, and after a split the rows
//! of the lists nearest it are checked against the new centroids and moved
//! where their nearest list changed (SPFresh's reassignment). A row may also
//! be kept in up to `replicas - 1` further lists whose centroid is nearly as
//! close (within `slack` of its distance to the nearest) and not nearer a
//! list already chosen than to the row (SPANN's two rules), so a query near
//! a boundary finds it from either side.
//!
//! The index is a view: each list is one content (its rows' keys and int8
//! codes) and a run of changes since it was last written, kept in one log
//! graph labelled by list and row; the centroids and the table of lists
//! are two more contents, and a graph keyed by row says which lists hold
//! each row. An update writes only its changes to the log (a chunk or so
//! of the graph for each list it touches), and a list is written again
//! only when it splits, or when its run of changes passes `fold` times
//! `list_rows`. A loaded index ([`ClusterIndex`]) holds only the centroids
//! and the table; a query reads the `probes` lists nearest it and their
//! changes, scores their codes, and rescores the best `rescore` with the
//! exact vectors in the database.
//!
//! Decisions after the first placement (splits and the reassignment after
//! them, merges) read each row's code (its vector to 1/127), not its exact
//! vector, so no row is read from the database to keep the index balanced.
//!
//! E533: with `codes: Codes::Rabitq`, each list is also kept as 1-bit
//! codes (`rabitq.rs`: 56 bytes a row at 384 dimensions, against its
//! int8 code's 384), written with the list, and a query reads those in
//! place of the int8 codes; its changes in the log are still scored by
//! their int8 codes. The int8 codes stay for keeping the lists balanced,
//! so the lists are the same either way; a spec with int8 codes searches
//! such an index by its int8 codes.
//!
//! Opt-in: nothing indexes vectors this way unless a caller asks
//! (`search.vectors.index: clusters` in a search spec for `db serve`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::bm25::Writes;
use crate::rabitq::{Block, Query, Rotation, code_len};
use crate::vectors::{Assign, code_dot_lanes, dot, dot_lanes, kmeans_with, quantize, to_f32s};
use crate::{Arg, Db, Error, Id, Keys, Node, Repo, Store, Target};

const MAGIC: &[u8; 16] = b"ikam-clusters/1\n";

/// A table whose lists may have 1-bit codes too (E533); an index without
/// them is still written as `MAGIC`.
const MAGIC_BITS: &[u8; 16] = b"ikam-clusters/2\n";

/// Rows read at a time while an index is first built.
const PAGE: usize = 4096;

/// k-means rounds for the first centroids.
const ITERS: usize = 8;

/// 2-means rounds when a list splits.
const SPLIT_ITERS: usize = 6;

/// What a query scores a list's rows by (E533).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Codes {
    /// Their int8 codes (E532).
    #[default]
    Int8,
    /// Their 1-bit codes against the list's mean, turned by the rotation
    /// `seed` gives (`rabitq.rs`), kept beside the int8 codes.
    Rabitq { seed: u64 },
}

impl Codes {
    /// The seed `Codes::Rabitq` takes unless one is given.
    pub const SEED: u64 = 533;

    pub fn name(&self) -> &'static str {
        match self {
            Codes::Int8 => "int8",
            Codes::Rabitq { .. } => "rabitq",
        }
    }
}

/// How a cluster index is built, kept and searched. A spec that changes
/// only `probes` or `rescore` searches the same index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClusterSpec {
    /// Rows a list aims at: it splits past twice this and is merged under
    /// a quarter of it.
    pub list_rows: usize,
    /// Lists a row may be kept in (1: only its nearest).
    pub replicas: usize,
    /// A row is kept in a further list too when its distance to that
    /// list's centroid is at most `1 + slack` times its distance to the
    /// nearest.
    pub slack: f32,
    /// Lists a query reads, nearest first.
    pub probes: usize,
    /// Candidates rescored with their exact vectors (at least `k`).
    pub rescore: usize,
    /// Lists nearest a split whose rows are checked against the new
    /// centroids.
    pub reassign: usize,
    /// A list is written again with its changes folded in once it has had
    /// more than this times `list_rows` changes since it was last written.
    pub fold: f32,
    /// How the index's contents and chunks are stored when it is built
    /// or updated (E536's setting): the same index either way. `Plain` by
    /// default: a log chunk planned as a slice or a template of an earlier
    /// one is read with it, so after a few updates a query read three
    /// times the bytes and took four times as long (E532).
    pub writes: Writes,
    /// Threads that place rows in a first build (never changes a result).
    pub threads: usize,
    /// What a query scores rows by (E533): int8 codes by default.
    pub codes: Codes,
}

impl Default for ClusterSpec {
    fn default() -> Self {
        ClusterSpec {
            list_rows: 1000,
            replicas: 2,
            slack: 0.1,
            probes: 16,
            rescore: 100,
            reassign: 8,
            fold: 0.1,
            writes: Writes::Plain,
            threads: 1,
            codes: Codes::Int8,
        }
    }
}

/// A cluster index of the rows under a prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clusters {
    /// The lists' centroids, `dim` f32s each, in the table's order.
    pub centroids: Id,
    /// The table of lists: each one's id, rows, changes since it was
    /// written, and content.
    pub table: Id,
    /// The log of changes: a graph labelled by list id (16 hex digits),
    /// U+001F and row key, holding the row's code (the row joined the list
    /// or its code changed) or nothing (it left).
    pub delta: Id,
    /// A graph labelled by row key: the ids of the lists holding the row.
    pub rows: Id,
    pub dim: usize,
}

/// What a built index holds (`Repo::clusters_stats`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClusterStats {
    pub lists: usize,
    /// Rows in the index (each once).
    pub rows: usize,
    /// Rows in lists, a row counted once for each list holding it.
    pub placed: usize,
    pub min_list: usize,
    pub max_list: usize,
    /// Bytes a loaded index keeps in memory: centroids and table.
    pub resident: usize,
}

/// One list in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    id: u64,
    rows: u32,
    /// Changes in the log since the list was written (at least as many as
    /// the log holds for it).
    edits: u32,
    content: Id,
    /// The list's 1-bit codes (E533), written with `content`.
    bits: Option<Id>,
}

fn encode_table(dim: usize, next: u64, lists: &[Entry]) -> Vec<u8> {
    let bits = lists.iter().any(|e| e.bits.is_some());
    let mut out = Vec::with_capacity(32 + lists.len() * if bits { 81 } else { 48 });
    out.extend_from_slice(if bits { MAGIC_BITS } else { MAGIC });
    out.extend_from_slice(&(dim as u32).to_le_bytes());
    out.extend_from_slice(&next.to_le_bytes());
    out.extend_from_slice(&(lists.len() as u32).to_le_bytes());
    for e in lists {
        out.extend_from_slice(&e.id.to_le_bytes());
        out.extend_from_slice(&e.rows.to_le_bytes());
        out.extend_from_slice(&e.edits.to_le_bytes());
        out.extend_from_slice(e.content.as_bytes());
        if bits {
            match e.bits {
                Some(b) => {
                    out.push(1);
                    out.extend_from_slice(b.as_bytes());
                }
                None => out.push(0),
            }
        }
    }
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.0.len() < n {
            return Err(Error::Decode("cluster index"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

fn decode_table(b: &[u8]) -> Result<(usize, u64, Vec<Entry>), Error> {
    let mut r = Reader(b);
    let bits = match r.take(16)? {
        m if m == MAGIC => false,
        m if m == MAGIC_BITS => true,
        _ => return Err(Error::Decode("cluster table")),
    };
    let dim = r.u32()? as usize;
    let next = r.u64()?;
    let n = r.u32()? as usize;
    let mut lists = Vec::with_capacity(n);
    for _ in 0..n {
        let id = r.u64()?;
        let rows = r.u32()?;
        let edits = r.u32()?;
        let content = Id::from_bytes(r.take(32)?.try_into().unwrap());
        let bits = match bits {
            true => match r.take(1)?[0] {
                0 => None,
                1 => Some(Id::from_bytes(r.take(32)?.try_into().unwrap())),
                _ => return Err(Error::Decode("cluster table")),
            },
            false => None,
        };
        lists.push(Entry {
            id,
            rows,
            edits,
            content,
            bits,
        });
    }
    Ok((dim, next, lists))
}

/// A list's content: its row count, keys and codes, keys in order.
fn encode_list(rows: &BTreeMap<String, Vec<u8>>, dim: usize) -> Vec<u8> {
    let keys: usize = rows.keys().map(|k| 4 + k.len()).sum();
    let mut out = Vec::with_capacity(4 + keys + rows.len() * dim);
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for k in rows.keys() {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
    }
    for code in rows.values() {
        out.extend_from_slice(code);
    }
    out
}

/// A list's keys and its codes back to back.
fn decode_list(b: &[u8], dim: usize) -> Result<(Vec<String>, &[u8]), Error> {
    let mut r = Reader(b);
    let n = r.u32()? as usize;
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        let len = r.u32()? as usize;
        let k = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Decode("cluster key"))?;
        keys.push(k.to_string());
    }
    let codes = r.take(n * dim)?;
    Ok((keys, codes))
}

/// A list's 1-bit codes (E533): its row count and keys as in its content,
/// then its rows' codes (from their int8 codes) against their mean.
fn encode_bits(rows: &BTreeMap<String, Vec<u8>>, rot: &Rotation) -> Vec<u8> {
    let vs: Vec<Vec<f32>> = rows.values().map(|c| unquantize(c)).collect();
    let block = Block::of(rot, vs.iter().map(Vec::as_slice));
    let keys: usize = rows.keys().map(|k| 4 + k.len()).sum();
    let mut out = Vec::with_capacity(12 + keys + rot.dim() * 4 + block.codes.len());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for k in rows.keys() {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
    }
    block.encode(&mut out);
    out
}

/// A list's keys and its 1-bit codes.
fn decode_bits(b: &[u8], dim: usize) -> Result<(Vec<String>, Block), Error> {
    let mut r = Reader(b);
    let n = r.u32()? as usize;
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        let len = r.u32()? as usize;
        let k = std::str::from_utf8(r.take(len)?).map_err(|_| Error::Decode("cluster key"))?;
        keys.push(k.to_string());
    }
    let (block, rest) = Block::decode(r.0, dim, n)?;
    if !rest.is_empty() {
        return Err(Error::Decode("bit codes"));
    }
    Ok((keys, block))
}

fn list_ids(b: &[u8]) -> Result<Vec<u64>, Error> {
    if !b.len().is_multiple_of(8) {
        return Err(Error::Decode("cluster row"));
    }
    Ok(b.chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect())
}

const US: char = '\u{1f}';

/// The labels of list `id`'s changes in the log start with this.
fn log_prefix(id: u64) -> String {
    format!("{id:016x}{US}")
}

/// A list's changes: row key to its code, or `None` where the row left.
type Changes = Vec<(String, Option<Vec<u8>>)>;

/// List `id`'s changes in the log under `delta`: row key to its code, or
/// `None` where the row left the list.
fn log_of<S: Store>(repo: &Repo<S>, delta: &Id, id: u64) -> Result<Changes, Error> {
    let pre = log_prefix(id);
    repo.graph_prefix(delta, &pre)?
        .into_iter()
        .map(|n| {
            let key = n.label[pre.len()..].to_string();
            match n.target {
                Target::Inline(code) => Ok((key, Some(code))),
                Target::None => Ok((key, None)),
                _ => Err(Error::Decode("cluster log")),
            }
        })
        .collect()
}

/// A list's rows: its content with its changes in the log applied.
fn list_rows<S: Store>(
    repo: &Repo<S>,
    delta: &Id,
    id: u64,
    content: Option<&Id>,
    edits: u32,
    dim: usize,
) -> Result<BTreeMap<String, Vec<u8>>, Error> {
    let mut rows = BTreeMap::new();
    if let Some(content) = content {
        let bytes = repo.read_content(content)?;
        let (keys, codes) = decode_list(&bytes, dim)?;
        for (k, c) in keys.into_iter().zip(codes.chunks_exact(dim.max(1))) {
            rows.insert(k, c.to_vec());
        }
    }
    if edits > 0 {
        for (k, c) in log_of(repo, delta, id)? {
            match c {
                Some(c) => rows.insert(k, c),
                None => rows.remove(&k),
            };
        }
    }
    Ok(rows)
}

/// A code as a vector again (each component to 1/127).
fn unquantize(code: &[u8]) -> Vec<f32> {
    code.iter().map(|&c| f32::from(c as i8) / 127.0).collect()
}

fn normalize(v: &mut [f32]) {
    let n = dot(v, v).sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

/// The lists `v` is kept in, by position in `cents`: its nearest, then up
/// to `replicas - 1` more of the next nearest whose distance is within
/// `1 + slack` of the nearest's and at most their distance to each list
/// chosen before them, nearest first (ties to the earlier list).
fn place(cents: &[f32], dim: usize, v: &[f32], spec: &ClusterSpec) -> Vec<usize> {
    let n = cents.len() / dim.max(1);
    if n == 0 {
        return Vec::new();
    }
    let want = spec.replicas.clamp(1, n);
    // The `want` best by score, kept sorted (best first).
    let mut best: Vec<(f32, usize)> = Vec::with_capacity(want + 1);
    for (c, cent) in cents.chunks_exact(dim).enumerate() {
        let s = dot_lanes(cent, v);
        if best.len() == want && s.total_cmp(&best[want - 1].0).is_le() {
            continue;
        }
        let at = best.partition_point(|b| b.0.total_cmp(&s).is_ge());
        best.insert(at, (s, c));
        best.truncate(want);
    }
    // Squared distance of unit vectors: 2 - 2 s.
    let d2 = |s: f32| (2.0 - 2.0 * s).max(0.0);
    let limit = d2(best[0].0) * (1.0 + spec.slack).powi(2);
    let mut out: Vec<usize> = vec![best[0].1];
    for &(s, c) in &best[1..] {
        if d2(s) > limit {
            break;
        }
        // SPANN's rule: not in a list whose centroid is nearer one already
        // chosen than it is to the row (two halves of one split cluster).
        let cent = &cents[c * dim..][..dim];
        if out
            .iter()
            .all(|&o| d2(s) <= d2(dot_lanes(&cents[o * dim..][..dim], cent)))
        {
            out.push(c);
        }
    }
    out
}

/// `place` for each of `vs`, on `threads` threads.
fn place_all(cents: &[f32], dim: usize, vs: &[Vec<f32>], spec: &ClusterSpec) -> Vec<Vec<usize>> {
    let threads = spec.threads.clamp(1, vs.len().max(1));
    if threads == 1 {
        return vs.iter().map(|v| place(cents, dim, v, spec)).collect();
    }
    let per = vs.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let parts: Vec<_> = vs
            .chunks(per)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|v| place(cents, dim, v, spec))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|p| p.join().expect("place thread"))
            .collect()
    })
}

/// A balanced split of `vs` in two: 2-means from the two rows farthest
/// apart (as far as two passes find), then cut at the median of which
/// centroid each row is nearer, so each half has half the rows. The halves
/// (indexes into `vs`) and their centroids.
fn split_two(vs: &[(String, Vec<f32>)], dim: usize) -> [(Vec<usize>, Vec<f32>); 2] {
    let mean = |idx: &[usize]| {
        let mut m = vec![0f32; dim];
        for &i in idx {
            for (s, x) in m.iter_mut().zip(&vs[i].1) {
                *s += x;
            }
        }
        normalize(&mut m);
        m
    };
    let all: Vec<usize> = (0..vs.len()).collect();
    let centre = mean(&all);
    let far = |from: &[f32]| {
        let mut best = (0, f32::INFINITY);
        for (i, (_, v)) in vs.iter().enumerate() {
            let s = dot(from, v);
            if s < best.1 {
                best = (i, s);
            }
        }
        best.0
    };
    let a = far(&centre);
    let b = far(&vs[a].1);
    let (mut c1, mut c2) = (vs[a].1.clone(), vs[b].1.clone());
    let mut halves = (Vec::new(), Vec::new());
    for round in 0..=SPLIT_ITERS {
        // Rows by how much nearer c1 is than c2; ties by key.
        let mut by: Vec<(f32, usize)> = vs
            .iter()
            .enumerate()
            .map(|(i, (_, v))| (dot(v, &c1) - dot(v, &c2), i))
            .collect();
        by.sort_by(|x, y| y.0.total_cmp(&x.0).then_with(|| vs[x.1].0.cmp(&vs[y.1].0)));
        let cut = if round == SPLIT_ITERS {
            by.len() / 2
        } else {
            by.partition_point(|x| x.0 >= 0.0)
                .clamp(1, by.len().saturating_sub(1).max(1))
        };
        halves = (
            by[..cut].iter().map(|x| x.1).collect(),
            by[cut..].iter().map(|x| x.1).collect(),
        );
        c1 = mean(&halves.0);
        c2 = mean(&halves.1);
    }
    [(halves.0, c1), (halves.1, c2)]
}

/// An index being built or changed: the table and centroids, the lists
/// read so far, and the rows whose lists changed.
struct Work {
    dim: usize,
    next: u64,
    /// List ids and centroids, in the same order.
    ids: Vec<u64>,
    cents: Vec<f32>,
    /// Rows of every list, its stored content (none for a list made here)
    /// and its changes in the stored log.
    rows: HashMap<u64, u32>,
    content: HashMap<u64, Id>,
    /// Their 1-bit codes, where they have them (E533).
    bits: HashMap<u64, Id>,
    edits: HashMap<u64, u32>,
    /// Lists read: row key to code, changes here applied.
    open: HashMap<u64, BTreeMap<String, Vec<u8>>>,
    /// Changes here to each list, to go in the log.
    pending: HashMap<u64, BTreeMap<String, Option<Vec<u8>>>>,
    /// Lists changed here, those to be written whole (made or split here),
    /// and stored lists taken out.
    dirty: BTreeSet<u64>,
    rebuilt: BTreeSet<u64>,
    dropped: BTreeSet<u64>,
    /// The log as stored.
    delta: Option<Id>,
    /// Rows whose lists changed (`None`: no longer in the index).
    placed: BTreeMap<String, Option<Vec<u64>>>,
    /// The rows graph as stored, when there is one.
    stored_rows: Option<Id>,
}

impl Work {
    fn pos(&self, list: u64) -> Option<usize> {
        self.ids.iter().position(|&x| x == list)
    }

    fn centroid(&self, p: usize) -> &[f32] {
        &self.cents[p * self.dim..][..self.dim]
    }

    fn new_list(&mut self, centroid: &[f32]) -> u64 {
        let id = self.next;
        self.next += 1;
        self.ids.push(id);
        self.cents.extend_from_slice(centroid);
        self.rows.insert(id, 0);
        self.edits.insert(id, 0);
        self.open.insert(id, BTreeMap::new());
        self.dirty.insert(id);
        self.rebuilt.insert(id);
        id
    }

    fn list<S: Store>(
        &mut self,
        repo: &Repo<S>,
        id: u64,
    ) -> Result<&mut BTreeMap<String, Vec<u8>>, Error> {
        if !self.open.contains_key(&id) {
            if !self.rows.contains_key(&id) {
                return Err(Error::Decode("cluster list"));
            }
            let mut rows = match self.delta {
                Some(delta) => list_rows(
                    repo,
                    &delta,
                    id,
                    self.content.get(&id),
                    self.edits[&id],
                    self.dim,
                )?,
                None => BTreeMap::new(),
            };
            for (k, c) in self.pending.get(&id).into_iter().flatten() {
                match c {
                    Some(c) => rows.insert(k.clone(), c.clone()),
                    None => rows.remove(k),
                };
            }
            self.open.insert(id, rows);
        }
        Ok(self.open.get_mut(&id).unwrap())
    }

    /// Take `row` out of `list`, which holds it. A list not read here is
    /// not read for this: the change goes in the log.
    fn remove(&mut self, list: u64, row: &str) {
        let had = match self.open.get_mut(&list) {
            Some(rows) => rows.remove(row).is_some(),
            None => true,
        };
        if had {
            *self.rows.get_mut(&list).unwrap() -= 1;
        }
        self.pending
            .entry(list)
            .or_default()
            .insert(row.to_string(), None);
        self.dirty.insert(list);
    }

    /// Put `row` in `list`, which does not hold it (or holds it with
    /// another code, as it does when a row changes in place).
    fn insert(&mut self, list: u64, row: &str, code: &[u8]) {
        let new = match self.open.get_mut(&list) {
            Some(rows) => rows.insert(row.to_string(), code.to_vec()).is_none(),
            None => self
                .pending
                .get(&list)
                .and_then(|p| p.get(row))
                .is_none_or(Option::is_none),
        };
        if new {
            *self.rows.get_mut(&list).unwrap() += 1;
        }
        self.pending
            .entry(list)
            .or_default()
            .insert(row.to_string(), Some(code.to_vec()));
        self.dirty.insert(list);
    }

    /// The lists holding each of `keys`: as changed here, else as stored.
    fn lists_of<S: Store>(
        &self,
        repo: &Repo<S>,
        keys: &BTreeSet<String>,
    ) -> Result<HashMap<String, Vec<u64>>, Error> {
        let mut out = HashMap::new();
        let mut look = BTreeSet::new();
        for k in keys {
            match self.placed.get(k) {
                Some(Some(ls)) => {
                    out.insert(k.clone(), ls.clone());
                }
                Some(None) => {
                    out.insert(k.clone(), Vec::new());
                }
                None => {
                    look.insert(k.clone());
                }
            }
        }
        if let Some(root) = self.stored_rows
            && !look.is_empty()
        {
            for (k, v) in repo.node_values(repo.graph_nodes_in(&root, &look)?)? {
                out.insert(k, list_ids(&v)?);
            }
        }
        Ok(out)
    }

    /// Move `row` from the lists `cur` to the lists `new`.
    fn apply(&mut self, row: &str, code: &[u8], cur: &[u64], new: Vec<u64>) -> Result<(), Error> {
        for &l in cur {
            if !new.contains(&l) {
                self.remove(l, row);
            }
        }
        for &l in &new {
            if !cur.contains(&l) {
                self.insert(l, row, code);
            }
        }
        self.placed.insert(row.to_string(), Some(new));
        Ok(())
    }

    fn place_ids(&self, v: &[f32], spec: &ClusterSpec) -> Vec<u64> {
        place(&self.cents, self.dim, v, spec)
            .into_iter()
            .map(|p| self.ids[p])
            .collect()
    }

    /// Split `list` in two, then move the rows of it and of the lists
    /// nearest it whose lists changed.
    fn split<S: Store>(
        &mut self,
        repo: &Repo<S>,
        list: u64,
        spec: &ClusterSpec,
    ) -> Result<bool, Error> {
        let dim = self.dim;
        let rows: Vec<(String, Vec<u8>)> = self
            .list(repo, list)?
            .iter()
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        let vs: Vec<(String, Vec<f32>)> = rows
            .iter()
            .map(|(k, c)| (k.clone(), unquantize(c)))
            .collect();
        let p = self.pos(list).ok_or(Error::Decode("cluster list"))?;
        let old: Vec<f32> = self.centroid(p).to_vec();
        let [(_, c1), (_, c2)] = split_two(&vs, dim);
        if c1 == c2 {
            return Ok(false);
        }
        self.cents[p * dim..][..dim].copy_from_slice(&c1);
        self.rebuilt.insert(list);
        let other = self.new_list(&c2);
        // The lists nearest the old centroid, the split's two aside.
        let mut near: Vec<(f32, u64)> = self
            .ids
            .iter()
            .enumerate()
            .filter(|(_, id)| **id != list && **id != other)
            .map(|(q, &id)| (dot(self.centroid(q), &old), id))
            .collect();
        near.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        near.truncate(spec.reassign);
        // The split's own rows each find their lists again.
        let keys: BTreeSet<String> = rows.iter().map(|r| r.0.clone()).collect();
        let cur = self.lists_of(repo, &keys)?;
        for ((k, code), (_, v)) in rows.iter().zip(&vs) {
            let new = self.place_ids(v, spec);
            let had = cur.get(k).cloned().unwrap_or_else(|| vec![list]);
            self.apply(k, code, &had, new)?;
        }
        // A neighbour's row moves only if a new centroid is now one of its
        // lists; the other centroids did not change. `place` keeps a list
        // only within `1 + slack` of the row's nearest, and the row's own
        // list is no nearer than that, so a row farther than that from
        // both new centroids stays without being placed again (the same
        // test `place` makes, on the same scores).
        let d2 = |s: f32| (2.0 - 2.0 * s).max(0.0);
        let grow = (1.0 + spec.slack).powi(2).max(1.0);
        let (pl, po) = (p, self.pos(other).ok_or(Error::Decode("cluster list"))?);
        let mut moving = Vec::new();
        for (_, n) in near {
            let pn = self.pos(n).ok_or(Error::Decode("cluster list"))?;
            let rows: Vec<(String, Vec<u8>)> = self
                .list(repo, n)?
                .iter()
                .filter(|(k, _)| !keys.contains(*k))
                .map(|(k, c)| (k.clone(), c.clone()))
                .collect();
            for (k, code) in rows {
                let v = unquantize(&code);
                let limit = d2(dot_lanes(self.centroid(pn), &v)) * grow;
                if d2(dot_lanes(self.centroid(pl), &v)) > limit
                    && d2(dot_lanes(self.centroid(po), &v)) > limit
                {
                    continue;
                }
                let new = place(&self.cents, dim, &v, spec);
                if new
                    .iter()
                    .any(|&q| self.ids[q] == list || self.ids[q] == other)
                {
                    moving.push((k, code, new));
                }
            }
        }
        let keys: BTreeSet<String> = moving.iter().map(|m| m.0.clone()).collect();
        let cur = self.lists_of(repo, &keys)?;
        for (k, code, new) in moving {
            let new: Vec<u64> = new.into_iter().map(|q| self.ids[q]).collect();
            let had = cur.get(&k).cloned().unwrap_or_default();
            self.apply(&k, &code, &had, new)?;
        }
        Ok(true)
    }

    /// Take `list` and its centroid out; its rows find their lists among
    /// the others.
    fn merge<S: Store>(
        &mut self,
        repo: &Repo<S>,
        list: u64,
        spec: &ClusterSpec,
    ) -> Result<(), Error> {
        let rows: Vec<(String, Vec<u8>)> = self
            .list(repo, list)?
            .iter()
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        let p = self.pos(list).ok_or(Error::Decode("cluster list"))?;
        self.ids.remove(p);
        self.cents.drain(p * self.dim..(p + 1) * self.dim);
        let keys: BTreeSet<String> = rows.iter().map(|r| r.0.clone()).collect();
        let cur = self.lists_of(repo, &keys)?;
        for (k, code) in &rows {
            let new = self.place_ids(&unquantize(code), spec);
            let had: Vec<u64> = cur
                .get(k)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|&l| l != list)
                .collect();
            self.apply(k, code, &had, new)?;
        }
        self.open.remove(&list);
        self.pending.remove(&list);
        self.rows.remove(&list);
        self.dirty.remove(&list);
        self.rebuilt.remove(&list);
        if self.content.remove(&list).is_some() {
            self.dropped.insert(list);
        }
        Ok(())
    }

    /// Split and merge the changed lists until each holds a quarter to
    /// twice `list_rows` (or a set number of rounds has passed).
    fn balance<S: Store>(&mut self, repo: &Repo<S>, spec: &ClusterSpec) -> Result<(), Error> {
        let most = spec.list_rows.max(1) * 2;
        let least = spec.list_rows / 4;
        let mut rounds = 0;
        let cap = 64 + 4 * self.ids.len();
        // Lists whose rows are too alike to part: not split again in this
        // call.
        let mut stuck: HashSet<u64> = HashSet::new();
        while rounds < cap {
            rounds += 1;
            let alive = |w: &Work, l: &u64| w.rows.contains_key(l);
            let big = self
                .dirty
                .iter()
                .find(|l| {
                    alive(self, l)
                        && !stuck.contains(l)
                        && self.rows[l] as usize > most
                        && self.rows[l] > 1
                })
                .copied();
            if let Some(l) = big {
                let before = self.rows[&l] as usize;
                // A split that leaves the list at three quarters of its
                // rows or more parts nothing.
                if !self.split(repo, l, spec)? || self.rows[&l] as usize * 4 >= before * 3 {
                    stuck.insert(l);
                }
                continue;
            }
            let small = self
                .dirty
                .iter()
                .find(|l| {
                    alive(self, l)
                        && (self.rows[l] == 0
                            || (self.ids.len() > 1 && (self.rows[l] as usize) < least))
                })
                .copied();
            match small {
                Some(l) if self.ids.len() > 1 || self.rows[&l] == 0 => self.merge(repo, l, spec)?,
                _ => break,
            }
        }
        Ok(())
    }

    /// Store the changed lists (whole, or their changes in the log), the
    /// table and the centroids, and the rows graph (`edit`: as edits of
    /// the stored one).
    fn write<S: Store>(
        mut self,
        repo: &mut Repo<S>,
        edit: bool,
        spec: &ClusterSpec,
    ) -> Result<Clusters, Error> {
        let fold = (spec.fold.max(0.0) * spec.list_rows as f32) as usize;
        let mut log: BTreeMap<String, Option<Node>> = BTreeMap::new();
        // Stored lists taken out, and lists to be written whole: their
        // changes in the log go.
        let dirty: Vec<u64> = self.dirty.iter().copied().collect();
        let mut whole = Vec::new();
        for &l in &dirty {
            let changes = self.pending.get(&l).map_or(0, BTreeMap::len);
            if self.rebuilt.contains(&l) || self.edits[&l] as usize + changes > fold {
                whole.push(l);
            }
        }
        for &l in self.dropped.iter().chain(&whole) {
            if let (true, Some(delta)) = (self.edits.get(&l).is_some_and(|&e| e > 0), self.delta) {
                for n in repo.graph_prefix(&delta, &log_prefix(l))? {
                    log.insert(n.label, None);
                }
            }
        }
        let rot = match spec.codes {
            Codes::Rabitq { seed } => Some(Rotation::new(self.dim, seed)),
            Codes::Int8 => None,
        };
        for &l in &whole {
            self.list(repo, l)?;
            let id = repo.put_derived(&encode_list(&self.open[&l], self.dim))?;
            self.content.insert(l, id);
            self.edits.insert(l, 0);
            match &rot {
                Some(rot) => {
                    let b = repo.put_derived(&encode_bits(&self.open[&l], rot))?;
                    self.bits.insert(l, b);
                }
                None => {
                    self.bits.remove(&l);
                }
            }
        }
        for &l in &dirty {
            if whole.contains(&l) {
                continue;
            }
            let pre = log_prefix(l);
            let changes = self.pending.remove(&l).unwrap_or_default();
            *self.edits.get_mut(&l).unwrap() += changes.len() as u32;
            for (k, c) in changes {
                let label = format!("{pre}{k}");
                let target = match c {
                    Some(c) => Target::Inline(c),
                    None => Target::None,
                };
                log.insert(
                    label.clone(),
                    Some(Node {
                        label,
                        target,
                        edges: Vec::new(),
                    }),
                );
            }
        }
        let delta = match self.delta {
            Some(root) if !log.is_empty() => repo.graph_edit_with(&root, log, Keys::Any)?,
            Some(root) => root,
            None => repo.put_graph_with(log.into_values().flatten().collect(), Keys::Any)?,
        };
        let table: Vec<Entry> = self
            .ids
            .iter()
            .map(|&id| Entry {
                id,
                rows: self.rows[&id],
                edits: self.edits[&id],
                content: self.content[&id],
                bits: self.bits.get(&id).copied(),
            })
            .collect();
        let table = repo.put_derived(&encode_table(self.dim, self.next, &table))?;
        let centroids = repo.put_derived(&crate::vectors::from_f32s(&self.cents))?;
        let mut pack = Vec::new();
        let mut at = Vec::new();
        for ls in self.placed.values().flatten() {
            at.push(pack.len());
            for l in ls {
                pack.extend_from_slice(&l.to_le_bytes());
            }
        }
        let pack_id = repo.put_derived(&pack)?;
        let mut nodes = Vec::new();
        let mut gone = Vec::new();
        let mut i = 0;
        for (k, ls) in &self.placed {
            match ls {
                Some(ls) => {
                    nodes.push(Node {
                        label: k.clone(),
                        target: Target::Content(Arg::Range {
                            id: pack_id,
                            start: at[i] as u64,
                            len: (ls.len() * 8) as u64,
                        }),
                        edges: Vec::new(),
                    });
                    i += 1;
                }
                None => gone.push(k.clone()),
            }
        }
        let rows = match (edit, self.stored_rows) {
            (true, Some(root)) => {
                let mut edits: BTreeMap<String, Option<Node>> =
                    gone.into_iter().map(|k| (k, None)).collect();
                for n in nodes {
                    edits.insert(n.label.clone(), Some(n));
                }
                repo.graph_edit_with(&root, edits, Keys::Any)?
            }
            _ => repo.put_graph_with(nodes, Keys::Any)?,
        };
        Ok(Clusters {
            centroids,
            table,
            delta,
            rows,
            dim: self.dim,
        })
    }
}

/// Read pages of the rows under `prefix` in `db`, in key order, as vectors.
/// A row's value as a vector: little-endian f32s, at least one.
fn vector(v: &[u8]) -> Result<Vec<f32>, Error> {
    if v.is_empty() || !v.len().is_multiple_of(4) {
        return Err(Error::Decode("rows that are not f32 vectors"));
    }
    Ok(to_f32s(v))
}

fn pages<S: Store>(
    repo: &Repo<S>,
    db: &Db,
    prefix: &str,
    mut f: impl FnMut(Vec<(String, Vec<f32>)>) -> Result<(), Error>,
) -> Result<(), Error> {
    let end = crate::prefix_end(prefix);
    let mut from = prefix.to_string();
    loop {
        let page = repo.db_range(db, &from, end.as_deref(), PAGE, false)?;
        let full = page.len() == PAGE;
        let next = page.last().map(|(k, _)| format!("{k}\0"));
        let page = page
            .into_iter()
            .map(|(k, v)| Ok((k, vector(&v)?)))
            .collect::<Result<_, Error>>()?;
        f(page)?;
        match (full, next) {
            (true, Some(n)) => from = n,
            _ => return Ok(()),
        }
    }
}

impl<S: Store> Repo<S> {
    /// A cluster index of the rows under `prefix` in `db`: centroids by
    /// k-means on an even sample (`rows / list_rows` of them), every row
    /// placed by them, then lists split and merged as an update would.
    /// Rows are read a page at a time, twice.
    pub fn clusters_build(
        &mut self,
        db: &Db,
        prefix: &str,
        spec: &ClusterSpec,
    ) -> Result<Clusters, Error> {
        self.bm25_writes(spec.writes, |r| r.clusters_build_inner(db, prefix, spec))
    }

    fn clusters_build_inner(
        &mut self,
        db: &Db,
        prefix: &str,
        spec: &ClusterSpec,
    ) -> Result<Clusters, Error> {
        let (mut n, mut dim) = (0usize, 0usize);
        pages(self, db, prefix, |p| {
            if let Some((_, v)) = p.first()
                && dim == 0
            {
                dim = v.len();
            }
            n += p.len();
            Ok(())
        })?;
        let mut work = Work {
            dim,
            next: 0,
            ids: Vec::new(),
            cents: Vec::new(),
            rows: HashMap::new(),
            content: HashMap::new(),
            bits: HashMap::new(),
            edits: HashMap::new(),
            open: HashMap::new(),
            pending: HashMap::new(),
            dirty: BTreeSet::new(),
            rebuilt: BTreeSet::new(),
            dropped: BTreeSet::new(),
            delta: None,
            placed: BTreeMap::new(),
            stored_rows: None,
        };
        if n > 0 {
            let lists = n.div_ceil(spec.list_rows.max(1)).max(1);
            let want = n.min((lists * 40).max(10_000));
            let step = (n / want).max(1);
            let mut sample = Vec::new();
            let mut i = 0usize;
            pages(self, db, prefix, |p| {
                for (_, v) in p {
                    if i.is_multiple_of(step) && sample.len() < want {
                        sample.push(v);
                    }
                    i += 1;
                }
                Ok(())
            })?;
            let how = Assign {
                lanes: true,
                threads: spec.threads.max(1),
            };
            let cents = kmeans_with(&sample, lists.min(sample.len()), ITERS, how);
            drop(sample);
            for c in cents.chunks_exact(dim.max(1)) {
                work.new_list(c);
            }
            pages(self, db, prefix, |p| {
                let vs: Vec<Vec<f32>> = p.iter().map(|(_, v)| v.clone()).collect();
                if vs.iter().any(|v| v.len() != dim) {
                    return Err(Error::Decode("rows of different lengths"));
                }
                let at = place_all(&work.cents, dim, &vs, spec);
                for ((k, v), ps) in p.into_iter().zip(at) {
                    let code = quantize(&v);
                    let ls: Vec<u64> = ps.into_iter().map(|q| work.ids[q]).collect();
                    for &l in &ls {
                        work.open
                            .get_mut(&l)
                            .unwrap()
                            .insert(k.clone(), code.clone());
                        *work.rows.get_mut(&l).unwrap() += 1;
                    }
                    work.placed.insert(k, Some(ls));
                }
                Ok(())
            })?;
            work.balance(self, spec)?;
        }
        work.write(self, false, spec)
    }

    /// Bring `c`, kept at `old`, up to `new`: rows that changed or went
    /// leave their lists, rows that are new or changed join theirs, and the
    /// lists they touched are split and merged as needed.
    pub fn clusters_update(
        &mut self,
        c: &Clusters,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &ClusterSpec,
    ) -> Result<Clusters, Error> {
        self.bm25_writes(spec.writes, |r| {
            r.clusters_update_inner(c, old, new, prefix, spec)
        })
    }

    fn clusters_update_inner(
        &mut self,
        c: &Clusters,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &ClusterSpec,
    ) -> Result<Clusters, Error> {
        let (dim, next, table) = decode_table(&self.read_content(&c.table)?)?;
        let mut work = Work {
            dim,
            next,
            ids: table.iter().map(|e| e.id).collect(),
            cents: to_f32s(&self.read_content(&c.centroids)?),
            rows: table.iter().map(|e| (e.id, e.rows)).collect(),
            content: table.iter().map(|e| (e.id, e.content)).collect(),
            bits: table.iter().filter_map(|e| Some((e.id, e.bits?))).collect(),
            edits: table.iter().map(|e| (e.id, e.edits)).collect(),
            open: HashMap::new(),
            pending: HashMap::new(),
            dirty: BTreeSet::new(),
            rebuilt: BTreeSet::new(),
            dropped: BTreeSet::new(),
            delta: Some(c.delta),
            placed: BTreeMap::new(),
            stored_rows: Some(c.rows),
        };
        let (mut gone, mut fresh) = (BTreeSet::new(), Vec::new());
        for (row, before, after) in self.graph_diff(&old.kv, &new.kv)? {
            if !row.starts_with(prefix) {
                continue;
            }
            if before.is_some() {
                gone.insert(row.clone());
            }
            if let Some(n) = after {
                fresh.push((row, vector(&self.node_value(&n)?)?));
            }
        }
        if gone.is_empty() && fresh.is_empty() {
            return Ok(*c);
        }
        let cur = work.lists_of(self, &gone)?;
        for row in &gone {
            for &l in cur.get(row).map(Vec::as_slice).unwrap_or_default() {
                work.remove(l, row);
            }
            work.placed.insert(row.clone(), None);
        }
        for (row, v) in fresh {
            if work.dim == 0 {
                work.dim = v.len();
            }
            if v.len() != work.dim {
                return Err(Error::Decode("rows of different lengths"));
            }
            if work.ids.is_empty() {
                let mut c = v.clone();
                normalize(&mut c);
                work.new_list(&c);
            }
            let code = quantize(&v);
            let ls = work.place_ids(&v, spec);
            for &l in &ls {
                work.insert(l, &row, &code);
            }
            work.placed.insert(row, Some(ls));
        }
        work.balance(self, spec)?;
        work.write(self, true, spec)
    }

    /// Load `c` for queries: its centroids and table.
    pub fn clusters_load(&self, c: &Clusters) -> Result<ClusterIndex, Error> {
        let (dim, _, table) = decode_table(&self.read_content(&c.table)?)?;
        let cents = to_f32s(&self.read_content(&c.centroids)?);
        if cents.len() != table.len() * dim {
            return Err(Error::Decode("cluster centroids"));
        }
        Ok(ClusterIndex {
            dim,
            cents,
            lists: table,
            delta: c.delta,
            rows: c.rows,
        })
    }

    /// How many lists `c` has, of what sizes, and what a loaded index holds.
    pub fn clusters_stats(&self, c: &Clusters) -> Result<ClusterStats, Error> {
        let idx = self.clusters_load(c)?;
        let rows = self.graph_nodes(&c.rows)?.len();
        let sizes: Vec<usize> = idx.lists.iter().map(|l| l.rows as usize).collect();
        Ok(ClusterStats {
            lists: sizes.len(),
            rows,
            placed: sizes.iter().sum(),
            min_list: sizes.iter().copied().min().unwrap_or(0),
            max_list: sizes.iter().copied().max().unwrap_or(0),
            resident: idx.resident(),
        })
    }

    /// What is wrong with `c` as an index of the rows under `prefix` in
    /// `db` built with `spec`: a row missing or kept more than `replicas`
    /// times, a code that is not its row's, a table or rows graph that
    /// disagrees with the lists, or a list out of its bounds. Empty when
    /// nothing is.
    pub fn clusters_check(
        &self,
        c: &Clusters,
        db: &Db,
        prefix: &str,
        spec: &ClusterSpec,
    ) -> Result<Vec<String>, Error> {
        let mut bad = Vec::new();
        let (dim, _, table) = decode_table(&self.read_content(&c.table)?)?;
        let mut held: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        let mut codes: HashMap<String, Vec<u8>> = HashMap::new();
        let ids: BTreeSet<u64> = table.iter().map(|e| e.id).collect();
        for n in self.graph_nodes(&c.delta)? {
            let id = n
                .label
                .split_once(US)
                .and_then(|(l, _)| u64::from_str_radix(l, 16).ok());
            if !id.is_some_and(|id| ids.contains(&id)) {
                bad.push(format!("{}: a change to no list", n.label));
            }
        }
        for e in &table {
            let log = log_of(self, &c.delta, e.id)?;
            if log.len() > e.edits as usize {
                bad.push(format!(
                    "list {} has {} changes, the table says {}",
                    e.id,
                    log.len(),
                    e.edits
                ));
            }
            let rows = list_rows(
                self,
                &c.delta,
                e.id,
                Some(&e.content),
                e.edits.max(log.len() as u32),
                dim,
            )?;
            if rows.len() != e.rows as usize {
                bad.push(format!(
                    "list {} holds {} rows, the table says {}",
                    e.id,
                    rows.len(),
                    e.rows
                ));
            }
            match (e.bits, spec.codes) {
                (Some(b), _) => bad.extend(self.bits_check(e, &b, dim, spec)?),
                (None, Codes::Rabitq { .. }) => {
                    bad.push(format!("list {} has no 1-bit codes", e.id))
                }
                (None, Codes::Int8) => {}
            }
            let most = spec.list_rows.max(1) * 2;
            if rows.len() > most || (table.len() > 1 && rows.len() < spec.list_rows / 4) {
                bad.push(format!("list {} holds {} rows", e.id, rows.len()));
            }
            for (k, code) in rows {
                if let Some(prev) = codes.insert(k.clone(), code.clone())
                    && prev != code
                {
                    bad.push(format!("{k}: two codes"));
                }
                held.entry(k).or_default().insert(e.id);
            }
        }
        let mut graph: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        for (k, v) in self.node_values(self.graph_nodes(&c.rows)?)? {
            graph.insert(k, list_ids(&v)?.into_iter().collect());
        }
        let mut rows = BTreeSet::new();
        pages(self, db, prefix, |p| {
            for (k, v) in p {
                match held.get(&k) {
                    None => bad.push(format!("{k}: in no list")),
                    Some(ls) if ls.len() > spec.replicas.max(1) => {
                        bad.push(format!("{k}: in {} lists", ls.len()))
                    }
                    _ => {}
                }
                if codes.get(&k).is_some_and(|c| *c != quantize(&v)) {
                    bad.push(format!("{k}: a code that is not its row's"));
                }
                if graph.get(&k) != held.get(&k) {
                    bad.push(format!("{k}: the rows graph says other lists"));
                }
                rows.insert(k);
            }
            Ok(())
        })?;
        for k in held.keys().chain(graph.keys()) {
            if !rows.contains(k) {
                bad.push(format!("{k}: indexed, not in the database"));
            }
        }
        bad.dedup();
        Ok(bad)
    }

    /// What is wrong with list `e`'s 1-bit codes `bits`: other rows than
    /// its content's, codes that are not those rows' (from their int8
    /// codes), or another seed than `spec`'s.
    fn bits_check(
        &self,
        e: &Entry,
        bits: &Id,
        dim: usize,
        spec: &ClusterSpec,
    ) -> Result<Vec<String>, Error> {
        let mut bad = Vec::new();
        let stored = self.read_content(bits)?;
        let (keys, block) = decode_bits(&stored, dim)?;
        let content = self.read_content(&e.content)?;
        let (ckeys, codes) = decode_list(&content, dim)?;
        if keys != ckeys {
            bad.push(format!("list {}: 1-bit codes of other rows", e.id));
            return Ok(bad);
        }
        let rows: BTreeMap<String, Vec<u8>> = ckeys
            .into_iter()
            .zip(codes.chunks_exact(dim.max(1)).map(<[u8]>::to_vec))
            .collect();
        if encode_bits(&rows, &Rotation::new(dim, block.seed)) != stored {
            bad.push(format!("list {}: 1-bit codes that are not its rows'", e.id));
        }
        if let Codes::Rabitq { seed } = spec.codes
            && seed != block.seed
        {
            bad.push(format!("list {}: 1-bit codes of seed {}", e.id, block.seed));
        }
        Ok(bad)
    }
}

/// A cluster index loaded for queries: centroids and the table of lists.
/// A query reads the lists it probes and their changes in the log.
#[derive(Clone, Debug)]
pub struct ClusterIndex {
    dim: usize,
    cents: Vec<f32>,
    /// Each list, in the centroids' order.
    lists: Vec<Entry>,
    delta: Id,
    /// The graph of which lists hold each row (E534 reads it to find the
    /// lists holding rows a filter passes).
    rows: Id,
}

/// E534: which rows a query may return and which lists it reads
/// (`ClusterIndex::search_where`); `Where::default()` is
/// `ClusterIndex::search`.
#[derive(Default)]
pub struct Where<'a> {
    /// Lists read, nearest first (`None`: the spec's `probes`).
    pub probes: Option<usize>,
    /// Only lists with these ids are read and counted (`None`: any);
    /// `ClusterIndex::lists_holding` gives them.
    pub lists: Option<&'a HashSet<u64>>,
    /// Which rows may be candidates.
    pub admit: Admit<'a>,
}

/// E534: given keys, which of them pass a filter.
pub type Passes<'a> = dyn Fn(&[String]) -> Result<Vec<bool>, Error> + 'a;

/// E534: which rows of the lists read may be candidates for rescoring.
#[derive(Default)]
pub enum Admit<'a> {
    /// Every row.
    #[default]
    All,
    /// Only these keys, left out as the lists are scored.
    Set(&'a HashSet<String>),
    /// Asked of the rows best by code first, a batch of `rescore` at a
    /// time, until `rescore` pass or none are left: which of these keys
    /// pass. Gives the same candidates as `Set` with the passing keys.
    Ask(&'a Passes<'a>),
}

/// What `ClusterIndex::search_where` read (for measuring).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Read {
    /// Lists read.
    pub lists: usize,
    /// Rows scored by their codes.
    pub scored: usize,
    /// Rows asked about (`Admit::Ask`).
    pub asked: usize,
    /// Rows rescored with their vectors.
    pub rescored: usize,
}

impl ClusterIndex {
    /// Bytes this index keeps in memory.
    pub fn resident(&self) -> usize {
        self.cents.len() * 4 + self.lists.len() * std::mem::size_of::<Entry>()
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// The `k` rows nearest `q` by dot product: the `spec.probes` lists
    /// nearest `q` read and their codes scored, the best `spec.rescore`
    /// (at least `k`) rescored with their vectors in `db`, as
    /// `vectors::dot_lanes` scores them (the server's exact index's
    /// scores). Ties go to the smaller key.
    pub fn search<S: Store>(
        &self,
        repo: &Repo<S>,
        db: &Db,
        q: &[f32],
        k: usize,
        spec: &ClusterSpec,
    ) -> Result<Vec<(String, f32)>, Error> {
        Ok(self
            .search_where(repo, db, q, k, spec, &Where::default())?
            .0)
    }

    /// `search`, reading the lists and admitting the candidates `w` says
    /// (E534), and what it read.
    pub fn search_where<S: Store>(
        &self,
        repo: &Repo<S>,
        db: &Db,
        q: &[f32],
        k: usize,
        spec: &ClusterSpec,
        w: &Where,
    ) -> Result<(Vec<(String, f32)>, Read), Error> {
        let dim = self.dim;
        let mut read = Read::default();
        if dim == 0 || k == 0 || self.lists.is_empty() {
            return Ok((Vec::new(), read));
        }
        let mut order: Vec<(f32, usize)> = self
            .cents
            .chunks_exact(dim)
            .enumerate()
            .filter(|(c, _)| w.lists.is_none_or(|l| l.contains(&self.lists[*c].id)))
            .map(|(c, cent)| (dot_lanes(cent, q), c))
            .collect();
        order.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        order.truncate(w.probes.unwrap_or(spec.probes).max(1));
        read.lists = order.len();
        // E533: lists with 1-bit codes are read by them when the spec asks;
        // int8 scores are then put on the same scale (a code is 127 times
        // its vector), and are kept as they are otherwise.
        let bits = matches!(spec.codes, Codes::Rabitq { .. });
        let by_bits = |e: &Entry| if bits { e.bits } else { None };
        let ids: Vec<Id> = order
            .iter()
            .map(|&(_, c)| {
                let e = &self.lists[c];
                by_bits(e).unwrap_or(e.content)
            })
            .collect();
        let int8 = if bits { 1.0 / 127.0 } else { 1.0 };
        let only = match w.admit {
            Admit::Set(keys) => Some(keys),
            _ => None,
        };
        let mut turned: HashMap<u64, Query> = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut scored: Vec<(f32, String)> = Vec::new();
        let mut score = |key: String, s: f32| {
            if !seen.contains(&key) && only.is_none_or(|o| o.contains(&key)) {
                scored.push((s, key.clone()));
                seen.insert(key);
            }
        };
        for (&(_, c), bytes) in order.iter().zip(repo.read_contents(&ids)?) {
            let e = &self.lists[c];
            let log: HashMap<String, Option<Vec<u8>>> = if e.edits > 0 {
                log_of(repo, &self.delta, e.id)?.into_iter().collect()
            } else {
                HashMap::new()
            };
            if by_bits(e).is_some() {
                let (keys, block) = decode_bits(&bytes, dim)?;
                let qy = turned
                    .entry(block.seed)
                    .or_insert_with(|| Query::new(&Rotation::new(dim, block.seed), q));
                let cq = dot_lanes(&block.centre, q);
                for (key, code) in keys
                    .into_iter()
                    .zip(block.codes.chunks_exact(code_len(dim)))
                {
                    if !log.contains_key(&key) {
                        score(key, qy.estimate(cq, code));
                    }
                }
            } else {
                let (keys, codes) = decode_list(&bytes, dim)?;
                for (key, code) in keys.into_iter().zip(codes.chunks_exact(dim)) {
                    if !log.contains_key(&key) {
                        score(key, code_dot_lanes(q, code) * int8);
                    }
                }
            }
            for (key, code) in log {
                if let Some(code) = code {
                    score(key, code_dot_lanes(q, &code) * int8);
                }
            }
        }
        read.scored = scored.len();
        let want = spec.rescore.max(k);
        let by =
            |a: &(f32, String), b: &(f32, String)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1));
        if let Admit::Ask(ask) = w.admit {
            // Best by code first, a batch at a time, until enough pass.
            scored.sort_unstable_by(by);
            let mut kept = Vec::with_capacity(want.min(scored.len()));
            for batch in scored.chunks(want.max(1)) {
                let keys: Vec<String> = batch.iter().map(|s| s.1.clone()).collect();
                read.asked += keys.len();
                let pass = ask(&keys)?;
                if pass.len() != keys.len() {
                    return Err(Error::Decode("a filter answered another number of rows"));
                }
                for (s, p) in batch.iter().zip(pass) {
                    if p && kept.len() < want {
                        kept.push(s.clone());
                    }
                }
                if kept.len() >= want {
                    break;
                }
            }
            scored = kept;
        }
        let keep = want.min(scored.len());
        if keep == 0 {
            return Ok((Vec::new(), read));
        }
        scored.select_nth_unstable_by(keep - 1, by);
        scored.truncate(keep);
        read.rescored = keep;
        let keep: BTreeSet<String> = scored.into_iter().map(|s| s.1).collect();
        let mut exact: Vec<(String, f32)> = repo
            .node_values(repo.graph_nodes_in(&db.kv, &keep)?)?
            .into_iter()
            .map(|(key, v)| {
                let s = dot_lanes(q, &to_f32s(&v));
                (key, s)
            })
            .collect();
        exact.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        exact.truncate(k);
        Ok((exact, read))
    }

    /// The ids of the lists holding any of `keys` (rows' keys), read from
    /// the index's graph of rows (E534).
    pub fn lists_holding<S: Store>(
        &self,
        repo: &Repo<S>,
        keys: &BTreeSet<String>,
    ) -> Result<HashSet<u64>, Error> {
        let mut out = HashSet::new();
        for (_, v) in repo.node_values(repo.graph_nodes_in(&self.rows, keys)?)? {
            out.extend(list_ids(&v)?);
        }
        Ok(out)
    }

    /// How many lists the index has.
    pub fn list_count(&self) -> usize {
        self.lists.len()
    }

    /// About how many bytes of codes a query reading `lists` lists scores
    /// under `spec` (E534): that many lists of the mean size, at a byte a
    /// dimension (int8) or the 1-bit code's length, keys not counted.
    pub fn code_bytes(&self, lists: usize, spec: &ClusterSpec) -> usize {
        let n = self.lists.len();
        if n == 0 {
            return 0;
        }
        let rows: usize = self
            .lists
            .iter()
            .map(|e| e.rows as usize + e.edits as usize)
            .sum();
        let row = match spec.codes {
            Codes::Rabitq { .. } if self.lists.iter().all(|e| e.bits.is_some()) => {
                code_len(self.dim)
            }
            _ => self.dim,
        };
        lists.min(n).saturating_mul(rows / n).saturating_mul(row)
    }
}
