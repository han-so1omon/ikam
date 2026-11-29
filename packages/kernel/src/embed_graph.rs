//! E464: embedders as graphs of stages, so any embedder is built from the
//! same few node kinds instead of being one hard-coded type (E387's
//! `Embedder` is a BERT with CLS pooling). Off by default: built only with
//! the `embed` feature, and nothing embeds unless a caller builds a graph.
//!
//! An embedder is a chain of [`Stage`]s, each a node of a graph: a batch of
//! texts goes in at the first, one vector a text comes out of the last.
//! The kinds the kernel knows, each with its parameters as text:
//!
//! - `tokenize`: texts to token ids and a mask, from a `tokenizer.json`
//!   (truncated to `max_tokens`, a batch padded to its longest text).
//! - `lookup`: token ids to one row each of an embedding table, optionally
//!   with position and token-type tables and a layer norm (BERT's input
//!   embeddings).
//! - `bert-encoder`: candle's BERT layers over the states, masked (a
//!   candle-backed layer; any other candle layer is a [`Stage`] too).
//! - `pool`: one vector a text, by `mean`, `cls` (first token) or `max`
//!   over the unmasked tokens; a mean may name the `order` of its sums
//!   (E469, [`SumOrder`]).
//! - `truncate`: the first `dims` numbers (Matryoshka truncation).
//! - `l2`: unit length (a zero vector stays zero), with an `order` too.
//!
//! WordLlama is `tokenize, lookup, pool mean, [truncate], l2`, its sums in
//! the f64 order unless set otherwise ([`WordLlamaOptions::order`]); E387's BERT
//! is the same shape with one more node: `tokenize, lookup (with positions,
//! types and norm), bert-encoder, pool cls, l2`.
//!
//! The id. A stage's id is a BLAKE3 of the id of the stage before it, its
//! kind and its parameters (weights and tokenizers by their BLAKE3), so an
//! embedder's id is a hash chain over its whole graph: changing any node,
//! any parameter, any weight or the order of the nodes gives another id,
//! and vectors from different embedders are never mixed (E387's guarantee,
//! for any graph). One exception, the owner's choice: a graph that is
//! exactly E387's BERT (as [`bert_spec`] gives it for its folder, built by
//! [`EmbedGraph::from_spec`]) reports E387's `Embedder::id`, computed as
//! E387 computes it, because its vectors are bit-equal to
//! `Embedder::embed`; so vectors E387 stored serve the graph. Every other
//! graph keeps its chain id, which can never be an E387 id: the chain
//! hashes under its own prefix (`ikam-embed-graph/1`), E387 under
//! `ikam-embed/1 cls-l2`. Every prefix of the chain has its own id, which
//! is what lets [`crate::Repo::embed_corpus`] keep and share a stage's
//! output (pooled vectors before a truncation, for example). The id does
//! not depend on how the graph is stored.
//!
//! A graph is stored as an ikam graph ([`EmbedGraph::spec`]): node `NN
//! kind`, its parameters inline, an edge `in` to the node before. Built-in
//! graphs are made from their spec ([`EmbedGraph::from_spec`]), which reads
//! the files a spec names from a model folder and checks each against its
//! pinned BLAKE3, so a spec read back from a store builds the same embedder
//! or refuses. Weights are never bundled or downloaded here.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use candle_core::{DType, Device, IndexOp, Module, Tensor};
use candle_nn::{Embedding, LayerNorm, VarBuilder};
use candle_transformers::models::bert::{BertEncoder, Config};
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

use crate::embed::{BGE_QUERY_PREFIX, EmbedError};
pub use crate::sum_order::SumOrder;
use crate::embed_table::Rows;
use crate::{Edge, Id, Node, Target, node_key};

/// What the id chain starts from.
const ID_ROOT: &[u8] = b"ikam-embed-graph/1\0";

/// A batch of token ids, `[n, len]` each, padded to the longest and masked.
#[derive(Clone, Debug)]
pub struct Tokens {
    pub ids: Tensor,
    pub types: Tensor,
    /// 1 for a token, 0 for padding (u32).
    pub mask: Tensor,
}

/// What flows along an edge: a batch at one stage.
#[derive(Clone, Debug)]
pub enum Value {
    Texts(Vec<String>),
    Tokens(Tokens),
    /// One state a token, `[n, len, d]`, with the tokens (for the mask).
    States {
        x: Tensor,
        tokens: Tokens,
    },
    /// One vector a text, `[n, d]`.
    Vectors(Tensor),
}

impl Value {
    fn name(&self) -> &'static str {
        match self {
            Value::Texts(_) => "texts",
            Value::Tokens(_) => "tokens",
            Value::States { .. } => "states",
            Value::Vectors(_) => "vectors",
        }
    }
}

/// The kind of value a stage takes or gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Texts,
    Tokens,
    States,
    Vectors,
}

/// A node of an embedder graph. The kernel's kinds are below; a caller can
/// add its own (another candle layer, a projection), as long as `params`
/// names everything that decides its output, weights by their hash.
pub trait Stage: Send + Sync {
    /// The kind, as the graph records it.
    fn kind(&self) -> &str;
    /// `key=value` lines (sorted) for everything else that decides the
    /// output; weights and tokenizers by their BLAKE3.
    fn params(&self) -> String;
    /// What it takes and gives.
    fn flow(&self) -> (Flow, Flow);
    /// The width of vectors or states it gives, from the width it takes.
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError>;
    fn run(&self, v: Value) -> Result<Value, EmbedError>;
    /// E468: add this stage to a lowered segment (its ops on the segment's
    /// current value), if it can be lowered with the same bits as `run`.
    /// False (the default) leaves it to `run`.
    #[cfg(feature = "lower")]
    fn lower(&self, _seg: &mut crate::lower::embed::Segment) -> bool {
        false
    }
    /// Stored objects its parameters name (E466: a table's root), linked
    /// from the spec so gc keeps them while the spec is kept.
    fn links(&self) -> Vec<Id> {
        Vec::new()
    }
}

fn bad(msg: impl Into<String>) -> EmbedError {
    EmbedError::Config(msg.into())
}

fn wrong(stage: &str, v: &Value) -> EmbedError {
    bad(format!("{stage}: got {}", v.name()))
}

fn params_text(kv: &[(&str, String)]) -> String {
    let mut kv: Vec<_> = kv.iter().map(|(k, v)| format!("{k}={v}")).collect();
    kv.sort();
    kv.join("\n")
}

fn parse_params(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// ---------------------------------------------------------------- stages

/// `tokenize`: texts to tokens.
pub struct Tokenize {
    tokenizer: Tokenizer,
    file: String,
    hash: String,
    max_tokens: usize,
    special: bool,
}

impl Tokenize {
    /// From a `tokenizer.json`'s bytes. `special`: add the tokenizer's
    /// special tokens (BERT's CLS and SEP).
    pub fn new(
        file: &str,
        bytes: &[u8],
        max_tokens: usize,
        special: bool,
    ) -> Result<Self, EmbedError> {
        let mut tokenizer =
            Tokenizer::from_bytes(bytes).map_err(|e| EmbedError::Tokenizer(e.to_string()))?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: max_tokens,
                ..Default::default()
            }))
            .map_err(|e| EmbedError::Tokenizer(e.to_string()))?;
        tokenizer.with_padding(Some(PaddingParams::default()));
        Ok(Tokenize {
            tokenizer,
            file: file.into(),
            hash: blake3::hash(bytes).to_hex().to_string(),
            max_tokens,
            special,
        })
    }

    /// Token ids of one text, unpadded (for direct implementations).
    pub fn ids(&self, text: &str) -> Result<Vec<u32>, EmbedError> {
        let enc = self
            .tokenizer
            .encode(text, self.special)
            .map_err(|e| EmbedError::Tokenizer(e.to_string()))?;
        Ok(enc.get_ids().to_vec())
    }
}

