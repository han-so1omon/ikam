//! `ikam live`: one process owns a store and presents its current tree as a
//! filesystem you can change while it runs (E110).
//!
//! - An edit (put, remove, rename, copy, mkdir) stores new content with
//!   `put_content` and rewrites only the trees on the changed path. Nothing
//!   is repacked: an edit costs about what storing that one file costs.
//!   `repack` stays a separate step, run when you choose.
//! - Edits show at once to every reader. They are committed to the ref a
//!   moment after the last one (`commit_after`), so a burst of edits (a
//!   Finder copy) is one commit. If the ref moves under us (another `ikam`
//!   command), pending edits are re-applied on top of it.
//! - Caches that are only ever a copy of what the store says, keyed by
//!   content or tree id so they cannot go stale: file sizes (also kept on
//!   disk in `<store>/cache/sizes`), tree entries, recently read bytes, and
//!   each file's extracted text for search and questions.
//! - E590 (`attribute`, off): each commit names who made its edits, in a
//!   `Changed-by:` line per caller added after the message. The caller is
//!   whoever the request that made the edit came from ([`as_caller`]); an
//!   edit with none (a restart's recovered edits) is named `unknown`. A
//!   caller's own message may not hold such a line, so a writer cannot put
//!   an edit on someone else.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ikam_kernel::bm25::Bm25Mem;
use ikam_kernel::{Edit, FsStore, Id, Kind, Object, Repo, Store, TreeEntry, snapshot};

use crate::corpus::err;
use crate::json::{self, Json};
use crate::text::{self, Doc};

/// Bytes of recently read content kept in memory.
const BYTE_CACHE: usize = 256 << 20;

/// E590: the trailer naming a commit's callers.
pub const CHANGED_BY: &str = "Changed-by:";

thread_local! {
    /// E590: who the request this thread serves came from.
    static CALLER: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// E590: run `f` as `caller`: the edits it makes are theirs. The caller is
/// put back when `f` returns or panics.
pub fn as_caller<T>(caller: Option<String>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALLER.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CALLER.with(|c| c.replace(caller)));
    f()
}

/// E590: the caller set by [`as_caller`] on this thread, if any.
pub fn caller() -> Option<String> {
    CALLER.with(|c| c.borrow().clone())
}

/// E590: refuse a caller's commit message that names callers itself.
pub fn own_message(message: &str) -> Result<(), String> {
    let named = message.lines().any(|l| {
        l.trim_start()
            .get(..CHANGED_BY.len())
            .is_some_and(|h| h.eq_ignore_ascii_case(CHANGED_BY))
    });
    if named {
        return Err(format!(
            "a commit message here may not have a {CHANGED_BY} line; one is added naming who made the edits"
        ));
    }
    Ok(())
}

/// E590: `message` on one line for a listing, with the callers its
/// `Changed-by:` lines name after it in brackets; `attribute` off, or no
/// such lines, the message as it is.
pub fn listed(message: &str, attribute: bool) -> String {
    let by: Vec<&str> = message
        .lines()
        .filter_map(|l| l.strip_prefix(CHANGED_BY))
        .map(str::trim)
        .collect();
    if !attribute || by.is_empty() {
        return message.to_string();
    }
    let head = message.lines().next().unwrap_or("");
    format!("{head} [changed by {}]", by.join(", "))
}

/// E388: how `rank_files` fuses its keyword and vector lists.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fuse {
    Convex(f32),
    Rrf,
}

/// How deep each list is read before fusing, as `db serve` reads it.
pub const FUSE_DEPTH: usize = 100;

/// The `k` best of `files` for `query`, best first (E388's ranking, shared
/// by `Live::rank_files` and E416's ranking through a share): BM25 from
/// `bm25`; with a query vector and vectors (by content) of `dim` numbers,
/// fused with the files nearest it, both lists read to `FUSE_DEPTH`.
#[allow(clippy::too_many_arguments)]
pub fn rank_in(
    bm25: &Bm25Mem,
    files: &BTreeMap<String, Id>,
    vectors: &HashMap<Id, Vec<f32>>,
    dim: usize,
    query: &str,
    vector: Option<&[f32]>,
    k: usize,
    fuse: Fuse,
) -> Result<Vec<(String, f32)>, String> {
    let Some(q) = vector.filter(|_| dim > 0) else {
        return Ok(bm25.search(query, k));
    };
    if q.len() != dim {
        return Err(format!(
            "the query vector has {} numbers, files {}",
            q.len(),
            dim
        ));
    }
    let depth = FUSE_DEPTH.max(k);
    let keyword = bm25.search(query, depth);
    let mut near: Vec<(f32, &String)> = files
        .iter()
        .filter_map(|(p, id)| Some((ikam_kernel::vectors::dot_lanes(q, vectors.get(id)?), p)))
        .collect();
    let by =
        |a: &(f32, &String), b: &(f32, &String)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1));
    if near.len() > depth {
        near.select_nth_unstable_by(depth - 1, by);
        near.truncate(depth);
    }
    near.sort_by(by);
    let near: Vec<(String, f32)> = near.into_iter().map(|(s, p)| (p.clone(), s)).collect();
    let mut fused = match fuse {
        Fuse::Convex(alpha) => ikam_kernel::fusion::convex(&keyword, &near, alpha),
        Fuse::Rrf => {
            let keys = |l: &[(String, f32)]| l.iter().map(|x| x.0.clone()).collect();
            ikam_kernel::fusion::rrf(&[keys(&keyword), keys(&near)], 60.0)
        }
    };
    fused.truncate(k);
    Ok(fused)
}

/// E388: the file ranker `--rank-files` keeps.
pub struct FileRanker {
    pub bm25: Bm25Mem,
    /// Vectors by content id, all of `dim` numbers (0: none yet).
    pub vectors: HashMap<Id, Vec<f32>>,
    pub dim: usize,
}

/// A file's text as the ranker reads it: its parts in order, one line
/// apart (a plain text file's own text).
pub fn doc_text(doc: &Doc) -> std::borrow::Cow<'_, str> {
    match doc.parts.as_slice() {
        [one] => std::borrow::Cow::Borrowed(one.text.as_str()),
        parts => std::borrow::Cow::Owned(
            parts
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

/// The text the file ranker reads for `path`: its text, and with `paths`
/// (E553) its path first, each run of letters and digits a word
/// (`invoices/2026-q1.xlsx` adds `invoices 2026 q1 xlsx`).
pub fn ranked_text<'a>(paths: bool, path: &str, doc: &'a Doc) -> std::borrow::Cow<'a, str> {
    if !paths {
        return doc_text(doc);
    }
    let words: Vec<&str> = path
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    std::borrow::Cow::Owned(format!("{}\n{}", words.join(" "), doc_text(doc)))
}

