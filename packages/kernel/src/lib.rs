//! IKAM kernel: a content-addressed store whose files are guaranteed to
//! reconstruct byte-for-byte, with data-driven dedup, git-like versioning,
//! and a ledger of verified derivations that is at once storage, provenance
//! and the object graph.
//! See docs/plans/2026-10-02-rust-kernel.md for the layer laws.

mod abbrev;
pub mod answers;
pub mod artifacts;
pub mod backends;
pub mod backup;
pub mod bm25;
pub mod clusters;
pub mod config;
pub mod rabitq;
mod chunk_delta;
mod chunk_refs;
mod claims;
mod codec;
pub mod colblock;
pub mod rowpack;
pub mod colstats;
mod coldpass;
mod container;
mod db;
mod dict;
pub mod drafts;
#[cfg(feature = "embed")]
pub mod embed;
#[cfg(feature = "embed")]
pub mod embed_graph;
/// E466: embedding tables stored as graphs of fragments (opt-in).
#[cfg(feature = "embed")]
pub mod embed_table;
pub mod embeds;
pub mod filters;
mod exec;
mod fragment;
pub mod func;
pub mod fusion;
mod grant;
mod graph;
mod graph_fast;
mod group;
mod history;
pub mod hnsw;
pub mod hot;
mod id;
mod ingest;
pub mod integrate;
pub mod ir;
pub mod join;
pub mod joinkeys;
mod library;
pub mod lineage;
#[cfg(feature = "lower")]
pub mod lower;
mod markup;
pub mod matcher;
pub mod merge;
pub mod net;
mod object;
mod pdftext;
pub mod planes;
pub mod planner;
mod range;
mod repack;
mod repo;
pub mod rotq;
pub mod sampler;
mod search;
pub mod semantic;
/// E952: secrets sealed in the age format (opt-in).
#[cfg(feature = "secrets")]
pub mod secret;
pub mod share;
pub mod sketch;
pub mod snapshot;
pub mod spec;
pub mod stem;
pub mod step;
pub mod stepcache;
mod store;
pub mod sum_order;
pub mod temperature;
mod template;
pub mod tensors;
pub mod train;
pub mod vectors;
pub mod views;
mod wasm;
pub mod worktree;

pub use chunk_refs::DirectChunks;
pub use coldpass::{COLD_PASS_REF, ColdPass, ColdPassOpts};
pub use container::expand;
pub use db::{Counts, Db, Event, Op, prefix_end};
pub use dict::decode_cost;
pub use fragment::{FragmentIndex, blocks};
pub use grant::{Denied, FileGrant, FragmentGrant, Grant, Sections, windows_around};
pub use graph::compute as graph_compute;
pub use graph::{ChunkSizes, Keys};
pub use graph_fast::Leaf;
pub use graph::derive as graph_derive;
pub use graph::wasm_read as graph_wasm;
pub use id::Id;
pub use object::{
    Arg, Check, Claim, Commit, Derivation, Edge, Graph, GraphDerivation, Kind, Node, Object, Run,
    Target, TreeEntry, node_key,
};
pub use range::ReadSession;
pub use repack::Repacked;
pub use repo::{DEFAULT_READ_WEIGHT, Form, Put, Repo};
pub use search::{SEARCH_REF, SearchIndex};
pub use store::{FsStore, MemStore, Overlay, SharedStore, Store};
pub use worktree::Edit;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("object {0} not found")]
    NotFound(Id),
    #[error("object {0} does not match its id")]
    Corrupt(Id),
    #[error("object {0} has the wrong kind for this operation")]
    WrongKind(Id),
    #[error("decode error: {0}")]
    Decode(&'static str),
    #[error("invalid name: {0:?}")]
    InvalidName(String),
    #[error("execution failed: {0}")]
    Exec(String),
    #[error("idempotency key {0:?} is already logged with a different event")]
    IdempotencyConflict(String),
    #[error("ref {0} moved or is locked; retry")]
    RefConflict(String),
    #[error("spec: {0}")]
    Spec(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