impl Stage for Tokenize {
    fn kind(&self) -> &str {
        "tokenize"
    }
    fn params(&self) -> String {
        params_text(&[
            ("file", self.file.clone()),
            ("blake3", self.hash.clone()),
            ("max_tokens", self.max_tokens.to_string()),
            ("special", (self.special as u8).to_string()),
        ])
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::Texts, Flow::Tokens)
    }
    fn width(&self, _: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(None)
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::Texts(texts) = v else {
            return Err(wrong("tokenize", &v));
        };
        let enc = self
            .tokenizer
            .encode_batch(texts.iter().map(String::as_str).collect(), self.special)
            .map_err(|e| EmbedError::Tokenizer(e.to_string()))?;
        let n = enc.len();
        // A batch of empty texts still has one (masked) position.
        let len = enc.first().map_or(0, |e| e.get_ids().len()).max(1);
        let flat = |f: &dyn Fn(&tokenizers::Encoding) -> &[u32]| -> Vec<u32> {
            let mut out = Vec::with_capacity(n * len);
            for e in &enc {
                let s = f(e);
                out.extend_from_slice(s);
                out.resize(out.len() + len - s.len(), 0);
            }
            out
        };
        let dev = Device::Cpu;
        Ok(Value::Tokens(Tokens {
            ids: Tensor::from_vec(flat(&|e| e.get_ids()), (n, len), &dev)?,
            types: Tensor::from_vec(flat(&|e| e.get_type_ids()), (n, len), &dev)?,
            mask: Tensor::from_vec(flat(&|e| e.get_attention_mask()), (n, len), &dev)?,
        }))
    }
}

/// What gives a stored table's rows (E466), from its root and its `cols`.
pub type Tables<'a> = dyn FnMut(&Id, Option<usize>) -> Result<Table, EmbedError> + 'a;

/// Where a `lookup` stage's rows come from.
pub enum Table {
    /// The whole table in memory (a weight file's, or a stored table read
    /// in full: E466).
    Tensor(Tensor),
    /// Rows read on demand (E466: a stored table's pieces).
    Rows(Box<dyn Rows>),
}

/// `lookup`: a row of a table for each token; with BERT's extras, plus a
/// position row and a token-type row, then a layer norm.
pub struct Lookup {
    word: Table,
    links: Vec<Id>,
    position: Option<Embedding>,
    types: Option<Embedding>,
    norm: Option<LayerNorm>,
    rows: usize,
    dims: usize,
    params: String,
}

impl Lookup {
    /// A plain table, `[rows, dims]`.
    pub fn table(table: Tensor, params: String) -> Result<Self, EmbedError> {
        Self::from_table(Table::Tensor(table), params, Vec::new())
    }

    /// A plain table from either source; `links`: what its parameters name.
    pub fn from_table(table: Table, params: String, links: Vec<Id>) -> Result<Self, EmbedError> {
        let (rows, dims) = match &table {
            Table::Tensor(t) => t.dims2()?,
            Table::Rows(r) => (r.rows(), r.cols()),
        };
        Ok(Lookup {
            word: table,
            links,
            position: None,
            types: None,
            norm: None,
            rows,
            dims,
            params,
        })
    }

    /// The table when it is in memory, for direct implementations.
    pub fn word_table(&self) -> Option<&Tensor> {
        match &self.word {
            Table::Tensor(t) => Some(t),
            Table::Rows(_) => None,
        }
    }
}

impl Stage for Lookup {
    fn kind(&self) -> &str {
        "lookup"
    }
    fn params(&self) -> String {
        self.params.clone()
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::Tokens, Flow::States)
    }
    fn width(&self, _: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(Some(self.dims))
    }
    fn links(&self) -> Vec<Id> {
        self.links.clone()
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::Tokens(t) = v else {
            return Err(wrong("lookup", &v));
        };
        let max = t.ids.max_all()?.to_scalar::<u32>()? as usize;
        if max >= self.rows {
            return Err(bad(format!("lookup: token {max} of {} rows", self.rows)));
        }
        // As candle's BertEmbeddings: word + type, + position, norm.
        let mut x = match &self.word {
            Table::Tensor(table) => Embedding::new(table.clone(), self.dims).forward(&t.ids)?,
            Table::Rows(r) => {
                let (n, len) = t.ids.dims2()?;
                let ids: Vec<u32> = t.ids.flatten_all()?.to_vec1()?;
                Tensor::from_vec(r.gather(&ids)?, (n, len, self.dims), &Device::Cpu)?
            }
        };
        if let Some(ty) = &self.types {
            x = (&x + ty.forward(&t.types)?)?;
        }
        if let Some(p) = &self.position {
            let len = t.ids.dims2()?.1;
            let pos = Tensor::new(&(0..len as u32).collect::<Vec<_>>()[..], &Device::Cpu)?;
            x = x.broadcast_add(&p.forward(&pos)?)?;
        }
        if let Some(n) = &self.norm {
            x = n.forward(&x)?;
        }
        Ok(Value::States { x, tokens: t })
    }
    /// A plain table held whole only: a gather of its rows.
    #[cfg(feature = "lower")]
    fn lower(&self, seg: &mut crate::lower::embed::Segment) -> bool {
        if self.position.is_some() || self.types.is_some() || self.norm.is_some() {
            return false;
        }
        // E466's rows read on demand stay with `run`.
        match &self.word {
            Table::Tensor(table) => seg.lookup(table),
            Table::Rows(_) => false,
        }
    }
}

/// `bert-encoder`: candle's BERT layers, masked as candle's `BertModel`
/// masks them.
pub struct BertLayers {
    encoder: BertEncoder,
    dims: usize,
    params: String,
}

impl Stage for BertLayers {
    fn kind(&self) -> &str {
        "bert-encoder"
    }
    fn params(&self) -> String {
        self.params.clone()
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::States, Flow::States)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        match input == Some(self.dims) {
            true => Ok(input),
            false => Err(bad(format!(
                "bert-encoder: {} wide, given {input:?}",
                self.dims
            ))),
        }
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::States { x, tokens } = v else {
            return Err(wrong("bert-encoder", &v));
        };
        let m = tokens
            .mask
            .to_dtype(x.dtype())?
            .unsqueeze(1)?
            .unsqueeze(1)?;
        let ext = (m.ones_like()? - &m)?.broadcast_mul(&Tensor::try_from(f32::MIN)?)?;
        let x = self.encoder.forward(&x, &ext)?;
        Ok(Value::States { x, tokens })
    }
}

/// How `pool` makes one vector of a text's token states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pooling {
    /// The mean over unmasked tokens (a text with none: zeros).
    Mean,
    /// The first token's state.
    Cls,
    /// The largest value over unmasked tokens, each dimension (none: zeros).
    Max,
}

impl Pooling {
    pub fn name(self) -> &'static str {
        match self {
            Pooling::Mean => "mean",
            Pooling::Cls => "cls",
            Pooling::Max => "max",
        }
    }
    fn parse(s: &str) -> Result<Self, EmbedError> {
        match s {
            "mean" => Ok(Pooling::Mean),
            "cls" => Ok(Pooling::Cls),
            "max" => Ok(Pooling::Max),
            s => Err(bad(format!("pool: unknown {s:?}"))),
        }
    }
}

/// `pool`.
pub struct Pool(pub Pooling);

impl Stage for Pool {
    fn kind(&self) -> &str {
        "pool"
    }
    fn params(&self) -> String {
        params_text(&[("by", self.0.name().into())])
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::States, Flow::Vectors)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(input)
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::States { x, tokens } = v else {
            return Err(wrong("pool", &v));
        };
        let m = tokens.mask.to_dtype(x.dtype())?.unsqueeze(2)?;
        let count = m.sum(1)?;
        let has = count.gt(0.0)?.to_dtype(x.dtype())?;
        let out = match self.0 {
            Pooling::Cls => x.i((.., 0))?,
            // The masked sum as a batched product (`[n,1,len] x [n,len,d]`):
            // one gemm, where a strided sum over tokens is several times
            // slower in candle.
            Pooling::Mean => m
                .transpose(1, 2)?
                .contiguous()?
                .matmul(&x.contiguous()?)?
                .squeeze(1)?
                .broadcast_div(&count.maximum(1.0)?)?,
            Pooling::Max => {
                let low = x.ones_like()?.affine(0.0, f32::MIN as f64)?;
                let keep = m.broadcast_as(x.shape())?.gt(0.0)?;
                keep.where_cond(&x, &low)?.max(1)?.broadcast_mul(&has)?
            }
        };
        Ok(Value::Vectors(out.contiguous()?))
    }
}

/// `truncate`: the first `dims` numbers of each vector (Matryoshka).
pub struct Truncate(pub usize);

impl Stage for Truncate {
    fn kind(&self) -> &str {
        "truncate"
    }
    fn params(&self) -> String {
        params_text(&[("dims", self.0.to_string())])
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::Vectors, Flow::Vectors)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        match input {
            Some(d) if self.0 >= 1 && self.0 <= d => Ok(Some(self.0)),
            _ => Err(bad(format!("truncate: {} of {input:?}", self.0))),
        }
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::Vectors(x) = v else {
            return Err(wrong("truncate", &v));
        };
        Ok(Value::Vectors(x.narrow(1, 0, self.0)?.contiguous()?))
    }
    #[cfg(feature = "lower")]
    fn lower(&self, seg: &mut crate::lower::embed::Segment) -> bool {
        seg.truncate(self.0)
    }
}

