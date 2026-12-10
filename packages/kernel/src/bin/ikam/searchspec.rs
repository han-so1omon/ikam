//! Search build specs for `db serve` (E501): how a BM25 view is built and
//! searched, given at run time as data instead of compiled in. A spec is a
//! YAML file in the build-spec format (`ikam_kernel::spec`, E510 to E515),
//! laid out like a Kubernetes resource with `kind: Build`, named on the
//! command line (`--search-spec NAME=FILE`), and a query picks one with
//! `spec=NAME`; without `spec=` a query is served as before (the kernel's
//! `Bm25Spec::default()`).
//!
//! ```yaml
//! # Lucene's BM25 weights, letter-digit splits, question words dropped.
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: all
//!   labels:
//!     experiment: E501
//! spec:
//!   search:
//!     bm25:
//!       k1: 1.2
//!       b: 0.75
//!     terms:
//!       split: [letter-digit]
//!     query:
//!       drop: file:local:question-words.txt
//!       max_df: 0.2
//!     rows:
//!       context: file:local:doc-context.tsv
//! ```
//!
//! Under `spec:`, nested and dotted keys are the same key
//! (`search.bm25.k1: 1.2`). `metadata` is for finding a spec; it is not
//! part of the lock, so a spec's id does not change with its name or
//! labels.
//!
//! The keys are [`SEARCH_KEYS`]; a key left out keeps today's behaviour,
//! and an unknown key is refused, so a misspelt one cannot be silently
//! ignored. `stem` is `plain`, `plural` or `porter`; `split` names rules the
//! kernel knows (`letter-digit`). `drop` is a word list (whitespace
//! separated, `#` to the end of a line a comment), analyzed as the spec
//! analyzes queries; `max_df` leaves out query terms more than that
//! fraction of rows hold (1 keeps them all). `context` is a table, one
//! `KEY_PREFIX<TAB>TEXT` a line: a row indexes the text of the entry with
//! the longest prefix of its key with its own.
//!
//! Data (`drop`, `context`) is a `file:` reference: `file:local:PATH`
//! (relative to the spec's folder, read only from a spec on disk),
//! `file:id:HEX` (a content already in the store) or `file:PATH@REV` (a
//! file in the repository). Before it serves, the server locks each spec
//! (`spec::lock`): every key with its value, defaults filled, each file
//! stored as a content and named by its id, in a fixed order. The lock and
//! its inputs are committed on `specs/search/NAME` (`Lock::commit`, so the
//! data lives as long as the ref), and the spec's id is the lock's.
//!
//! A view is built and kept per *index* a spec gives: the keys that change
//! how rows become terms (`search.terms.*`, `search.rows.context` by its
//! content id) or how postings are kept (`search.postings.*`, E531),
//! hashed (`Loaded::view`, `dbsearch::bm25_spec_ref`). A spec that only
//! scores or cuts queries (`search.bm25.*`, `search.query.*`), or sets how
//! the view's chunks are stored (`search.view.writes`, E536: the same graph
//! either way), searches the plain view; changed terms or context data give
//! a new view, never a mix. A spec kept by an earlier run is served by name
//! without its file.
//!
//! E532: `search.vectors.*` say how `vsearch` and fused `search` find the
//! nearest vectors for a query that names the spec. `index: server`, the
//! default, leaves it to the server's own index (exact, or `--hnsw`), as
//! without `spec=`; `index: clusters` searches a cluster index
//! (`ikam_kernel::clusters`) kept per database, prefix and the keys that
//! change it (`list_rows`, `replicas`, `slack`, `reassign`, `fold`).
//! `probes` and `rescore` change only how a query reads it, and `writes`
//! only how its chunks are stored. E533: `codes: rabitq` keeps each list
//! as 1-bit codes too (turned by the rotation `code_seed` gives), which a
//! query reads in place of the int8 codes: another index.
//!
//! E534: `search.filter.*` say how a vector search with `filter=` keeps to
//! the items under the filter's prefixes (`ikam_kernel::filters`): `post`,
//! the default, keeps what passes of a search `widen_cap` times as deep;
//! `exact` scores every passing item; `auto` scores exactly when at most
//! `exact_below` pass or (`choose: bytes`, the default) when that reads
//! fewer bytes, and otherwise, with `index: clusters`, searches inside the
//! filter (`lists` says which lists it reads). None of them changes an
//! index.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ikam_kernel::bm25::{
    Analyzer, Bisection, Blocks, Bm25Spec, Gaps, Layout, Order, Pruning, Split, Writes,
};
use ikam_kernel::clusters::{ClusterSpec, Codes};
use ikam_kernel::filters::{Choose, FilterSpec, Lists, Plan};
use ikam_kernel::fusion::{FusionSpec, Method};
use ikam_kernel::spec::{self, Key, Loc, Local, RefKind, Spec, SpecKind, Ty, Value};
use ikam_kernel::{Id, Object, Repo, Store};

