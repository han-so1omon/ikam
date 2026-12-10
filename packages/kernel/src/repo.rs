//! The verified layer over a `Store`: reading content through the ledger.
//!
//! Laws (tested in tests/):
//! - `read_content(put_content(x).id) == x`, and the id is `Id::of_content(x)`
//!   however `x` is stored: as bytes, or only through derivations.
//! - Every result is checked against its id, or, for bytes stored as is
//!   with a CRC ("W", E074), against that CRC: repack verified them against
//!   their id before writing it, and fsck hashes them. A corrupt stored copy
//!   falls through to the id's derivations; if none reproduces the bytes,
//!   the read fails. Corruption is an error, never data.
//! - Derivations enter the ledger only after they reproduce their output.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard};

use crate::dict::object_tag;
use crate::matcher::Index;
use crate::{Arg, Derivation, Error, Id, Object, Store, func};

/// Stack-safety guard for malformed stores (reconstruction recurses). It is
/// not a planning policy: the evaluator (`read_weight`) prices read work, so
/// plans this deep are never chosen in practice.
pub(crate) const STACK_GUARD: usize = 256;

/// Default weight of decode work against storage in plan choice: 1 KiB of
/// bytes produced while rebuilding content costs as much as 1 stored byte.
pub const DEFAULT_READ_WEIGHT: f64 = 0.001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// Already stored or derivable; nothing new written for the bytes.
    Existing,
    /// Stored as bytes (zstd-compressed when smaller).
    Blob,
    /// Not stored as bytes; reconstructed from a derivation.
    Derived,
}

#[derive(Debug)]
pub struct Put {
    pub id: Id,
    pub form: Form,
}

/// The ledger, read: derefs to the ledger, which is built by then.
pub(crate) struct LedgerRef<'a>(RwLockReadGuard<'a, Option<Ledger>>);

impl std::ops::Deref for LedgerRef<'_> {
    type Target = Ledger;
    fn deref(&self) -> &Ledger {
        self.0.as_ref().expect("built before it is handed out")
    }
}

/// Ledger projection: rebuilt from derivation objects on demand.
#[derive(Default)]
pub(crate) struct Ledger {
    pub(crate) by_output: BTreeMap<Id, Vec<Derivation>>,
    /// E391, a lean ledger (`Repo::lean_ledger`): in place of `by_output`,
    /// each output's derivation record ids, the records themselves read
    /// from the store when wanted. Empty otherwise.
    pub(crate) records: BTreeMap<Id, Vec<Id>>,
    pub(crate) lean: bool,
    pub(crate) by_key: HashMap<Id, Id>,
    /// Every stored id this ledger has looked at, in id order, so
    /// `refresh_ledger` (E298) reads only objects written since (by another
    /// process), and a short id can be looked up here (E721).
    pub(crate) seen: Vec<Id>,
}

impl Ledger {
    /// Add `d`, whose record is stored as `record`.
    fn insert(&mut self, d: Derivation, record: Id) {
        self.by_key
            .insert(Derivation::key(&d.func, &d.args), d.output);
        if self.lean {
            // Most outputs have one record: start at one slot (not the
            // four a first push gives) and let later pushes grow as usual.
            let rs = self
                .records
                .entry(d.output)
                .or_insert_with(|| Vec::with_capacity(1));
            if !rs.contains(&record) {
                rs.push(record);
            }
            return;
        }
        let ds = self.by_output.entry(d.output).or_default();
        if !ds.contains(&d) {
            ds.push(d);
        }
    }

    /// Ids in `seen` or recorded outputs starting with `prefix` (E721):
    /// what `Repo::ids_with_prefix` found when this ledger was built, with
    /// no look in the store.
    pub(crate) fn listed_with_prefix(&self, prefix: &[u8]) -> Vec<Id> {
        let start = Id::from_bytes(std::array::from_fn(|i| prefix.get(i).copied().unwrap_or(0)));
        let at = self.seen.partition_point(|id| *id < start);
        let mut out: Vec<Id> = self.seen[at..]
            .iter()
            .take_while(|id| id.as_bytes().starts_with(prefix))
            .copied()
            .collect();
        for id in self.outputs_from(start) {
            if !id.as_bytes().starts_with(prefix) {
                break;
            }
            if !out.contains(id) {
                out.push(*id);
            }
        }
        out
    }

    /// True if `id` has a recorded derivation.
    pub(crate) fn has_output(&self, id: &Id) -> bool {
        match self.lean {
            true => self.records.contains_key(id),
            false => self.by_output.contains_key(id),
        }
    }

    /// Outputs with a recorded derivation, from `start` on, in id order.
    pub(crate) fn outputs_from(&self, start: Id) -> Box<dyn Iterator<Item = &Id> + '_> {
        match self.lean {
            true => Box::new(self.records.range(start..).map(|(id, _)| id)),
            false => Box::new(self.by_output.range(start..).map(|(id, _)| id)),
        }
    }
}

/// State of one reconstruction: the derivation stack (cycle guard and depth
/// bound) and bytes already resolved, including not-yet-stored candidates.
#[derive(Default)]
pub(crate) struct Cx {
    pub(crate) stack: Vec<Id>,
    pub(crate) known: HashMap<Id, Vec<u8>>,
    /// Bytes produced by function evaluations so far: the decode work.
    pub(crate) work: usize,
    /// Content lengths learned without rebuilding (E166).
    pub(crate) lens: HashMap<Id, u64>,
    /// Serve contents from `read_cache` (E294). Only a plain read sets it:
    /// a write's checks count decode work and test which stored copies a
    /// derivation depends on, and a kept copy would hide both.
    pub(crate) cached: bool,
    /// The ledger was refreshed once for this read (E298).
    pub(crate) refreshed: bool,
}

impl Cx {
    /// Treat `id` as being reconstructed, so nothing below may read it.
    pub(crate) fn stack_guard(&mut self, id: Id) {
        self.stack.push(id);
    }
}