/// `l2`: unit length.
pub struct L2;

impl Stage for L2 {
    fn kind(&self) -> &str {
        "l2"
    }
    fn params(&self) -> String {
        String::new()
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::Vectors, Flow::Vectors)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(input)
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::Vectors(x) = v else {
            return Err(wrong("l2", &v));
        };
        let norm = x.sqr()?.sum_keepdim(1)?.sqrt()?;
        // A zero vector stays zero (no NaN); others as E387 divides them.
        let safe = norm.maximum(f32::MIN_POSITIVE as f64)?;
        Ok(Value::Vectors(x.broadcast_div(&safe)?))
    }
}

/// Call `f` with a tensor's values as f32, row-major: borrowed when it is a
/// contiguous f32 tensor on the CPU, else converted.
pub(crate) fn with_f32<R>(t: &Tensor, f: impl FnOnce(&[f32]) -> R) -> Result<R, EmbedError> {
    {
        let (s, l) = t.storage_and_layout();
        if let (candle_core::Storage::Cpu(candle_core::CpuStorage::F32(v)), Some((a, b))) =
            (&*s, l.contiguous_offsets())
        {
            return Ok(f(&v[a..b]));
        }
    }
    let v = t.to_dtype(DType::F32)?.flatten_all()?.to_vec1::<f32>()?;
    Ok(f(&v))
}

/// E468, E469: `pool` by mean with its sum in a fixed order
/// ([`SumOrder`]): each text's tokens added in that order (a masked token
/// counts as `+0.0`), divided by their count (at least 1). [`Pool`]'s mean
/// is a batched matrix product, whose order is the library's; this one's is
/// fixed, so a kernel lowered from it ([`crate::lower`]) gives the same
/// bits. `OrderedMean(SumOrder::Sequential)` is E464's plain loop.
/// Parameters `by=mean`, `order=<name>`.
pub struct OrderedMean(pub SumOrder);

impl Stage for OrderedMean {
    fn kind(&self) -> &str {
        "pool"
    }
    fn params(&self) -> String {
        params_text(&[("by", "mean".into()), ("order", self.0.name().into())])
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::States, Flow::Vectors)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(input)
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::States { x, tokens } = v else {
            return Err(wrong("pool", &v));
        };
        let (n, len, d) = x.dims3()?;
        let mask = tokens.mask.flatten_all()?.to_vec1::<u32>()?;
        if mask.len() != n * len {
            return Err(bad("pool: mask and states differ"));
        }
        let q = self.0;
        let out = with_f32(&x, |x| {
            let mut out = vec![0f32; n * d];
            for (i, v) in out.chunks_mut(d.max(1)).enumerate().take(n) {
                let row = |j: usize| (mask[i * len + j] != 0).then(|| &x[(i * len + j) * d..][..d]);
                q.sum_rows(len, row, v);
                let count = (0..len).filter(|&j| mask[i * len + j] != 0).count() as f32;
                let c = if count > 1.0 { count } else { 1.0 };
                v.iter_mut().for_each(|a| *a /= c);
            }
            out
        })?;
        Ok(Value::Vectors(Tensor::from_vec(out, (n, d), &Device::Cpu)?))
    }
    #[cfg(feature = "lower")]
    fn lower(&self, seg: &mut crate::lower::embed::Segment) -> bool {
        seg.mean(self.0)
    }
}

/// E468, E469: `l2` with its sum of squares in a fixed order
/// ([`SumOrder`]), a square root, and each number divided by it when it
/// is above zero (a zero vector stays as it is). Parameters `order=<name>`.
pub struct OrderedL2(pub SumOrder);

impl Stage for OrderedL2 {
    fn kind(&self) -> &str {
        "l2"
    }
    fn params(&self) -> String {
        params_text(&[("order", self.0.name().into())])
    }
    fn flow(&self) -> (Flow, Flow) {
        (Flow::Vectors, Flow::Vectors)
    }
    fn width(&self, input: Option<usize>) -> Result<Option<usize>, EmbedError> {
        Ok(input)
    }
    fn run(&self, v: Value) -> Result<Value, EmbedError> {
        let Value::Vectors(x) = v else {
            return Err(wrong("l2", &v));
        };
        let (n, d) = x.dims2()?;
        let q = self.0;
        let out = with_f32(&x, |x| {
            let mut out = x.to_vec();
            for v in out.chunks_mut(d.max(1)).take(n) {
                let norm = q.sum(v.len(), |k| v[k] * v[k]).sqrt();
                if norm > 0.0 {
                    v.iter_mut().for_each(|x| *x /= norm);
                }
            }
            out
        })?;
        Ok(Value::Vectors(Tensor::from_vec(out, (n, d), &Device::Cpu)?))
    }
    #[cfg(feature = "lower")]
    fn lower(&self, seg: &mut crate::lower::embed::Segment) -> bool {
        seg.l2(self.0)
    }
}

/// A spec with its `pool` by mean and its `l2` in the plain loop's order
/// ([`OrderedMean`], [`OrderedL2`]): another embedder (another id), whose
/// vectors are E464's plain loop's, bit for bit, and which can be lowered.
pub fn sequential(spec: &[Node]) -> Vec<Node> {
    with_order(spec, SumOrder::Sequential)
}

