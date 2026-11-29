//! E466: an embedding table stored in ikam itself, as a graph of
//! fragments, instead of a weight file beside the store. Off by default:
//! built only with the `embed` feature, and nothing is stored this way
//! unless a caller puts a table.
//!
//! A table of `rows x dims` numbers (f16, bf16 or f32, as its file had
//! them) is cut into blocks of `rows` rows and, optionally, into column
//! bands (Matryoshka prefixes such as 64, 128, ..., 1024). Each piece is a
//! content of its own (its bytes as the file had them, row by row), and the
//! table is a `put_graph` graph: a node `r000123.01` a piece (block 123,
//! band 1), pointing at it, and a node `meta` with the shape, the type and
//! the layout inline. Two versions of a table share every piece they have
//! in common, and a narrower Matryoshka width reads only the bands it
//! needs.
//!
//! An embedder's `lookup` stage names the table by its root
//! (`table=<root>`, optionally `cols=<n>`: the first `n` columns only), so
//! the root pins every byte and the embedder's id differs whenever the
//! table does. [`Repo::table_rows`] reads the whole table (or its first
//! `cols` columns) into memory; [`GraphRows`] reads only the pieces a
//! batch's tokens fall in, and keeps them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use candle_core::{DType, Device, Tensor};

use crate::embed::EmbedError;
use crate::embed_graph::Table;
use crate::{Arg, Error, Id, Node, Repo, Store, Target};

/// How a table is cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableLayout {
    /// Rows a block.
    pub rows: usize,
    /// Where each column band ends, ascending, the last the table's width
    /// (empty: whole rows, one band).
    pub bands: Vec<usize>,
}

impl Default for TableLayout {
    fn default() -> Self {
        TableLayout {
            rows: 256,
            bands: Vec::new(),
        }
    }
}

/// A stored table's shape, type and layout (its `meta` node).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMeta {
    pub rows: usize,
    pub dims: usize,
    pub dtype: DType,
    pub layout: TableLayout,
}

fn bad(msg: impl Into<String>) -> EmbedError {
    EmbedError::Config(msg.into())
}

fn store(e: Error) -> EmbedError {
    EmbedError::Config(format!("table: {e}"))
}

fn dtype_name(d: DType) -> Result<&'static str, EmbedError> {
    match d {
        DType::F16 => Ok("f16"),
        DType::BF16 => Ok("bf16"),
        DType::F32 => Ok("f32"),
        d => Err(bad(format!("table: type {d:?}"))),
    }
}

impl TableMeta {
    /// Band ends, whole rows being one band.
    pub fn band_ends(&self) -> Vec<usize> {
        match self.layout.bands.is_empty() {
            true => vec![self.dims],
            false => self.layout.bands.clone(),
        }
    }

    fn blocks(&self) -> usize {
        self.rows.div_ceil(self.layout.rows)
    }

    /// The bands that hold the first `cols` columns.
    fn bands_for(&self, cols: usize) -> usize {
        let ends = self.band_ends();
        ends.iter()
            .position(|e| *e >= cols)
            .map_or(ends.len(), |i| i + 1)
    }

    fn text(&self) -> Result<String, EmbedError> {
        let bands: Vec<String> = self.layout.bands.iter().map(|b| b.to_string()).collect();
        Ok(format!(
            "bands={}\ndims={}\ndtype={}\nrows={}\nrows_per_block={}",
            bands.join(","),
            self.dims,
            dtype_name(self.dtype)?,
            self.rows,
            self.layout.rows
        ))
    }