pub struct Repo<S: Store> {
    pub(crate) store: S,
    pub(crate) index: Option<Index>,
    /// Shared with `sibling`s (E232), so a derivation the writer records
    /// is seen by every handle reading the same store.
    ledger: Arc<RwLock<Option<Ledger>>>,
    /// Current shared dictionary (see `dict.rs`), loaded on first use.
    pub(crate) dict: OnceLock<Option<(Id, Vec<u8>)>>,
    /// Encoded bytes newly written through this handle.
    pub bytes_written: usize,
    /// Evaluator weight of decode work against storage when choosing plans:
    /// a plan scores `bytes written + read_weight * decode work`.
    pub read_weight: f64,
    /// An external proposal of content order for grouping (e.g. from an
    /// embedding model or an LLM; see `group.rs`). Only ever a proposal:
    /// it is used when it saves bytes, and never affects what is stored
    /// otherwise or how anything is rebuilt.
    pub proposed_order: Vec<Id>,
    /// The search workload, as the caller describes it (E065): searches per
    /// read pass, and sample queries. Repack stores a search index only if it
    /// pays for this workload; with a rate of 0 (the default) it never does.
    pub search_rate: f64,
    pub search_sample: Vec<Vec<u8>>,
    /// Store derivation records with short ids (E104): ids in a record are
    /// cut to 8-byte prefixes and resolved against the store and ledger on
    /// read, exactly as trees are. Off by default. On, it saves about a
    /// third of derivation-record bytes (north score 0.3035 to 0.2793 in
    /// E104), at the price of a two-pass ledger build and a prefix lookup per
    /// id. Reading always accepts both forms, so it can be switched at will.
    pub short_records: bool,
    /// Store a tree's entry ids short (`abbrev.rs`): on, an id the store
    /// can resolve is cut to its first 8 bytes; off (E722), every id is kept
    /// whole, so reading the tree looks nothing up and needs no ledger, at
    /// about twice the tree's bytes (E721). Off by default since E723.
    /// Reading always accepts both forms.
    pub short_trees: bool,
    /// Drop a removed key range from the `kv` view a chunk at a time (E240):
    /// chunks wholly inside the range are cut out without being read, and
    /// only the chunks at its two ends are rewritten. Off by default, when
    /// a subtree remove lists every key below it and drops them one by
    /// one. Either way the view's root is the same.
    pub db_range_drop: bool,
    /// E392: a deferred catch-up (`db_catch_up`) writes the kv view every
    /// this many folded events instead of once at the end, so it holds at
    /// most that many changes. 0 (the default) folds the whole span in one
    /// edit. The view's root is the same either way; each early write
    /// leaves chunks that only `gc` removes.
    pub catch_up_flush: u64,
    /// Split the words of a zip's markup members (docx, xlsx, pptx XML)
    /// from their tags at ingest (E112): one skeleton member and one text
    /// member per zip, so the words compress with the same text in other
    /// formats. Off by default. Reading accepts both plans at any setting.
    pub markup_layers: bool,
    /// Contents larger than this skip the slow codecs (brotli) when repack
    /// picks their encoding (E109). Off (`usize::MAX`) by default. Brotli
    /// cannot use more than one core, so on a large content it bounds the
    /// whole recompress: on four pandas source releases it took 44 s of a
    /// 129 s repack for one 23.6 MB tar, and lost to zstd there (3% smaller,
    /// but four times the decode work). Set, a large content can be stored
    /// a few percent larger where brotli would have won.
    pub slow_codec_max: usize,
    /// The largest group repack packs small contents into (E151), 64 KiB
    /// by default. Reading one member fetches its whole group, so smaller
    /// groups fetch less per file read (E133's first goal reads its files in
    /// 208 KB at 16 KiB against 385 KB at 64 KiB) and store more where
    /// contents share context across files (the north corpora 2% larger
    /// at 16 KiB). Stores packed either way read the same.
    pub group_size: usize,
    /// Keep the set of ids stored encodings name (groups, contexts,
    /// dictionaries) in memory, so ingest can drop a superseded stored copy
    /// without reading every stored object first (E129). Off by default.
    /// On, it assumes this handle is the store's only writer while it is
    /// open (as `ikam serve` is): an encoding another process writes later
    /// is not seen, and the copy it needs could be dropped. Handles made
    /// with `sibling` share the index (E262), so they count as one writer.
    /// Off, every drop at ingest reads the whole store.
    pub needed_index: bool,
    pub(crate) needed: Arc<std::sync::Mutex<Option<crate::dict::Needed>>>,
    /// Stored copies this handle dropped while `needed_index` was on
    /// (E537), for `lost_drops` to check once the run is over.
    pub(crate) dropped: Arc<std::sync::Mutex<Vec<Id>>>,
    /// Where new content looks for repeats (E131). `None` (the default):
    /// every stored content, so the first write on a handle reads the whole
    /// store to build the matcher's seed index. `Some(roots)`: only those
    /// contents and what they are derived from, for example the files of
    /// the tree being written, or of one tenant's refs. Trees and graph
    /// chunks are stored as content too, so name the trees and view chunks
    /// a write will replace if their new versions should repeat them (E133:
    /// a view update stored 404 KB without its chunks, 227 KB with). A
    /// smaller scope
    /// reads less and never builds new content out of bytes outside it, at
    /// the price of missing repeats of content outside it. Content written
    /// through the handle is added to the index either way. Set it before
    /// the handle's first write, or with `set_seed_scope` later.
    pub seed_scope: Option<Vec<Id>>,
    /// zstd level new encodings use (`dict::MEASURE_LEVEL` unless
    /// `recompress` is running).
    pub(crate) level: i32,
    /// Large members' deflates, reused while a repack runs (E109); `None`
    /// otherwise, so every other read and fsck does the full work.
    pub(crate) deflate_memo: Option<std::sync::Arc<crate::container::DeflateMemo>>,
    /// Keep the stored contents one tree or view edit reads, for the rest
    /// of that edit (E138). Off by default. Each graph chunk and tree a
    /// view or tree edit writes is matched against the old chunks near it,
    /// and each match is read again to verify it, so the same few hundred
    /// old chunks are read several times each. On, `graph_edit_with` and
    /// `edit_tree` read each at most once (up to `MEMO_LIMIT` bytes), and
    /// drop the copies when they return. Only contents stored as bytes and
    /// checked against their id are kept, and evaluation work is counted
    /// as before, so the bytes written are the same either way.
    pub read_memo: bool,
    /// E390: repack tries each costly encoding (blocks, a frame with related
    /// content as its context) at the fast level first, and builds it at the
    /// store level only if that estimate, scaled by the content's own fast to
    /// store ratio, comes within `SCREEN_MARGIN` of the best so far. Off by
    /// default. On a wiki-shaped corpus nearly every such trial lost, and
    /// they were most of a repack's time; on, an encoding that would have won
    /// by less than its estimate's error can be missed, so a store can come
    /// out slightly larger.
    pub screen_trials: bool,
    /// E390: repack runs every content's store-level trials ahead of its
    /// sequential pass on this many threads (0 or 1: off), keeping only
    /// their lengths; the pass then builds a frame again only to keep it.
    /// The same encodings either way, at more cores and the threads' zstd
    /// state in memory.
    pub trial_threads: usize,
    /// E390: repack appends one tab-separated line per trial (its kind, the
    /// content's sizes and reads, the best cost before it, its fast estimate
    /// when screened, its size, cost, whether it won and its build time) to
    /// this file. Off by default; the store is the same either way.
    pub trial_log: Option<std::path::PathBuf>,
    /// E249: `graph_diff` walks both graphs level by level and skips the
    /// subtrees both share (same id), instead of listing every leaf of
    /// both. The same changes either way; off by default.
    pub prune_diff: bool,
    pub(crate) memo: std::sync::Mutex<Option<Memo>>,
    /// Graph derivations (E452) by key and by output, built on first use.
    pub(crate) graph_ledger: std::sync::Mutex<Option<crate::graph::derive::GraphLedger>>,
    /// How graph computation results label their nodes (E452): by key in
    /// hex (the default, E450's) or by the input's labels. Off by default.
    pub graph_result_layout: crate::graph::compute::Layout,
    /// How stored graph computations are brought up to date (E454): each
    /// option off by default, and every result's root the same either way.
    pub graph_update: crate::graph::compute::UpdateOptions,
    /// E454 `pagerank_kept`: the last graph's adjacency and PageRank results.
    pub(crate) graph_kept: std::sync::Mutex<Option<crate::graph::compute::Kept>>,
    /// E671: while a step batch is open (`Repo::step_batch`), the step
    /// refs filed since it opened, written together when it closes.
    pub(crate) step_batch: Option<crate::stepcache::StepBatch>,
    /// Keep up to this many step lookups (a step ref's name with its
    /// record, decoded) for the life of the handle, so a lookup made or a
    /// step filed before reads no ref and decodes no record again (E673).
    /// The step cache writes each ref once and never moves it, so a kept
    /// lookup stays right while its record is stored; one whose record is
    /// gone is looked up again, and gc drops them all. Every lookup the
    /// handle keeps is dropped at once when the limit is reached; 0 keeps
    /// none. Default 65,536 (a few hundred bytes each).
    pub step_keep: usize,
    /// Move step refs with [`Store::set_refs_later`] (E677): on a store
    /// that keeps them in order without a sync (the pack store's ref log
    /// or later log) or in memory until then (the pack store with ref
    /// files, E684) they are made durable by its next sync, ref move or
    /// close, and a crash before then loses them (their results are
    /// computed again); every other store moves them durably at once, as
    /// when off. Off by default.
    pub step_sync_later: bool,
    pub(crate) step_kept: std::sync::Mutex<HashMap<String, (Id, crate::object::Run)>>,
    /// Keep up to this many bytes of contents read, rebuilt ones included,
    /// across reads (E294). 0, the default, keeps none. A content's bytes
    /// never change for its id and are checked against it before they are
    /// kept, so a kept copy is always right; it saves rebuilding a graph
    /// chunk or a tree from slices on every read. Only `read_content` and
    /// the reads built on it are served from it: a write's own checks and
    /// fsck read the store, so writes store the same bytes either way and
    /// fsck still sees damage. A plain read of content kept before the store
    /// was damaged returns the kept, right bytes. Shared with siblings; gc
    /// empties it.
    pub read_cache: usize,
    pub(crate) cache: Arc<std::sync::Mutex<Cache>>,
    /// Keep up to this many bytes of groups and related bases decoded whole
    /// (E717). 0, the default, keeps none: a group member is read by
    /// decoding its group up to the member's end, so reading every member
    /// of a group decodes it once per member. On, the first member read
    /// decodes its group to the end and keeps it, and the group's other
    /// members, and other contents compressed against the same base, are
    /// taken from what is kept, dropped oldest first. Each is still checked
    /// against its own id, and served only while the stored copy it was
    /// decoded from exists. Shared with siblings; gc empties it.
    pub group_cache: usize,
    pub(crate) groups: Arc<std::sync::Mutex<crate::group::Decoded>>,
    /// Take a content's length from what the store records where it can
    /// (E719, `content_size`): a group member's entry records its range in
    /// the group, a `concat` or `render` derivation its arguments' lengths.
    /// Off, the default, `content_size` reads the content whole and checks
    /// it. On, a recorded length is not checked against the bytes (fsck
    /// checks them), so a damaged group's members still have lengths.
    pub recorded_sizes: bool,
    /// When content is neither stored nor derivable, look once for
    /// derivation records written since the ledger was built, then try
    /// again (E298). Off by default. The ledger is built once per handle
    /// (and shared by siblings), so a handle never sees what another
    /// process records later, and reading a database that process committed
    /// fails with NotFound for as long as the handle lives. On, such a miss
    /// lists the store and reads only the objects this ledger has not seen,
    /// at most once per read; a read of content that really is missing pays
    /// that listing.
    pub refresh_ledger: bool,
    /// With a `seed_scope`, add each old tree and graph chunk that a tree
    /// or view edit reads to the seed index before the edit writes its new
    /// chunks (E141). Off by default. A new chunk repeats the chunks it
    /// replaces, and those are the ones the edit reads, so a scope can name
    /// only the files a goal touches instead of every tree and view chunk,
    /// and the first write no longer reads them all to index them.
    pub replace_hints: bool,
    /// With a trigram search index, answer patterns of one to three bytes
    /// from the postings alone (E149). Off by default. A trigram's posting
    /// lists exactly the contents holding it, so for these patterns the
    /// candidates are the matches and need not be decoded; contents too
    /// short to have trigrams, and contents the index does not cover, are
    /// still scanned. Off, every candidate is decoded and scanned, so
    /// results never rest on the index alone.
    pub exact_short_search: bool,
    /// Pack a BM25 view's postings lists into shared contents of up to
    /// this many bytes when the view is built (E408): each term's node is
    /// then a range of a pack, so a table with many rare terms (ids,
    /// numbers) writes a few thousand contents instead of one per term.
    /// Off (0) by default, when each list is a content of its own. A list
    /// as large as the target stays its own content. Searches read a
    /// whole pack for each term they look up; updates rewrite the terms
    /// they touch as contents of their own either way. Views built either
    /// way rank the same.
    pub bm25_pack: usize,
    /// Let repack store float content as byte planes (E410, Xet's BG4):
    /// a content of 4 KiB or more whose 4 byte positions the predictor
    /// finds distributed differently (`planes::predict`) is also tried as
    /// a zstd frame of its planes ("V"), kept if cheaper. Off by default.
    /// Reading accepts "V" at any setting.
    pub float_planes: bool,
    /// Cut a safetensors file at its tensors when it is written (E411):
    /// each tensor (and the header) is a content of its own and the file a
    /// concatenation of them, so a checkpoint stores only the tensors that
    /// changed since one already stored. Off by default. Reading needs
    /// nothing new: the file is a `concat` record.
    pub tensor_cuts: bool,
    /// Let repack store float content as its XOR with a stored earlier
    /// version of itself, cut into byte planes ("F", E463): for content
    /// the planes predictor picks, against the stored float content of the
    /// same length whose values' high bytes agree most. Kept only if
    /// cheaper. Off by default. Reading accepts "F" at any setting.
    pub float_deltas: bool,
    pub(crate) hints: std::sync::Mutex<Option<Hints>>,
    /// Whether a stored tree or graph chunk may be planned as a fill of a
    /// template (E144). On by default. Off, its plans are only slices of
    /// earlier content, and the edit does not read the similar chunks a
    /// template plan would be tried against.
    pub object_templates: bool,
    /// Store database events as they are, without looking for a slice or
    /// template plan (E229). Off by default. A row event is small and
    /// rarely shares much with earlier ones, so the search mostly costs
    /// time; on, an append skips it, and a batch of similar rows may take
    /// more room.
    pub plain_db_events: bool,
    /// Store every new content as it is (compressed, with the store
    /// dictionary), without the slice, template or container search
    /// (E261). Off by default. On, a write costs about what compressing it
    /// costs; what the search would have shared is left to the cold pass
    /// (`repack_incremental`, E268), which recompresses new contents, and to
    /// a full repack, the only pass that finds slices and templates.
    /// Plans a caller proposes (hints) are still tried.
    pub plain_hot_writes: bool,
    /// Store every new content as it is, uncompressed, with no search and
    /// no plan a caller proposes, and leave it out of the write-time slice
    /// index and sketches, so a later write's search does not find it
    /// (E680). Off by default. On, a write costs its copy into the store
    /// (a 128 KB value: about 15 us in memory, where compressing it cost
    /// about 750 us and indexing it about 400 us); compressing it is left
    /// to the cold pass (`repack_incremental`, E268) and a full repack, as
    /// with `plain_hot_writes`. For values written to be read back soon or
    /// never, such as compute's cut values for a check in parts.
    pub raw_hot_writes: bool,
    /// With a `seed_scope`, the most seed entries the index may hold
    /// before it is dropped (E383); 0, the default, keeps every content
    /// written for the life of the handle. With a scope the index holds
    /// only what this handle wrote and what its edits read (E133, E141),
    /// so a dropped index starts again empty, as after a restart, and the
    /// next edit adds the chunks it reads (`replace_hints`). Without a
    /// scope it is ignored: that index is every stored object, read again
    /// in full when built.
    pub seed_index_max: usize,
    /// E391: keep only each derivation's record id in the ledger, not the
    /// derivation, and read a record from the store when a read needs it.
    /// Off by default. A long-running writer's ledger grows with every
    /// derivation it records (all of their arguments, in memory); lean, it
    /// holds an id per record, at the price of a store read and a decode
    /// each time a derived content is rebuilt. The store is the same.
    /// Takes effect when the ledger is (re)built.
    pub lean_ledger: bool,
    /// Store a new tree's or graph chunk's content as a zstd frame against
    /// the most related stored content ("Q"), when that scores below the
    /// slice, template and plain plans (E448, `chunk_delta.rs`). Off by
    /// default, when only repack writes "Q". Reads accept it either way.
    pub object_contexts: bool,
    /// Also store a new file content (not only a tree or graph chunk) as a
    /// "Q" frame against the most related stored content when that scores
    /// below every other plan (E460). Off by default.
    pub content_contexts: bool,
    /// Find the bases `object_contexts` and `content_contexts` frame
    /// against through a resemblance sketch index (E460, `sketch.rs`:
    /// super-features, the newest bases kept per feature) instead of the
    /// seed index's shared-seed counts. Off by default. With a
    /// `seed_scope` the seed index is used either way.
    pub sketch_bases: bool,
    /// The zstd level of the frames `object_contexts` and
    /// `content_contexts` write (E460). The default is ingest's own fast
    /// level (`dict::MEASURE_LEVEL`, 3), as E448 wrote them; higher levels
    /// give smaller frames for more write CPU. Reads are the same.
    pub frame_level: i32,
    pub(crate) sketches: Option<crate::sketch::SketchIndex>,
    /// Bounds on the chunk sizes of the prolly trees `put_graph` and the
    /// graph edits cut (E448; E447's `(min, max)` is
    /// `ChunkSizes::uniform(min, max)`, E451). The default is the fixed
    /// 4 KiB to 32 KiB. A graph is edited with the bounds it was built with
    /// (other bounds still give a valid graph, but another root).
    pub graph_chunks: crate::graph::ChunkSizes,
    pub(crate) writing_object: bool,
    /// A learned planner (E425): decision trees trained offline on
    /// `plan_log` records that leave out candidate plans they predict lose
    /// (grouping proposals, codecs). Off (`None`) by default. Every
    /// candidate is exact, so a wrong guess costs bytes, never a read.
    pub planner: Option<Arc<crate::planner::Planner>>,
    /// Records each choice the learned planner's sites make (features, each
    /// candidate's outcome and build time), for training it (E425). Off
    /// (`None`) by default.
    pub plan_log: Option<Arc<crate::planner::PlanLog>>,
    /// Keep up to this many decoded graph chunks, and what readers decode
    /// from them, across reads and versions (E449). 0, the default, keeps
    /// none. A chunk id names its bytes, so a kept chunk is always right;
    /// only the `_cached` graph reads, `graph_read` and the fast net read
    /// use it. Shared with siblings; gc empties it.
    pub graph_cache: usize,
    pub(crate) chunk_cache: Arc<std::sync::Mutex<crate::graph_fast::ChunkCache>>,
    /// Threads the `_par` graph and net reads decode chunks on (E449); 0
    /// or 1, the default, decodes on the calling thread.
    pub read_threads: usize,
    /// Read fragment versions of nets (`net_fragments`, `net_fragment_file`,
    /// `net_version`) by the fast path of E449: each leaf decoded once, kept
    /// by `graph_cache`, a strict canonical parse in place of building every
    /// node again. Off by default.
    pub net_fast_read: bool,
    /// Write fragment versions of nets against the last version written
    /// (E449): only what changed is built and put, and the graph edited in
    /// place; the same root. Off by default.
    pub net_delta_write: bool,
    /// Store the derivation records of graph and tree chunks with short
    /// ids (E451): `short_records` (E104) for the records a chunk's
    /// content is derived by, and no others. Off by default; reading
    /// accepts both forms.
    pub short_chunk_records: bool,
    /// Pick the chunk bounds of a net's graph (layouts `Tree` and
    /// `Inline`) from the net's size and the read weight when it is first
    /// written, and cut every later version of it with the same bounds
    /// (E453, `net/bounds.rs`). None, the default, cuts every graph with
    /// `graph_chunks`.
    pub net_chunk_policy: Option<crate::net::NetChunkPolicy>,
    /// The bounds kept for each net name under `net_chunk_policy` (E453).
    pub(crate) net_bounds: HashMap<String, crate::graph::ChunkSizes>,
    /// Store a new tree or graph chunk under its own id, whole or as a
    /// frame against a chunk stored whole, instead of a pointer object and
    /// a content (E456, `chunk_refs.rs`); with `short_base` and
    /// `short_children`, 8-byte references in the frame. Takes effect only
    /// with `object_contexts`. Off by default; reads accept both forms.
    pub direct_chunks: crate::DirectChunks,
    /// Chunks stored whole under `direct_chunks`: the bases frames are
    /// planned against. A projection, rebuilt from the store.
    pub(crate) chunk_index: Option<Index>,
}