/// A spec with its `pool` by mean and its `l2` (default or ordered) in
/// order `q` (E469): another embedder, another id.
pub fn with_order(spec: &[Node], q: SumOrder) -> Vec<Node> {
    spec.iter()
        .map(|n| {
            let kind = n.label.split_once(' ').map(|x| x.1).unwrap_or_default();
            let text = match &n.target {
                Target::Inline(b) => std::str::from_utf8(b).unwrap_or_default(),
                _ => "",
            };
            let mean = text == Pool(Pooling::Mean).params()
                || SumOrder::ALL
                    .iter()
                    .any(|&o| text == OrderedMean(o).params());
            let l2 =
                text == L2.params() || SumOrder::ALL.iter().any(|&o| text == OrderedL2(o).params());
            let seq = match kind {
                "pool" if mean => OrderedMean(q).params(),
                "l2" if l2 => OrderedL2(q).params(),
                _ => return n.clone(),
            };
            Node {
                label: n.label.clone(),
                target: Target::Inline(seq.into_bytes()),
                edges: n.edges.clone(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------- graphs

/// An embedder: a chain of stages from texts to vectors.
pub struct EmbedGraph {
    stages: Vec<Box<dyn Stage>>,
    /// `ids[i]`: the id of the graph's first `i` stages (`ids[0]` is the
    /// empty chain).
    ids: Vec<String>,
    widths: Vec<Option<usize>>,
    /// E468: compiled kernels for lowerable runs of stages (None: off).
    #[cfg(all(feature = "lower", any(target_os = "linux", target_vendor = "apple")))]
    lowering: Option<crate::lower::embed::Lowering>,
}

fn chain(prev: &str, kind: &str, params: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(ID_ROOT);
    h.update(prev.as_bytes());
    for part in [kind.as_bytes(), params.as_bytes()] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex().to_string()
}

impl EmbedGraph {
    /// A graph of `stages`, checked: texts in at the first, vectors out of
    /// the last, each stage taking what the one before gives.
    pub fn new(stages: Vec<Box<dyn Stage>>) -> Result<Self, EmbedError> {
        let mut ids = vec![blake3::hash(ID_ROOT).to_hex().to_string()];
        let mut widths = Vec::with_capacity(stages.len());
        let (mut flow, mut width) = (Flow::Texts, None);
        for s in &stages {
            let (takes, gives) = s.flow();
            if takes != flow {
                return Err(bad(format!("{} takes {takes:?}, given {flow:?}", s.kind())));
            }
            width = s.width(width)?;
            flow = gives;
            widths.push(width);
            ids.push(chain(ids.last().unwrap(), s.kind(), &s.params()));
        }
        if flow != Flow::Vectors {
            return Err(bad(format!("an embedder ends in vectors, not {flow:?}")));
        }
        Ok(EmbedGraph {
            stages,
            ids,
            widths,
            #[cfg(all(feature = "lower", any(target_os = "linux", target_vendor = "apple")))]
            lowering: None,
        })
    }

    /// The id stored vectors are kept under (hex): the id chain's last, or,
    /// for exactly E387's BERT built by [`Self::from_spec`], E387's
    /// `Embedder::id` (its vectors are bit-equal).
    pub fn id(&self) -> &str {
        self.ids.last().unwrap()
    }

    /// The id of the first `n` stages (of all of them: [`Self::id`]).
    pub fn prefix_id(&self, n: usize) -> &str {
        &self.ids[n]
    }

    pub fn dims(&self) -> usize {
        self.widths.last().copied().flatten().unwrap_or(0)
    }

    pub fn stages(&self) -> &[Box<dyn Stage>] {
        &self.stages
    }

    /// The width of the vectors after the first `n` stages, if vectors.
    pub fn width_after(&self, n: usize) -> Option<usize> {
        let s = self.stages.get(n.checked_sub(1)?)?;
        (s.flow().1 == Flow::Vectors)
            .then_some(self.widths[n - 1])
            .flatten()
    }

    /// Where a `pool` stage ends (vectors from then on), if there is one.
    pub fn pooled_at(&self) -> Option<usize> {
        self.stages
            .iter()
            .position(|s| s.kind() == "pool")
            .map(|i| i + 1)
    }

    /// The graph as ikam graph nodes (first `n` stages): `NN kind`, the
    /// parameters inline, an edge `in` to the node before.
    pub fn spec_prefix(&self, n: usize) -> Vec<Node> {
        let label = |i: usize, s: &dyn Stage| format!("{i:02} {}", s.kind());
        let mut out = Vec::with_capacity(n);
        for (i, s) in self.stages[..n].iter().enumerate() {
            let edges = match i {
                0 => Vec::new(),
                _ => vec![Edge {
                    to: node_key(&label(i - 1, self.stages[i - 1].as_ref())),
                    label: "in".into(),
                }],
            };
            out.push(Node {
                label: label(i, s.as_ref()),
                target: Target::Inline(s.params().into_bytes()),
                edges,
            });
            out.extend(link_nodes(&label(i, s.as_ref()), &s.links()));
        }
        out
    }

    pub fn spec(&self) -> Vec<Node> {
        self.spec_prefix(self.stages.len())
    }

    /// Run stages `from..to` on a batch: each stage's `run`, or, with
    /// lowering on ([`Self::set_lowering`]), a compiled kernel for each run
    /// of stages that lowers (the same bits, checked on its first batch).
    pub fn run_range(&self, from: usize, to: usize, v: Value) -> Result<Value, EmbedError> {
        #[cfg(all(feature = "lower", any(target_os = "linux", target_vendor = "apple")))]
        if let Some(l) = &self.lowering {
            return l.run(self, from, to, v);
        }
        self.run_stages(from, to, v)
    }

    /// Run stages `from..to` with their own `run`.
    pub fn run_stages(&self, from: usize, to: usize, mut v: Value) -> Result<Value, EmbedError> {
        for s in &self.stages[from..to] {
            v = s.run(v)?;
        }
        Ok(v)
    }

    /// E468: run lowerable stages as compiled kernels (None: off, the
    /// default). Ids do not change: a lowered run gives the stages' bits,
    /// so the vectors share every memo and store.
    #[cfg(all(feature = "lower", any(target_os = "linux", target_vendor = "apple")))]
    pub fn set_lowering(&mut self, lowering: Option<crate::lower::embed::Lowering>) {
        self.lowering = lowering;
    }

    /// What lowering did so far, when it is on.
    #[cfg(all(feature = "lower", any(target_os = "linux", target_vendor = "apple")))]
    pub fn lowering(&self) -> Option<&crate::lower::embed::Lowering> {
        self.lowering.as_ref()
    }

    /// The width after the first `n` stages (states or vectors).
    pub fn width_at(&self, n: usize) -> Option<usize> {
        n.checked_sub(1)
            .and_then(|i| self.widths.get(i).copied().flatten())
    }

    /// One vector a text, in batches of `batch` texts (0: one batch).
    pub fn embed(&self, texts: &[&str], batch: usize) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.embed_upto(self.stages.len(), texts, batch)
    }

    /// The vectors after the first `n` stages (which must give vectors).
    pub fn embed_upto(
        &self,
        n: usize,
        texts: &[&str],
        batch: usize,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let mut out = Vec::with_capacity(texts.len());
        let size = if batch == 0 {
            texts.len().max(1)
        } else {
            batch
        };
        for part in texts.chunks(size) {
            let v = Value::Texts(part.iter().map(|t| t.to_string()).collect());
            match self.run_range(0, n, v)? {
                Value::Vectors(x) => out.extend(x.to_vec2::<f32>()?),
                v => return Err(wrong("embed", &v)),
            }
        }
        Ok(out)
    }

    /// Stages `from..` over vectors (each of the width after `from`).
    pub fn embed_from(
        &self,
        from: usize,
        vectors: &[Vec<f32>],
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let Some(d) = self.width_after(from) else {
            return Err(bad(format!("no vectors after stage {from}")));
        };
        if vectors.is_empty() {
            return Ok(Vec::new());
        }
        let flat: Vec<f32> = vectors.iter().flatten().copied().collect();
        if flat.len() != vectors.len() * d {
            return Err(bad(format!("vectors of {d} expected")));
        }
        let x = Tensor::from_vec(flat, (vectors.len(), d), &Device::Cpu)?;
        match self.run_range(from, self.stages.len(), Value::Vectors(x))? {
            Value::Vectors(x) => Ok(x.to_vec2::<f32>()?),
            v => Err(wrong("embed", &v)),
        }
    }

    /// Build the kernel's kinds from a spec, reading the files it names
    /// from `dir` and checking each against its BLAKE3.
    pub fn from_spec(nodes: &[Node], dir: &Path) -> Result<Self, EmbedError> {
        Self::from_spec_with(nodes, dir, &mut |_, _| {
            Err(bad("lookup: a stored table needs a store"))
        })
    }

    /// `from_spec`, with `tables` giving the rows of a stored table (E466:
    /// a `lookup` with `table=<root>`, and `cols` if given), such as
    /// [`crate::Repo::table_resolver`] (read whole) or a
    /// [`crate::embed_table::GraphRows`] (read on demand).
    pub fn from_spec_with(
        nodes: &[Node],
        dir: &Path,
        tables: &mut Tables<'_>,
    ) -> Result<Self, EmbedError> {
        let mut files = Files::new(dir);
        let mut nodes: Vec<&Node> = nodes.iter().collect();
        nodes.sort_by(|a, b| a.label.cmp(&b.label));
        // A stage's links (E466) are nodes of their own, kept for gc.
        let linked: Vec<Id> = nodes
            .iter()
            .filter_map(|n| match n.target {
                Target::Object(id) => Some(id),
                _ => None,
            })
            .collect();
        nodes.retain(|n| !matches!(n.target, Target::Object(_)));
        let mut stages: Vec<Box<dyn Stage>> = Vec::new();
        for n in nodes {
            let kind = n.label.split_once(' ').map(|x| x.1).unwrap_or_default();
            let text = match &n.target {
                Target::Inline(b) => String::from_utf8_lossy(b).into_owned(),
                _ => String::new(),
            };
            let p = parse_params(&text);
            let get = |k: &str| {
                p.get(k)
                    .cloned()
                    .ok_or_else(|| bad(format!("{kind}: no {k}")))
            };
            let num = |k: &str| -> Result<usize, EmbedError> {
                get(k)?.parse().map_err(|_| bad(format!("{kind}: {k}")))
            };
            let stage: Box<dyn Stage> = match kind {
                "tokenize" => {
                    let file = get("file")?;
                    let bytes = files.read(&file, Some(&get("blake3")?))?.to_vec();
                    Box::new(Tokenize::new(
                        &file,
                        &bytes,
                        num("max_tokens")?,
                        num("special")? != 0,
                    )?)
                }
                "lookup" if p.contains_key("table") => {
                    let root = hex_id(&get("table")?)?;
                    if !linked.contains(&root) {
                        return Err(bad("lookup: its table is not linked from the spec"));
                    }
                    let cols = p.get("cols").map(|_| num("cols")).transpose()?;
                    Box::new(Lookup::from_table(
                        tables(&root, cols)?,
                        table_params(&root, cols),
                        vec![root],
                    )?)
                }
                "lookup" => Box::new(files.lookup(&p, text.clone())?),
                "bert-encoder" => Box::new(files.bert_layers(&p, text.clone())?),
                "pool" => match p.get("order").map(String::as_str) {
                    None => Box::new(Pool(Pooling::parse(&get("by")?)?)),
                    Some(o) => match SumOrder::parse(o) {
                        Some(q) if get("by")? == "mean" => Box::new(OrderedMean(q)),
                        _ => return Err(bad(format!("pool: order {o:?} by {:?}", p.get("by")))),
                    },
                },
                "truncate" => Box::new(Truncate(num("dims")?)),
                "l2" => match p.get("order").map(String::as_str) {
                    None => Box::new(L2),
                    Some(o) => match SumOrder::parse(o) {
                        Some(q) => Box::new(OrderedL2(q)),
                        None => return Err(bad(format!("l2: order {o:?}"))),
                    },
                },
                k => return Err(bad(format!("unknown stage kind {k:?}"))),
            };
            if stage.params() != text {
                return Err(bad(format!("{kind}: parameters not canonical")));
            }
            stages.push(stage);
        }
        let mut g = EmbedGraph::new(stages)?;
        if let Some(id) = files.e387_id(&g)? {
            *g.ids.last_mut().unwrap() = id;
        }
        Ok(g)
    }
}

/// The files of a model folder, each read and hashed once.
struct Files {
    dir: PathBuf,
    read: HashMap<String, (Vec<u8>, String)>,
    tensors: HashMap<String, HashMap<String, Tensor>>,
}

impl Files {
    fn new(dir: &Path) -> Self {
        Files {
            dir: dir.to_path_buf(),
            read: HashMap::new(),
            tensors: HashMap::new(),
        }
    }

    fn read(&mut self, file: &str, pin: Option<&str>) -> Result<&[u8], EmbedError> {
        if file.contains('/') || file.contains('\\') || file.starts_with('.') {
            return Err(bad(format!("file name {file:?}")));
        }
        if !self.read.contains_key(file) {
            let bytes = std::fs::read(self.dir.join(file))?;
            let hash = blake3::hash(&bytes).to_hex().to_string();
            self.read.insert(file.into(), (bytes, hash));
        }
        let (bytes, hash) = &self.read[file];
        if let Some(p) = pin.filter(|p| !p.eq_ignore_ascii_case(hash)) {
            return Err(EmbedError::Pin {
                found: hash.clone(),
                pinned: p.into(),
            });
        }
        Ok(bytes)
    }

    /// E387's `Embedder::id` for `g` when `g` is exactly E387's BERT, as
    /// [`bert_spec`] gives it for this folder (the same stages and
    /// parameters, so the same weights, tokenizer, config, `max_tokens`
    /// and pooling, read from the files E387 reads), computed as E387
    /// computes it; None for any other graph, which keeps its chain id.
    fn e387_id(&mut self, g: &EmbedGraph) -> Result<Option<String>, EmbedError> {
        let kinds: Vec<&str> = g.stages.iter().map(|s| s.kind()).collect();
        if kinds != ["tokenize", "lookup", "bert-encoder", "pool", "l2"] {
            return Ok(None);
        }
        let p: Vec<_> = g.stages.iter().map(|s| parse_params(&s.params())).collect();
        let named = |i: usize, k: &str, file: &str| p[i].get(k).is_some_and(|f| f == file);
        // The files E387 reads (which the stages have just read and pinned).
        if !(named(0, "file", "tokenizer.json")
            && named(1, "file", "model.safetensors")
            && named(2, "file", "model.safetensors")
            && named(2, "config", "config.json"))
        {
            return Ok(None);
        }
        let Some(max_tokens) = p[0].get("max_tokens").and_then(|m| m.parse::<usize>().ok()) else {
            return Ok(None);
        };
        let want = bert_spec(&self.dir, max_tokens)?;
        let same = want.len() == g.stages.len()
            && (want.iter().zip(&g.stages)).all(|(n, s)| {
                n.label.split_once(' ').map(|x| x.1) == Some(s.kind())
                    && n.target == Target::Inline(s.params().into_bytes())
            });
        if !same {
            return Ok(None);
        }
        let Some(weights) = self.read.get("model.safetensors").map(|e| e.1.clone()) else {
            return Ok(None);
        };
        let tokenizer = self.read("tokenizer.json", None)?.to_vec();
        let config = self.read("config.json", None)?.to_vec();
        Ok(Some(crate::embed::vectors_id(
            &weights, &tokenizer, &config, max_tokens,
        )))
    }

    fn tensors(&mut self, file: &str, pin: &str) -> Result<&HashMap<String, Tensor>, EmbedError> {
        if !self.tensors.contains_key(file) {
            let t =
                candle_core::safetensors::load_buffer(self.read(file, Some(pin))?, &Device::Cpu)?;
            // Drop the file's bytes once its tensors are loaded.
            if let Some(e) = self.read.get_mut(file) {
                e.0 = Vec::new();
            }
            self.tensors.insert(file.into(), t);
        }
        Ok(&self.tensors[file])
    }

    fn tensor(&mut self, file: &str, pin: &str, name: &str) -> Result<Tensor, EmbedError> {
        let t = self.tensors(file, pin)?;
        let t = t
            .get(name)
            .ok_or_else(|| bad(format!("{file}: no tensor {name:?}")))?;
        Ok(t.to_dtype(DType::F32)?)
    }

    fn lookup(
        &mut self,
        p: &BTreeMap<String, String>,
        params: String,
    ) -> Result<Lookup, EmbedError> {
        let (file, pin) = (
            p.get("file").ok_or_else(|| bad("lookup: no file"))?.clone(),
            p.get("blake3")
                .ok_or_else(|| bad("lookup: no blake3"))?
                .clone(),
        );
        let word = p.get("word").ok_or_else(|| bad("lookup: no word"))?;
        let mut l = Lookup::table(self.tensor(&file, &pin, word)?, params)?;
        let table = |s: &mut Self, k: &str| -> Result<Option<Embedding>, EmbedError> {
            match p.get(k) {
                Some(name) => {
                    let t = s.tensor(&file, &pin, name)?;
                    let d = t.dims2()?.1;
                    Ok(Some(Embedding::new(t, d)))
                }
                None => Ok(None),
            }
        };
        l.position = table(self, "position")?;
        l.types = table(self, "type")?;
        if let Some(prefix) = p.get("norm") {
            let eps: f64 = p
                .get("eps")
                .and_then(|e| e.parse().ok())
                .ok_or_else(|| bad("lookup: norm without eps"))?;
            let w = self.tensor(&file, &pin, &format!("{prefix}.weight"))?;
            let b = self.tensor(&file, &pin, &format!("{prefix}.bias"))?;
            l.norm = Some(LayerNorm::new(w, b, eps));
        }
        for e in [&l.position, &l.types].into_iter().flatten() {
            if e.embeddings().dims2()?.1 != l.dims {
                return Err(bad("lookup: tables of different widths"));
            }
        }
        Ok(l)
    }

    fn bert_layers(
        &mut self,
        p: &BTreeMap<String, String>,
        params: String,
    ) -> Result<BertLayers, EmbedError> {
        let get = |k: &str| {
            p.get(k)
                .cloned()
                .ok_or_else(|| bad(format!("bert-encoder: no {k}")))
        };
        let cfg = self
            .read(&get("config")?, Some(&get("config_blake3")?))?
            .to_vec();
        let config: Config =
            serde_json::from_slice(&cfg).map_err(|e| EmbedError::Config(e.to_string()))?;
        let file = get("file")?;
        let map = self.tensors(&file, &get("blake3")?)?.clone();
        let vb = VarBuilder::from_tensors(map, DType::F32, &Device::Cpu);
        let encoder = BertEncoder::load(vb.pp(get("prefix")?), &config)?;
        Ok(BertLayers {
            encoder,
            dims: config.hidden_size,
            params,
        })
    }
}

// ------------------------------------------------- built-in embedders

/// The safetensors file of a folder: the one `*.safetensors` in it.
fn safetensors_in(dir: &Path) -> Result<String, EmbedError> {
    let mut found: Vec<String> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".safetensors"))
        .collect();
    found.sort();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(bad("no .safetensors file in the model folder")),
        _ => match found.iter().position(|f| f == "model.safetensors") {
            Some(i) => Ok(found.remove(i)),
            None => Err(bad(format!("several .safetensors files: {found:?}"))),
        },
    }
}

fn hash_file(dir: &Path, file: &str) -> Result<String, EmbedError> {
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(dir.join(file))?)?;
    Ok(h.finalize().to_hex().to_string())
}