    fn parse(text: &str) -> Result<TableMeta, EmbedError> {
        let kv: HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
        let num = |k: &str| -> Result<usize, EmbedError> {
            kv.get(k)
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| bad(format!("table meta: {k}")))
        };
        let dtype = match kv.get("dtype").copied() {
            Some("f16") => DType::F16,
            Some("bf16") => DType::BF16,
            Some("f32") => DType::F32,
            d => return Err(bad(format!("table meta: dtype {d:?}"))),
        };
        let bands = match kv.get("bands").copied().unwrap_or("") {
            "" => Vec::new(),
            b => b
                .split(',')
                .map(|x| x.parse().map_err(|_| bad("table meta: bands")))
                .collect::<Result<_, _>>()?,
        };
        let m = TableMeta {
            rows: num("rows")?,
            dims: num("dims")?,
            dtype,
            layout: TableLayout {
                rows: num("rows_per_block")?,
                bands,
            },
        };
        m.check()?;
        Ok(m)
    }

    fn check(&self) -> Result<(), EmbedError> {
        let b = &self.layout.bands;
        let ascending = b.windows(2).all(|w| w[0] < w[1]) && b.first().is_none_or(|x| *x > 0);
        if self.rows == 0 || self.dims == 0 || self.layout.rows == 0 {
            return Err(bad("table: empty shape or block"));
        }
        if !(b.is_empty() || ascending && b.last() == Some(&self.dims)) {
            return Err(bad("table: bands must ascend to the width"));
        }
        Ok(())
    }
}

fn label(block: usize, band: usize) -> String {
    format!("r{block:06}.{band:02}")
}

/// A piece's numbers as f32, through candle's conversion (the one a
/// safetensors load uses, so values equal the file path's bit for bit).
fn to_f32(bytes: &[u8], dtype: DType, rows: usize, cols: usize) -> Result<Vec<f32>, EmbedError> {
    let t = Tensor::from_raw_buffer(bytes, dtype, &[rows, cols], &Device::Cpu)?;
    Ok(t.to_dtype(DType::F32)?.flatten_all()?.to_vec1()?)
}

/// The raw bytes, type and shape of one 2-d tensor of a safetensors file.
pub fn safetensors_table(
    file: &[u8],
    name: &str,
) -> Result<(Vec<u8>, DType, usize, usize), EmbedError> {
    let st = candle_core::safetensors::SliceSafetensors::new(file)?;
    let v = st.get(name)?;
    let dtype = match format!("{:?}", v.dtype()).as_str() {
        "F16" => DType::F16,
        "BF16" => DType::BF16,
        "F32" => DType::F32,
        d => return Err(bad(format!("{name}: type {d}"))),
    };
    match v.shape() {
        [r, d] => Ok((v.data().to_vec(), dtype, *r, *d)),
        s => Err(bad(format!("{name}: shape {s:?}"))),
    }
}

impl<S: Store> Repo<S> {
    /// Store a `rows x dims` table (its bytes row by row, little-endian
    /// `dtype`) as a graph of pieces; returns its root. Each piece is
    /// stored plain (zstd); see [`Repo::put_table_planned`].
    pub fn put_table(
        &mut self,
        bytes: &[u8],
        rows: usize,
        dims: usize,
        dtype: DType,
        layout: &TableLayout,
    ) -> Result<Id, EmbedError> {
        self.put_table_with(bytes, rows, dims, dtype, layout, false)
    }

    /// `put_table`, each piece written as any content is (`put_content`),
    /// so a piece of a new version may be stored as slices of the pieces
    /// already stored. The root is the same either way; only how pieces
    /// are stored differs, and a piece stored as slices reads its sources.
    pub fn put_table_planned(
        &mut self,
        bytes: &[u8],
        rows: usize,
        dims: usize,
        dtype: DType,
        layout: &TableLayout,
    ) -> Result<Id, EmbedError> {
        self.put_table_with(bytes, rows, dims, dtype, layout, true)
    }

    fn put_table_with(
        &mut self,
        bytes: &[u8],
        rows: usize,
        dims: usize,
        dtype: DType,
        layout: &TableLayout,
        planned: bool,
    ) -> Result<Id, EmbedError> {
        let meta = TableMeta {
            rows,
            dims,
            dtype,
            layout: layout.clone(),
        };
        meta.check()?;
        let size = dtype.size_in_bytes();
        if bytes.len() != rows * dims * size {
            return Err(bad("table: bytes do not match the shape"));
        }
        let mut nodes = vec![Node {
            label: "meta".into(),
            target: Target::Inline(meta.text()?.into_bytes()),
            edges: Vec::new(),
        }];
        let ends = meta.band_ends();
        for b in 0..meta.blocks() {
            let (r0, r1) = (b * layout.rows, ((b + 1) * layout.rows).min(rows));
            let mut start = 0;
            for (k, &end) in ends.iter().enumerate() {
                let mut piece = Vec::with_capacity((r1 - r0) * (end - start) * size);
                for r in r0..r1 {
                    let row = &bytes[r * dims * size..][..dims * size];
                    piece.extend_from_slice(&row[start * size..end * size]);
                }
                let id = if planned {
                    self.put_content(&piece).map_err(store)?.id
                } else {
                    self.put_derived(&piece).map_err(store)?
                };
                nodes.push(Node {
                    label: label(b, k),
                    target: Target::Content(Arg::Whole(id)),
                    edges: Vec::new(),
                });
                start = end;
            }
        }
        self.put_graph(nodes).map_err(store)
    }