/// Old chunk contents read during one edit with `replace_hints` on.
#[derive(Default)]
pub(crate) struct Hints {
    pending: Vec<Id>,
    added: HashSet<Id>,
    /// The index was dropped once during this edit (E383).
    reset: bool,
}

/// Contents read during one edit with `read_memo` on.
#[derive(Default)]
pub(crate) struct Memo {
    map: HashMap<Id, Vec<u8>>,
    /// Length of the stored encoding of each kept content (E143).
    stored: HashMap<Id, usize>,
    bytes: usize,
}

/// Contents kept by `read_cache` (E294), dropped oldest first.
#[derive(Default)]
pub(crate) struct Cache {
    map: HashMap<Id, Vec<u8>>,
    order: std::collections::VecDeque<Id>,
    bytes: usize,
}

/// Most bytes one edit's memo keeps; reads past it go to the store.
pub(crate) const MEMO_LIMIT: usize = 64 << 20;

impl<S: Store> Repo<S> {
    pub fn new(store: S) -> Repo<S> {
        let r = Repo {
            store,
            index: None,
            ledger: Default::default(),
            dict: OnceLock::new(),
            bytes_written: 0,
            read_weight: DEFAULT_READ_WEIGHT,
            proposed_order: Vec::new(),
            search_rate: 0.0,
            search_sample: Vec::new(),
            short_records: false,
            short_trees: false,
            db_range_drop: false,
            catch_up_flush: 0,
            markup_layers: false,
            slow_codec_max: usize::MAX,
            group_size: crate::group::GROUP_SIZE,
            needed_index: false,
            needed: Default::default(),
            dropped: Default::default(),
            seed_scope: None,
            level: crate::dict::MEASURE_LEVEL,
            deflate_memo: None,
            read_memo: false,
            screen_trials: false,
            trial_threads: 0,
            trial_log: None,
            prune_diff: false,
            memo: Default::default(),
            graph_ledger: Default::default(),
            graph_result_layout: Default::default(),
            graph_update: Default::default(),
            graph_kept: Default::default(),
            step_batch: None,
            step_keep: 65_536,
            step_sync_later: false,
            step_kept: Default::default(),
            read_cache: 0,
            group_cache: 0,
            groups: Default::default(),
            recorded_sizes: false,
            refresh_ledger: false,
            cache: Default::default(),
            replace_hints: false,
            exact_short_search: false,
            bm25_pack: 0,
            float_planes: false,
            tensor_cuts: false,
            float_deltas: false,
            object_templates: true,
            plain_db_events: false,
            plain_hot_writes: false,
            raw_hot_writes: false,
            seed_index_max: 0,
            lean_ledger: false,
            object_contexts: false,
            content_contexts: false,
            sketch_bases: false,
            frame_level: crate::dict::MEASURE_LEVEL,
            sketches: None,
            graph_chunks: Default::default(),
            writing_object: false,
            hints: Default::default(),
            planner: None,
            plan_log: None,
            graph_cache: 0,
            chunk_cache: Default::default(),
            read_threads: 0,
            net_fast_read: false,
            net_delta_write: false,
            short_chunk_records: false,
            net_chunk_policy: None,
            net_bounds: Default::default(),
            direct_chunks: crate::DirectChunks::OFF,
            chunk_index: None,
        };
        // E451: a test-only switch (never in a default build) that turns
        // the fragment-net options on for every handle, to run the whole
        // suite under them.
        #[cfg(feature = "test-net-options")]
        let r = crate::net::test_options(r);
        r
    }