/// The keys a search spec may set, each with today's behaviour as its
/// default.
pub const SEARCH_KEYS: &[Key] = &[
    Key {
        name: "search.bm25.k1",
        ty: Ty::Float,
        default: "0.9",
        doc: "BM25 term-frequency saturation (0 or more; Anserini's 0.9)",
        since: "E501",
    },
    Key {
        name: "search.bm25.b",
        ty: Ty::Float,
        default: "0.4",
        doc: "BM25 length normalization (0 to 1; Anserini's 0.4)",
        since: "E501",
    },
    Key {
        name: "search.bm25.pruning",
        ty: Ty::Word(&["none", "maxscore", "block-max"]),
        default: "none",
        doc: "how a query finds its best rows: none scores every posting, maxscore and block-max skip those that cannot reach the top k (the same rows and scores)",
        since: "E530",
    },
    Key {
        name: "search.postings.layout",
        ty: Ty::Word(&["records", "blocks"]),
        default: "records",
        doc: "how the index keeps each term's postings: records (a record a row) or blocks (bitpacked, read a group at a time; the same rows and scores)",
        since: "E531",
    },
    Key {
        name: "search.postings.block",
        ty: Ty::Int,
        default: "128",
        doc: "with blocks, postings a block (1 to 65536)",
        since: "E531",
    },
    Key {
        name: "search.postings.group_bytes",
        ty: Ty::Int,
        default: "65536",
        doc: "with blocks, about how many bytes of blocks one stored group holds (64 to 16777216)",
        since: "E531",
    },
    Key {
        name: "search.postings.row_keys",
        ty: Ty::Int,
        default: "512",
        doc: "with blocks, row keys a stored part of the row map holds (1 to 65536)",
        since: "E531",
    },
    Key {
        name: "search.postings.order",
        ty: Ty::Word(&["keys", "bisection"]),
        default: "keys",
        doc: "with blocks, how rows are numbered: keys (in key order) or bisection (rows that share terms get near numbers, so gaps are smaller; the same rows and scores)",
        since: "E538",
    },
    Key {
        name: "search.postings.bisection_rounds",
        ty: Ty::Int,
        default: "20",
        doc: "with bisection, the most rounds of swaps at each split (1 to 1000)",
        since: "E538",
    },
    Key {
        name: "search.postings.bisection_leaf",
        ty: Ty::Int,
        default: "32",
        doc: "with bisection, rows a part holds when splitting stops (1 to 1000000)",
        since: "E538",
    },
    Key {
        name: "search.postings.bisection_min_df",
        ty: Ty::Int,
        default: "2",
        doc: "with bisection, rows a term must be in to count toward the order (1 to 1000000000)",
        since: "E538",
    },
    Key {
        name: "search.postings.gaps",
        ty: Ty::Word(&["packed", "patched"]),
        default: "packed",
        doc: "with blocks, how a block's row gaps are stored: packed (all at the block's widest) or patched (at a narrower width where the block is smaller so, the few wider gaps' high bits kept after it; the same rows and scores)",
        since: "E539",
    },
    Key {
        name: "search.view.writes",
        ty: Ty::Word(&["planned", "slices", "plain"]),
        default: "planned",
        doc: "how the view's chunks are stored when it is built, updated or folded: planned (as the server plans every write), slices (no template search) or plain (as they are; the same view and results)",
        since: "E536",
    },
    Key {
        name: "search.terms.stem",
        ty: Ty::Word(&["plain", "plural", "porter"]),
        default: "plain",
        doc: "how words are stemmed in rows and queries",
        since: "E501",
    },
    Key {
        name: "search.terms.split",
        ty: Ty::List(&Ty::Word(&["letter-digit"])),
        default: "[]",
        doc: "rules that split terms further (letter-digit: FY1941 gives fy, 1941)",
        since: "E501",
    },
    Key {
        name: "search.terms.keep_whole",
        ty: Ty::Bool,
        default: "false",
        doc: "with split rules, keep the unsplit term as well",
        since: "E501",
    },
    Key {
        name: "search.query.drop",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "words left out of queries (whitespace separated, # comments)",
        since: "E501",
    },
    Key {
        name: "search.query.max_df",
        ty: Ty::Float,
        default: "1",
        doc: "leave out query terms more than this fraction of rows hold (over 0, at most 1)",
        since: "E501",
    },
    Key {
        name: "search.rows.context",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "text indexed with each row by key prefix (KEY_PREFIX<TAB>TEXT a line)",
        since: "E501",
    },
    Key {
        name: "search.vectors.index",
        ty: Ty::Word(&["server", "clusters"]),
        default: "server",
        doc: "how vsearch and fused search find the nearest vectors: server (the server's own index, exact or --hnsw) or clusters (lists kept balanced as rows change, a few of them read a query)",
        since: "E532",
    },
    Key {
        name: "search.vectors.list_rows",
        ty: Ty::Int,
        default: "1000",
        doc: "with clusters, rows a list aims at: it splits past twice this and is merged under a quarter of it (16 to 1000000)",
        since: "E532",
    },
    Key {
        name: "search.vectors.replicas",
        ty: Ty::Int,
        default: "2",
        doc: "with clusters, lists a row may be kept in (1 to 8; 1: only its nearest)",
        since: "E532",
    },
    Key {
        name: "search.vectors.slack",
        ty: Ty::Float,
        default: "0.1",
        doc: "with clusters, a row is kept in a further list too when that list is at most this much farther than its nearest (0 to 1)",
        since: "E532",
    },
    Key {
        name: "search.vectors.probes",
        ty: Ty::Int,
        default: "16",
        doc: "with clusters, lists a query reads, nearest first (1 to 1000000)",
        since: "E532",
    },
    Key {
        name: "search.vectors.rescore",
        ty: Ty::Int,
        default: "100",
        doc: "with clusters, candidates rescored with their exact vectors (1 to 100000, at least k)",
        since: "E532",
    },
    Key {
        name: "search.vectors.reassign",
        ty: Ty::Int,
        default: "8",
        doc: "with clusters, lists nearest a split whose rows are checked against its new centroids (0 to 1024)",
        since: "E532",
    },
    Key {
        name: "search.vectors.fold",
        ty: Ty::Float,
        default: "0.1",
        doc: "with clusters, a list is written again once its changes pass this times list_rows (0: at every change; 0 to 1000000)",
        since: "E532",
    },
    Key {
        name: "search.vectors.writes",
        ty: Ty::Word(&["planned", "slices", "plain"]),
        default: "plain",
        doc: "with clusters, how the index's chunks are stored, as search.view.writes (the same index either way)",
        since: "E532",
    },
    Key {
        name: "search.vectors.codes",
        ty: Ty::Word(&["int8", "rabitq"]),
        default: "int8",
        doc: "with clusters, what a query scores a list's rows by before rescoring: int8 (a byte a dimension) or rabitq (a bit a dimension, kept beside the int8 codes)",
        since: "E533",
    },
    Key {
        name: "search.vectors.code_seed",
        ty: Ty::Int,
        default: "533",
        doc: "with codes: rabitq, the seed of the rotation the codes are turned by (0 to 4294967295)",
        since: "E533",
    },
    Key {
        name: "search.filter.plan",
        ty: Ty::Word(&["post", "exact", "auto"]),
        default: "post",
        doc: "how a vector search with filter= keeps to the items under the filter's prefixes: post (search, then keep what passes), exact (score every passing item) or auto (exact when at most exact_below pass, else, with clusters, search inside the filter)",
        since: "E534",
    },
    Key {
        name: "search.filter.exact_below",
        ty: Ty::Int,
        default: "2000",
        doc: "with auto, score the passing items exactly when at most this many pass (0 to 1000000000)",
        since: "E534",
    },
    Key {
        name: "search.filter.choose",
        ty: Ty::Word(&["count", "bytes"]),
        default: "bytes",
        doc: "with auto, when else to score exactly: count (only at most exact_below passing) or bytes (also when, with clusters, the passing vectors are no more bytes than the codes a search inside the filter would read)",
        since: "E534",
    },
    Key {
        name: "search.filter.widen_cap",
        ty: Ty::Int,
        default: "8",
        doc: "at most how many times the lists an unfiltered query reads auto reads inside a filter, and the rows post takes before keeping what passes (1 to 1024)",
        since: "E534",
    },
    Key {
        name: "search.filter.lists",
        ty: Ty::Word(&["nearest", "passing"]),
        default: "nearest",
        doc: "with auto and clusters, which lists a search inside a filter reads: nearest, or only those holding a passing item (listed from the filter's keys)",
        since: "E534",
    },
    Key {
        name: "search.fusion.method",
        ty: Ty::Word(&["convex", "rrf", "dbsf"]),
        default: "convex",
        doc: "how fused search merges the keyword and vector lists: convex (each list scaled by its lowest and highest score), rrf (reciprocal rank, each list weighted by alpha) or dbsf (each list scaled by its mean and three standard deviations); a fuse= parameter wins",
        since: "E535",
    },
    Key {
        name: "search.fusion.alpha",
        ty: Ty::Float,
        default: "0.5",
        doc: "the keyword list's share of fused search, 0 to 1 (with rrf, 0.5 is plain rrf); an alpha= parameter wins with convex and dbsf",
        since: "E535",
    },
    Key {
        name: "search.fusion.rrf_k",
        ty: Ty::Float,
        default: "60",
        doc: "with rrf, the k added to each rank (more than 0, at most 1000000)",
        since: "E535",
    },
    Key {
        name: "search.fusion.depth",
        ty: Ty::Int,
        default: "100",
        doc: "rows fused search reads from each list, or k when k is more (1 to 10000)",
        since: "E535",
    },
    Key {
        name: "search.fusion.window",
        ty: Ty::Int,
        default: "0",
        doc: "with convex or dbsf, how many of the fused rows are scored again with the exact vector score of each one the vector list missed (0: none; 0 to 10000)",
        since: "E535",
    },
];

