//! Ranked and semantic search for `ikam db serve` (E358): the kernel's
//! BM25 (E324, kept up by edits as `Bm25Live`, E329), a vector index of
//! rows holding embeddings (an exact scan, or E332's graph as an option)
//! and their fusion (E312, E326), behind three routes.
//!
//! - `GET /db/NAME/search?q=TEXT&prefix=P[&k=N]`: the rows under `P` best
//!   matching `TEXT` by BM25 (values read as text).
//! - `POST /db/NAME/vsearch?prefix=VP[&k=N]`: the rows under `VP` nearest a
//!   query vector, by dot product. Rows under `VP` hold unit vectors as
//!   little-endian f32; the body is the query, the same way or as a JSON
//!   array of numbers. The server holds no embedding model: the client
//!   embeds rows and queries with its own.
//! - `POST /db/NAME/search?q=TEXT&prefix=P&vectors=VP[&k=N][&alpha=A]
//!   [&fuse=rrf|dbsf]`, the query vector as body: both lists fused, convex
//!   with `A` on the keyword list (default `fusion::DEFAULT_ALPHA`),
//!   reciprocal rank fusion or (E535) distribution-based score fusion. A
//!   row `P` + `S` and a vector `VP` + `S` are the same item. A search
//!   spec's `search.fusion.*` keys (E535) set the method, its weights, how
//!   deep each list is read and a window of fused rows scored again with
//!   their exact vector scores; `fuse=` and `alpha=` win over them, and
//!   the default spec fuses as no spec does.
//!
//! Answers are `[{"key":"...","score":S},...]`, best first, at the head
//! (no `at=`). An index is built on the first query of its database and
//! prefix, kept in memory, and brought to the head on later queries from
//! the rows that changed; a restarted server builds it again. The BM25
//! view's postings are written to the store as content no commit names.
//! Nothing is built for a database nobody searches.
//!
//! `--keep-search` (E369, off by default) keeps each BM25 view on a ref of
//! its own, `search/NAME/p` and the prefix in hex, written after every
//! build or update: a restarted server reads the view back and updates it
//! from the rows changed since, instead of building it again. The ref
//! keeps the view's graphs (and the two databases it was built from)
//! through `gc`. Vector indexes are not kept (an exact one loads in a
//! scan; `--hnsw` builds again).
//!
//! E501: `search` and fused `search` take `spec=NAME`, a search build spec
//! given at start (`--search-spec NAME=FILE`, `searchspec.rs`) or kept by
//! an earlier run: the BM25 view is built, kept up and searched as the spec
//! says (weights, how text becomes terms, query terms dropped, context
//! indexed with rows), one view per spec, kept under the spec's id
//! (`bm25_spec_ref`). Without `spec=`, nothing changes.
//!
//! E532: `vsearch` takes `spec=NAME` too, and a spec with
//! `search.vectors.index: clusters` has `vsearch` and fused `search` read a
//! cluster index (`ikam_kernel::clusters`) in place of the server's own:
//! lists kept balanced as rows change, the few nearest a query read from
//! the store, their best candidates rescored with the rows' vectors. Only
//! its centroids and table of lists are kept in memory; it is built on the
//! first such query of its database and prefix and brought to the head
//! from the rows that changed, under the writer's lock (it writes lists),
//! one per database, prefix and the keys that change it. It is not kept
//! across restarts (one is built again). A spec that leaves vectors to the
//! server's index, or no spec, searches vectors as before.
//!
//! E534: `vsearch` and fused `search` take `filter=F`, repeated for more
//! than one: only items whose suffix is under every `F` are returned (a
//! vector `VP` + S passes when `F` + S is set; empty marker rows file items
//! under a value). How is the spec's `search.filter.*` (`ikam_kernel::
//! filters`): by default `post`, the top `k` times `widen_cap` (8) kept
//! where they pass; `exact` and `auto` as the spec says, `auto` searching
//! inside the filter only on a cluster index (on the server's own index it
//! is `post` when more than `exact_below` pass). Fused search keeps the
//! keyword list to passing rows the same way as `post`. Without `filter=`
//! nothing changes.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use ikam_kernel::bm25::{Bm25Live, Bm25Spec};
use ikam_kernel::clusters::{ClusterIndex, ClusterSpec, Clusters, Codes};
use ikam_kernel::filters::{Filter, FilterSpec, Plan};
use ikam_kernel::fusion::{FusionSpec, Method};
use ikam_kernel::hnsw::HnswIndex;
use ikam_kernel::rotq::RotqIndex;
use ikam_kernel::{Db, Error, Repo, Store, vectors};