    /// For [`crate::embed_graph::EmbedGraph::from_spec_with`]: each stored
    /// table a spec names read whole into memory (its first `cols`
    /// columns, with `cols`).
    pub fn table_resolver(
        &self,
    ) -> impl FnMut(&Id, Option<usize>) -> Result<Table, EmbedError> + '_ {
        move |root, cols| Ok(Table::Tensor(self.table_rows(root, cols)?))
    }

    /// A stored table's `meta`.
    pub fn table_meta(&self, root: &Id) -> Result<TableMeta, EmbedError> {
        match self.graph_node(root, "meta").map_err(store)? {
            Some(Node {
                target: Target::Inline(b),
                ..
            }) => TableMeta::parse(&String::from_utf8_lossy(&b)),
            _ => Err(bad("table: no meta")),
        }
    }

    /// The pieces' content ids, `[block * bands + band]`, checked against
    /// the meta: every piece present, nothing else.
    fn table_pieces(&self, root: &Id) -> Result<(TableMeta, Vec<Id>), EmbedError> {
        let meta = self.table_meta(root)?;
        let bands = meta.band_ends().len();
        let mut ids = Vec::with_capacity(meta.blocks() * bands);
        let nodes = self.graph_nodes(root).map_err(store)?;
        let pieces: Vec<&Node> = nodes.iter().filter(|n| n.label != "meta").collect();
        for (i, n) in pieces.iter().enumerate() {
            match &n.target {
                Target::Content(Arg::Whole(id)) if n.label == label(i / bands, i % bands) => {
                    ids.push(*id)
                }
                _ => return Err(bad(format!("table: unexpected node {}", n.label))),
            }
        }
        if ids.len() != meta.blocks() * bands {
            return Err(bad("table: pieces missing"));
        }
        Ok((meta, ids))
    }

    /// The first `cols` columns of every row (all with None), as f32
    /// `[rows, cols]`, reading only the bands that hold them.
    pub fn table_rows(&self, root: &Id, cols: Option<usize>) -> Result<Tensor, EmbedError> {
        let (meta, ids) = self.table_pieces(root)?;
        let cols = cols.unwrap_or(meta.dims);
        if cols == 0 || cols > meta.dims {
            return Err(bad(format!("table: {cols} of {} columns", meta.dims)));
        }
        let ends = meta.band_ends();
        let mut out = vec![0f32; meta.rows * cols];
        for b in 0..meta.blocks() {
            let r0 = b * meta.layout.rows;
            let n = meta.layout.rows.min(meta.rows - r0);
            let mut start = 0;
            for (k, &end) in ends.iter().enumerate().take(meta.bands_for(cols)) {
                let piece = self.read_piece(&ids[b * ends.len() + k], &meta, n, end - start)?;
                let (w, take) = (end - start, end.min(cols) - start);
                for r in 0..n {
                    out[(r0 + r) * cols + start..][..take].copy_from_slice(&piece[r * w..][..take]);
                }
                start = end;
            }
        }
        Ok(Tensor::from_vec(out, (meta.rows, cols), &Device::Cpu)?)
    }

    fn read_piece(
        &self,
        id: &Id,
        meta: &TableMeta,
        rows: usize,
        cols: usize,
    ) -> Result<Vec<f32>, EmbedError> {
        let bytes = self.read_content_direct(id).map_err(store)?;
        if bytes.len() != rows * cols * meta.dtype.size_in_bytes() {
            return Err(bad("table: piece of the wrong size"));
        }
        to_f32(&bytes, meta.dtype, rows, cols)
    }
}