pub struct Live {
    pub repo: Repo<FsStore>,
    pub store_dir: PathBuf,
    pub refname: String,
    /// The ref the process opened (E360): drafts are made at, and promoted
    /// to, it, while `refname` may be a draft.
    pub home: String,
    /// The commit pending edits apply on, and its tree.
    base: Option<Id>,
    base_tree: Option<Id>,
    pending: Vec<Edit>,
    /// E590: who made the pending edits, in order, once each.
    authors: Vec<String>,
    /// E590 (off): commits name who made their edits.
    pub attribute: bool,
    /// Current tree: `base_tree` with `pending` applied.
    pub work: Id,
    last_edit: Instant,
    pub commit_after: Duration,
    /// E360: edits made through the agent tools wait for their own
    /// `commit` (and its message) until this instant: the timed commit of
    /// `flush(false)` leaves them alone. Cleared by a commit.
    pub hold_until: Option<Instant>,
    trees: HashMap<Id, Arc<Vec<TreeEntry>>>,
    /// Entries held in `trees`, and (E418, off) how many it may hold
    /// before it is emptied: every edit makes a new root tree, and each
    /// version read stays cached otherwise, so memory grows with edits.
    tree_entries: usize,
    pub tree_cache_max: Option<usize>,
    sizes: HashMap<Id, u64>,
    sizes_file: Option<std::fs::File>,
    bytes: VecDeque<(Id, Arc<Vec<u8>>)>,
    bytes_held: usize,
    /// Current files (path -> content id) and their text.
    pub files: BTreeMap<String, Id>,
    pub docs: HashMap<String, Arc<Doc>>,
    /// `--passage-index` (E378, off): the words of `docs`, kept as files
    /// change, so questions read postings instead of scanning the text.
    pub passages: Option<text::PassageIndex>,
    /// `--rank-files` (E388, off): BM25 over each file's whole text, kept
    /// as files change, and vectors supplied by content, for ranked and
    /// hybrid file search (the `rank` tool). Built on first use otherwise.
    pub ranker: Option<FileRanker>,
    /// E553 (`mcp.rank.paths`, off): the ranker also reads each file's
    /// path as words (`ranked_text`), so a name that says what a file is
    /// counts toward `rank`, as it already does toward `passages`.
    pub rank_paths: bool,
    extracted: HashMap<Id, Arc<Doc>>,
    /// Edit times by path (the store records none); start time otherwise.
    mtimes: HashMap<String, SystemTime>,
    pub started: SystemTime,
    /// Recent activity, newest last.
    pub events: VecDeque<String>,
    pub llm: bool,
    /// `--view-specs` (E560, off): files of kind View are drawn at
    /// `/view?path=P`.
    pub view_specs: bool,
    /// `--render-tools` (E569, off): the `render` tools (`render`,
    /// `render_nodes`, `render_edit`, `render_decompose`) draw Render
    /// chains into this tree.
    pub render_tools: bool,
    /// `--render-hand-edits MODE` (E583, `replace` by default): what a
    /// render tool's draw does with an artifact's file changed since its
    /// last draw.
    pub render_hand_edits: crate::render::HandEdits,
    /// `--spec-patches` (E911, off): edits to specs as checked JSON
    /// Patches at `POST /api/patch` and the `spec_patch` tool, and the
    /// explorer's and studio's spec saves through them.
    pub spec_patches: bool,
    /// `--studio` (E615, off): the editor for the project's artifacts,
    /// fragments and graphs at `/studio`.
    pub studio: bool,
    /// `--studio-spec PATH` (E619): the path in the tree of the project's
    /// studio spec (kinds of graph and lenses), `studio.yaml` by default.
    pub studio_spec: String,
    /// E616: graphs held for the studio's editor, and its spec, each kept
    /// up to date by what changed.
    pub studio_cache: crate::graphed::Cache,
    /// Desktop metadata files (`is_junk`) a WebDAV client wrote: kept in
    /// memory for the client, never stored.
    pub junk: BTreeMap<String, (Vec<u8>, SystemTime)>,
    /// WebDAV locks by path (advisory: one user, never enforced).
    pub locks: HashMap<String, String>,
    /// `--max-store`: bytes the store, plus desktop metadata held in memory,
    /// may reach before edits that add content are refused.
    pub max_store: Option<u64>,
    /// Run `gc` after this many commits (off by default: each gc walks the
    /// whole store while edits wait) (E116).
    pub gc_every: Option<usize>,
    /// `--edit-journal` (E398, off): each edit is written to
    /// `<store>/live-journal` and synced before it is answered, and a start
    /// commits what a killed process left there. Without it an answered
    /// edit lives only in memory until it commits.
    journal: Option<std::fs::File>,
    commits_since_gc: usize,
    /// The store's size when last measured, and `repo.bytes_written` then.
    measured: Option<(u64, usize)>,
}

/// What each desktop metadata file costs beyond its bytes, for `--max-store`.
const JUNK_OVERHEAD: u64 = 256;

/// What an edit cost.
#[derive(Default, Debug)]
pub struct Cost {
    pub store_ms: f64,
    pub tree_ms: f64,
    pub index_ms: f64,
    pub new_bytes: usize,
}

/// E593: the start of the error a write outside the caller's paths gets.
pub const OUTSIDE: &str = "outside the paths this caller may write";

thread_local! {
    /// E593: the paths the request being served may write; none: any.
    static WRITE_PATHS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// E593: run `f` with this thread's writes limited to `paths` and below
/// (none: no limit), as `ikam host` does for a caller with `paths=`; the
/// limit before is put back after, even if `f` panics.
pub fn writing_within<T>(paths: Option<Vec<String>>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let old = self.0.take();
            WRITE_PATHS.with(|w| *w.borrow_mut() = old);
        }
    }
    let _restore = Restore(WRITE_PATHS.with(|w| w.replace(paths)));
    f()
}

/// E593: whether this thread's writes are limited to some paths.
pub fn write_limited() -> bool {
    WRITE_PATHS.with(|w| w.borrow().is_some())
}