use crate::http::{Request, Response};
use crate::json::{self, Json, quote};
use crate::searchspec::Loaded;

/// The most rows one query may ask for.
const MAX_K: usize = 1000;

/// HNSW settings E332 suggests: m 16, ef_build 100, search beam 80.
const HNSW_M: usize = 16;
const HNSW_EF_BUILD: usize = 100;
const HNSW_EF: usize = 80;

/// E389: rows read at a time while a vector index is first built.
const BUILD_PAGE: usize = 4096;

/// E462: codes of more than one bit score every row by their top plane
/// first, then this many by the whole code, or ten for each row rescored
/// if that is more (spread-out rows, with no shared direction, need the
/// wider stage).
const CODES_PREFILTER: usize = 1000;

/// How vector rows are searched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VectorIndex {
    /// Every row scored: exact, in memory (dim x 4 bytes a row).
    #[default]
    Exact,
    /// E332's graph (option): about 0.93 of the exact top 10, scoring a
    /// few thousand rows a query whatever the table's size.
    Hnsw,
    /// E462 (option): every row kept only as a rotated code of `bits` bits
    /// a dimension (`rotq`), coded about the mean of the first page of
    /// rows (and above one bit, scored by the top plane first); the best
    /// `rescore` rows by code are read back from the database and scored
    /// exactly. No f32 vector is held.
    Codes { bits: u32, rescore: usize },
}

/// Vectors of the rows under one prefix.
enum Vecs {
    Exact {
        keys: Vec<String>,
        flat: Vec<f32>,
        pos: HashMap<String, usize>,
    },
    Hnsw(Box<HnswIndex>),
    Codes {
        index: Option<Box<RotqIndex>>,
        bits: u32,
        rescore: usize,
        threads: usize,
    },
}

/// One kept vector index and the database it is at.
struct KeptVecs {
    at: Db,
    dim: usize,
    vecs: Vecs,
}

type Key = (String, String);

/// A BM25 view's database, prefix and index (`Loaded::view`; empty: plain).
type ViewKey = (String, String, String);

/// E532: a cluster index's database it is at, its contents and it loaded.
type KeptClusters = (Db, Clusters, Arc<ClusterIndex>);

/// The indexes a server keeps, by database name and prefix.
#[derive(Default)]
pub struct Kept {
    /// BM25 views by database, prefix and index (empty: the plain one).
    bm25: Mutex<HashMap<ViewKey, (Db, Bm25Live)>>,
    /// Search specs (E501) by name, as stored at start or loaded on use.
    specs: Mutex<HashMap<String, Arc<Loaded>>>,
    vecs: Mutex<HashMap<Key, Arc<Mutex<KeptVecs>>>>,
    /// E532: cluster indexes by database, prefix and the keys that change
    /// them (`cluster_key`).
    clusters: Mutex<HashMap<ViewKey, KeptClusters>>,
    pub index: VectorIndex,
    /// Keep BM25 views on refs across restarts (E369).
    pub keep: bool,
    /// E389 (off: 1): threads that link a graph's first build.
    pub threads: usize,
}

/// How a server searches: its vector index and whether it keeps BM25
/// views across restarts (E369).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOpts {
    pub index: VectorIndex,
    pub keep: bool,
    /// E389: `--hnsw-threads N` (off: 1).
    pub threads: usize,
}

/// The ref a kept BM25 view of `prefix` in `name` lives on: `p` and the
/// prefix in hex, or for a prefix over 32 bytes `h` and its BLAKE3 hash,
/// so the name stays within a file name's length on disk.
pub fn bm25_ref(name: &str, prefix: &str) -> String {
    if prefix.len() > 32 {
        return format!(
            "search/{name}/h{}",
            blake3::hash(prefix.as_bytes()).to_hex()
        );
    }
    let hex: String = prefix.bytes().map(|b| format!("{b:02x}")).collect();
    format!("search/{name}/p{hex}")
}