/// A spec ready to serve: its name, id and what it says.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub name: String,
    /// The lock's id: the content id of its text.
    pub id: Id,
    pub spec: Bm25Spec,
    /// The index the spec's terms and context give, in hex; none when they
    /// are the plain view's.
    pub view: Option<String>,
    /// E532: the cluster index vector searches use; none when they use the
    /// server's own index.
    pub vectors: Option<ClusterSpec>,
    /// E534: how vector searches with `filter=` run.
    pub filter: FilterSpec,
    /// E535: how fused search merges its two lists.
    pub fusion: FusionSpec,
}

/// A spec read from a file, waiting to be locked into the store.
pub struct Source {
    pub name: String,
    text: String,
    dir: PathBuf,
}

/// The name a spec is kept under (`specs/<it>`).
fn lock_name(name: &str) -> String {
    format!("search/{name}")
}

/// The ref a spec named `name` is kept on.
pub fn spec_ref(name: &str) -> String {
    format!("{}/{}", spec::SPECS_REF, lock_name(name))
}

/// A spec's name is one ref segment: `[A-Za-z0-9._-]`, not starting `.`.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with(".lock")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "search spec name {name:?}: letters, digits, '.', '_' and '-' only"
        ))
    }
}

/// `--search-spec NAME=FILE`: the file read, parsed and its own keys
/// checked; `put` locks it (reading its data) before the server serves.
pub fn read(arg: &str) -> Result<Source, String> {
    let (name, path) = arg
        .split_once('=')
        .ok_or("--search-spec NAME=FILE (a search spec in YAML)")?;
    check_name(name)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let parsed = Spec::parse(&text).map_err(|e| format!("{path}: {e}"))?;
    if parsed.kind != SpecKind::Build {
        return Err(format!(
            "{path}: a search spec is kind: Build, not {}",
            parsed.kind.name()
        ));
    }
    let unknown: Vec<&str> = parsed
        .entries
        .keys()
        .filter(|k| !SEARCH_KEYS.iter().any(|s| s.name == k.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!("{path}: unknown keys: {}", unknown.join(", ")));
    }
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    // A missing file is named now; the lock reads it.
    for (k, v) in &parsed.entries {
        if let Value::Ref(r) = v
            && let Loc::Local(p) = &r.loc
            && !dir.join(p).exists()
        {
            return Err(format!("{path}: {k}: no file {}", dir.join(p).display()));
        }
    }
    Ok(Source {
        name: name.to_string(),
        text,
        dir: dir.to_path_buf(),
    })
}

/// A search spec read from the store's config graph (`--search-config
/// NAME`, E711): the text of the object's lock, which `put` locks again to
/// the same id, since it names every input by content id.
pub fn from_config(name: &str, lock: &str) -> Result<Source, String> {
    check_name(name)?;
    Ok(Source {
        name: name.to_string(),
        text: lock.to_string(),
        dir: PathBuf::from("."),
    })
}

/// Every key at its default.
fn defaults() -> BTreeMap<String, Value> {
    Spec::parse(&spec::defaults(SEARCH_KEYS))
        .expect("search key defaults parse")
        .entries
}

/// What a lock says: the BM25 spec, the view it gives, the cluster index
/// vector searches use (E532), how filtered ones run (E534) and how fused
/// search merges (E535).
type Built = (
    Bm25Spec,
    Option<String>,
    Option<ClusterSpec>,
    FilterSpec,
    FusionSpec,
);

/// The spec, view and cluster index `entries` (a lock's, every key set)
/// give, data read from `repo`.
fn build<S: Store>(repo: &Repo<S>, entries: &BTreeMap<String, Value>) -> Result<Built, String> {
    let get = |k: &str| entries.get(k).ok_or(format!("lock has no {k}"));
    let num = |k: &str| match get(k)? {
        Value::Num(n) => Ok(*n),
        v => Err(format!("{k}: {v} is not a number")),
    };
    let word = |k: &str| match get(k)? {
        Value::Word(w) => Ok(w.clone()),
        v => Err(format!("{k}: {v} is not a word")),
    };
    // A file the lock names by id, or none.
    let data = |k: &str| -> Result<Option<(Id, String)>, String> {
        match get(k)? {
            Value::Word(w) if w == "none" => Ok(None),
            Value::Ref(r) => {
                let Loc::Id(id) = r.loc else {
                    return Err(format!("{k}: a lock names data by id"));
                };
                let bytes = repo
                    .read_content(&id)
                    .map_err(|e| format!("{k} {}: {e}", id.to_hex()))?;
                let text = String::from_utf8(bytes).map_err(|_| format!("{k} is UTF-8 text"))?;
                Ok(Some((id, text)))
            }
            v => Err(format!("{k}: {v} is not a file")),
        }
    };

    let mut s = Bm25Spec::default();
    let k1 = num("search.bm25.k1")?;
    if k1.is_nan() || k1 < 0.0 {
        return Err("search.bm25.k1 is 0 or more".into());
    }
    s.k1 = k1 as f32;
    let b = num("search.bm25.b")?;
    if !(0.0..=1.0).contains(&b) {
        return Err("search.bm25.b is 0 to 1".into());
    }
    s.b = b as f32;
    let pruning = word("search.bm25.pruning")?;
    s.pruning =
        Pruning::from_name(&pruning).ok_or("search.bm25.pruning is none, maxscore or block-max")?;
    let int = |k: &str, lo: f64, hi: f64| -> Result<usize, String> {
        let n = num(k)?;
        if n.fract() != 0.0 || !(lo..=hi).contains(&n) {
            return Err(format!("{k} is a whole number, {lo} to {hi}"));
        }
        Ok(n as usize)
    };
    s.layout = match word("search.postings.layout")?.as_str() {
        "records" => Layout::Records,
        "blocks" => Layout::Blocks(Blocks {
            block: int("search.postings.block", 1.0, 65536.0)?,
            group_bytes: int("search.postings.group_bytes", 64.0, 16777216.0)?,
            keys: int("search.postings.row_keys", 1.0, 65536.0)?,
            order: match word("search.postings.order")?.as_str() {
                "keys" => Order::Keys,
                "bisection" => Order::Bisection(Bisection {
                    iters: int("search.postings.bisection_rounds", 1.0, 1000.0)?,
                    leaf: int("search.postings.bisection_leaf", 1.0, 1e6)?,
                    min_df: int("search.postings.bisection_min_df", 1.0, 1e9)?,
                }),
                _ => return Err("search.postings.order is keys or bisection".into()),
            },
            gaps: match word("search.postings.gaps")?.as_str() {
                "packed" => Gaps::Packed,
                "patched" => Gaps::Patched,
                _ => return Err("search.postings.gaps is packed or patched".into()),
            },
        }),
        _ => return Err("search.postings.layout is records or blocks".into()),
    };
    let writes = word("search.view.writes")?;
    s.writes =
        Writes::from_name(&writes).ok_or("search.view.writes is planned, slices or plain")?;
    let stem = word("search.terms.stem")?;
    s.stem = Analyzer::named(&stem).ok_or("search.terms.stem is plain, plural or porter")?;
    let Value::List(rules) = get("search.terms.split")? else {
        return Err("search.terms.split is a list of rule names".into());
    };
    let mut split = Vec::new();
    for r in rules {
        let Value::Word(rule) = r else {
            return Err("search.terms.split is a list of rule names".into());
        };
        s.split.push(Split::named(rule).ok_or(format!(
            "search.terms.split: no rule {rule:?} (known: letter-digit)"
        ))?);
        split.push(rule.clone());
    }
    s.keep_whole = match get("search.terms.keep_whole")? {
        Value::Bool(b) => *b,
        v => return Err(format!("search.terms.keep_whole: {v} is not true or false")),
    };
    let max_df = num("search.query.max_df")?;
    if !(max_df > 0.0 && max_df <= 1.0) {
        return Err("search.query.max_df is more than 0, at most 1".into());
    }
    // 1 keeps every term, as with no cut.
    s.max_df = (max_df < 1.0).then_some(max_df as f32);
    if let Some((_, text)) = data("search.query.drop")? {
        s.drop_words(&text);
    }
    let context = data("search.rows.context")?;
    if let Some((_, text)) = &context {
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            let (prefix, t) = line.split_once('\t').ok_or(format!(
                "search.rows.context line {}: KEY_PREFIX<TAB>TEXT",
                i + 1
            ))?;
            let e = s.context.entry(prefix.to_string()).or_default();
            if !e.is_empty() {
                e.push(' ');
            }
            e.push_str(t);
        }
    }
    let view = view_of(
        &stem,
        &split,
        s.keep_whole,
        context.map(|(id, _)| id),
        s.layout,
    );
    Ok((
        s,
        view,
        vectors(&num, &word)?,
        filter(&num, &word)?,
        fusion(&num, &word)?,
    ))
}