/// The names WordLlama's embedding matrix is looked for under, in order
/// (a file with one tensor uses it whatever its name).
pub const WORDLLAMA_TENSORS: [&str; 5] = [
    "embedding",
    "embedding.weight",
    "embed_tokens.weight",
    "model.embed_tokens.weight",
    "weight",
];

/// WordLlama's settings a folder does not decide.
#[derive(Clone, Debug)]
pub struct WordLlamaOptions {
    /// Matryoshka dimensions (None: the matrix's full width).
    pub dims: Option<usize>,
    pub max_tokens: usize,
    /// Add the tokenizer's special tokens (Llama 3's begin-of-text).
    pub special: bool,
    /// The order of `pool`'s mean and `l2`'s sum of squares (E469): a
    /// fixed order ([`OrderedMean`], [`OrderedL2`]), written into the spec
    /// and so into the id, or `None` for candle's own sums ([`Pool`],
    /// [`L2`]: E464's spec and its ids). [`WORDLLAMA_ORDER`] by default.
    pub order: Option<SumOrder>,
}

/// The order new WordLlama specs add in: the f64 sum, the owner's choice
/// of Nov 29 (E469 owner choice 1: "f64 sum", "But able to be specified any
/// way"). Any other order is a setting ([`WordLlamaOptions::order`]).
pub const WORDLLAMA_ORDER: SumOrder = SumOrder::Wide;