/// E501: the ref a BM25 view built with a spec is kept on: under `s` and
/// the first 32 hex digits of the index the spec gives (`Loaded::view`),
/// then as `bm25_ref`'s last segment. Without a spec, or with one that
/// leaves rows' terms as they are, `bm25_ref`'s own name.
pub fn bm25_spec_ref(name: &str, prefix: &str, spec: Option<&Loaded>) -> String {
    let plain = bm25_ref(name, prefix);
    let Some(view) = spec.and_then(|l| l.view.as_deref()) else {
        return plain;
    };
    let last = plain.rsplit('/').next().unwrap_or_default();
    format!("search/{name}/s{}/{last}", &view[..32])
}

fn fail(e: Error) -> Response {
    Response::text(500, e.to_string())
}

/// E532: the keys of a cluster spec that change its index; `probes`,
/// `rescore`, `writes` and `threads` do not. E533: nor do int8 codes, and
/// 1-bit codes give another index for each seed.
fn cluster_key(s: &ClusterSpec) -> String {
    let codes = match s.codes {
        Codes::Int8 => String::new(),
        Codes::Rabitq { seed } => format!("/rabitq-{seed:x}"),
    };
    format!(
        "clusters/{}/{}/{:08x}/{}/{:08x}{codes}",
        s.list_rows,
        s.replicas,
        s.slack.to_bits(),
        s.reassign,
        s.fold.to_bits()
    )
}

fn f32s(b: &[u8]) -> Option<Vec<f32>> {
    b.len().is_multiple_of(4).then(|| vectors::to_f32s(b))
}

impl Vecs {
    fn new(index: VectorIndex, dim: usize, threads: usize) -> Vecs {
        match index {
            VectorIndex::Exact => Vecs::Exact {
                keys: Vec::new(),
                flat: Vec::new(),
                pos: HashMap::new(),
            },
            VectorIndex::Hnsw => Vecs::Hnsw(Box::new(
                HnswIndex::new(dim, HNSW_M, HNSW_EF_BUILD)
                    .with_lanes(true)
                    .with_threads(threads.max(1)),
            )),
            VectorIndex::Codes { bits, rescore } => Vecs::Codes {
                index: None,
                bits,
                rescore,
                threads: threads.max(1),
            },
        }
    }

    /// The first build's rows, in key order: as `set` one at a time, or
    /// for the graph as `HnswIndex::extend` (batches on its threads).
    fn extend(&mut self, rows: Vec<(String, Vec<f32>)>, dim: usize) {
        match self {
            Vecs::Hnsw(h) => h.extend(rows),
            Vecs::Codes {
                index,
                bits,
                threads,
                rescore,
            } => {
                // The first page's mean is the centre every code is
                // taken about; it stays as built, like IVF centroids.
                let ix = index.get_or_insert_with(|| {
                    let mut c = vec![0f32; dim];
                    for (_, v) in &rows {
                        c.iter_mut().zip(v).for_each(|(a, b)| *a += b);
                    }
                    let n = rows.len().max(1) as f32;
                    c.iter_mut().for_each(|a| *a /= n);
                    Box::new(
                        RotqIndex::new(dim, *bits)
                            .with_center(c)
                            .with_prefilter(CODES_PREFILTER.max(10 * *rescore)),
                    )
                });
                ix.extend(rows, *threads);
            }
            _ => {
                for (k, v) in rows {
                    self.set(k, &v, dim);
                }
            }
        }
    }

    fn remove(&mut self, key: &str, dim: usize) {
        match self {
            Vecs::Exact { keys, flat, pos } => {
                let Some(i) = pos.remove(key) else { return };
                let last = keys.len() - 1;
                keys.swap_remove(i);
                if i != last {
                    let (a, b) = flat.split_at_mut(last * dim);
                    a[i * dim..][..dim].copy_from_slice(&b[..dim]);
                    pos.insert(keys[i].clone(), i);
                }
                flat.truncate(last * dim);
            }
            Vecs::Hnsw(h) => {
                h.remove(key);
            }
            Vecs::Codes { index, .. } => {
                if let Some(ix) = index {
                    ix.remove(key);
                }
            }
        }
    }