/// E534: how vector searches with `filter=` run.
fn filter(
    num: &dyn Fn(&str) -> Result<f64, String>,
    word: &dyn Fn(&str) -> Result<String, String>,
) -> Result<FilterSpec, String> {
    let int = |k: &str, lo: f64, hi: f64| -> Result<usize, String> {
        let n = num(k)?;
        if n.fract() != 0.0 || !(lo..=hi).contains(&n) {
            return Err(format!("{k} is a whole number, {lo} to {hi}"));
        }
        Ok(n as usize)
    };
    Ok(FilterSpec {
        plan: Plan::from_name(&word("search.filter.plan")?)
            .ok_or("search.filter.plan is post, exact or auto")?,
        exact_below: int("search.filter.exact_below", 0.0, 1e9)?,
        choose: Choose::from_name(&word("search.filter.choose")?)
            .ok_or("search.filter.choose is count or bytes")?,
        widen_cap: int("search.filter.widen_cap", 1.0, 1024.0)?,
        lists: Lists::from_name(&word("search.filter.lists")?)
            .ok_or("search.filter.lists is nearest or passing")?,
    })
}

/// E535: how fused search merges, from the `search.fusion.*` keys.
fn fusion(
    num: &dyn Fn(&str) -> Result<f64, String>,
    word: &dyn Fn(&str) -> Result<String, String>,
) -> Result<FusionSpec, String> {
    let method = Method::from_name(&word("search.fusion.method")?)
        .ok_or("search.fusion.method is convex, rrf or dbsf")?;
    let alpha = num("search.fusion.alpha")?;
    if !(0.0..=1.0).contains(&alpha) {
        return Err("search.fusion.alpha is 0 to 1".into());
    }
    let rrf_k = num("search.fusion.rrf_k")?;
    if !(rrf_k > 0.0 && rrf_k <= 1e6) {
        return Err("search.fusion.rrf_k is more than 0, at most 1000000".into());
    }
    let int = |k: &str, lo: f64, hi: f64| -> Result<usize, String> {
        let n = num(k)?;
        if n.fract() != 0.0 || !(lo..=hi).contains(&n) {
            return Err(format!("{k} is a whole number, {lo} to {hi}"));
        }
        Ok(n as usize)
    };
    Ok(FusionSpec {
        method,
        alpha: alpha as f32,
        rrf_k: rrf_k as f32,
        depth: int("search.fusion.depth", 1.0, 10000.0)?,
        window: int("search.fusion.window", 0.0, 10000.0)?,
    })
}

/// E532: the cluster index the `search.vectors.*` keys give; none for the
/// server's own index (the other keys are then unused, though still
/// checked).
fn vectors(
    num: &dyn Fn(&str) -> Result<f64, String>,
    word: &dyn Fn(&str) -> Result<String, String>,
) -> Result<Option<ClusterSpec>, String> {
    let int = |k: &str, lo: f64, hi: f64| -> Result<usize, String> {
        let n = num(k)?;
        if n.fract() != 0.0 || !(lo..=hi).contains(&n) {
            return Err(format!("{k} is a whole number, {lo} to {hi}"));
        }
        Ok(n as usize)
    };
    let float = |k: &str, lo: f64, hi: f64| -> Result<f32, String> {
        let n = num(k)?;
        if !(lo..=hi).contains(&n) {
            return Err(format!("{k} is {lo} to {hi}"));
        }
        Ok(n as f32)
    };
    let writes = word("search.vectors.writes")?;
    let seed = int("search.vectors.code_seed", 0.0, 4294967295.0)? as u64;
    let codes = match word("search.vectors.codes")?.as_str() {
        "int8" => Codes::Int8,
        "rabitq" => Codes::Rabitq { seed },
        _ => return Err("search.vectors.codes is int8 or rabitq".into()),
    };
    let c = ClusterSpec {
        list_rows: int("search.vectors.list_rows", 16.0, 1e6)?,
        replicas: int("search.vectors.replicas", 1.0, 8.0)?,
        slack: float("search.vectors.slack", 0.0, 1.0)?,
        probes: int("search.vectors.probes", 1.0, 1e6)?,
        rescore: int("search.vectors.rescore", 1.0, 1e5)?,
        reassign: int("search.vectors.reassign", 0.0, 1024.0)?,
        fold: float("search.vectors.fold", 0.0, 1e6)?,
        writes: Writes::from_name(&writes)
            .ok_or("search.vectors.writes is planned, slices or plain")?,
        threads: 1,
        codes,
    };
    match word("search.vectors.index")?.as_str() {
        "server" => Ok(None),
        "clusters" => Ok(Some(c)),
        _ => Err("search.vectors.index is server or clusters".into()),
    }
}

/// The index the terms keys, context and postings layout give: none when
/// rows become terms as in the plain view, kept as records. A records
/// layout adds nothing to the hash, so views kept before E531 keep their
/// names, and nor do rows in key order or packed gaps, so blocks views
/// kept before E538 and E539 keep theirs.
fn view_of(
    stem: &str,
    split: &[String],
    keep_whole: bool,
    context: Option<Id>,
    layout: Layout,
) -> Option<String> {
    let stem = Some(stem).filter(|s| *s != "plain");
    let whole = keep_whole && !split.is_empty();
    let blocks = match layout {
        Layout::Records => None,
        Layout::Blocks(b) => Some(b),
    };
    if stem.is_none() && split.is_empty() && context.is_none() && blocks.is_none() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"ikam-bm25-index/1\0");
    h.update(stem.unwrap_or("plain").as_bytes());
    h.update(b"\0");
    for r in split {
        h.update(r.as_bytes());
        h.update(b"\0");
    }
    h.update(if whole { b"w\0" } else { b"-\0" });
    if let Some(c) = context {
        h.update(c.to_hex().as_bytes());
    }
    if let Some(b) = blocks {
        h.update(
            format!(
                "\0postings\0blocks\0{}\0{}\0{}",
                b.block, b.group_bytes, b.keys
            )
            .as_bytes(),
        );
        if let Order::Bisection(p) = b.order {
            h.update(
                format!("\0order\0bisection\0{}\0{}\0{}", p.iters, p.leaf, p.min_df).as_bytes(),
            );
        }
        if b.gaps == Gaps::Patched {
            h.update(b"\0gaps\0patched");
        }
    }
    Some(h.finalize().to_hex().to_string())
}