/// The words a setting names a WordLlama order by
/// ([`WordLlamaOptions::set_order`]): `candle` for candle's own sums, then
/// each [`SumOrder`]'s name. A build spec's word key takes this list.
pub const WORDLLAMA_ORDERS: [&str; 7] = [
    "candle",
    "sequential",
    "lanes8",
    "pairwise",
    "neumaier",
    "f64",
    "binned",
];

/// The order as a build-spec key (E511's [`crate::spec::Key`]), so a lock
/// lists it and its word is part of the build's identity (the lock's id).
/// Its default is [`WORDLLAMA_ORDER`]'s name, `f64`.
pub const WORDLLAMA_ORDER_KEY: crate::spec::Key = crate::spec::Key {
    name: "embed.wordllama.order",
    ty: crate::spec::Ty::Word(&WORDLLAMA_ORDERS),
    default: "f64",
    doc: "the order of a WordLlama embedder's mean and norm sums: candle's own, or a built order",
    since: "E469",
};

impl Default for WordLlamaOptions {
    fn default() -> Self {
        WordLlamaOptions {
            dims: None,
            max_tokens: 512,
            special: false,
            order: Some(WORDLLAMA_ORDER),
        }
    }
}

impl WordLlamaOptions {
    /// The order's word in [`WORDLLAMA_ORDERS`].
    pub fn order_word(&self) -> &'static str {
        self.order.map_or(WORDLLAMA_ORDERS[0], SumOrder::name)
    }

    /// Set the order from a lock made with [`WORDLLAMA_ORDER_KEY`] among
    /// its keys: the word the lock lists under that key.
    pub fn set_order_from_lock(&mut self, lock: &crate::spec::Lock) -> Result<(), EmbedError> {
        let s = crate::spec::Spec::parse(&lock.text).map_err(|e| bad(format!("lock: {e}")))?;
        match s.entries.get(WORDLLAMA_ORDER_KEY.name) {
            Some(crate::spec::Value::Word(w)) => self.set_order(w),
            v => Err(bad(format!(
                "lock: {} is {v:?}, not a word",
                WORDLLAMA_ORDER_KEY.name
            ))),
        }
    }

    /// Set the order by its word in [`WORDLLAMA_ORDERS`]; any other word
    /// is refused and leaves the options as they were.
    pub fn set_order(&mut self, word: &str) -> Result<(), EmbedError> {
        self.order = match word {
            "candle" => None,
            w => Some(SumOrder::parse(w).ok_or_else(|| {
                bad(format!(
                    "order {w:?}: one of {}",
                    WORDLLAMA_ORDERS.join(", ")
                ))
            })?),
        };
        Ok(())
    }
}

/// The spec of a WordLlama embedder (dleemiller/wordllama-l3-supercat and
/// its kind): `tokenizer.json` and one `.safetensors` file holding the
/// embedding matrix `[vocab, width]`; mean pooling over the tokens,
/// Matryoshka truncation, L2, with the mean's and the norm's sums in
/// `o.order` (the f64 sum unless set; `None`, candle's, is E464's spec).
pub fn wordllama_spec(dir: &Path, o: &WordLlamaOptions) -> Result<Vec<Node>, EmbedError> {
    let file = safetensors_in(dir)?;
    let hash = hash_file(dir, &file)?;
    let names = safetensors_names(&dir.join(&file))?;
    let word = match names.len() {
        1 => names[0].clone(),
        _ => WORDLLAMA_TENSORS
            .iter()
            .find(|n| names.iter().any(|m| m == *n))
            .map(|n| n.to_string())
            .ok_or_else(|| bad(format!("no embedding matrix among {names:?}")))?,
    };
    let tok = hash_file(dir, "tokenizer.json")?;
    let mut stages: Vec<(String, String)> = vec![
        (
            "tokenize".into(),
            params_text(&[
                ("file", "tokenizer.json".into()),
                ("blake3", tok),
                ("max_tokens", o.max_tokens.to_string()),
                ("special", (o.special as u8).to_string()),
            ]),
        ),
        (
            "lookup".into(),
            params_text(&[("file", file), ("blake3", hash), ("word", word)]),
        ),
        (
            "pool".into(),
            match o.order {
                None => Pool(Pooling::Mean).params(),
                Some(q) => OrderedMean(q).params(),
            },
        ),
    ];
    if let Some(d) = o.dims {
        stages.push(("truncate".into(), Truncate(d).params()));
    }
    let l2 = match o.order {
        None => L2.params(),
        Some(q) => OrderedL2(q).params(),
    };
    stages.push(("l2".into(), l2));
    Ok(spec_nodes(&stages))
}

/// The tensor names of a safetensors file, from its header alone.
fn safetensors_names(path: &Path) -> Result<Vec<String>, EmbedError> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut len = [0u8; 8];
    f.read_exact(&mut len)?;
    let n = u64::from_le_bytes(len);
    if n > 100 << 20 {
        return Err(bad("safetensors: header too large"));
    }
    let mut head = vec![0u8; n as usize];
    f.read_exact(&mut head)?;
    let v: serde_json::Value =
        serde_json::from_slice(&head).map_err(|e| bad(format!("safetensors header: {e}")))?;
    let mut names: Vec<String> = v
        .as_object()
        .map(|o| o.keys().filter(|k| *k != "__metadata__").cloned().collect())
        .unwrap_or_default();
    names.sort();
    Ok(names)
}

/// E466: a stage's links, as nodes `NN kind.table` pointing at each.
fn link_nodes(stage: &str, links: &[Id]) -> Vec<Node> {
    links
        .iter()
        .enumerate()
        .map(|(j, id)| Node {
            label: match j {
                0 => format!("{stage}.table"),
                j => format!("{stage}.table{j}"),
            },
            target: Target::Object(*id),
            edges: Vec::new(),
        })
        .collect()
}

/// A `lookup` over a stored table's first `cols` columns (all with None).
fn table_params(root: &Id, cols: Option<usize>) -> String {
    let mut kv = vec![("table", root.to_hex())];
    kv.extend(cols.map(|c| ("cols", c.to_string())));
    params_text(&kv)
}

fn hex_id(s: &str) -> Result<Id, EmbedError> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return Err(bad(format!("not an id: {s:?}")));
    }
    let mut out = [0u8; 32];
    for (i, pair) in b.chunks(2).enumerate() {
        let h = std::str::from_utf8(pair).ok();
        out[i] = h
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .ok_or_else(|| bad(format!("not an id: {s:?}")))?;
    }
    Ok(Id::from_bytes(out))
}

/// E466: the spec of a WordLlama embedder over a table stored in ikam
/// (`root`, from [`crate::Repo::put_table`]) and `dir`'s `tokenizer.json`.
/// With `narrow` and a width, the lookup reads only the table's first
/// `dims` columns (mean pooling is per column, so the vectors are the
/// truncated ones) and there is no `truncate` node; otherwise it is the
/// file path's graph with the table in place of the file.
pub fn wordllama_table_spec(
    dir: &Path,
    root: &Id,
    o: &WordLlamaOptions,
    narrow: bool,
) -> Result<Vec<Node>, EmbedError> {
    let cols = o.dims.filter(|_| narrow);
    let mut stages: Vec<(String, String)> = vec![
        (
            "tokenize".into(),
            params_text(&[
                ("file", "tokenizer.json".into()),
                ("blake3", hash_file(dir, "tokenizer.json")?),
                ("max_tokens", o.max_tokens.to_string()),
                ("special", (o.special as u8).to_string()),
            ]),
        ),
        ("lookup".into(), table_params(root, cols)),
        (
            "pool".into(),
            match o.order {
                None => Pool(Pooling::Mean).params(),
                Some(q) => OrderedMean(q).params(),
            },
        ),
    ];
    if let (Some(d), None) = (o.dims, cols) {
        stages.push(("truncate".into(), Truncate(d).params()));
    }
    // The same sum order as the file path's spec (E469), so the vectors
    // are the same.
    let l2 = match o.order {
        None => L2.params(),
        Some(q) => OrderedL2(q).params(),
    };
    stages.push(("l2".into(), l2));
    let mut nodes = spec_nodes(&stages);
    nodes.extend(link_nodes("01 lookup", &[*root]));
    Ok(nodes)
}