    fn set(&mut self, key: String, v: &[f32], dim: usize) {
        self.remove(&key, dim);
        match self {
            Vecs::Exact { keys, flat, pos } => {
                pos.insert(key.clone(), keys.len());
                keys.push(key);
                flat.extend_from_slice(v);
            }
            Vecs::Hnsw(h) => h.insert(key, v),
            Vecs::Codes {
                index: Some(ix), ..
            } => ix.set(key, v),
            Vecs::Codes { .. } => self.extend(vec![(key, v.to_vec())], dim),
        }
    }

    fn top(&mut self, q: &[f32], k: usize, dim: usize) -> Vec<(String, f32)> {
        match self {
            Vecs::Exact { keys, flat, .. } => {
                let mut s: Vec<(f32, usize)> = flat
                    .chunks_exact(dim)
                    .enumerate()
                    .map(|(i, v)| (vectors::dot_lanes(q, v), i))
                    .collect();
                let k = k.min(s.len());
                if k == 0 {
                    return Vec::new();
                }
                let by = |a: &(f32, usize), b: &(f32, usize)| {
                    b.0.total_cmp(&a.0).then_with(|| keys[a.1].cmp(&keys[b.1]))
                };
                s.select_nth_unstable_by(k - 1, by);
                s.truncate(k);
                s.sort_by(by);
                s.into_iter().map(|(x, i)| (keys[i].clone(), x)).collect()
            }
            Vecs::Hnsw(h) => h.search(q, k, HNSW_EF.max(k)),
            // Rescored from the database by `vector_top`.
            Vecs::Codes { .. } => Vec::new(),
        }
    }
}

/// `k`, `q` and `prefix` of a request.
fn params(req: &Request, prefix: &str) -> Result<(usize, String), Response> {
    let k = match req.param("k") {
        None => 10,
        Some(n) => n
            .parse::<usize>()
            .map_err(|_| Response::text(400, "k=N"))?
            .min(MAX_K),
    };
    let p = req
        .param(prefix)
        .ok_or_else(|| Response::text(400, format!("{prefix}=P is needed")))?;
    Ok((k, p))
}

/// The query vector in a body: f32 little endian, or a JSON array.
fn query_vector(req: &Request) -> Result<Vec<f32>, Response> {
    let bad = || Response::text(400, "the body is the query vector: f32 LE or a JSON array");
    if req
        .header("content-type")
        .is_some_and(|t| t.starts_with("application/json"))
    {
        let text = std::str::from_utf8(&req.body).map_err(|_| bad())?;
        let j = json::parse(text).map_err(|_| bad())?;
        let mut out = Vec::new();
        for x in j.as_arr() {
            let Json::Num(n) = x else { return Err(bad()) };
            out.push(*n as f32);
        }
        if out.is_empty() {
            return Err(bad());
        }
        return Ok(out);
    }
    f32s(&req.body).filter(|v| !v.is_empty()).ok_or_else(bad)
}

fn hits(list: &[(String, f32)], k: usize) -> Response {
    let items: Vec<String> = list
        .iter()
        .take(k)
        .map(|(key, s)| format!("{{\"key\":{},\"score\":{s}}}", quote(key)))
        .collect();
    Response::new(200).body("application/json", format!("[{}]", items.join(",")))
}

impl Kept {
    /// Serve `l` by its name (E501), in place of any spec of that name.
    pub fn add_spec(&self, l: Loaded) {
        self.specs
            .lock()
            .unwrap()
            .insert(l.name.clone(), Arc::new(l));
    }

    /// The spec a query names (E501): one given at start, else one kept on
    /// its ref; none without `spec=`. A 404 for a spec there is none of.
    pub fn spec<S: Store>(
        &self,
        r: &Repo<S>,
        name: Option<&str>,
    ) -> Result<Option<Arc<Loaded>>, Response> {
        let Some(name) = name else {
            return Ok(None);
        };
        if let Some(l) = self.specs.lock().unwrap().get(name) {
            return Ok(Some(l.clone()));
        }
        match crate::searchspec::load(r, name) {
            Ok(Some(l)) => {
                let l = Arc::new(l);
                self.specs
                    .lock()
                    .unwrap()
                    .insert(name.to_string(), l.clone());
                Ok(Some(l))
            }
            Ok(None) => Err(Response::text(
                404,
                format!("no search spec {name}: start with --search-spec {name}=FILE"),
            )),
            Err(e) => Err(Response::text(400, e)),
        }
    }

