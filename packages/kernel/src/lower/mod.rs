//! General lowering of pure ikam subgraphs to MLIR (E468).
//!
//! A pure subgraph is written as an [`ir::OpGraph`]: a small vocabulary of
//! elementwise, compare, select, reduce, gather and slice ops over named
//! inputs. The graph is itself an ikam artifact ([`ir::OpGraph::spec`]
//! stores it as graph nodes, and [`ir::OpGraph::id`] is a hash of its
//! content), so a stored subgraph can be lowered by any reader.
//!
//! - [`eval`] runs a graph in the reference order: the bits every lowering
//!   must give.
//! - [`emit`] writes the graph as one MLIR function, fusing per row where it
//!   can.
//! - `jit` (Linux and macOS) finds MLIR's tools at run time, compiles the
//!   function to a shared object and calls it. Nothing here links MLIR: the
//!   kernel stays Rust-only, and a host without the tools simply gets no
//!   compiled kernel.
//! - `embed` (with the `embed` feature) lowers runs of embed-graph stages,
//!   behind [`crate::embed_graph::EmbedGraph::set_lowering`], which is off by
//!   default.

use std::fmt;

pub mod chains;
#[cfg(feature = "embed")]
pub mod embed;
pub mod emit;
pub mod eval;
pub mod ir;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub mod jit;

pub use ir::{Bin, Cmp, DType, Dim, NodeId, Op, OpGraph, Red, Un};

/// Why a graph could not be built, lowered, compiled or run.
#[derive(Debug)]
pub enum LowerError {
    /// The graph is not well formed (a bad name, an unknown op, a cycle).
    Invalid(String),
    /// The graph is well formed, but this lowering does not handle it.
    Unsupported(String),
    /// Operand shapes or types don't fit, at build or at run time.
    Shape(String),
    /// An MLIR or LLVM tool is missing or failed.
    Tool(String),
    Io(std::io::Error),
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LowerError::Invalid(m) => write!(f, "invalid op graph: {m}"),
            LowerError::Unsupported(m) => write!(f, "not lowered: {m}"),
            LowerError::Shape(m) => write!(f, "shape: {m}"),
            LowerError::Tool(m) => write!(f, "mlir tools: {m}"),
            LowerError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for LowerError {}

impl From<std::io::Error> for LowerError {
    fn from(e: std::io::Error) -> Self {
        LowerError::Io(e)
    }
}