    /// Start noting old chunks read, if `replace_hints` is on, a scope is
    /// set and no outer edit already does. True if this call started it.
    pub(crate) fn begin_hints(&self) -> bool {
        let mut hints = self.hints.lock().unwrap();
        if !self.replace_hints || self.seed_scope.is_none() || hints.is_some() {
            return false;
        }
        *hints = Some(Hints::default());
        true
    }

    pub(crate) fn end_hints(&self, began: bool) {
        if began {
            *self.hints.lock().unwrap() = None;
        }
    }

    /// Note `content`, the content holding an old tree or chunk just read.
    pub(crate) fn hint(&self, content: &Id) {
        if let Some(h) = self.hints.lock().unwrap().as_mut()
            && !h.added.contains(content)
        {
            h.pending.push(*content);
        }
    }

    /// Index the contents noted since the last call, in the order read.
    fn index_hints(&mut self) -> Result<(), Error> {
        // E383: past its bound the index starts again, before this edit's
        // reads go in, so they are always indexed for its plan. The chunks
        // this edit read before the drop go in again, so a later chunk of
        // the same edit can still slice against them; an edit drops the
        // index at most once, so one larger than the bound is not indexed
        // over and over.
        if self.seed_index_max > 0
            && self.seed_scope.is_some()
            && self
                .index
                .as_ref()
                .is_some_and(|i| i.entries() > self.seed_index_max)
            && !self.hints.lock().unwrap().as_ref().is_some_and(|h| h.reset)
        {
            self.index = None;
            if let Some(h) = self.hints.lock().unwrap().as_mut() {
                let mut again: Vec<Id> = h.added.drain().collect();
                again.sort();
                again.append(&mut h.pending);
                h.pending = again;
                h.reset = true;
            }
        }
        let pending = match self.hints.lock().unwrap().as_mut() {
            Some(h) => std::mem::take(&mut h.pending),
            None => return Ok(()),
        };
        if pending.is_empty() {
            return Ok(());
        }
        self.ensure_index()?;
        // As `ensure_index` does for a scope: a derived content is indexed
        // through the stored contents it is made of, which a plan can read.
        let (content, _) = self.closure(pending, |_| true)?;
        let mut ids: Vec<Id> = content.into_iter().collect();
        ids.sort();
        for id in ids {
            let fresh = self
                .hints
                .lock()
                .unwrap()
                .as_mut()
                .is_some_and(|h| h.added.insert(id));
            if !fresh {
                continue;
            }
            let bytes = match self.memo_get(&id) {
                Some(b) => b,
                None => {
                    let Ok(encoded) = self.store.read(&id) else {
                        continue; // derived: its arguments are in `ids`
                    };
                    match self.decode_plain(&id, &encoded) {
                        Ok(b) => b,
                        Err(_) => continue,
                    }
                }
            };
            if let Some(index) = &mut self.index {
                index.add(id, &bytes);
            }
        }
        Ok(())
    }