    /// The BM25 view of `prefix` in `name`, at `db` (built or updated under
    /// the writer's lock, which the caller holds as `w`), built with `spec`
    /// (E501) when given.
    pub fn bm25_at<S: Store>(
        &self,
        w: &mut Repo<S>,
        name: &str,
        prefix: &str,
        db: &Db,
        spec: Option<&Loaded>,
    ) -> Result<Bm25Live, Error> {
        let plain = Bm25Spec::default();
        let s = spec.map_or(&plain, |l| &l.spec);
        let mut kept = self.bm25.lock().unwrap();
        let view = spec.and_then(|l| l.view.clone()).unwrap_or_default();
        let key = (name.to_string(), prefix.to_string(), view);
        let refname = bm25_spec_ref(name, prefix, spec);
        let held = match kept.get(&key) {
            Some(held) => Some(*held),
            // A view kept by an earlier run; one that cannot be read is
            // built again.
            None if self.keep => w.bm25_live_load(&refname).ok().flatten(),
            None => None,
        };
        let v = match held {
            Some((at, v)) if at == *db => {
                kept.insert(key, (at, v));
                return Ok(v);
            }
            Some((at, v)) => w.bm25_live_update_spec(&v, &at, db, prefix, s)?,
            None => {
                let rows = w.db_count_prefix(db, prefix)?;
                w.bm25_live_build_spec(db, prefix, (rows / 20).max(1000), s)?
            }
        };
        // A view that cannot be kept is still served; the next restart
        // builds it again.
        if self.keep
            && let Err(e) = w.bm25_live_save(&refname, db, &v)
        {
            say!(
                "{} keeping the search view of {name}: {e}",
                crate::live::stamp()
            );
        }
        kept.insert(key, (*db, v));
        Ok(v)
    }

    /// E532: the cluster index of `prefix` in `name` that `spec` asks for
    /// (`search.vectors.index: clusters`), brought to `db` under the
    /// writer's lock, which the caller holds as `w`; none when the spec
    /// leaves vectors to the server's own index. Rows that are not vectors
    /// of one length are a 422, as for the server's index.
    pub fn clusters_at<S: Store>(
        &self,
        w: &mut Repo<S>,
        name: &str,
        prefix: &str,
        db: &Db,
        spec: Option<&Loaded>,
    ) -> Result<Option<Arc<ClusterIndex>>, Response> {
        let Some(s) = spec.and_then(|l| l.vectors) else {
            return Ok(None);
        };
        let s = ClusterSpec {
            threads: self.threads.max(1),
            ..s
        };
        let key = (name.to_string(), prefix.to_string(), cluster_key(&s));
        let mut kept = self.clusters.lock().unwrap();
        let c = match kept.get(&key) {
            Some((at, _, idx)) if at == db => return Ok(Some(idx.clone())),
            Some((at, c, _)) => w.clusters_update(c, at, db, prefix, &s),
            None => w.clusters_build(db, prefix, &s),
        };
        let c = c.map_err(|e| match e {
            Error::Decode(why) if why.starts_with("rows ") => Response::text(
                422,
                format!("the rows under {prefix:?} are not vectors of one length"),
            ),
            e => fail(e),
        })?;
        let idx = Arc::new(w.clusters_load(&c).map_err(fail)?);
        kept.insert(key, (*db, c, idx.clone()));
        Ok(Some(idx))
    }