/// A lock's entries by key, from its text (itself a spec).
fn lock_entries(text: &str) -> Result<BTreeMap<String, Value>, String> {
    let parsed = Spec::parse(text).map_err(|e| e.to_string())?;
    if !text.starts_with(spec::HEADER) || parsed.kind != SpecKind::Lock {
        return Err("not a lock (kind: Lock)".into());
    }
    Ok(parsed.entries)
}

/// Lock `src` into `w` (its files stored), check what it says, and commit
/// the lock with its inputs on its ref. The spec as it will be served.
pub fn put<S: Store>(w: &mut Repo<S>, src: &Source) -> Result<Loaded, String> {
    let lock = spec::lock(
        w,
        &src.text,
        spec::Origin::Disk(src.dir.clone()),
        SEARCH_KEYS,
        &mut Local,
    )
    .map_err(|e| e.to_string())?;
    let (spec, view, vectors, filter, fusion) = build(w, &lock_entries(&lock.text)?)?;
    lock.commit(w, &lock_name(&src.name))
        .map_err(|e| e.to_string())?;
    Ok(Loaded {
        name: src.name.clone(),
        id: lock.id,
        spec,
        view,
        vectors,
        filter,
        fusion,
    })
}

/// The spec kept on `name`'s ref; none without it. A key added since the
/// lock was made takes its default; a key no longer known is refused.
pub fn load<S: Store>(r: &Repo<S>, name: &str) -> Result<Option<Loaded>, String> {
    check_name(name)?;
    let rf = spec_ref(name);
    let Ok(head) = r.resolve(&rf) else {
        return Ok(None);
    };
    let Object::Commit(c) = r.get(&head).map_err(|e| e.to_string())? else {
        return Err(format!("{rf}: not a kept spec"));
    };
    let Object::Tree(items) = r.get(&c.tree).map_err(|e| e.to_string())? else {
        return Err(format!("{rf}: not a kept spec"));
    };
    let lock = items
        .iter()
        .find(|e| e.name == "lock")
        .ok_or(format!("{rf}: no lock"))?;
    let text = String::from_utf8(r.read_content(&lock.id).map_err(|e| e.to_string())?)
        .map_err(|_| format!("{rf}: the lock is not text"))?;
    let kept = lock_entries(&text).map_err(|e| format!("{rf}: {e}"))?;
    let mut entries = defaults();
    let unknown: Vec<&str> = kept
        .keys()
        .filter(|k| !entries.contains_key(k.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!("{rf}: unknown keys: {}", unknown.join(", ")));
    }
    entries.extend(kept);
    let (spec, view, vectors, filter, fusion) =
        build(r, &entries).map_err(|e| format!("{rf}: {e}"))?;
    Ok(Some(Loaded {
        name: name.to_string(),
        id: lock.id,
        spec,
        view,
        vectors,
        filter,
        fusion,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikam_kernel::MemStore;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ikam-searchspec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn source(d: &Path, name: &str, text: &str) -> Result<Source, String> {
        std::fs::write(d.join("s.yaml"), text).unwrap();
        read(&format!("{name}={}", d.join("s.yaml").display()))
    }

    fn put_text(
        repo: &mut Repo<MemStore>,
        d: &Path,
        name: &str,
        text: &str,
    ) -> Result<Loaded, String> {
        put(repo, &source(d, name, text)?)
    }

    /// A Build spec with `body` (lines of YAML) under `spec:`.
    fn build_yaml(body: &str) -> String {
        let mut out = String::from("apiVersion: ikam/v1\nkind: Build\nspec:\n");
        for l in body.lines() {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
        }
        out
    }

    const LUCENE: &str = "# a test spec\n\
        apiVersion: ikam/v1\n\
        kind: Build\n\
        metadata:\n  \
          name: lucene\n  \
          labels:\n    \
            experiment: E501\n\
        spec:\n  \
          search:\n    \
            bm25:\n      \
              k1: 1.2\n      \
              b: 0.75\n    \
            terms:\n      \
              split: [letter-digit]\n    \
            query:\n      \
              drop: file:local:words.txt\n      \
              max_df: 0.5\n    \
            rows:\n      \
              context: file:local:ctx.tsv # by page\n";

    /// LUCENE with dotted keys, in another order, and no metadata.
    const LUCENE_DOTTED: &str = "kind: Build\n\
        spec:\n  \
          search.rows.context: file:local:ctx.tsv\n  \
          search.query.max_df: 0.5\n  \
          search.query.drop: file:local:words.txt\n  \
          search.terms.split: [letter-digit]\n  \
          search.bm25: {b: 0.75, k1: 1.2}\n\
        apiVersion: ikam/v1\n";

    #[test]
    fn a_spec_file_and_its_data_are_locked_and_come_back() {
        let d = temp("roundtrip");
        std::fs::write(d.join("words.txt"), "# words\nthe What\n").unwrap();
        std::fs::write(d.join("ctx.tsv"), "p/a/\tbulletin 1941\n\np/b/\tFY1950\n").unwrap();
        let mut repo = Repo::new(MemStore::default());
        let put = put_text(&mut repo, &d, "lucene", LUCENE).unwrap();
        assert_eq!((put.spec.k1, put.spec.b), (1.2, 0.75));
        assert_eq!(put.spec.split, vec![Split::LetterDigit]);
        assert_eq!(put.spec.max_df, Some(0.5));
        assert!(put.spec.drop.contains("what") && put.spec.drop.contains("the"));
        assert_eq!(put.spec.context_of("p/b/3"), Some("FY1950"));
        // The lock lists every key, in order, its data by content id.
        let text = String::from_utf8(repo.read_content(&put.id).unwrap()).unwrap();
        let keys: Vec<&str> = text
            .lines()
            .skip(spec::HEADER.lines().count())
            .map(|l| l.strip_prefix("  ").unwrap().split_once(": ").unwrap().0)
            .collect();
        let mut want: Vec<&str> = SEARCH_KEYS.iter().map(|k| k.name).collect();
        want.sort();
        assert_eq!(keys, want);
        assert!(text.starts_with(spec::HEADER), "{text}");
        assert!(text.contains("\n  search.terms.stem: plain\n"), "{text}");
        assert!(text.contains("\n  search.query.drop: file:id:"), "{text}");
        let back = load(&repo, "lucene").unwrap().unwrap();
        assert_eq!((back.id, &back.spec), (put.id, &put.spec));
        assert!(put.view.is_some());
        assert_eq!(back.view, put.view);
        assert!(load(&repo, "other").unwrap().is_none());
        // The same spec and data give the same id, and keeping it again
        // changes nothing; other data gives another.
        let head = repo.resolve(&spec_ref("lucene")).unwrap();
        assert_eq!(
            put_text(&mut repo, &d, "lucene", LUCENE).unwrap().id,
            put.id
        );
        assert_eq!(repo.resolve(&spec_ref("lucene")).unwrap(), head);
        // Nested and dotted keys are the same keys, so the same lock; and
        // metadata is not part of it.
        assert_eq!(
            put_text(&mut repo, &d, "lucene", LUCENE_DOTTED).unwrap().id,
            put.id
        );
        std::fs::write(d.join("ctx.tsv"), "p/a/\tbulletin 1942\n").unwrap();
        assert_ne!(
            put_text(&mut repo, &d, "lucene", LUCENE).unwrap().id,
            put.id
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_empty_spec_is_todays_search() {
        let d = temp("empty");
        let mut repo = Repo::new(MemStore::default());
        let l = put_text(
            &mut repo,
            &d,
            "plain",
            "# nothing set\napiVersion: ikam/v1\nkind: Build\n",
        )
        .unwrap();
        assert_eq!(l.spec, Bm25Spec::default());
        assert!(l.view.is_none());
        assert!(l.vectors.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_clusters_spec_gives_its_index_and_the_kernels_defaults() {
        // E532: the keys left out are the kernel's defaults, so a spec that
        // only names the index searches as `ClusterSpec::default()` does;
        // the BM25 side is untouched.
        let d = temp("clusters");
        let mut repo = Repo::new(MemStore::default());
        let l = put_text(
            &mut repo,
            &d,
            "c",
            &build_yaml("search.vectors.index: clusters"),
        )
        .unwrap();
        assert_eq!(l.vectors, Some(ClusterSpec::default()));
        assert_eq!(l.spec, Bm25Spec::default());
        assert!(l.view.is_none());
        let l = put_text(
            &mut repo,
            &d,
            "c",
            &build_yaml(
                "search.vectors:\n  index: clusters\n  list_rows: 64\n  replicas: 1\n\
                 \x20 slack: 0\n  probes: 3\n  rescore: 40\n  reassign: 0\n  fold: 0\n\
                 \x20 writes: planned",
            ),
        )
        .unwrap();
        assert_eq!(
            l.vectors,
            Some(ClusterSpec {
                list_rows: 64,
                replicas: 1,
                slack: 0.0,
                probes: 3,
                rescore: 40,
                reassign: 0,
                fold: 0.0,
                writes: Writes::Planned,
                threads: 1,
                codes: Codes::Int8,
            })
        );
        let back = load(&repo, "c").unwrap().unwrap();
        assert_eq!(back.vectors, l.vectors);
        // E533: 1-bit codes with the default seed, and with one named.
        let l = put_text(
            &mut repo,
            &d,
            "q",
            &build_yaml("search.vectors:\n  index: clusters\n  codes: rabitq"),
        )
        .unwrap();
        assert_eq!(
            l.vectors.map(|c| c.codes),
            Some(Codes::Rabitq { seed: Codes::SEED })
        );
        let l = put_text(
            &mut repo,
            &d,
            "q",
            &build_yaml("search.vectors:\n  index: clusters\n  codes: rabitq\n  code_seed: 9"),
        )
        .unwrap();
        assert_eq!(l.vectors.map(|c| c.codes), Some(Codes::Rabitq { seed: 9 }));
        assert_eq!(load(&repo, "q").unwrap().unwrap().vectors, l.vectors);
        // The other keys alone leave vectors to the server's index.
        let l = put_text(&mut repo, &d, "s", &build_yaml("search.vectors.probes: 3")).unwrap();
        assert!(l.vectors.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn filter_keys_say_how_filtered_searches_run() {
        // E534: post by default; the keys read back from the lock, and they
        // change no index.
        let d = temp("filter");
        let mut repo = Repo::new(MemStore::default());
        let l = put_text(&mut repo, &d, "p", &build_yaml("search.bm25.k1: 0.9")).unwrap();
        assert_eq!(l.filter, FilterSpec::default());
        assert_eq!(l.filter.plan, Plan::Post);
        let l = put_text(
            &mut repo,
            &d,
            "f",
            &build_yaml(
                "search.vectors.index: clusters\nsearch.filter:\n  plan: auto\n  exact_below: 500\n\
                \x20 widen_cap: 4\n  lists: passing\n  choose: count",
            ),
        )
        .unwrap();
        let want = FilterSpec {
            plan: Plan::Auto,
            exact_below: 500,
            choose: Choose::Count,
            widen_cap: 4,
            lists: Lists::Passing,
        };
        assert_eq!(l.filter, want);
        assert_eq!(l.vectors, Some(ClusterSpec::default()));
        assert!(l.view.is_none());
        assert_eq!(load(&repo, "f").unwrap().unwrap().filter, want);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_specs_are_refused_before_serving() {
        let d = temp("bad");
        std::fs::write(d.join("ctx.tsv"), "no tab here\n").unwrap();
        let mut repo = Repo::new(MemStore::default());
        for (body, want) in [
            ("search.bm25.k: 1", "unknown keys: search.bm25.k"),
            ("search.bm25.b: 2", "search.bm25.b is 0 to 1"),
            ("search.bm25.k1: -1", "search.bm25.k1 is 0 or more"),
            (
                "search.terms.split: [camel]",
                "camel is not one of letter-digit",
            ),
            ("search.terms.stem: snowball", "snowball is not one of"),
            ("search.bm25.pruning: wand", "wand is not one of"),
            ("search.postings.layout: columns", "columns is not one of"),
            ("search.view.writes: fast", "fast is not one of"),
            ("search.vectors.index: hnsw", "hnsw is not one of"),
            ("search.filter.plan: pre", "pre is not one of"),
            ("search.filter.lists: all", "all is not one of"),
            ("search.filter.choose: cost", "cost is not one of"),
            (
                "search.filter.widen_cap: 0",
                "search.filter.widen_cap is a whole number, 1 to 1024",
            ),
            (
                "search.filter.exact_below: -1",
                "search.filter.exact_below is a whole number",
            ),
            ("search.vectors.writes: fast", "fast is not one of"),
            (
                "search.vectors.list_rows: 8",
                "search.vectors.list_rows is a whole number, 16 to 1000000",
            ),
            (
                "search.vectors.replicas: 0",
                "search.vectors.replicas is a whole number, 1 to 8",
            ),
            ("search.vectors.slack: 2", "search.vectors.slack is 0 to 1"),
            (
                "search.vectors.probes: 0",
                "search.vectors.probes is a whole number",
            ),
            ("search.vectors.rescore: 1.5", "search.vectors.rescore"),
            ("search.vectors.fold: -1", "search.vectors.fold is 0 to"),
            ("search.vectors.codes: f32", "f32 is not one of"),
            (
                "search.vectors.code_seed: -1",
                "search.vectors.code_seed is a whole number",
            ),
            ("search.fusion.method: max", "max is not one of"),
            ("search.fusion.alpha: 1.5", "search.fusion.alpha is 0 to 1"),
            (
                "search.fusion.rrf_k: 0",
                "search.fusion.rrf_k is more than 0",
            ),
            (
                "search.fusion.depth: 0",
                "search.fusion.depth is a whole number, 1 to 10000",
            ),
            (
                "search.fusion.window: -1",
                "search.fusion.window is a whole number, 0 to 10000",
            ),
            ("search.fusion.window: 2.5", "2.5 is not a Int"),
            (
                "search.postings.layout: blocks\nsearch.postings.block: 0",
                "search.postings.block is a whole number, 1 to 65536",
            ),
            (
                "search.postings.layout: blocks\nsearch.postings.group_bytes: 10",
                "search.postings.group_bytes is a whole number, 64 to 16777216",
            ),
            (
                "search.postings.layout: blocks\nsearch.postings.row_keys: 70000",
                "search.postings.row_keys is a whole number",
            ),
            ("search.postings.order: random", "random is not one of"),
            ("search.postings.gaps: zigzag", "zigzag is not one of"),
            (
                "search.postings.layout: blocks\nsearch.postings.order: bisection\nsearch.postings.bisection_rounds: 0",
                "search.postings.bisection_rounds is a whole number, 1 to 1000",
            ),
            (
                "search.postings.layout: blocks\nsearch.postings.order: bisection\nsearch.postings.bisection_leaf: 0.5",
                "search.postings.bisection_leaf: 0.5 is not a",
            ),
            (
                "search.postings.layout: blocks\nsearch.postings.order: bisection\nsearch.postings.bisection_min_df: 0",
                "search.postings.bisection_min_df is a whole number",
            ),
            ("search.query.max_df: 0", "max_df"),
            ("search.query.drop: file:local:missing.txt", "missing.txt"),
            (
                "search.query.drop: corpus:local:ctx.tsv",
                "takes a file reference",
            ),
            (
                "search.rows.context: file:local:ctx.tsv",
                "rows.context line 1",
            ),
            ("search.bm25.k1: ~", "not filled in"),
            (
                "search:\n  bm25:\n    k1: 1\nsearch.bm25.k1: 2",
                "search.bm25.k1 is set twice",
            ),
            ("{\"bm25\": {\"k1\": 1.2}}", "unknown keys: bm25.k1"),
            ("- search.bm25.k1", "spec is a mapping"),
        ] {
            let spec = build_yaml(body);
            let e = put_text(&mut repo, &d, "x", &spec)
                .err()
                .unwrap_or_else(|| panic!("{spec} was taken"));
            assert!(e.contains(want), "{spec}: {e}");
        }
        // The envelope: a version and a kind, and only Build for search.
        for (spec, want) in [
            (
                "search.bm25.k1: 1.2",
                "unknown top-level key \"search.bm25.k1\"",
            ),
            ("kind: Build\nspec: {}\n", "starts with apiVersion: ikam/v1"),
            (
                "apiVersion: ikam/v2\nkind: Build\n",
                "reads apiVersion: ikam/v1",
            ),
            (
                "apiVersion: ikam/v1\nkind: Template\nspec:\n  search.bm25.k1: ~\n",
                "a search spec is kind: Build, not Template",
            ),
            (
                "apiVersion: ikam/v1\nkind: Build\nsearch:\n  bm25.k1: 1\n",
                "unknown top-level key",
            ),
        ] {
            let e = put_text(&mut repo, &d, "x", spec)
                .err()
                .unwrap_or_else(|| panic!("{spec} was taken"));
            assert!(e.contains(want), "{spec}: {e}");
        }
        assert!(read("bad name=x").is_err());
        assert!(read("noequals").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_query_only_spec_searches_the_plain_view() {
        let d = temp("query-only");
        let mut repo = Repo::new(MemStore::default());
        let words = repo.put_content(b"the a").unwrap().id;
        let text = build_yaml(&format!("search.query.drop: file:id:{}", words.to_hex()));
        let l = put_text(&mut repo, &d, "x", &text).unwrap();
        assert_eq!(l.spec.drop.len(), 2);
        assert!(l.view.is_none());
        assert_eq!(load(&repo, "x").unwrap().unwrap().spec, l.spec);
        // A kept lock with a key no list knows is refused.
        let bad = format!("{}  search.bm25.k9: 1\n", spec::HEADER);
        let id = repo.put_content(bad.as_bytes()).unwrap().id;
        let tree = repo
            .put(
                &Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "lock".into(),
                    kind: ikam_kernel::Kind::File,
                    id,
                }])
                .unwrap(),
            )
            .unwrap();
        repo.commit(&spec_ref("y"), tree, "bad").unwrap();
        let e = load(&repo, "y").unwrap_err();
        assert!(e.contains("unknown keys: search.bm25.k9"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// E530: pruning is a query-time key: the plain view, the setting read
    /// back from the lock, and a lock kept before the key searches as it
    /// did.
    #[test]
    fn a_pruning_spec_searches_the_plain_view() {
        let d = temp("pruning");
        let mut repo = Repo::new(MemStore::default());
        for (name, want) in [
            ("none", Pruning::None),
            ("maxscore", Pruning::MaxScore),
            ("block-max", Pruning::BlockMax),
        ] {
            let text = build_yaml(&format!("search.bm25.pruning: {name}"));
            let l = put_text(&mut repo, &d, name, &text).unwrap();
            assert_eq!(l.spec.pruning, want);
            assert!(l.view.is_none());
            assert_eq!(load(&repo, name).unwrap().unwrap().spec, l.spec);
        }
        // A lock with every key but pruning, as one kept before E530: the
        // key's default fills in.
        let l = put_text(&mut repo, &d, "old", &build_yaml("search.bm25.k1: 1.2")).unwrap();
        let text = String::from_utf8(repo.read_content(&l.id).unwrap()).unwrap();
        let old: String = text
            .lines()
            .filter(|l| !l.contains("search.bm25.pruning"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(old, text);
        let id = repo.put_content(old.as_bytes()).unwrap().id;
        let tree = repo
            .put(
                &Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "lock".into(),
                    kind: ikam_kernel::Kind::File,
                    id,
                }])
                .unwrap(),
            )
            .unwrap();
        repo.commit(&spec_ref("kept"), tree, "kept").unwrap();
        let back = load(&repo, "kept").unwrap().unwrap();
        assert_eq!((back.spec.k1, back.spec.pruning), (1.2, Pruning::None));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// E536: how a view's chunks are stored is not part of the view: each
    /// setting searches the plain view (or the view its other keys give),
    /// and a lock kept before the key reads as planned.
    #[test]
    fn a_writes_spec_keeps_the_view_it_has() {
        let d = temp("writes");
        let mut repo = Repo::new(MemStore::default());
        for (name, want) in [
            ("planned", Writes::Planned),
            ("slices", Writes::Slices),
            ("plain", Writes::Plain),
        ] {
            let text = build_yaml(&format!("search.view.writes: {name}"));
            let l = put_text(&mut repo, &d, name, &text).unwrap();
            assert_eq!(l.spec.writes, want);
            assert!(l.view.is_none());
            assert_eq!(load(&repo, name).unwrap().unwrap().spec, l.spec);
        }
        let blocks = |w: &str| format!("search.postings.layout: blocks\nsearch.view.writes: {w}");
        let a = put_text(&mut repo, &d, "b1", &build_yaml(&blocks("planned"))).unwrap();
        let b = put_text(&mut repo, &d, "b2", &build_yaml(&blocks("slices"))).unwrap();
        assert!(a.view.is_some());
        assert_eq!(a.view, b.view);
        // A lock with every key but writes, as one kept before E536.
        let l = put_text(&mut repo, &d, "old", &build_yaml("search.bm25.k1: 1.2")).unwrap();
        let text = String::from_utf8(repo.read_content(&l.id).unwrap()).unwrap();
        let old: String = text
            .lines()
            .filter(|l| !l.contains("search.view.writes"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(old, text);
        let id = repo.put_content(old.as_bytes()).unwrap().id;
        let tree = repo
            .put(
                &Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "lock".into(),
                    kind: ikam_kernel::Kind::File,
                    id,
                }])
                .unwrap(),
            )
            .unwrap();
        repo.commit(&spec_ref("kept"), tree, "kept").unwrap();
        let back = load(&repo, "kept").unwrap().unwrap();
        assert_eq!((back.spec.k1, back.spec.writes), (1.2, Writes::Planned));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// E531: the postings layout is part of the view: blocks keep a view
    /// of their own (one for each block size), records add nothing to a
    /// view's name, and a lock kept before the keys reads as records.
    #[test]
    fn fusion_keys_are_read_back_from_the_lock() {
        // E535: the default spec fuses as today's server; each key is kept
        // in the lock and read back; fusion keys leave the view alone.
        let d = temp("fusion");
        let mut repo = Repo::new(MemStore::default());
        let mut put_body =
            |name: &str, body: &str| put_text(&mut repo, &d, name, &build_yaml(body)).unwrap();
        let plain = put_body("plain", "search.bm25.k1: 0.9");
        assert_eq!(plain.fusion, FusionSpec::default());
        assert_eq!(
            (plain.fusion.method, plain.fusion.alpha, plain.fusion.rrf_k),
            (Method::Convex, ikam_kernel::fusion::DEFAULT_ALPHA, 60.0)
        );
        assert_eq!((plain.fusion.depth, plain.fusion.window), (100, 0));
        let dbsf = put_body(
            "dbsf",
            "search.fusion:\n  method: dbsf\n  alpha: 0.3\n  depth: 200\n  window: 20",
        );
        assert_eq!(
            dbsf.fusion,
            FusionSpec {
                method: Method::Dbsf,
                alpha: 0.3,
                rrf_k: 60.0,
                depth: 200,
                window: 20,
            }
        );
        assert!(dbsf.view.is_none());
        let rrf = put_body(
            "rrf",
            "search.fusion.method: rrf\nsearch.fusion.rrf_k: 10\nsearch.fusion.alpha: 0.7",
        );
        assert_eq!(
            (rrf.fusion.method, rrf.fusion.rrf_k, rrf.fusion.alpha),
            (Method::Rrf, 10.0, 0.7)
        );
        assert_ne!(rrf.id, plain.id);
        for l in [&plain, &dbsf, &rrf] {
            let back = load(&repo, &l.name).unwrap().unwrap();
            assert_eq!((back.fusion, back.id), (l.fusion, l.id));
        }
    }

    #[test]
    fn a_blocks_spec_keeps_a_view_of_its_own() {
        let d = temp("blocks");
        let mut repo = Repo::new(MemStore::default());
        let mut put_body =
            |name: &str, body: &str| put_text(&mut repo, &d, name, &build_yaml(body)).unwrap();
        let plain = put_body("plain", "search.bm25.k1: 1.2");
        assert_eq!(plain.spec.layout, Layout::Records);
        assert!(plain.view.is_none());
        let blocks = put_body(
            "blocks",
            "search.bm25.k1: 1.2\nsearch.postings.layout: blocks",
        );
        assert_eq!(blocks.spec.layout, Layout::Blocks(Blocks::default()));
        assert!(blocks.view.is_some());
        let small = put_body(
            "small",
            "search.postings:\n  layout: blocks\n  block: 32\n  group_bytes: 4096\n  row_keys: 64",
        );
        assert_eq!(
            small.spec.layout,
            Layout::Blocks(Blocks {
                block: 32,
                group_bytes: 4096,
                keys: 64,
                order: Order::Keys,
                gaps: Gaps::Packed,
            })
        );
        assert!(small.view.is_some() && small.view != blocks.view);
        // E538: rows by bisection keep a view of their own, one for each
        // setting; keys, the default, names the view as before.
        let keys = put_body(
            "keys",
            "search.bm25.k1: 1.2\nsearch.postings.layout: blocks\nsearch.postings.order: keys",
        );
        assert_eq!(keys.view, blocks.view);
        let bp = put_body(
            "bisection",
            "search.postings:\n  layout: blocks\n  order: bisection",
        );
        assert_eq!(
            bp.spec.layout,
            Layout::Blocks(Blocks {
                order: Order::Bisection(Bisection::default()),
                ..Blocks::default()
            })
        );
        assert!(bp.view.is_some() && bp.view != blocks.view);
        let bp8 = put_body(
            "bisection-8",
            "search.postings:\n  layout: blocks\n  order: bisection\n  bisection_leaf: 8",
        );
        assert!(bp8.view.is_some() && bp8.view != bp.view);
        // Bisection keys with records change nothing.
        let records_bp = put_body(
            "records-bisection",
            "search.postings.layout: records\nsearch.postings.order: bisection",
        );
        assert_eq!(records_bp.spec.layout, Layout::Records);
        assert!(records_bp.view.is_none());
        // E539: patched gaps keep a view of their own, in either order;
        // packed, the default, names the view as before.
        let packed = put_body(
            "packed",
            "search.postings:\n  layout: blocks\n  gaps: packed",
        );
        assert_eq!(packed.view, blocks.view);
        let patched = put_body(
            "patched",
            "search.postings:\n  layout: blocks\n  gaps: patched",
        );
        assert_eq!(
            patched.spec.layout,
            Layout::Blocks(Blocks {
                gaps: Gaps::Patched,
                ..Blocks::default()
            })
        );
        assert!(patched.view.is_some() && patched.view != blocks.view);
        let bp_patched = put_body(
            "bisection-patched",
            "search.postings:\n  layout: blocks\n  order: bisection\n  gaps: patched",
        );
        assert!(
            bp_patched.view.is_some()
                && bp_patched.view != bp.view
                && bp_patched.view != patched.view
        );
        // Block sizes with records change nothing.
        let records = put_body(
            "records",
            "search.postings.layout: records\nsearch.postings.block: 32",
        );
        assert_eq!(records.spec.layout, Layout::Records);
        assert!(records.view.is_none());
        // Terms keep their view name with records; blocks give another.
        let split = put_body("split", "search.terms.split: [letter-digit]");
        let split_records = put_body(
            "split-records",
            "search.terms.split: [letter-digit]\nsearch.postings.layout: records",
        );
        let split_blocks = put_body(
            "split-blocks",
            "search.terms.split: [letter-digit]\nsearch.postings.layout: blocks",
        );
        assert!(split.view.is_some());
        assert_eq!(split_records.view, split.view);
        assert!(split_blocks.view.is_some() && split_blocks.view != split.view);
        assert_ne!(split_blocks.view, blocks.view);
        for l in [&blocks, &small, &split_blocks, &bp, &bp8] {
            let back = load(&repo, &l.name).unwrap().unwrap();
            assert_eq!((&back.spec, &back.view), (&l.spec, &l.view));
        }
        // A lock with every key but the postings keys, as one kept before
        // E531: records, the same view.
        let text = String::from_utf8(repo.read_content(&split.id).unwrap()).unwrap();
        let old: String = text
            .lines()
            .filter(|l| !l.contains("search.postings."))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(old, text);
        let id = repo.put_content(old.as_bytes()).unwrap().id;
        let tree = repo
            .put(
                &Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "lock".into(),
                    kind: ikam_kernel::Kind::File,
                    id,
                }])
                .unwrap(),
            )
            .unwrap();
        repo.commit(&spec_ref("kept"), tree, "kept").unwrap();
        let back = load(&repo, "kept").unwrap().unwrap();
        assert_eq!((&back.spec, &back.view), (&split.spec, &split.view));
        let _ = std::fs::remove_dir_all(&d);
    }
}