/// Rows of a stored table read on demand: only the pieces a batch's tokens
/// fall in, each read once and kept.
pub struct GraphRows<S: Store> {
    repo: Arc<Mutex<Repo<S>>>,
    meta: TableMeta,
    ids: Vec<Id>,
    cols: usize,
    kept: Mutex<HashMap<usize, Arc<Vec<f32>>>>,
    pieces_read: AtomicUsize,
    bytes_read: AtomicUsize,
}

impl<S: Store> GraphRows<S> {
    /// Open the table at `root` (its meta and its pieces' ids; no piece is
    /// read), giving its first `cols` columns (all with None).
    pub fn open(
        repo: Arc<Mutex<Repo<S>>>,
        root: &Id,
        cols: Option<usize>,
    ) -> Result<Self, EmbedError> {
        let (meta, ids) = repo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .table_pieces(root)?;
        let cols = cols.unwrap_or(meta.dims);
        if cols == 0 || cols > meta.dims {
            return Err(bad(format!("table: {cols} of {} columns", meta.dims)));
        }
        Ok(GraphRows {
            repo,
            meta,
            ids,
            cols,
            kept: Mutex::new(HashMap::new()),
            pieces_read: AtomicUsize::new(0),
            bytes_read: AtomicUsize::new(0),
        })
    }

    pub fn meta(&self) -> &TableMeta {
        &self.meta
    }

    /// Pieces read so far, and their bytes as numbers (before f32).
    pub fn reads(&self) -> (usize, usize) {
        (
            self.pieces_read.load(Relaxed),
            self.bytes_read.load(Relaxed),
        )
    }

    fn piece(&self, i: usize) -> Result<Arc<Vec<f32>>, EmbedError> {
        if let Some(p) = self.kept.lock().unwrap_or_else(|e| e.into_inner()).get(&i) {
            return Ok(p.clone());
        }
        let ends = self.meta.band_ends();
        let (b, k) = (i / ends.len(), i % ends.len());
        let n = self
            .meta
            .layout
            .rows
            .min(self.meta.rows - b * self.meta.layout.rows);
        let w = ends[k] - if k == 0 { 0 } else { ends[k - 1] };
        let p = Arc::new(
            self.repo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .read_piece(&self.ids[i], &self.meta, n, w)?,
        );
        self.pieces_read.fetch_add(1, Relaxed);
        self.bytes_read
            .fetch_add(n * w * self.meta.dtype.size_in_bytes(), Relaxed);
        self.kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(i, p.clone());
        Ok(p)
    }
}

/// A source of table rows for a `lookup` stage.
pub trait Rows: Send + Sync {
    fn rows(&self) -> usize;
    /// The columns each row gives.
    fn cols(&self) -> usize;
    /// `ids.len() x cols` numbers, a row a token.
    fn gather(&self, ids: &[u32]) -> Result<Vec<f32>, EmbedError>;
}

impl<T: Rows + ?Sized> Rows for Arc<T> {
    fn rows(&self) -> usize {
        (**self).rows()
    }
    fn cols(&self) -> usize {
        (**self).cols()
    }
    fn gather(&self, ids: &[u32]) -> Result<Vec<f32>, EmbedError> {
        (**self).gather(ids)
    }
}

impl<S: Store + Send> Rows for GraphRows<S> {
    fn rows(&self) -> usize {
        self.meta.rows
    }
    fn cols(&self) -> usize {
        self.cols
    }
    fn gather(&self, ids: &[u32]) -> Result<Vec<f32>, EmbedError> {
        let ends = self.meta.band_ends();
        let used = self.meta.bands_for(self.cols);
        let mut out = vec![0f32; ids.len() * self.cols];
        for (t, &id) in ids.iter().enumerate() {
            let id = id as usize;
            if id >= self.meta.rows {
                return Err(bad(format!(
                    "lookup: token {id} of {} rows",
                    self.meta.rows
                )));
            }
            let (b, r) = (id / self.meta.layout.rows, id % self.meta.layout.rows);
            let mut start = 0;
            for (k, &end) in ends.iter().enumerate().take(used) {
                let p = self.piece(b * ends.len() + k)?;
                let (w, take) = (end - start, end.min(self.cols) - start);
                out[t * self.cols + start..][..take].copy_from_slice(&p[r * w..][..take]);
                start = end;
            }
        }
        Ok(out)
    }
}