    /// The vector index of `prefix` in `name`, brought to `db`.
    fn vecs_at<S: Store>(
        &self,
        r: &Repo<S>,
        name: &str,
        prefix: &str,
        db: &Db,
    ) -> Result<Arc<Mutex<KeptVecs>>, Response> {
        let key = (name.to_string(), prefix.to_string());
        let slot = self.vecs.lock().unwrap().get(&key).cloned();
        // An index built while the prefix held no vectors has no dimension
        // yet: build it again, from the rows, once the database changes.
        let slot = slot.filter(|s| {
            let k = s.lock().unwrap();
            k.dim > 0 || k.at == *db
        });
        let slot = match slot {
            Some(s) => s,
            None => {
                // E389: the rows are read a page at a time, so the build
                // holds one page of values beside the index (the index was
                // the same when every value was read first).
                let end = ikam_kernel::prefix_end(prefix);
                let page = |from: &str| {
                    r.db_range(db, from, end.as_deref(), BUILD_PAGE, false)
                        .map_err(fail)
                };
                let mut rows = page(prefix)?;
                let dim = rows.first().map_or(0, |(_, v)| v.len() / 4);
                let mut vecs = Vecs::new(self.index, dim, self.threads);
                while !rows.is_empty() {
                    let next = rows.last().map(|(k, _)| format!("{k}\0"));
                    let full = rows.len() == BUILD_PAGE;
                    let mut page_vecs = Vec::with_capacity(rows.len());
                    for (k, v) in rows {
                        let v = f32s(&v).filter(|v| v.len() == dim).ok_or_else(|| {
                            Response::text(422, format!("{k:?} is not a vector of {dim}"))
                        })?;
                        page_vecs.push((k, v));
                    }
                    vecs.extend(page_vecs, dim);
                    rows = match (full, next) {
                        (true, Some(n)) => page(&n)?,
                        _ => Vec::new(),
                    };
                }
                let s = Arc::new(Mutex::new(KeptVecs { at: *db, dim, vecs }));
                self.vecs.lock().unwrap().insert(key, s.clone());
                return Ok(s);
            }
        };
        {
            let mut k = slot.lock().unwrap();
            if k.at != *db {
                for (row, _, after) in r.graph_diff(&k.at.kv, &db.kv).map_err(fail)? {
                    if !row.starts_with(prefix) {
                        continue;
                    }
                    let dim = k.dim;
                    match after {
                        None => k.vecs.remove(&row, dim),
                        Some(_) => {
                            let v = r.db_get(db, &row).map_err(fail)?.unwrap_or_default();
                            let v = f32s(&v).filter(|v| v.len() == dim).ok_or_else(|| {
                                Response::text(422, format!("{row:?} is not a vector of {dim}"))
                            })?;
                            k.vecs.set(row, &v, dim);
                        }
                    }
                }
                k.at = *db;
            }
        }
        Ok(slot)
    }

    fn vector_top<S: Store>(
        &self,
        r: &Repo<S>,
        name: &str,
        prefix: &str,
        db: &Db,
        q: &[f32],
        k: usize,
    ) -> Result<Vec<(String, f32)>, Response> {
        let slot = self.vecs_at(r, name, prefix, db)?;
        let mut kept = slot.lock().unwrap();
        if kept.dim == 0 {
            return Ok(Vec::new());
        }
        if q.len() != kept.dim {
            return Err(Response::text(
                400,
                format!("the query has {} numbers, rows {}", q.len(), kept.dim),
            ));
        }
        let dim = kept.dim;
        if let Vecs::Codes { index, rescore, .. } = &kept.vecs {
            let Some(ix) = index else {
                return Ok(Vec::new());
            };
            // The rows to rescore are read in one call, so an append
            // batch that holds several of them is read once.
            let mut failed = None;
            let got = ix.search_batch(q, k, (*rescore).max(k), |keys| {
                match r.db_get_many(db, &keys.into_iter().collect()) {
                    Ok(rows) => (rows.into_iter())
                        .filter_map(|(key, v)| f32s(&v).map(|v| (key, v)))
                        .collect(),
                    Err(e) => {
                        failed = Some(e);
                        Vec::new()
                    }
                }
            });
            return match failed {
                Some(e) => Err(fail(e)),
                None => Ok(got),
            };
        }
        Ok(kept.vecs.top(q, k, dim))
    }