    /// Start keeping contents read, if `read_memo` is on and no outer edit
    /// already does. True if this call started it (pass it to `end_memo`).
    pub(crate) fn begin_memo(&self) -> bool {
        let mut memo = self.memo.lock().unwrap();
        if !self.read_memo || memo.is_some() {
            return false;
        }
        *memo = Some(Memo::default());
        true
    }

    pub(crate) fn end_memo(&self, began: bool) {
        if began {
            *self.memo.lock().unwrap() = None;
        }
    }

    /// The kept content of `id`, while its stored copy exists (a copy
    /// dropped during the edit reads as it would without the memo).
    pub(crate) fn memo_get(&self, id: &Id) -> Option<Vec<u8>> {
        let bytes = self.memo.lock().unwrap().as_ref()?.map.get(id).cloned()?;
        self.store.has(id).then_some(bytes)
    }

    /// Keep `bytes` as the content of `id`, stored as `stored` encoded
    /// bytes; callers have checked it.
    pub(crate) fn memo_put(&self, id: &Id, bytes: &[u8], stored: usize) {
        self.memo_insert(id, bytes, Some(stored));
    }

    fn memo_insert(&self, id: &Id, bytes: &[u8], stored: Option<usize>) {
        if let Some(m) = self.memo.lock().unwrap().as_mut()
            && m.bytes + bytes.len() <= MEMO_LIMIT
            && !m.map.contains_key(id)
        {
            m.bytes += bytes.len();
            m.map.insert(*id, bytes.to_vec());
            if let Some(n) = stored {
                m.stored.insert(*id, n);
            }
        }
    }

    /// Start running several writes as one edit (E145): with `read_memo`
    /// on, what any of them reads is kept until `end_batch`, so a goal's
    /// file puts, tree edit and view update read each stored content at
    /// most once. Returns whether this call started it; pass that to
    /// `end_batch`. Nested batches and edits join the outer one.
    pub fn begin_batch(&self) -> bool {
        self.begin_memo()
    }

    /// End a batch `begin_batch` started; what it kept is dropped.
    pub fn end_batch(&self, began: bool) {
        self.end_memo(began)
    }

    /// Hand a batch bytes the caller already holds (E145), such as the
    /// files a goal's read session decoded, so its writes need not fetch
    /// them again. Kept only inside a `batch` with `read_memo` on, only if
    /// `bytes` hash to `id` and `id` is stored; otherwise ignored.
    pub fn keep_read(&self, id: &Id, bytes: &[u8]) {
        if self.memo.lock().unwrap().is_some() && self.store.has(id) && Id::of_content(bytes) == *id
        {
            self.memo_insert(id, bytes, None);
        }
    }