fn spec_nodes(stages: &[(String, String)]) -> Vec<Node> {
    let label = |i: usize| format!("{i:02} {}", stages[i].0);
    (0..stages.len())
        .map(|i| Node {
            label: label(i),
            target: Target::Inline(stages[i].1.clone().into_bytes()),
            edges: match i {
                0 => Vec::new(),
                _ => vec![Edge {
                    to: node_key(&label(i - 1)),
                    label: "in".into(),
                }],
            },
        })
        .collect()
}

/// The spec of E387's BERT embedder as a graph (`config.json`,
/// `tokenizer.json`, `model.safetensors`): tokenize with special tokens to
/// at most `max_tokens` (and the model's positions), BERT's input
/// embeddings, its encoder, CLS pooling, L2.
pub fn bert_spec(dir: &Path, max_tokens: usize) -> Result<Vec<Node>, EmbedError> {
    let cfg = std::fs::read(dir.join("config.json"))?;
    let config: Config =
        serde_json::from_slice(&cfg).map_err(|e| EmbedError::Config(e.to_string()))?;
    let file = "model.safetensors".to_string();
    let hash = hash_file(dir, &file)?;
    let names = safetensors_names(&dir.join(&file))?;
    // As candle's BertModel: the root, else under the model type.
    let base = match names.iter().any(|n| n.starts_with("embeddings.")) {
        true => String::new(),
        false => match &config.model_type {
            Some(t)
                if names
                    .iter()
                    .any(|n| n.starts_with(&format!("{t}.embeddings."))) =>
            {
                format!("{t}.")
            }
            _ => return Err(bad("model: no BERT embeddings")),
        },
    };
    let e = format!("{base}embeddings");
    let stages = vec![
        (
            "tokenize".to_string(),
            params_text(&[
                ("file", "tokenizer.json".into()),
                ("blake3", hash_file(dir, "tokenizer.json")?),
                (
                    "max_tokens",
                    max_tokens.min(config.max_position_embeddings).to_string(),
                ),
                ("special", "1".into()),
            ]),
        ),
        (
            "lookup".to_string(),
            params_text(&[
                ("file", file.clone()),
                ("blake3", hash.clone()),
                ("word", format!("{e}.word_embeddings.weight")),
                ("position", format!("{e}.position_embeddings.weight")),
                ("type", format!("{e}.token_type_embeddings.weight")),
                ("norm", format!("{e}.LayerNorm")),
                ("eps", format!("{:e}", config.layer_norm_eps)),
            ]),
        ),
        (
            "bert-encoder".to_string(),
            params_text(&[
                ("file", file),
                ("blake3", hash),
                ("prefix", format!("{base}encoder")),
                ("config", "config.json".into()),
                ("config_blake3", blake3::hash(&cfg).to_hex().to_string()),
            ]),
        ),
        ("pool".to_string(), Pool(Pooling::Cls).params()),
        ("l2".to_string(), String::new()),
    ];
    Ok(spec_nodes(&stages))
}

/// A WordLlama embedder from a model folder.
pub fn wordllama(dir: &Path, o: &WordLlamaOptions) -> Result<EmbedGraph, EmbedError> {
    EmbedGraph::from_spec(&wordllama_spec(dir, o)?, dir)
}

/// E387's BERT embedder, as a graph.
pub fn bert(dir: &Path, max_tokens: usize) -> Result<EmbedGraph, EmbedError> {
    EmbedGraph::from_spec(&bert_spec(dir, max_tokens)?, dir)
}

// ------------------------------------------------ the entry point

/// Which side of a retrieval a text is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Query,
    Passage,
}

/// E464's entry point for retrieval: text in, unit vectors out, queries
/// and passages each with their own prefix, at a chosen dimension.
///
/// ```no_run
/// # use ikam_kernel::embed_graph::{TextEmbedder, Role};
/// let e = TextEmbedder::open(std::path::Path::new("MODEL_DIR"), Some(256)).unwrap();
/// let passages = e.embed(&["a passage", "another"], Role::Passage).unwrap();
/// let query = e.embed(&["a question"], Role::Query).unwrap();
/// assert_eq!(query[0].len(), e.dims());
/// ```
pub struct TextEmbedder {
    pub graph: EmbedGraph,
    pub query_prefix: String,
    pub passage_prefix: String,
    /// Texts a batch (32 by default).
    pub batch: usize,
}

impl TextEmbedder {
    /// Open a model folder: a BERT (E387's folder, `config.json` with
    /// `num_hidden_layers`; bge's query prefix, 512 tokens, `dims` must be
    /// None or its width) or else a WordLlama (`tokenizer.json` and one
    /// `.safetensors`; `dims` its Matryoshka truncation, no prefixes, sums
    /// in [`WORDLLAMA_ORDER`]; [`wordllama`] takes any other order).
    pub fn open(dir: &Path, dims: Option<usize>) -> Result<Self, EmbedError> {
        let cfg = std::fs::read(dir.join("config.json")).ok();
        let is_bert = cfg
            .and_then(|c| serde_json::from_slice::<serde_json::Value>(&c).ok())
            .is_some_and(|v| v.get("num_hidden_layers").is_some());
        let (graph, query_prefix) = match is_bert {
            true => {
                let g = bert(dir, 512)?;
                if dims.is_some_and(|d| d != g.dims()) {
                    return Err(bad("a BERT embedder has its own width"));
                }
                (g, BGE_QUERY_PREFIX.to_string())
            }
            false => {
                let o = WordLlamaOptions {
                    dims,
                    ..Default::default()
                };
                (wordllama(dir, &o)?, String::new())
            }
        };
        Ok(TextEmbedder {
            graph,
            query_prefix,
            passage_prefix: String::new(),
            batch: 32,
        })
    }

    pub fn id(&self) -> &str {
        self.graph.id()
    }

    pub fn dims(&self) -> usize {
        self.graph.dims()
    }

    /// One unit vector a text, in order.
    pub fn embed(&self, texts: &[&str], role: Role) -> Result<Vec<Vec<f32>>, EmbedError> {
        let prefix = match role {
            Role::Query => &self.query_prefix,
            Role::Passage => &self.passage_prefix,
        };
        if prefix.is_empty() {
            return self.graph.embed(texts, self.batch);
        }
        let owned: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        self.graph.embed(&refs, self.batch)
    }
}

// ------------------------------------------- corpora, as derivations

/// How [`crate::Repo::embed_corpus`] runs.
#[derive(Clone, Debug)]
pub struct CorpusOptions {
    /// Texts a batch.
    pub batch: usize,
    /// Keep the vectors after this many stages (a prefix of the graph that
    /// ends in vectors, such as [`EmbedGraph::pooled_at`]) as a derivation
    /// of their own, and run the rest of the graph from them: another
    /// graph with the same prefix (another Matryoshka width) then starts
    /// from the kept vectors. Off by default (it stores a second vector a
    /// document).
    pub keep: Option<usize>,
}

impl Default for CorpusOptions {
    fn default() -> Self {
        CorpusOptions {
            batch: 32,
            keep: None,
        }
    }
}

/// What one [`crate::Repo::embed_corpus`] call did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CorpusStats {
    /// Documents (nodes with text) in the corpus.
    pub docs: usize,
    /// Distinct texts run through the stages from the start.
    pub embedded: usize,
    /// Distinct texts run from a kept prefix's vectors.
    pub resumed: usize,
    /// Documents whose vector was the earlier version's (unchanged text).
    pub reused: usize,
    /// True when the memo held this corpus already (then nothing else is
    /// counted).
    pub hit: bool,
    /// Derivation records written.
    pub records: usize,
}

/// A corpus's vectors: a graph with a node a document (the document's
/// label, its vector as content, f32 little-endian).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusEmbeds {
    pub output: crate::Id,
    pub record: crate::Id,
    pub stats: CorpusStats,
}

fn exec(e: EmbedError) -> crate::Error {
    crate::Error::Exec(format!("embed: {e}"))
}

fn has_text(n: &Node) -> bool {
    matches!(n.target, Target::Content(_))
}