    /// E534: `vector_top` among the items passing `f`, on the server's own
    /// index, which is not read a list at a time: `Exact`, and `Auto` with
    /// at most `exact_below` passing, score the passing rows (none of them
    /// from the index); `Post`, and `Auto` with more passing, keep what
    /// passes of the index's top `k` times `widen_cap`.
    #[allow(clippy::too_many_arguments)]
    fn vector_filtered<S: Store>(
        &self,
        r: &Repo<S>,
        name: &str,
        vp: &str,
        db: &Db,
        q: &[f32],
        k: usize,
        f: &Filter,
        fs: &FilterSpec,
    ) -> Result<Vec<(String, f32)>, Response> {
        let exact = match fs.plan {
            Plan::Post => false,
            Plan::Exact => true,
            Plan::Auto => r.filter_count(db, f).map_err(fail)? <= fs.exact_below,
        };
        if exact {
            // Rows not of the query's length are left out, unread by an
            // index.
            return Ok(r.vectors_filtered_exact(db, vp, f, q, k).map_err(fail)?.0);
        }
        let wide = k.saturating_mul(fs.widen_cap.max(1));
        let got = self.vector_top(r, name, vp, db, q, wide)?;
        r.filter_keep(db, f, vp, got, k).map_err(fail)
    }
}

/// A search request's parameters.
pub struct Query {
    k: usize,
    /// Text rows (`search`) or vector rows (`vsearch`).
    prefix: String,
    q: Option<String>,
    /// Vector rows, and the query vector.
    vectors: Option<(String, Vec<f32>)>,
    vsearch: bool,
    /// The search spec named by `spec=` (E501).
    spec: Option<String>,
    /// E534: the items a vector search keeps to (`filter=F`, repeated:
    /// under every one).
    filter: Option<Filter>,
}

impl Query {
    /// The parameters of `search` (`vsearch` false) or `vsearch`.
    pub fn parse(req: &Request, vsearch: bool) -> Result<Query, Response> {
        let (k, prefix) = params(req, "prefix")?;
        let q = req.param("q");
        if !vsearch && q.is_none() {
            return Err(Response::text(400, "search?q=TEXT&prefix=P"));
        }
        let vp = if vsearch {
            Some(prefix.clone())
        } else {
            req.param("vectors")
        };
        let vectors = match vp {
            Some(vp) => Some((vp, query_vector(req)?)),
            None => None,
        };
        let spec = req.param("spec");
        let fs = req.params("filter");
        let filter = if fs.is_empty() {
            None
        } else {
            Some(
                Filter::new(fs)
                    .map_err(|_| Response::text(400, "filter=F is a key prefix, not empty"))?,
            )
        };
        if filter.is_some() && vectors.is_none() {
            return Err(Response::text(
                400,
                "filter= is for vector searches: vsearch, or search with vectors=",
            ));
        }
        Ok(Query {
            k,
            prefix,
            q,
            vectors,
            vsearch,
            spec,
            filter,
        })
    }

    /// The search spec the query names (E501), if any.
    pub fn spec_name(&self) -> Option<&str> {
        self.spec.as_deref()
    }

    /// The BM25 rows' prefix, when the query ranks by keywords.
    pub fn keyword_prefix(&self) -> Option<&str> {
        (!self.vsearch).then_some(self.prefix.as_str())
    }

    /// The vector rows' prefix, when the query ranks by vectors.
    pub fn vector_prefix(&self) -> Option<&str> {
        self.vectors.as_ref().map(|(vp, _)| vp.as_str())
    }
}