    /// The kept content of `id` and the length of its stored encoding,
    /// while its stored copy exists (E143).
    pub(crate) fn memo_get_stored(&self, id: &Id) -> Option<(Vec<u8>, usize)> {
        let memo = self.memo.lock().unwrap();
        let m = memo.as_ref()?;
        let out = (m.map.get(id)?.clone(), *m.stored.get(id)?);
        drop(memo);
        self.store.has(id).then_some(out)
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// The store, giving up the handle (E412: a store's own maintenance,
    /// such as `PackStore::compact`, outside the trait).
    pub fn into_store(self) -> S {
        self.store
    }

    /// Make everything written so far durable ([`Store::sync`]): an open
    /// step batch's refs are written first, and step refs moved later
    /// ([`Repo::step_sync_later`], E677) are made durable with the rest.
    pub fn sync(&mut self) -> Result<(), Error> {
        self.flush_step_batch()?;
        self.store.sync()
    }

    pub(crate) fn ledger(&self) -> Result<LedgerRef<'_>, Error> {
        {
            let got = self.ledger.read().unwrap_or_else(|e| e.into_inner());
            if got.is_some() {
                return Ok(LedgerRef(got));
            }
        }
        let mut ledger = Ledger {
            lean: self.lean_ledger,
            ..Ledger::default()
        };
        // Records' outputs first: short records resolve their arguments
        // against stored ids and these (E104, `abbrev.rs`).
        let mut records = Vec::new();
        let mut outputs = std::collections::BTreeSet::new();
        // The needed index (E129) is another projection of every stored
        // encoding: build it from this same pass if it will be wanted
        // (E134), so a fresh handle reads the store once, not twice.
        let mut needed = (self.needed_index && self.needed.lock().unwrap().is_none())
            .then(crate::dict::Needed::default);
        // Both projections need only an encoding's header, except for
        // derivation records, which are read whole (E135), after the pass
        // over every head (one pass, E367).
        let (mut found, mut listed) = (Vec::new(), Vec::new());
        self.store.heads(crate::dict::HEAD_LEN, &mut |id, head| {
            listed.push(id);
            if let Some(set) = needed.as_mut() {
                set.add(head);
            }
            if object_tag(head) == Some(b'D') {
                let whole = head.len() < crate::dict::HEAD_LEN;
                found.push((id, whole.then(|| head.to_vec())));
            }
        })?;
        listed.sort_unstable();
        ledger.seen = listed;
        // In id order, as the listing gave them before E367.
        found.sort_unstable_by_key(|(id, _)| *id);
        for (id, head) in found {
            let encoded = match head {
                Some(head) => head,
                None => match self.store.read(&id) {
                    Ok(encoded) => encoded,
                    // Deleted by another handle since the pass (E292).
                    Err(Error::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                },
            };
            outputs.extend(self.derivation_output(&id, &encoded));
            records.push((id, encoded));
        }
        let resolve = |prefix: &[u8]| -> Result<Vec<Id>, Error> {
            let mut out = self.store.ids_with_prefix(prefix)?;
            let start =
                Id::from_bytes(std::array::from_fn(|i| prefix.get(i).copied().unwrap_or(0)));
            for id in outputs
                .range(start..)
                .take_while(|id| id.as_bytes().starts_with(prefix))
            {
                if !out.contains(id) {
                    out.push(*id);
                }
            }
            Ok(out)
        };
        for (id, stored) in records {
            let encoded = self.decode_object_with(&id, stored, &resolve)?;
            if Id::of(&encoded) == id
                && let Object::Derivation(d) = Object::decode(&encoded)?
            {
                ledger.insert(d, id);
            }
        }
        if let Some(set) = needed {
            let mut slot = self.needed.lock().unwrap();
            if slot.is_none() {
                *slot = Some(set);
            }
        }
        {
            let mut slot = self.ledger.write().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(ledger);
            }
        }
        Ok(LedgerRef(
            self.ledger.read().unwrap_or_else(|e| e.into_inner()),
        ))
    }