/// E593: refuse a write to `path` (normalized) outside this thread's
/// paths.
pub fn may_write(path: &str) -> Result<(), String> {
    WRITE_PATHS.with(|w| match &*w.borrow() {
        Some(paths)
            if !paths.iter().any(|p| {
                path == p
                    || path
                        .strip_prefix(p.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }) =>
        {
            Err(format!(
                "{OUTSIDE}: {path} (it may write under {})",
                paths.join(", ")
            ))
        }
        _ => Ok(()),
    })
}

/// A change requested through any front end; content as bytes.
pub enum Op {
    Put(String, Vec<u8>),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
    Copy(String, String),
}

pub fn norm(path: &str) -> String {
    path.split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
}

impl Live {
    pub fn open(store_dir: &str, refname: &str) -> Result<Live, String> {
        Live::open_with(store_dir, refname, false)
    }

    /// `open`, with `deferred_sync`: the store makes edits durable when they
    /// commit (`FsStore::open_deferred`, E227).
    pub fn open_with(store_dir: &str, refname: &str, deferred_sync: bool) -> Result<Live, String> {
        if crate::is_pack_store(store_dir) {
            return Err(format!(
                "{store_dir} is a pack store (made by `db serve --packs` or `--live`); this opens a store on disk"
            ));
        }
        let store = if deferred_sync {
            FsStore::open_deferred(store_dir)
        } else {
            FsStore::open(store_dir)
        };
        let repo = Repo::new(store.map_err(err)?);
        let store_dir = PathBuf::from(store_dir);
        let cache_dir = store_dir.join("cache");
        std::fs::create_dir_all(&cache_dir).map_err(err)?;
        let mut sizes = HashMap::new();
        if let Ok(s) = std::fs::read_to_string(cache_dir.join("sizes")) {
            for line in s.lines() {
                if let Some((id, n)) = line.split_once(' ')
                    && let (Ok(id), Ok(n)) = (id.parse::<Id>(), n.parse())
                {
                    sizes.insert(id, n);
                }
            }
        }
        let sizes_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(cache_dir.join("sizes"))
            .ok();
        let mut live = Live {
            repo,
            store_dir,
            refname: refname.into(),
            home: refname.into(),
            base: None,
            base_tree: None,
            pending: Vec::new(),
            authors: Vec::new(),
            attribute: false,
            work: Id::of(b""),
            last_edit: Instant::now(),
            commit_after: Duration::from_millis(1500),
            hold_until: None,
            trees: HashMap::new(),
            tree_entries: 0,
            tree_cache_max: None,
            sizes,
            sizes_file,
            bytes: VecDeque::new(),
            bytes_held: 0,
            files: BTreeMap::new(),
            docs: HashMap::new(),
            passages: None,
            ranker: None,
            rank_paths: false,
            extracted: HashMap::new(),
            mtimes: HashMap::new(),
            started: SystemTime::now(),
            max_store: None,
            gc_every: None,
            journal: None,
            commits_since_gc: 0,
            measured: None,
            events: VecDeque::new(),
            llm: false,
            view_specs: false,
            render_tools: false,
            spec_patches: false,
            render_hand_edits: crate::render::HandEdits::Replace,
            studio: false,
            studio_spec: crate::studiospec::PROJECT_SPEC.to_string(),
            studio_cache: Default::default(),
            junk: BTreeMap::new(),
            locks: HashMap::new(),
        };
        live.base = live.repo.store().get_ref(refname).map_err(err)?;
        live.base_tree = live
            .base
            .map(|c| snapshot::tree_of(&live.repo, &c))
            .transpose()
            .map_err(err)?;
        live.work = match live.base_tree {
            Some(t) => t,
            None => live.repo.edit_tree(None, &[]).map_err(err)?,
        };
        Ok(live)
    }

    /// Extract every file's text (startup), reporting progress.
    pub fn index_all(&mut self, progress: bool) -> Result<(), String> {
        let t = Instant::now();
        self.refresh()?;
        if progress {
            let bytes: usize = self.docs.values().map(|d| d.bytes()).sum();
            say!(
                "{} indexed {} files ({} bytes of text) in {:.1} s",
                stamp(),
                self.docs.len(),
                bytes,
                t.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }

    /// E360: move onto `refname` (a draft, or back home), keeping the
    /// caches and settings: the same store, extracted text and timers.
    /// Pending edits must be committed first.
    pub fn switch_ref(&mut self, refname: &str) -> Result<(), String> {
        if !self.pending.is_empty() {
            return Err("commit pending edits first".into());
        }
        self.switch_ref_dropping(refname)
    }

    /// `switch_ref` that drops pending edits instead of refusing (a draft
    /// being discarded).
    pub fn switch_ref_dropping(&mut self, refname: &str) -> Result<(), String> {
        self.pending.clear();
        self.authors.clear();
        self.journal_clear()?;
        self.hold_until = None;
        let base = self.repo.store().get_ref(refname).map_err(err)?;
        let base_tree = base
            .map(|c| snapshot::tree_of(&self.repo, &c))
            .transpose()
            .map_err(err)?;
        self.work = match base_tree {
            Some(t) => t,
            None => self.repo.edit_tree(None, &[]).map_err(err)?,
        };
        self.refname = refname.into();
        self.base = base;
        self.base_tree = base_tree;
        self.refresh()
    }

    /// The tree of `head`, which pending edits apply on.
    pub fn base_tree(&self) -> Option<Id> {
        self.base_tree
    }

    /// The commit the ref points at, as this process last saw it.
    pub fn head(&self) -> Option<Id> {
        self.base
    }

    /// The text search and questions read for a content, if extracted.
    pub fn extracted_text(&self, id: &Id) -> Option<String> {
        let doc = self.extracted.get(id)?;
        Some(
            doc.parts
                .iter()
                .map(|p| {
                    if p.name.is_empty() {
                        p.text.clone()
                    } else {
                        format!("== {} ==\n{}", p.name, p.text)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Bytes of object files on disk (what `du` of `objects/` counts,
    /// without block rounding).
    pub fn store_bytes(&self) -> u64 {
        fn walk(p: &Path) -> u64 {
            let Ok(rd) = std::fs::read_dir(p) else {
                return 0;
            };
            rd.flatten()
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => walk(&e.path()),
                    _ => e.metadata().map(|m| m.len()).unwrap_or(0),
                })
                .sum()
        }
        walk(&self.store_dir.join("objects"))
    }

    pub fn log(&mut self, msg: String) {
        let t = humantime(SystemTime::now());
        self.events.push_back(format!("{t} {msg}"));
        while self.events.len() > 200 {
            self.events.pop_front();
        }
    }

    // ---- reading -------------------------------------------------------

    pub fn entries(&mut self, tree: &Id) -> Result<Arc<Vec<TreeEntry>>, String> {
        if let Some(e) = self.trees.get(tree) {
            return Ok(e.clone());
        }
        let Object::Tree(entries) = self.repo.get(tree).map_err(err)? else {
            return Err("not a tree".into());
        };
        let e = Arc::new(entries);
        if let Some(max) = self.tree_cache_max {
            // A tree larger than the whole cap is read, never kept.
            if e.len() > max {
                return Ok(e);
            }
            if self.tree_entries + e.len() > max {
                self.trees.clear();
                self.tree_entries = 0;
            }
            self.tree_entries += e.len();
        }
        self.trees.insert(*tree, e.clone());
        Ok(e)
    }

    /// What is at `path` in the current tree: `(Kind::Tree, id)` for a
    /// directory (the root is `""`), `(Kind::File, id)` for a file.
    pub fn stat(&mut self, path: &str) -> Result<Option<(Kind, Id)>, String> {
        let mut cur = (Kind::Tree, self.work);
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if cur.0 != Kind::Tree {
                return Ok(None);
            }
            let entries = self.entries(&cur.1)?;
            match entries.iter().find(|e| e.name == part) {
                Some(e) => cur = (e.kind, e.id),
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    pub fn read(&mut self, id: &Id) -> Result<Arc<Vec<u8>>, String> {
        if let Some(pos) = self.bytes.iter().position(|(i, _)| i == id) {
            let item = self.bytes.remove(pos).unwrap();
            let b = item.1.clone();
            self.bytes.push_back(item);
            return Ok(b);
        }
        let b = Arc::new(self.repo.read_content(id).map_err(err)?);
        self.note_size(id, b.len() as u64);
        self.hold(*id, b.clone());
        Ok(b)
    }

    fn hold(&mut self, id: Id, b: Arc<Vec<u8>>) {
        if b.len() > BYTE_CACHE / 4 {
            return;
        }
        self.bytes_held += b.len();
        self.bytes.push_back((id, b));
        while self.bytes_held > BYTE_CACHE {
            let (_, old) = self.bytes.pop_front().unwrap();
            self.bytes_held -= old.len();
        }
    }

    pub fn size(&mut self, id: &Id) -> Result<u64, String> {
        match self.sizes.get(id) {
            Some(n) => Ok(*n),
            None => Ok(self.read(id)?.len() as u64),
        }
    }

    fn note_size(&mut self, id: &Id, n: u64) {
        if self.sizes.insert(*id, n).is_none()
            && let Some(f) = &mut self.sizes_file
        {
            let _ = writeln!(f, "{id} {n}");
        }
    }

    pub fn mtime(&self, path: &str) -> SystemTime {
        self.mtimes.get(path).copied().unwrap_or(self.started)
    }

    // ---- changing ------------------------------------------------------

    /// Apply `ops` to the current tree as one change, return its cost.
    pub fn apply(&mut self, ops: Vec<Op>) -> Result<Cost, String> {
        // E593: the whole change is refused if any of it is outside the
        // caller's paths. A copy may read from anywhere.
        for op in &ops {
            match op {
                Op::Put(p, _) | Op::Mkdir(p) | Op::Remove(p) => may_write(&norm(p))?,
                Op::Rename(from, to) => {
                    may_write(&norm(from))?;
                    may_write(&norm(to))?;
                }
                Op::Copy(_, to) => may_write(&norm(to))?,
            }
        }
        self.sync()?;
        let mut cost = Cost::default();
        let written = self.repo.bytes_written;
        let mut edits = Vec::new();
        let mut summary = Vec::new();
        let t = Instant::now();
        for op in ops {
            match op {
                Op::Put(path, bytes) => {
                    let path = norm(&path);
                    let id = self.repo.put_content(&bytes).map_err(err)?.id;
                    self.note_size(&id, bytes.len() as u64);
                    if let std::collections::hash_map::Entry::Vacant(e) = self.extracted.entry(id) {
                        let ti = Instant::now();
                        e.insert(Arc::new(text::extract(&path, &bytes)));
                        cost.index_ms += ti.elapsed().as_secs_f64() * 1e3;
                    }
                    self.hold(id, Arc::new(bytes));
                    summary.push(format!("put {path}"));
                    self.mtimes.insert(path.clone(), SystemTime::now());
                    edits.push(Edit::Put { path, id });
                }
                Op::Mkdir(path) => {
                    let path = norm(&path);
                    summary.push(format!("mkdir {path}"));
                    edits.push(Edit::Mkdir { path });
                }
                Op::Remove(path) => {
                    let path = norm(&path);
                    summary.push(format!("rm {path}"));
                    edits.push(Edit::Remove { path });
                }
                Op::Rename(from, to) => {
                    let (from, to) = (norm(&from), norm(&to));
                    summary.push(format!("mv {from} {to}"));
                    self.mtimes.insert(to.clone(), SystemTime::now());
                    edits.push(Edit::Rename { from, to });
                }
                Op::Copy(from, to) => {
                    let (from, to) = (norm(&from), norm(&to));
                    summary.push(format!("cp {from} {to}"));
                    self.mtimes.insert(to.clone(), SystemTime::now());
                    edits.push(Edit::Copy { from, to });
                }
            }
        }
        cost.store_ms = t.elapsed().as_secs_f64() * 1e3 - cost.index_ms;
        let t = Instant::now();
        // The work tree moves only once the journal holds the edits.
        let work = self.repo.edit_tree(Some(self.work), &edits).map_err(err)?;
        self.journal_edits(&edits)?;
        self.work = work;
        self.pending.extend(edits);
        self.note_caller();
        cost.tree_ms = t.elapsed().as_secs_f64() * 1e3;
        self.last_edit = Instant::now();
        let t = Instant::now();
        self.refresh()?;
        cost.index_ms += t.elapsed().as_secs_f64() * 1e3;
        cost.new_bytes = self.repo.bytes_written - written;
        let mut msg = summary.join(", ");
        if msg.len() > 200 {
            msg = format!(
                "{}… ({} changes)",
                &msg[..msg.floor_char_boundary(200)],
                summary.len()
            );
        }
        self.log(format!(
            "{msg}: {:.0} ms ({} new bytes stored)",
            cost.store_ms + cost.tree_ms + cost.index_ms,
            cost.new_bytes
        ));
        Ok(cost)
    }

    /// E569: apply `edits` whose contents are already stored (a drawn
    /// chain's artifacts, its graph) as one change, as [`Live::apply`]
    /// does: the work tree moves only once the journal holds them.
    /// `summary` names the change in the activity log.
    pub fn apply_edits(&mut self, edits: Vec<Edit>, summary: &str) -> Result<Cost, String> {
        // E593: as in `apply`, the caller's paths hold drawn edits too.
        for e in &edits {
            match e {
                Edit::Put { path, .. }
                | Edit::PutGraph { path, .. }
                | Edit::Mkdir { path }
                | Edit::Remove { path } => may_write(&norm(path))?,
                Edit::Rename { from, to } => {
                    may_write(&norm(from))?;
                    may_write(&norm(to))?;
                }
                Edit::Copy { to, .. } => may_write(&norm(to))?,
            }
        }
        self.sync()?;
        let mut cost = Cost::default();
        if edits.is_empty() {
            return Ok(cost);
        }
        let t = Instant::now();
        for e in &edits {
            if let Edit::Put { path, .. } | Edit::PutGraph { path, .. } = e {
                self.mtimes.insert(path.clone(), SystemTime::now());
            }
        }
        let work = self.repo.edit_tree(Some(self.work), &edits).map_err(err)?;
        self.journal_edits(&edits)?;
        self.work = work;
        self.pending.extend(edits);
        self.note_caller();
        cost.tree_ms = t.elapsed().as_secs_f64() * 1e3;
        self.last_edit = Instant::now();
        let t = Instant::now();
        self.refresh()?;
        cost.index_ms = t.elapsed().as_secs_f64() * 1e3;
        self.log(format!("{summary}: {:.0} ms", cost.tree_ms + cost.index_ms));
        Ok(cost)
    }

    /// Keep a passage index of the current files from now on (E378).
    pub fn index_passages(&mut self) {
        if self.passages.is_none() {
            let t = Instant::now();
            let idx = text::PassageIndex::build(&self.docs);
            let (files, words, postings) = idx.size();
            self.passages = Some(idx);
            self.log(format!(
                "passage index: {files} files, {words} words, {postings} postings in {:.0} ms",
                t.elapsed().as_secs_f64() * 1e3
            ));
        }
    }

    /// Keep the file ranker from now on (E388): BM25 over every current
    /// file's text.
    pub fn index_files(&mut self) {
        if self.ranker.is_none() {
            let t = Instant::now();
            let mut bm25 = Bm25Mem::new();
            for (path, doc) in &self.docs {
                bm25.put(path, &ranked_text(self.rank_paths, path, doc));
            }
            let (terms, postings) = bm25.size();
            self.log(format!(
                "file ranker: {} files, {terms} terms, {postings} postings in {:.0} ms",
                bm25.len(),
                t.elapsed().as_secs_f64() * 1e3
            ));
            self.ranker = Some(FileRanker {
                bm25,
                vectors: HashMap::new(),
                dim: 0,
            });
        }
    }

    /// Read vectors for files from `PREFIX.paths` (one path a line) and
    /// `PREFIX.f32` (little-endian f32, one vector a path, in that order),
    /// kept by the content each path holds now: a file whose content
    /// changes loses its vector, and a copy of it shares it. Paths not in
    /// the tree are skipped. Returns how many were kept.
    pub fn load_file_vectors(&mut self, prefix: &str) -> Result<usize, String> {
        self.index_files();
        let paths = std::fs::read_to_string(format!("{prefix}.paths")).map_err(err)?;
        let paths: Vec<&str> = paths.lines().filter(|l| !l.is_empty()).collect();
        let flat =
            ikam_kernel::vectors::to_f32s(&std::fs::read(format!("{prefix}.f32")).map_err(err)?);
        if paths.is_empty() || !flat.len().is_multiple_of(paths.len()) {
            return Err(format!(
                "{prefix}: {} numbers do not split into {} vectors",
                flat.len(),
                paths.len()
            ));
        }
        let dim = flat.len() / paths.len();
        let r = self.ranker.as_mut().expect("ranker");
        if r.dim != 0 && r.dim != dim {
            return Err(format!(
                "{prefix}: vectors of {dim}, earlier ones {}",
                r.dim
            ));
        }
        r.dim = dim;
        let mut kept = 0;
        for (p, v) in paths.iter().zip(flat.chunks_exact(dim)) {
            if let Some(id) = self.files.get(&norm(p)) {
                r.vectors.insert(*id, v.to_vec());
                kept += 1;
            }
        }
        self.log(format!(
            "file vectors: {kept} of {} kept, {dim} dims",
            paths.len()
        ));
        Ok(kept)
    }

    /// The `k` best files for `query`, best first: BM25 over whole files;
    /// with a query vector and file vectors, fused with the files nearest
    /// it (exact dot product) as `db serve`'s search route fuses (E312:
    /// convex with `alpha` on the keyword list, or reciprocal rank fusion).
    pub fn rank_files(
        &mut self,
        query: &str,
        vector: Option<&[f32]>,
        k: usize,
        fuse: Fuse,
    ) -> Result<Vec<(String, f32)>, String> {
        self.index_files();
        let r = self.ranker.as_ref().expect("ranker");
        rank_in(
            &r.bm25,
            &self.files,
            &r.vectors,
            r.dim,
            query,
            vector,
            k,
            fuse,
        )
    }

    /// E416: BM25 over just `files` (path, content), from their extracted
    /// text, for ranking a share's scope as if it were all the store held.
    pub fn scope_index(&self, files: &BTreeMap<String, Id>) -> Result<Bm25Mem, String> {
        let mut bm25 = Bm25Mem::new();
        for (path, id) in files {
            // Reuse only this path's own extraction: text depends on the
            // path (its extension), so the same content under an
            // out-of-scope name may have been read differently.
            let own = (self.files.get(path) == Some(id))
                .then(|| self.docs.get(path).cloned())
                .flatten();
            let doc = match own {
                Some(d) => d,
                None => Arc::new(text::extract(
                    path,
                    &self.repo.read_content(id).map_err(err)?,
                )),
            };
            bm25.put(path, &ranked_text(self.rank_paths, path, &doc));
        }
        Ok(bm25)
    }

    /// The `n` passages of `path` that best answer `query`.
    pub fn passages_in(&self, path: &str, query: &str, n: usize) -> Vec<text::Passage> {
        let Some(doc) = self.docs.get(path) else {
            return Vec::new();
        };
        let one: HashMap<String, Arc<Doc>> = [(path.to_string(), doc.clone())].into();
        text::retrieve(&one, query, n)
    }

    /// The `k` passages that best answer `question`: from the passage index
    /// when one is kept (same answers), else by scanning the text.
    pub fn retrieve(&self, question: &str, k: usize) -> Vec<text::Passage> {
        self.passages
            .as_ref()
            .and_then(|idx| text::retrieve_indexed(idx, &self.docs, question, k))
            .unwrap_or_else(|| text::retrieve(&self.docs, question, k))
    }

    /// Rebuild the path view and text index from the current tree. Only
    /// files whose content changed are extracted again.
    fn refresh(&mut self) -> Result<(), String> {
        let mut files = BTreeMap::new();
        let root = self.work;
        self.walk(&root, "", &mut files)?;
        let gone: Vec<String> = self
            .docs
            .keys()
            .filter(|p| !files.contains_key(*p))
            .cloned()
            .collect();
        for p in gone {
            self.docs.remove(&p);
            if let Some(idx) = &mut self.passages {
                idx.remove(&p);
            }
            if let Some(r) = &mut self.ranker {
                r.bm25.remove(&p);
            }
        }
        // Contents not yet extracted: many at startup, so in parallel.
        let todo: Vec<(&String, &Id)> = {
            let mut seen = HashSet::new();
            files
                .iter()
                .filter(|(_, id)| !self.extracted.contains_key(*id) && seen.insert(**id))
                .collect()
        };
        if todo.len() > 8 {
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
            let repo = &self.repo;
            let done: Vec<(Id, Arc<Doc>)> = std::thread::scope(|s| {
                let chunks: Vec<_> = todo
                    .chunks(todo.len().div_ceil(threads))
                    .map(|chunk| {
                        s.spawn(move || {
                            chunk
                                .iter()
                                .filter_map(|(path, id)| {
                                    let bytes = repo.read_content(id).ok()?;
                                    Some((**id, Arc::new(text::extract(path, &bytes))))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                chunks.into_iter().flat_map(|h| h.join().unwrap()).collect()
            });
            self.extracted.extend(done);
        }
        for (path, id) in &files {
            if self.files.get(path) == Some(id) && self.docs.contains_key(path) {
                continue;
            }
            let doc = match self.extracted.get(id) {
                Some(d) => d.clone(),
                None => {
                    let bytes = self.read(id)?;
                    let d = Arc::new(text::extract(path, &bytes));
                    self.extracted.insert(*id, d.clone());
                    d
                }
            };
            if let Some(idx) = &mut self.passages {
                idx.insert(path, &doc);
            }
            if let Some(r) = &mut self.ranker {
                r.bm25.put(path, &ranked_text(self.rank_paths, path, &doc));
            }
            self.docs.insert(path.clone(), doc);
        }
        // Extracted text of contents no longer in the tree is let go.
        let live: HashSet<&Id> = files.values().collect();
        self.extracted.retain(|id, _| live.contains(id));
        self.files = files;
        Ok(())
    }

    fn walk(
        &mut self,
        tree: &Id,
        prefix: &str,
        out: &mut BTreeMap<String, Id>,
    ) -> Result<(), String> {
        // E596: one level per call, so what lies past the bound (a tree
        // grown that deep by copies) is left out of the path view and the
        // text index, not walked until the stack runs out.
        if ikam_kernel::worktree::depth_of(prefix) >= ikam_kernel::worktree::MAX_TREE_DEPTH {
            return Ok(());
        }
        for e in self.entries(tree)?.iter() {
            let path = format!("{prefix}{}", e.name);
            match e.kind {
                Kind::Tree => self.walk(&e.id, &format!("{path}/"), out)?,
                Kind::File => {
                    out.insert(path, e.id);
                }
                Kind::Graph => {}
            }
        }
        Ok(())
    }

    /// Follow the ref if something else moved it, keeping pending edits.
    pub fn sync(&mut self) -> Result<(), String> {
        let head = self.repo.store().get_ref(&self.refname).map_err(err)?;
        if head == self.base {
            return Ok(());
        }
        self.base = head;
        self.base_tree = head
            .map(|c| snapshot::tree_of(&self.repo, &c))
            .transpose()
            .map_err(err)?;
        self.work = self
            .repo
            .edit_tree(self.base_tree, &self.pending)
            .map_err(err)?;
        self.log("the ref moved outside this server: now showing it".into());
        self.refresh()
    }

    /// Bytes the store holds now, by measuring once and then counting what
    /// the repo writes, plus desktop metadata held in memory.
    pub fn used_bytes(&mut self) -> u64 {
        let (base, at) = match self.measured {
            Some(m) => m,
            None => {
                let m = (self.store_bytes(), self.repo.bytes_written);
                self.measured = Some(m);
                m
            }
        };
        let junk: u64 = self
            .junk
            .iter()
            .map(|(p, (b, _))| (p.len() + b.len()) as u64 + JUNK_OVERHEAD)
            .sum();
        base + (self.repo.bytes_written - at) as u64 + junk
    }

    /// Whether the store is under `max_store` with `incoming` more bytes.
    pub fn has_room(&mut self, incoming: usize) -> bool {
        match self.max_store {
            None => true,
            Some(max) => {
                let used = self.used_bytes();
                used < max && used + incoming as u64 <= max
            }
        }
    }

    /// E398: turn on the edit journal. Edits a killed process answered
    /// and never committed are committed first, on the ref they were made
    /// on; returns how many. Needs a store that syncs every object (not
    /// `--deferred-sync`), since a record names its content by id.
    pub fn open_journal(&mut self) -> Result<usize, String> {
        let path = self.store_dir.join(JOURNAL);
        // Only a missing journal is an empty one: any other read error
        // stops the start rather than truncating edits it could not read.
        let (text, existed) = match std::fs::read(&path) {
            Ok(t) => (t, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), false),
            Err(e) => return Err(format!("edit journal {}: {e}", path.display())),
        };
        let (refname, base, edits) = parse_journal(&text)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(err)?;
        if !existed {
            // A new file's name is durable only once its folder is synced.
            std::fs::File::open(&self.store_dir)
                .and_then(|d| d.sync_all())
                .map_err(err)?;
        }
        let n = edits.len();
        if n > 0 {
            let home = self.refname.clone();
            if refname != home {
                self.switch_ref(&refname)?;
            }
            // A commit whose journal was not yet cleared when the process
            // died: the head already holds these edits.
            let base_tree = base
                .map(|c| snapshot::tree_of(&self.repo, &c))
                .transpose()
                .map_err(err)?;
            let done = self.base != base
                && base_tree
                    .is_some_and(|bt| self.repo.edit_tree(Some(bt), &edits).ok() == self.base_tree);
            if !done {
                self.work = self.repo.edit_tree(self.base_tree, &edits).map_err(err)?;
                self.pending.extend(edits);
                self.flush_with(
                    true,
                    Some(&format!("live: {n} edit(s) recovered after a restart")),
                )?;
            }
            if refname != home {
                self.switch_ref(&home)?;
            }
            self.log(format!(
                "edit journal: {n} edit(s) left by a stopped process{}",
                if done {
                    ", already committed"
                } else {
                    ", committed"
                }
            ));
        }
        file.set_len(0).map_err(err)?;
        file.sync_all().map_err(err)?;
        self.journal = Some(file);
        Ok(n)
    }

    /// Append `edits` to the journal and sync, before they are answered.
    fn journal_edits(&mut self, edits: &[Edit]) -> Result<(), String> {
        let Some(f) = self.journal.as_mut() else {
            return Ok(());
        };
        let mut out = String::new();
        if self.pending.is_empty() {
            out.push_str(&journal_head(&self.refname, self.base));
        }
        for e in edits {
            out.push_str(&journal_line(e));
        }
        // A failed append is cut back off, so a later record never follows
        // a torn one and a restart never replays edits nobody was told of.
        let len = f.metadata().map_err(err)?.len();
        if let Err(e) = f.write_all(out.as_bytes()).and_then(|_| f.sync_data()) {
            let _ = f.set_len(len).and_then(|_| f.sync_data());
            return Err(format!("edit journal: {e}"));
        }
        Ok(())
    }

    /// Empty the journal: its edits are committed or dropped.
    fn journal_clear(&mut self) -> Result<(), String> {
        if let Some(f) = self.journal.as_mut() {
            f.set_len(0).map_err(err)?;
            f.sync_data().map_err(err)?;
        }
        Ok(())
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// E590: who made the pending edits (empty with `attribute` off).
    pub fn authors(&self) -> &[String] {
        &self.authors
    }

    /// E590: count this thread's caller among the pending edits' makers.
    fn note_caller(&mut self) {
        if !self.attribute {
            return;
        }
        let who = caller().unwrap_or_else(|| "unknown".into());
        if !self.authors.contains(&who) {
            self.authors.push(who);
        }
    }

    /// E590: `message` with a `Changed-by:` line for each of `names` (or
    /// `unknown` when there are none); `attribute` off, `message` as it is.
    pub fn signed(&self, message: &str, names: &[String]) -> String {
        if !self.attribute {
            return message.to_string();
        }
        let unknown = ["unknown".to_string()];
        let names = if names.is_empty() {
            &unknown[..]
        } else {
            names
        };
        let mut out = format!("{message}\n");
        for n in names {
            out.push_str(&format!("\n{CHANGED_BY} {n}"));
        }
        out
    }

    /// Commit pending edits if the last was `commit_after` ago (or `now`).
    pub fn flush(&mut self, now: bool) -> Result<Option<Id>, String> {
        self.flush_with(now, None)
    }

    /// `flush` with a commit message of the caller's (`ikam mcp`, E359);
    /// `None` gives the default "live: N change(s)".
    pub fn flush_with(&mut self, now: bool, message: Option<&str>) -> Result<Option<Id>, String> {
        if self.pending.is_empty() || (!now && self.last_edit.elapsed() < self.commit_after) {
            return Ok(None);
        }
        if !now && self.hold_until.is_some_and(|t| Instant::now() < t) {
            return Ok(None);
        }
        self.hold_until = None;
        self.sync()?;
        if self.attribute
            && let Some(m) = message
        {
            own_message(m)?;
        }
        if Some(self.work) == self.base_tree {
            self.pending.clear();
            self.authors.clear();
            self.journal_clear()?;
            return Ok(None);
        }
        let n = self.pending.len();
        let message = message.map_or_else(|| format!("live: {n} change(s)"), String::from);
        let message = self.signed(&message, &self.authors);
        let commit = self
            .repo
            .commit(&self.refname, self.work, &message)
            .map_err(err)?;
        self.base = Some(commit);
        self.base_tree = Some(self.work);
        self.pending.clear();
        self.authors.clear();
        self.journal_clear()?;
        self.log(format!(
            "committed {n} change(s) as {}",
            &commit.to_hex()[..12]
        ));
        self.commits_since_gc += 1;
        if self.gc_every.is_some_and(|n| self.commits_since_gc >= n) {
            self.gc()?;
        }
        Ok(Some(commit))
    }

    /// Repack the store (all live content re-planned); commits first.
    pub fn repack(&mut self) -> Result<String, String> {
        self.flush(true)?;
        let t = Instant::now();
        let r = self.repo.repack().map_err(err)?;
        self.measured = None;
        self.commits_since_gc = 0;
        if self.base_tree.is_none() {
            // Nothing committed yet: the empty working tree was reachable from
            // no ref, so the repack's gc removed it. Store it again.
            self.work = self.repo.edit_tree(None, &[]).map_err(err)?;
        }
        let msg = format!(
            "repack: {} -> {} bytes, applied={}, {:.1} s",
            r.before,
            r.after,
            r.applied,
            t.elapsed().as_secs_f64()
        );
        self.log(msg.clone());
        Ok(msg)
    }

    /// Delete what no ref needs (commits first): the trees and file
    /// versions that edits wrote between commits, and files only the
    /// working tree held. Cheaper than a repack, which also re-plans
    /// storage; it walks the whole store while holding the lock (E116).
    pub fn gc(&mut self) -> Result<String, String> {
        self.flush(true)?;
        let t = Instant::now();
        let before = self.store_bytes();
        let deleted = self.repo.gc().map_err(err)?;
        self.measured = None;
        self.commits_since_gc = 0;
        if self.base_tree.is_none() {
            // As in repack: the empty working tree was reachable from no ref.
            self.work = self.repo.edit_tree(None, &[]).map_err(err)?;
        }
        let msg = format!(
            "gc: deleted {deleted} objects, {before} -> {} bytes, {:.2} s",
            self.store_bytes(),
            t.elapsed().as_secs_f64()
        );
        self.log(msg.clone());
        Ok(msg)
    }

    /// Commits of the ref, newest first, with the files each changed.
    pub fn history(&mut self, limit: usize) -> Result<Vec<(Id, String, Vec<String>)>, String> {
        let Some(head) = self.base else {
            return Ok(Vec::new());
        };
        let log = self.repo.log(head).map_err(err)?;
        let mut out = Vec::new();
        for (i, (id, c)) in log.iter().enumerate().take(limit) {
            let parent = log.get(i + 1).map(|(_, p)| p.tree);
            let mut changes = Vec::new();
            self.diff(parent, Some(c.tree), "", &mut changes)?;
            out.push((*id, c.message.clone(), changes));
        }
        Ok(out)
    }

    /// Changed paths between two trees (`+` added, `-` removed, `~` changed),
    /// skipping equal subtrees.
    pub fn diff(
        &mut self,
        a: Option<Id>,
        b: Option<Id>,
        prefix: &str,
        out: &mut Vec<String>,
    ) -> Result<(), String> {
        if a == b {
            return Ok(());
        }
        // E596: as in `walk`, said once where the comparison stops.
        if ikam_kernel::worktree::depth_of(prefix) >= ikam_kernel::worktree::MAX_TREE_DEPTH {
            out.push(format!("! {}", ikam_kernel::worktree::too_deep(prefix)));
            return Ok(());
        }
        let ea = match a {
            Some(t) => self.entries(&t)?,
            None => Arc::new(Vec::new()),
        };
        let eb = match b {
            Some(t) => self.entries(&t)?,
            None => Arc::new(Vec::new()),
        };
        let mut names: Vec<&String> = ea.iter().chain(eb.iter()).map(|e| &e.name).collect();
        names.sort();
        names.dedup();
        for name in names {
            let x = ea.iter().find(|e| &e.name == name);
            let y = eb.iter().find(|e| &e.name == name);
            let path = format!("{prefix}{name}");
            let tree = |e: Option<&TreeEntry>| e.filter(|e| e.kind == Kind::Tree).map(|e| e.id);
            match (x, y) {
                (Some(x), Some(y)) if x.id == y.id && x.kind == y.kind => {}
                _ if tree(x).is_some() || tree(y).is_some() => {
                    if let Some(x) = x.filter(|x| x.kind == Kind::File) {
                        let _ = x;
                        out.push(format!("- {path}"));
                    }
                    self.diff(tree(x), tree(y), &format!("{path}/"), out)?;
                    if y.is_some_and(|y| y.kind == Kind::File) {
                        out.push(format!("+ {path}"));
                    }
                }
                (Some(_), Some(_)) => out.push(format!("~ {path}")),
                (Some(_), None) => out.push(format!("- {path}")),
                (None, Some(_)) => out.push(format!("+ {path}")),
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// Versions of `path`: commits, newest first, where its content changed.
    pub fn versions(&mut self, path: &str) -> Result<Vec<(Id, String, Option<Id>)>, String> {
        let Some(head) = self.base else {
            return Ok(Vec::new());
        };
        let log = self.repo.log(head).map_err(err)?;
        let mut out: Vec<(Id, String, Option<Id>)> = Vec::new();
        let mut last: Option<Option<Id>> = None;
        for (id, c) in log.iter().rev() {
            let mut cur = (Kind::Tree, c.tree);
            let mut found = Some(());
            for part in path.split('/').filter(|p| !p.is_empty()) {
                let entries = self.entries(&cur.1)?;
                match entries.iter().find(|e| e.name == part) {
                    Some(e) if cur.0 == Kind::Tree => cur = (e.kind, e.id),
                    _ => {
                        found = None;
                        break;
                    }
                }
            }
            let at = found.filter(|_| cur.0 == Kind::File).map(|_| cur.1);
            if last != Some(at) {
                out.push((*id, c.message.clone(), at));
                last = Some(at);
            }
        }
        out.reverse();
        Ok(out)
    }
}

/// Watch `dir` and mirror it into the tree under `prefix`: new and changed
/// files are stored, deleted ones removed, every `every`. The prefix is the
/// watcher's: what is under it in the tree follows the folder.
pub fn watch(live: Arc<std::sync::Mutex<Live>>, dir: PathBuf, prefix: String, every: Duration) {
    let mut seen: HashMap<String, (u64, SystemTime)> = HashMap::new();
    let mut first = true;
    loop {
        let mut now = HashMap::new();
        scan(&dir, &dir, &mut now);
        let mut ops = Vec::new();
        let tree_files: Vec<(String, Id)> = if first {
            let l = live.lock().unwrap();
            l.files
                .iter()
                .filter(|(p, _)| prefix.is_empty() || p.starts_with(&format!("{prefix}/")))
                .map(|(p, id)| (p.clone(), *id))
                .collect()
        } else {
            Vec::new()
        };
        let in_tree: HashMap<&str, Id> = tree_files.iter().map(|(p, i)| (p.as_str(), *i)).collect();
        for (rel, meta) in &now {
            if seen.get(rel) == Some(meta) {
                continue;
            }
            let Ok(bytes) = std::fs::read(dir.join(rel)) else {
                continue;
            };
            let path = join(&prefix, rel);
            if first && in_tree.get(path.as_str()) == Some(&Id::of_content(&bytes)) {
                continue;
            }
            ops.push(Op::Put(path, bytes));
        }
        if first {
            for (p, _) in &tree_files {
                let rel = p.strip_prefix(&format!("{prefix}/")).unwrap_or(p);
                if !now.contains_key(rel) {
                    ops.push(Op::Remove(p.clone()));
                }
            }
        } else {
            for rel in seen.keys() {
                if !now.contains_key(rel) {
                    ops.push(Op::Remove(join(&prefix, rel)));
                }
            }
        }
        if !ops.is_empty() {
            let n = ops.len();
            let mut l = live.lock().unwrap();
            match l.apply(ops) {
                Ok(c) => l.log(format!(
                    "watch {}: {n} file change(s) in {:.0} ms",
                    dir.display(),
                    c.store_ms + c.tree_ms + c.index_ms
                )),
                Err(e) => l.log(format!("watch {}: failed: {e}", dir.display())),
            }
        }
        seen = now;
        first = false;
        std::thread::sleep(every);
    }
}

fn join(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

fn scan(root: &Path, dir: &Path, out: &mut HashMap<String, (u64, SystemTime)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if is_junk(&name) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_dir() {
            scan(root, &path, out);
        } else if ft.is_file()
            && let Ok(m) = e.metadata()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel = rel.to_string_lossy().replace('\\', "/");
            out.insert(
                rel,
                (m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)),
            );
        }
    }
}

/// Files a desktop writes for itself (Finder metadata, editor swap files):
/// never stored.
pub fn is_junk(name: &str) -> bool {
    name.starts_with("._")
        || name == ".DS_Store"
        || name == ".localized"
        || name.starts_with(".Spotlight-")
        || name == ".Trashes"
        || name == ".fseventsd"
        || name.starts_with(".metadata_never_index")
        || name.starts_with(".~lock.")
        || name.ends_with(".swp") && name.starts_with('.')
        || name == ".ikam"
}

pub fn humantime(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}Z")
}

/// RFC 1123 date, as HTTP and WebDAV want it.
pub fn http_date(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (y, mo, d) = civil(days);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][mo as usize - 1];
    format!(
        "{wd}, {d:02} {mon} {y} {:02}:{:02}:{:02} GMT",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// ISO 8601 UTC (WebDAV creationdate).
/// The time now, for log lines.
pub fn stamp() -> String {
    iso_date(SystemTime::now())
}

pub fn iso_date(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (y, mo, d) = civil(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to (year, month, day) (Howard Hinnant's algorithm).
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// E398: the edit journal's file, in the store's folder.
pub const JOURNAL: &str = "live-journal";

/// The journal's first line: the ref and the commit its edits apply on.
fn journal_head(refname: &str, base: Option<Id>) -> String {
    let base = base.map_or_else(|| "-".to_string(), |b| b.to_hex());
    format!(
        "{}\n",
        Json::Arr(vec![
            Json::Str("ref".into()),
            Json::Str(refname.into()),
            Json::Str(base)
        ])
        .encode()
    )
}

/// One edit, one line.
fn journal_line(e: &Edit) -> String {
    let v = |xs: &[&str]| Json::Arr(xs.iter().map(|x| Json::Str((*x).into())).collect());
    let line = match e {
        Edit::Put { path, id } => v(&["put", path, &id.to_hex()]),
        Edit::PutGraph { path, id } => v(&["graph", path, &id.to_hex()]),
        Edit::Mkdir { path } => v(&["mkdir", path]),
        Edit::Remove { path } => v(&["rm", path]),
        Edit::Rename { from, to } => v(&["mv", from, to]),
        Edit::Copy { from, to } => v(&["cp", from, to]),
    };
    format!("{}\n", line.encode())
}

/// The ref, base and edits of a journal. A last line cut off by a kill
/// (no newline, or not whole) was never answered and is left out.
fn parse_journal(text: &[u8]) -> Result<(String, Option<Id>, Vec<Edit>), String> {
    let text = String::from_utf8_lossy(text);
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.last().is_some_and(|l| !l.ends_with('\n')) {
        lines.pop();
    }
    let mut refname = String::new();
    let mut base = None;
    let mut edits = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Ok(j) = json::parse(line.trim_end()) else {
            if i + 1 == lines.len() {
                break;
            }
            return Err(format!("{JOURNAL}: line {} is not a record", i + 1));
        };
        let a: Vec<&str> = j.as_arr().iter().filter_map(Json::as_str).collect();
        let id = |s: &str| {
            s.parse::<Id>()
                .map_err(|_| format!("{JOURNAL}: bad id {s}"))
        };
        match a.as_slice() {
            ["ref", r, b] => {
                refname = (*r).to_string();
                base = if *b == "-" { None } else { Some(id(b)?) };
            }
            ["put", p, c] => edits.push(Edit::Put {
                path: (*p).into(),
                id: id(c)?,
            }),
            ["graph", p, g] => edits.push(Edit::PutGraph {
                path: (*p).into(),
                id: id(g)?,
            }),
            ["mkdir", p] => edits.push(Edit::Mkdir { path: (*p).into() }),
            ["rm", p] => edits.push(Edit::Remove { path: (*p).into() }),
            ["mv", f, to] => edits.push(Edit::Rename {
                from: (*f).into(),
                to: (*to).into(),
            }),
            ["cp", f, to] => edits.push(Edit::Copy {
                from: (*f).into(),
                to: (*to).into(),
            }),
            _ => return Err(format!("{JOURNAL}: line {} is not a record", i + 1)),
        }
    }
    if !edits.is_empty() && refname.is_empty() {
        return Err(format!("{JOURNAL}: edits without a ref line"));
    }
    Ok((refname, base, edits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_268_800); // 2026-11-10
        assert_eq!(http_date(t), "Tue, 10 Nov 2026 00:00:00 GMT");
        assert_eq!(iso_date(t), "2026-11-10T00:00:00Z");
    }

    #[test]
    fn the_edit_journal_keeps_answered_edits_across_a_kill() {
        // E398: edits answered and never committed (the process "killed":
        // dropped with no flush) are committed by the next start.
        let dir = std::env::temp_dir().join(format!("ikam-live-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = dir.to_str().unwrap();
        let read = |l: &mut Live, p: &str| -> Option<Vec<u8>> {
            match l.stat(p).unwrap() {
                Some((Kind::File, id)) => Some(l.read(&id).unwrap().to_vec()),
                _ => None,
            }
        };
        {
            let mut l = Live::open(d, "main").unwrap();
            assert_eq!(l.open_journal().unwrap(), 0);
            l.apply(vec![Op::Put("a.txt".into(), b"one".to_vec())])
                .unwrap();
            l.flush(true).unwrap().expect("a commit");
            assert_eq!(std::fs::metadata(dir.join(JOURNAL)).unwrap().len(), 0);
            l.apply(vec![Op::Mkdir("d".into())]).unwrap();
            l.apply(vec![Op::Put("d/b.txt".into(), b"two".to_vec())])
                .unwrap();
            l.apply(vec![Op::Copy("d/b.txt".into(), "c.txt".into())])
                .unwrap();
            l.apply(vec![Op::Rename("a.txt".into(), "e.txt".into())])
                .unwrap();
            l.apply(vec![Op::Remove("c.txt".into())]).unwrap();
            assert_eq!(l.pending(), 5);
        }
        let head = |d: &str| {
            let l = Live::open(d, "main").unwrap();
            l.head()
        };
        let before = head(d);
        // A record cut off mid-write was never answered: it is left out.
        let mut j = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(JOURNAL))
            .unwrap();
        j.write_all(b"[\"put\",\"torn.txt\",\"00").unwrap();
        drop(j);
        {
            let mut l = Live::open(d, "main").unwrap();
            assert_eq!(l.open_journal().unwrap(), 5);
            assert_ne!(l.head(), before);
            assert_eq!(l.pending(), 0);
            assert_eq!(read(&mut l, "e.txt").as_deref(), Some(&b"one"[..]));
            assert_eq!(read(&mut l, "d/b.txt").as_deref(), Some(&b"two"[..]));
            assert_eq!(read(&mut l, "a.txt"), None);
            assert_eq!(read(&mut l, "c.txt"), None);
            assert_eq!(read(&mut l, "torn.txt"), None);
            assert!(l.repo.fsck_deep().unwrap().is_empty());
        }
        // A commit made whose journal was not cleared (killed in between):
        // the next start sees the head already holds the edits.
        let committed = head(d);
        {
            let mut l = Live::open(d, "main").unwrap();
            l.open_journal().unwrap();
            l.apply(vec![Op::Put("f.txt".into(), b"three".to_vec())])
                .unwrap();
            let kept = std::fs::read(dir.join(JOURNAL)).unwrap();
            l.flush(true).unwrap().expect("a commit");
            std::fs::write(dir.join(JOURNAL), kept).unwrap();
        }
        let after = head(d);
        assert_ne!(after, committed);
        {
            let mut l = Live::open(d, "main").unwrap();
            assert_eq!(l.open_journal().unwrap(), 1);
            assert_eq!(l.head(), after, "no second commit");
            assert_eq!(read(&mut l, "f.txt").as_deref(), Some(&b"three"[..]));
        }
        assert_eq!(std::fs::metadata(dir.join(JOURNAL)).unwrap().len(), 0);
        // A journal that exists but cannot be read stops the start; it is
        // never taken as empty and truncated.
        std::fs::remove_file(dir.join(JOURNAL)).unwrap();
        std::fs::create_dir(dir.join(JOURNAL)).unwrap();
        {
            let mut l = Live::open(d, "main").unwrap();
            let e = l.open_journal().unwrap_err();
            assert!(e.contains("edit journal"), "{e}");
        }
        assert!(dir.join(JOURNAL).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_caller_is_put_back_and_listings_read_the_trailer() {
        // E590: a request's caller ends with it, even when it panics.
        assert_eq!(caller(), None);
        as_caller(Some("alice".into()), || {
            assert_eq!(caller().as_deref(), Some("alice"));
            let _ = std::panic::catch_unwind(|| {
                as_caller(Some("bob".into()), || panic!("a failed request"))
            });
            assert_eq!(caller().as_deref(), Some("alice"));
        });
        assert_eq!(caller(), None);
        let m = "raise it\n\nChanged-by: alice\nChanged-by: token 0011";
        assert_eq!(listed(m, true), "raise it [changed by alice, token 0011]");
        assert_eq!(listed(m, false), m);
        assert_eq!(listed("plain", true), "plain");
        assert!(own_message("x\n  CHANGED-BY: bob").is_err());
        assert!(own_message("changed by bob, see Changed-by").is_ok());
        // Off, nothing is named; an edit with no caller is `unknown`.
        let dir = std::env::temp_dir().join(format!("ikam-live-attr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.apply(vec![Op::Put("a".into(), b"a".to_vec())]).unwrap();
        l.flush(true).unwrap();
        assert_eq!(l.history(1).unwrap()[0].1, "live: 1 change(s)");
        l.attribute = true;
        l.apply(vec![Op::Put("b".into(), b"b".to_vec())]).unwrap();
        l.flush(true).unwrap();
        assert_eq!(
            l.history(1).unwrap()[0].1,
            "live: 1 change(s)\n\nChanged-by: unknown"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edits_after_repacking_an_empty_store() {
        let dir = std::env::temp_dir().join(format!("ikam-live-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.repack().unwrap();
        l.apply(vec![Op::Mkdir("made".into())]).unwrap();
        l.apply(vec![Op::Put("made/a.txt".into(), b"hello".to_vec())])
            .unwrap();
        l.flush(true).unwrap().expect("a commit");
        assert!(l.repo.fsck_deep().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_passage_index_follows_edits() {
        // E378: the index kept by `--passage-index` answers as the scan
        // after puts, overwrites, renames, copies and removals.
        let dir = std::env::temp_dir().join(format!("ikam-live-passages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.apply(vec![Op::Put("a.txt".into(), b"alpha beta\ngamma".to_vec())])
            .unwrap();
        l.index_passages();
        let check = |l: &Live| {
            for q in ["alpha", "beta gamma", "delta", "notes alpha"] {
                let scan = text::retrieve(&l.docs, q, 10);
                let got = l.retrieve(q, 10);
                let key = |p: &[text::Passage]| {
                    p.iter()
                        .map(|p| (p.path.clone(), p.first_line, p.score.to_bits()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(key(&scan), key(&got), "{q:?}");
            }
        };
        check(&l);
        l.apply(vec![
            Op::Put("notes/b.txt".into(), b"delta alpha alpha".to_vec()),
            Op::Put("a.txt".into(), b"beta only".to_vec()),
        ])
        .unwrap();
        check(&l);
        l.apply(vec![Op::Rename("notes/b.txt".into(), "c.txt".into())])
            .unwrap();
        l.apply(vec![Op::Copy("c.txt".into(), "notes/d.txt".into())])
            .unwrap();
        check(&l);
        l.apply(vec![Op::Remove("a.txt".into())]).unwrap();
        l.flush(true).unwrap();
        check(&l);
        assert_eq!(l.passages.as_ref().unwrap().size().0, l.docs.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Text no other test text shares, so each version stores its own bytes.
    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                b"abcdefghijklmnopqrstuvwxyz \n"[(x % 28) as usize]
            })
            .collect()
    }

    fn store(name: &str) -> (std::path::PathBuf, Live) {
        let dir = std::env::temp_dir().join(format!("ikam-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        (dir, l)
    }

    /// E418: with `tree_cache_max`, the tree cache stays under its bound
    /// through many edits, even below one directory's size (`d` reaches 40
    /// entries), and every file still reads back; without it, every root
    /// tree version stays cached.
    #[test]
    fn tree_cache_max_bounds_the_cached_trees() {
        for max in [None, Some(50), Some(10)] {
            let (dir, mut l) = store(&format!("trees-{}", max.unwrap_or(0)));
            l.tree_cache_max = max;
            for i in 0..40 {
                let body = format!("file {i}\n").into_bytes();
                l.apply(vec![Op::Put(format!("d/f{i:02}.md"), body)])
                    .unwrap();
            }
            l.flush(true).unwrap();
            let cached: usize = l.trees.values().map(|e| e.len()).sum();
            match max {
                Some(m) => assert!(cached <= m && l.tree_entries <= m, "{cached}"),
                None => assert!(cached > 400, "{cached}"),
            }
            for i in 0..40 {
                let Some((Kind::File, id)) = l.stat(&format!("d/f{i:02}.md")).unwrap() else {
                    panic!("f{i:02} missing")
                };
                assert_eq!(*l.read(&id).unwrap(), format!("file {i}\n").into_bytes());
            }
            assert_eq!(l.files.len(), 40);
            drop(l);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Edits between commits each store a working tree, and a file written
    /// then replaced or removed before a commit is in no commit: gc frees
    /// both, and every committed version still reads back (E116).
    #[test]
    fn gc_frees_what_edits_wrote_between_commits_and_keeps_history() {
        let (dir, mut l) = store("gc");
        let mut committed = Vec::new();
        for round in 0..3u64 {
            for v in 0..4 {
                let body = noise(round * 10 + v, 4000);
                l.apply(vec![Op::Put("notes/a.txt".into(), body.clone())])
                    .unwrap();
                l.apply(vec![Op::Put(
                    format!("tmp/{round}-{v}.txt"),
                    noise(100 + v, 3000),
                )])
                .unwrap();
                l.apply(vec![Op::Remove(format!("tmp/{round}-{v}.txt"))])
                    .unwrap();
                if v == 3 {
                    committed.push(body);
                }
            }
            l.flush(true).unwrap().expect("a commit");
        }
        let before = l.store_bytes();
        let msg = l.gc().unwrap();
        let after = l.store_bytes();
        assert!(after * 2 < before, "{msg}");
        assert!(l.repo.fsck_deep().unwrap().is_empty());
        let versions = l.versions("notes/a.txt").unwrap();
        assert_eq!(versions.len(), 3);
        for ((_, _, at), want) in versions.iter().rev().zip(&committed) {
            assert_eq!(**l.read(&at.unwrap()).unwrap(), *want);
        }
        // Edits go on as before, and a second gc finds nothing more.
        l.apply(vec![Op::Put("notes/b.txt".into(), b"after".to_vec())])
            .unwrap();
        l.flush(true).unwrap().expect("a commit");
        assert!(l.gc().unwrap().starts_with("gc: deleted 0 objects"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_every_runs_after_that_many_commits() {
        let (dir, mut l) = store("gc-every");
        l.gc_every = Some(2);
        let mut sizes = Vec::new();
        for round in 0..4u64 {
            for v in 0..3 {
                l.apply(vec![Op::Put("a.txt".into(), noise(round * 10 + v, 4000))])
                    .unwrap();
            }
            l.flush(true).unwrap().expect("a commit");
            sizes.push(l.store_bytes());
        }
        // Commits 2 and 4 collect: the store after each is smaller than after
        // the commit before it, though a commit only ever adds.
        assert!(sizes[1] < sizes[0] && sizes[3] < sizes[2], "{sizes:?}");
        assert!(l.repo.fsck_deep().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edits_after_a_gc_of_an_empty_store() {
        let (dir, mut l) = store("gc-empty");
        l.gc().unwrap();
        l.apply(vec![Op::Put("a.txt".into(), b"hello".to_vec())])
            .unwrap();
        l.flush(true).unwrap().expect("a commit");
        assert!(l.repo.fsck_deep().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