impl Kept {
    /// The answer to `q` at `db`; `bm25` is the keyword view at `db` when
    /// `q` has keywords, built with `spec` when given (E501), and
    /// `clusters` the cluster index at `db` when `q` has a vector and
    /// `spec` asks for one (E532).
    #[allow(clippy::too_many_arguments)]
    pub fn answer<S: Store>(
        &self,
        r: &Repo<S>,
        name: &str,
        db: &Db,
        bm25: Option<Bm25Live>,
        clusters: Option<&ClusterIndex>,
        spec: Option<&Loaded>,
        q: &Query,
        req: &Request,
    ) -> Response {
        let fused = q.vectors.is_some() && !q.vsearch;
        // E535: the spec's fusion, `fuse=` and `alpha=` over it. `alpha=`
        // is read with convex and dbsf only: with rrf it never was.
        let mut fusion = spec.map_or(FusionSpec::default(), |l| l.fusion);
        if fused {
            if let Some(m) = req.param("fuse") {
                fusion.method = match Method::from_name(&m) {
                    Some(m) => m,
                    None => return Response::text(400, "fuse=convex, fuse=rrf or fuse=dbsf"),
                };
            }
            if fusion.method != Method::Rrf {
                match req.param("alpha").map(|a| a.parse::<f32>()) {
                    None => {}
                    Some(Ok(a)) if (0.0..=1.0).contains(&a) => fusion.alpha = a,
                    Some(_) => return Response::text(400, "alpha is 0 to 1"),
                }
            }
            fusion.depth = fusion.depth.max(q.k);
        }
        let depth = if fused { fusion.depth } else { q.k };
        let plain = Bm25Spec::default();
        let s = spec.map_or(&plain, |l| &l.spec);
        // E534: how a filter is searched (post unless the spec says).
        let fs = spec.map_or(FilterSpec::default(), |l| l.filter);
        let wide = depth.saturating_mul(fs.widen_cap.max(1));
        let keyword = match (&bm25, &q.q) {
            (Some(v), Some(text)) => {
                // A filter keeps the keyword list to passing rows too, after
                // search.
                let at = if q.filter.is_some() { wide } else { depth };
                let l = match r.bm25_live_search_spec(v, text, at, s) {
                    Ok(l) => l,
                    Err(e) => return fail(e),
                };
                match &q.filter {
                    None => l,
                    Some(f) => match r.filter_keep(db, f, &q.prefix, l, depth) {
                        Ok(l) => l,
                        Err(e) => return fail(e),
                    },
                }
            }
            _ => Vec::new(),
        };
        let Some((vp, qv)) = &q.vectors else {
            return hits(&keyword, q.k);
        };
        let near = match (clusters, spec.and_then(|l| l.vectors.as_ref())) {
            (Some(idx), Some(cs)) => {
                if idx.dim() > 0 && qv.len() != idx.dim() {
                    return Response::text(
                        400,
                        format!("the query has {} numbers, rows {}", qv.len(), idx.dim()),
                    );
                }
                let got = match &q.filter {
                    None => idx.search(r, db, qv, depth, cs),
                    Some(f) => idx
                        .search_filtered(r, db, vp, qv, depth, cs, f, &fs)
                        .map(|x| x.0),
                };
                match got {
                    Ok(l) => l,
                    Err(e) => return fail(e),
                }
            }
            _ => match &q.filter {
                None => match self.vector_top(r, name, vp, db, qv, depth) {
                    Ok(l) => l,
                    Err(resp) => return resp,
                },
                Some(f) => match self.vector_filtered(r, name, vp, db, qv, depth, f, &fs) {
                    Ok(l) => l,
                    Err(resp) => return resp,
                },
            },
        };
        if q.vsearch {
            return hits(&near, q.k);
        }
        // A vector `vp` + S stands for the row `prefix` + S.
        let near: Vec<(String, f32)> = near
            .into_iter()
            .filter_map(|(key, s)| {
                Some((format!("{}{}", q.prefix, key.strip_prefix(vp.as_str())?), s))
            })
            .collect();
        // The window's rows the vector list missed are scored by their own
        // vectors, read in one call; the keyword list is not filled (the
        // live view keeps no score by row).
        let fill = |keys: &[String]| -> Result<Vec<Option<f32>>, Error> {
            let at = |k: &String| Some(format!("{vp}{}", k.strip_prefix(q.prefix.as_str())?));
            let want: BTreeSet<String> = keys.iter().filter_map(at).collect();
            let rows: HashMap<String, Vec<f32>> = (r.db_get_many(db, &want)?.into_iter())
                .filter_map(|(key, v)| f32s(&v).map(|v| (key, v)))
                .collect();
            Ok(keys
                .iter()
                .map(|k| {
                    let v = rows.get(&at(k)?)?;
                    (v.len() == qv.len()).then(|| vectors::dot_lanes(qv, v))
                })
                .collect())
        };
        match fusion.fuse_filled(&keyword, &near, None, Some(&fill)) {
            Ok(fused) => hits(&fused, q.k),
            Err(e) => fail(e),
        }
    }
}