    /// Read the derivation records stored since the ledger was built or
    /// last refreshed, by another process (E298). True if any was added.
    pub(crate) fn ledger_refresh(&self) -> Result<bool, Error> {
        let seen = self.ledger()?.seen.clone();
        let mut records = Vec::new();
        let mut outputs = std::collections::BTreeSet::new();
        let mut new_ids = Vec::new();
        for id in self.store.ids()? {
            if seen.binary_search(&id).is_ok() {
                continue;
            }
            new_ids.push(id);
            let encoded = match self.store.read(&id) {
                Ok(encoded) => encoded,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            if object_tag(&encoded) != Some(b'D') {
                continue;
            }
            outputs.extend(self.derivation_output(&id, &encoded));
            records.push((id, encoded));
        }
        let known: std::collections::BTreeSet<Id> = {
            let l = self.ledger()?;
            l.outputs_from(Id::from_bytes([0; 32]))
                .copied()
                .chain(outputs.iter().copied())
                .collect()
        };
        let resolve = |prefix: &[u8]| -> Result<Vec<Id>, Error> {
            let mut out = self.store.ids_with_prefix(prefix)?;
            let start =
                Id::from_bytes(std::array::from_fn(|i| prefix.get(i).copied().unwrap_or(0)));
            for id in known
                .range(start..)
                .take_while(|id| id.as_bytes().starts_with(prefix))
            {
                if !out.contains(id) {
                    out.push(*id);
                }
            }
            Ok(out)
        };
        let mut found = Vec::new();
        for (id, stored) in records {
            let encoded = self.decode_object_with(&id, stored, &resolve)?;
            if Id::of(&encoded) == id
                && let Object::Derivation(d) = Object::decode(&encoded)?
            {
                found.push((d, id));
            }
        }
        let mut slot = self.ledger.write().unwrap_or_else(|e| e.into_inner());
        let Some(ledger) = slot.as_mut() else {
            return Ok(false);
        };
        ledger.seen.extend(new_ids);
        ledger.seen.sort_unstable();
        let added = !found.is_empty();
        for (d, id) in found {
            ledger.insert(d, id);
        }
        Ok(added)
    }

    /// Copies dropped with the needed index on (E537) that some stored
    /// encoding names and the store no longer holds. The index assumes this
    /// handle is the store's only writer; an encoding another process wrote
    /// meanwhile is not in it, so its copy could have been dropped. One pass
    /// over every object's header, read fresh, finds any such loss.
    pub fn lost_drops(&self) -> Result<Vec<Id>, Error> {
        let dropped = self.dropped.lock().unwrap().clone();
        if dropped.is_empty() {
            return Ok(Vec::new());
        }
        let mut set = crate::dict::Needed::default();
        self.store
            .heads(crate::dict::HEAD_LEN, &mut |_, head| set.add(head))?;
        Ok(dropped
            .into_iter()
            .filter(|id| set.names(id) && !self.store.has(id))
            .collect())
    }

    /// Another handle on the same store (one whose clones share it, such as
    /// `SharedStore`), for reads on another thread (E232). It shares the
    /// ledger, so it reads what this handle derives, and the needed index
    /// (E129, E262), so a sibling that writes keeps it current for both;
    /// it copies the dictionary and the options; it has no seed index of
    /// its own until it writes.
    pub fn sibling(&self) -> Repo<S>
    where
        S: Clone,
    {
        let mut r = Repo::new(self.store.clone());
        r.ledger = self.ledger.clone();
        r.needed = self.needed.clone();
        r.dropped = self.dropped.clone();
        r.needed_index = self.needed_index;
        if let Some(d) = self.dict.get() {
            let _ = r.dict.set(d.clone());
        }
        r.read_weight = self.read_weight;
        r.read_cache = self.read_cache;
        r.step_keep = self.step_keep;
        r.refresh_ledger = self.refresh_ledger;
        r.lean_ledger = self.lean_ledger;
        r.cache = self.cache.clone();
        r.group_cache = self.group_cache;
        r.groups = self.groups.clone();
        r.recorded_sizes = self.recorded_sizes;
        r.graph_cache = self.graph_cache;
        r.chunk_cache = self.chunk_cache.clone();
        r.read_threads = self.read_threads;
        r.net_fast_read = self.net_fast_read;
        r.net_delta_write = self.net_delta_write;
        r.short_chunk_records = self.short_chunk_records;
        r.direct_chunks = self.direct_chunks;
        r.short_records = self.short_records;
        r.short_trees = self.short_trees;
        r.catch_up_flush = self.catch_up_flush;
        r.markup_layers = self.markup_layers;
        r.object_templates = self.object_templates;
        r.plain_db_events = self.plain_db_events;
        r.plain_hot_writes = self.plain_hot_writes;
        r.raw_hot_writes = self.raw_hot_writes;
        r.graph_result_layout = self.graph_result_layout;
        r.graph_update = self.graph_update;
        r.exact_short_search = self.exact_short_search;
        r.bm25_pack = self.bm25_pack;
        r.float_planes = self.float_planes;
        r.tensor_cuts = self.tensor_cuts;
        r.float_deltas = self.float_deltas;
        r.object_contexts = self.object_contexts;
        r.content_contexts = self.content_contexts;
        r.sketch_bases = self.sketch_bases;
        r.frame_level = self.frame_level;
        r.graph_chunks = self.graph_chunks;
        r.net_chunk_policy = self.net_chunk_policy.clone();
        r.net_bounds = self.net_bounds.clone();
        r
    }

    /// Change `seed_scope`, dropping the seed index so the next write builds
    /// it for the new scope (E133: one handle serving goals in different
    /// folders).
    /// Seed entries the index holds now; 0 when none is built (E383).
    pub fn seed_index_entries(&self) -> usize {
        self.index.as_ref().map_or(0, |i| i.entries())
    }

    pub fn set_seed_scope(&mut self, scope: Option<Vec<Id>>) {
        self.seed_scope = scope;
        self.index = None;
        self.sketches = None;
    }

    pub(crate) fn reset_projections(&mut self) {
        self.index = None;
        self.chunk_index = None;
        self.sketches = None;
        *self.ledger.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.dict = OnceLock::new();
        *self.needed.lock().unwrap() = None;
        *self.cache.lock().unwrap() = Cache::default();
        *self.groups.lock().unwrap() = Default::default();
        *self.chunk_cache.lock().unwrap() = Default::default();
        *self.graph_ledger.lock().unwrap() = None;
    }

    /// Keep the needed set current after storing `encoded` (E129).
    pub(crate) fn note_needs(&mut self, encoded: &[u8]) {
        if let Some(set) = self.needed.lock().unwrap().as_mut() {
            set.add(encoded);
        }
    }

    /// Every recorded derivation of `id`.
    pub fn derivations(&self, id: &Id) -> Result<Vec<Derivation>, Error> {
        let records = {
            let l = self.ledger()?;
            if !l.lean {
                return Ok(l.by_output.get(id).cloned().unwrap_or_default());
            }
            l.records.get(id).cloned().unwrap_or_default()
        };
        self.read_derivations(&records)
    }

    /// E391: the derivations stored as `records`, read and decoded; a
    /// record deleted since (by gc) is left out.
    fn read_derivations(&self, records: &[Id]) -> Result<Vec<Derivation>, Error> {
        let mut out = Vec::with_capacity(records.len());
        for r in records {
            match self.get(r) {
                Ok(Object::Derivation(d)) => out.push(d),
                Ok(_) => return Err(Error::WrongKind(*r)),
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Call `f` with each output and its recorded derivations, in output
    /// order: from memory, or read record by record from a lean ledger.
    pub(crate) fn each_derivations(
        &self,
        mut f: impl FnMut(&Id, &[Derivation]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let records: Vec<(Id, Vec<Id>)> = {
            let l = self.ledger()?;
            if !l.lean {
                for (output, ds) in &l.by_output {
                    f(output, ds)?;
                }
                return Ok(());
            }
            l.records.iter().map(|(o, r)| (*o, r.clone())).collect()
        };
        for (output, rs) in records {
            let ds = self.read_derivations(&rs)?;
            if !ds.is_empty() {
                f(&output, &ds)?;
            }
        }
        Ok(())
    }

    /// Stored or derivable ids starting with `prefix`, without duplicates.
    pub(crate) fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        let mut out = self.store.ids_with_prefix(prefix)?;
        for id in self
            .ledger()?
            .outputs_from(Id::from_bytes(std::array::from_fn(|i| {
                prefix.get(i).copied().unwrap_or(0)
            })))
        {
            if !id.as_bytes().starts_with(prefix) {
                break;
            }
            if !out.contains(id) {
                out.push(*id);
            }
        }
        Ok(out)
    }

    /// True if `id` (a content id) is stored as bytes or has a derivation.
    pub fn has_content(&self, id: &Id) -> Result<bool, Error> {
        Ok(self.store.has(id) || self.ledger()?.has_output(id))
    }

    /// Write content in a plain encoding, or an object in its canonical
    /// encoding (stored in its smallest encoding, see `dict.rs`).
    pub(crate) fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        if self.store.has(&id) {
            return Ok(false);
        }
        let mut base = false;
        let stored = match object_tag(encoded) {
            // Trees and graph chunks are stored as content, so a new version
            // is derived from earlier ones (slices); see `dict.rs`. With
            // `direct_chunks` (E456), under their own id instead.
            Some(tag @ (b'T' | b'G')) => {
                self.index_hints()?;
                match self.direct_chunk(encoded)? {
                    Some((stored, whole)) => {
                        base = whole;
                        stored
                    }
                    None => {
                        let outer = std::mem::replace(&mut self.writing_object, true);
                        let put = self.put_content(encoded);
                        self.writing_object = outer;
                        let content = put?.id;
                        [&[tag.to_ascii_lowercase(), 2][..], content.as_bytes()].concat()
                    }
                }
            }
            Some(_) => self.encode_object(encoded),
            None => encoded.to_vec(),
        };
        let fresh = self.store.write(id, &stored)?;
        self.note_needs(&stored);
        if fresh {
            self.bytes_written += stored.len();
            if base {
                self.chunk_index_add(id, encoded);
            }
        }
        Ok(fresh)
    }

    /// Store content bytes under their id.
    pub(crate) fn materialize(
        &mut self,
        id: Id,
        encoded: &[u8],
        bytes: &[u8],
    ) -> Result<(), Error> {
        if self.write(id, encoded)? {
            if let Some(index) = &mut self.index {
                index.add(id, bytes);
            }
            // E460: a content stored plain may be a base; a frame names
            // its own base (`note_frame`).
            if let Some(sketches) = &mut self.sketches
                && !matches!(encoded.first(), Some(b'Q' | b'M' | b'S'))
                && let Some(s) = crate::sketch::sketch(bytes)
            {
                sketches.add(&s, id);
            }
        }
        Ok(())
    }

    /// Append a (verified) derivation to the ledger. Returns its object id.
    pub(crate) fn record(&mut self, d: Derivation) -> Result<Id, Error> {
        if let Some(a) = d.args.iter().find(|a| a.is_graph()) {
            return Err(crate::object::graph_not_content(a.id()));
        }
        let encoded = Object::Derivation(d.clone()).encode();
        let id = Id::of(&encoded);
        // Added even when another handle on the store wrote the same record
        // first (E296): it may not have added it to the shared ledger yet,
        // and this handle reads the output next. `insert` keeps one copy.
        self.write(id, &encoded)?;
        if let Some(ledger) = self
            .ledger
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            ledger.insert(d, id);
        }
        Ok(id)
    }

    /// Store a tree, commit or graph chunk (content goes through `put_content`).
    pub fn put(&mut self, obj: &Object) -> Result<Id, Error> {
        if !matches!(obj, Object::Tree(_) | Object::Commit(_) | Object::Graph(_)) {
            return Err(Error::WrongKind(obj.id()));
        }
        let encoded = obj.encode();
        Object::decode(&encoded)?; // only canonical objects are stored
        let id = Id::of(&encoded);
        self.write(id, &encoded)?;
        Ok(id)
    }

    /// Store an object in its canonical encoding as it is, so a reader can
    /// decode it from the store alone (E712): no dictionary, no derivation
    /// and so no ledger. A blob is stored as content (`Id::of_content`).
    pub(crate) fn put_plain(&mut self, obj: &Object) -> Result<Id, Error> {
        let encoded = obj.encode();
        let id = Id::of(&encoded);
        if self.store.write(id, &encoded)? {
            self.note_needs(&encoded);
            self.bytes_written += encoded.len();
        }
        Ok(id)
    }

    /// Read a tree, commit or derivation record, verifying its hash.
    pub fn get(&self, id: &Id) -> Result<Object, Error> {
        let encoded = self.read_object(id)?;
        if Id::of(&encoded) != *id {
            return Err(Error::Corrupt(*id));
        }
        match Object::decode(&encoded)? {
            Object::Blob(_) => Err(Error::WrongKind(*id)),
            obj => Ok(obj),
        }
    }

    /// Content stored as it is ("B", as `raw_hot_writes` stores it) read
    /// without hashing it (E683), for a caller that compares every byte it
    /// relies on with values it computes itself, so that bytes of another
    /// content can only make it fall back to a verified path. `None` when
    /// the content is not stored as it is (compressed by a cold pass or a
    /// repack, derived, or not here): read it with `read_content`.
    pub fn read_unhashed(&self, id: &Id) -> Result<Option<Vec<u8>>, Error> {
        match self.store.read(id) {
            Ok(mut encoded) if encoded.first() == Some(&b'B') => {
                encoded.remove(0);
                Ok(Some(encoded))
            }
            Ok(_) | Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn read_content(&self, id: &Id) -> Result<Vec<u8>, Error> {
        self.rebuild(
            id,
            &mut Cx {
                cached: self.read_cache > 0,
                ..Cx::default()
            },
        )
    }

    pub(crate) fn rebuild(&self, id: &Id, cx: &mut Cx) -> Result<Vec<u8>, Error> {
        if let Some(bytes) = cx.known.get(id) {
            return Ok(bytes.clone());
        }
        if cx.stack.len() >= STACK_GUARD || cx.stack.contains(id) {
            return Err(Error::Exec(format!(
                "{id}: derivation cycle or nesting too deep"
            )));
        }
        if let Some(bytes) = self.memo_get(id) {
            return self.remember(id, bytes, cx);
        }
        if cx.cached
            && let Some(bytes) = self.cache.lock().unwrap().map.get(id).cloned()
        {
            return self.remember(id, bytes, cx);
        }
        let mut err = Error::NotFound(*id);
        match self.store.read(id) {
            Ok(encoded) => match self.decode_plain(id, &encoded) {
                Ok(bytes)
                    if crate::dict::self_verified(&encoded) || Id::of_content(&bytes) == *id =>
                {
                    self.memo_put(id, &bytes, encoded.len());
                    self.cache_put(id, &bytes);
                    return self.remember(id, bytes, cx);
                }
                Ok(_) | Err(Error::Corrupt(_)) => err = Error::Corrupt(*id),
                Err(e) => return Err(e),
            },
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let mut derivations = self.derivations(id)?;
        if derivations.is_empty()
            && matches!(err, Error::NotFound(_))
            && self.refresh_ledger
            && !cx.refreshed
        {
            cx.refreshed = true;
            if self.ledger_refresh()? {
                // Another process may also have stored it since.
                if self.store.has(id) {
                    return self.rebuild(id, cx);
                }
                derivations = self.derivations(id)?;
            }
        }
        cx.stack.push(*id);
        for d in derivations {
            match self.eval(&d.func, &d.args, cx) {
                Ok(bytes) if Id::of_content(&bytes) == *id => {
                    cx.stack.pop();
                    self.cache_put(id, &bytes);
                    return self.remember(id, bytes, cx);
                }
                Ok(_) => err = Error::Corrupt(*id),
                Err(e) if matches!(err, Error::NotFound(_)) => err = e,
                Err(_) => {}
            }
        }
        cx.stack.pop();
        Err(err)
    }

    /// What `read_cache` keeps for `id`, if anything (E346).
    pub(crate) fn cache_get(&self, id: &Id) -> Option<Vec<u8>> {
        self.cache.lock().unwrap().map.get(id).cloned()
    }

    /// Keep checked content `bytes` of `id`, if `read_cache` is on. E346:
    /// also a graph chunk's checked encoding, under its object id.
    pub(crate) fn cache_put(&self, id: &Id, bytes: &[u8]) {
        let limit = self.read_cache;
        if limit == 0 || bytes.len() > limit {
            return;
        }
        let mut c = self.cache.lock().unwrap();
        if c.map.contains_key(id) {
            return;
        }
        while c.bytes + bytes.len() > limit {
            let Some(old) = c.order.pop_front() else {
                break;
            };
            if let Some(b) = c.map.remove(&old) {
                c.bytes -= b.len();
            }
        }
        c.bytes += bytes.len();
        c.order.push_back(*id);
        c.map.insert(*id, bytes.to_vec());
    }

    fn remember(&self, id: &Id, bytes: Vec<u8>, cx: &mut Cx) -> Result<Vec<u8>, Error> {
        cx.known.insert(*id, bytes.clone());
        Ok(bytes)
    }

    /// Evaluate `func(args)` over stored content.
    pub(crate) fn eval(&self, func: &Id, args: &[Arg], cx: &mut Cx) -> Result<Vec<u8>, Error> {
        let mut inputs = Vec::with_capacity(args.len());
        for arg in args {
            inputs.push(match *arg {
                Arg::Whole(id) => self.rebuild(&id, cx)?,
                // A range is cut from the rebuilt content in place: a slice
                // plan names its source once per range, and copying the whole
                // source for each was most of reading a release's archive
                // spliced from the one before (E109).
                Arg::Range { id, start, len } => {
                    if !cx.known.contains_key(&id) {
                        self.rebuild(&id, cx)?;
                    }
                    let bytes = cx.known.get(&id).ok_or(Error::NotFound(id))?;
                    select(bytes, start, len)
                        .ok_or(Error::Corrupt(id))?
                        .to_vec()
                }
                // A content function never reads a graph (E452).
                Arg::Graph(id) => return Err(crate::object::graph_not_content(id)),
            });
        }
        let module = if func::is_builtin(func) {
            None
        } else {
            Some(self.rebuild(func, cx)?)
        };
        let (out, work) = func::run(
            func,
            module.as_deref(),
            &inputs,
            self.deflate_memo.as_deref(),
        )?;
        cx.work += work;
        Ok(out)
    }
}

pub(crate) fn select(bytes: &[u8], start: u64, len: u64) -> Option<&[u8]> {
    let start = usize::try_from(start).ok()?;
    bytes.get(start..start.checked_add(usize::try_from(len).ok()?)?)
}

#[cfg(test)]
mod lost_drops_tests {
    use super::*;
    use crate::MemStore;

    #[test]
    fn lost_drops_names_a_dropped_copy_another_writer_still_needs() {
        let mut repo = Repo::new(MemStore::default());
        repo.needed_index = true;
        let gone = Id::of_content(b"a template page");
        let unnamed = Id::of_content(b"a page nothing names");
        repo.dropped.lock().unwrap().extend([gone, unnamed]);
        // Nothing names either: nothing was lost.
        assert!(repo.lost_drops().unwrap().is_empty());
        // Another writer stores a "Q" encoding whose context is `gone`.
        let mut q = vec![b'Q'];
        q.extend_from_slice(gone.as_bytes());
        q.extend_from_slice(b"frame");
        repo.store.write(Id::of(&q), &q).unwrap();
        assert_eq!(repo.lost_drops().unwrap(), vec![gone]);
        // Stored again, it is not lost.
        repo.store.write(gone, b"\0a template page").unwrap();
        assert!(repo.lost_drops().unwrap().is_empty());
    }
}