impl<S: crate::Store> crate::Repo<S> {
    /// The vectors of every document of `corpus` (a graph whose nodes
    /// point at their texts as content; other nodes are skipped) under the
    /// embedder `g`, as a graph derivation (E452's `H` record,
    /// `ikam/embed-graph/1 <id>` over the graph's spec and the corpus): a
    /// memo hit for a corpus seen before; given `prev`, an earlier version
    /// of the corpus embedded by the same graph, only documents whose text
    /// changed (by the graph delta) are run, the rest keep their vectors;
    /// otherwise every distinct text is run once. The output's root is the
    /// same whichever way it was reached.
    pub fn embed_corpus(
        &mut self,
        g: &EmbedGraph,
        corpus: &crate::Id,
        prev: Option<&crate::Id>,
        o: &CorpusOptions,
    ) -> Result<CorpusEmbeds, crate::Error> {
        let mut stats = CorpusStats::default();
        let (output, record) =
            self.embed_upto_stage(g, g.stages().len(), corpus, prev, o, &mut stats, true)?;
        Ok(CorpusEmbeds {
            output,
            record,
            stats,
        })
    }

    /// The function and the spec graph of `g`'s first `n` stages.
    fn embed_func(
        &mut self,
        g: &EmbedGraph,
        n: usize,
    ) -> Result<(crate::Id, crate::Id), crate::Error> {
        let text = format!("ikam/embed-graph/1 {}", g.prefix_id(n));
        let func = self.put_content(text.as_bytes())?.id;
        let spec = self.put_graph(g.spec_prefix(n))?;
        Ok((func, spec))
    }

    #[allow(clippy::too_many_arguments)]
    fn embed_upto_stage(
        &mut self,
        g: &EmbedGraph,
        n: usize,
        corpus: &crate::Id,
        prev: Option<&crate::Id>,
        o: &CorpusOptions,
        stats: &mut CorpusStats,
        top: bool,
    ) -> Result<(crate::Id, crate::Id), crate::Error> {
        use crate::{Arg, GraphDerivation, Id, Keys};
        let (func, spec) = self.embed_func(g, n)?;
        let args = |c: &Id| vec![Arg::Graph(spec), Arg::Graph(*c)];
        if let Some((record, output)) = self.graph_memo(&func, &args(corpus))? {
            // A hit reads nothing more (`docs` and `reused` stay 0).
            stats.hit |= top;
            return Ok((output, record));
        }
        // What must be run: changed documents from an earlier version's
        // output, or all of them.
        let mut edits: BTreeMap<String, Option<Node>> = BTreeMap::new();
        let mut todo: Vec<Node> = Vec::new();
        let base = match prev.map(|p| self.graph_memo(&func, &args(p))).transpose()? {
            Some(Some((_, old))) => {
                let delta = self.graph_delta(prev.unwrap(), corpus)?;
                for (label, before, after) in delta.nodes {
                    match after.filter(has_text) {
                        None => {
                            edits.insert(label, None);
                        }
                        Some(a) => match before {
                            Some(b) if has_text(&b) && b.target == a.target => {}
                            _ => todo.push(a),
                        },
                    }
                }
                Some(old)
            }
            _ => {
                todo = self
                    .graph_nodes(corpus)?
                    .into_iter()
                    .filter(has_text)
                    .collect();
                None
            }
        };
        if top {
            let docs = self
                .graph_nodes(corpus)?
                .iter()
                .filter(|n| has_text(n))
                .count();
            stats.docs = docs;
            stats.reused = match base {
                Some(_) => docs - todo.len(),
                None => 0,
            };
        }
        // Each distinct text once.
        let mut texts: Vec<Vec<u8>> = Vec::new();
        let mut slot: HashMap<Id, usize> = HashMap::new();
        let mut of_doc: Vec<usize> = Vec::with_capacity(todo.len());
        let mut first_label: Vec<String> = Vec::new();
        for d in &todo {
            let bytes = self.node_value(d)?;
            let id = Id::of_content(&bytes);
            let i = *slot.entry(id).or_insert_with(|| {
                texts.push(bytes);
                first_label.push(d.label.clone());
                texts.len() - 1
            });
            of_doc.push(i);
        }
        let keep = o.keep.filter(|k| *k < n && g.width_after(*k).is_some());
        let vectors = match keep {
            Some(k) if !texts.is_empty() => {
                let (kept, _) = self.embed_upto_stage(g, k, corpus, prev, o, stats, false)?;
                let labels: std::collections::BTreeSet<String> =
                    first_label.iter().cloned().collect();
                let mut by_label = HashMap::new();
                for node in self.graph_nodes_in(&kept, &labels)? {
                    let v = crate::vectors::to_f32s(&self.node_value(&node)?);
                    by_label.insert(node.label, v);
                }
                let base: Vec<Vec<f32>> = first_label
                    .iter()
                    .map(|l| {
                        by_label
                            .remove(l)
                            .ok_or(crate::Error::Decode("kept vectors"))
                    })
                    .collect::<Result<_, _>>()?;
                stats.resumed += texts.len();
                g.embed_from(k, &base).map_err(exec)?
            }
            _ => {
                let strs: Vec<String> = texts
                    .iter()
                    .map(|t| String::from_utf8_lossy(t).into_owned())
                    .collect();
                let refs: Vec<&str> = strs.iter().map(String::as_str).collect();
                stats.embedded += texts.len();
                g.embed_upto(n, &refs, o.batch).map_err(exec)?
            }
        };
        let mut ids = Vec::with_capacity(vectors.len());
        for v in &vectors {
            ids.push(self.put_derived(&crate::vectors::from_f32s(v))?);
        }
        for (d, i) in todo.iter().zip(of_doc) {
            edits.insert(
                d.label.clone(),
                Some(Node {
                    label: d.label.clone(),
                    target: Target::Content(Arg::Whole(ids[i])),
                    edges: Vec::new(),
                }),
            );
        }
        let output = match base {
            Some(b) => self.graph_edit_with(&b, edits, Keys::Any)?,
            None => self.put_graph_with(edits.into_values().flatten().collect(), Keys::Any)?,
        };
        let record = self.record_graph_derivation(GraphDerivation {
            output,
            func,
            args: args(corpus),
        })?;
        stats.records += 1;
        Ok((output, record))
    }

    /// The vectors of a corpus's documents, by label, from an output of
    /// [`Self::embed_corpus`].
    pub fn corpus_vectors(
        &self,
        output: &crate::Id,
    ) -> Result<Vec<(String, Vec<f32>)>, crate::Error> {
        self.graph_nodes(output)?
            .into_iter()
            .map(|n| {
                Ok((
                    n.label.clone(),
                    crate::vectors::to_f32s(&self.node_value(&n)?),
                ))
            })
            .collect()
    }
}

/// Synthetic model folders for tests and benches (random weights, a word
/// vocabulary `w0 w1 ...`): nothing here is a real model.
pub mod synthetic {
    use std::collections::HashMap;
    use std::path::Path;

    use candle_core::{DType, Device, Tensor};

    use crate::embed::EmbedError;

    /// A `tokenizer.json` of whole words split on whitespace: `[UNK]` is
    /// 0, then `w1` to `w{vocab - 1}` (`w0` is unknown).
    pub fn word_tokenizer(vocab: usize) -> String {
        let mut v = serde_json::Map::new();
        v.insert("[UNK]".into(), 0.into());
        for i in 1..vocab {
            v.insert(format!("w{i}"), i.into());
        }
        serde_json::json!({
            "version": "1.0", "truncation": null, "padding": null, "added_tokens": [],
            "normalizer": null, "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null, "decoder": null,
            "model": {"type": "WordLevel", "vocab": v, "unk_token": "[UNK]"}
        })
        .to_string()
    }

    /// A WordLlama-shaped folder: `tokenizer.json` and `name` holding one
    /// random `[vocab, dims]` matrix named `embedding`, stored as `dtype`.
    pub fn wordllama_folder(
        dir: &Path,
        vocab: usize,
        dims: usize,
        dtype: DType,
        name: &str,
    ) -> Result<(), EmbedError> {
        std::fs::write(dir.join("tokenizer.json"), word_tokenizer(vocab))?;
        let t = Tensor::randn(0f32, 1.0, (vocab, dims), &Device::Cpu)?.to_dtype(dtype)?;
        let map = HashMap::from([("embedding".to_string(), t)]);
        candle_core::safetensors::save(&map, dir.join(name))?;
        Ok(())
    }

    /// Words `w1 ...` drawn from a seed (a small xorshift), `n` of them.
    pub fn words(seed: u64, n: usize, vocab: usize) -> String {
        let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            out.push(format!("w{}", 1 + s % (vocab as u64 - 1)));
        }
        out.join(" ")
    }
}
