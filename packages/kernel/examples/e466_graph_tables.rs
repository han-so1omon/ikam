//! E466: an embedding table stored in ikam as a graph of pieces (row
//! blocks, optionally cut into column bands), measured against E464's file
//! path.
//!
//!   cargo run --release --features embed --example e466_graph_tables -- synth [VOCAB DIMS]
//!   cargo run --release --features embed --example e466_graph_tables -- full-shape
//!   cargo run --release --features embed --example e466_graph_tables -- folder MODEL_DIR [TEXTS]
//!
//! `synth` builds a random WordLlama-shaped folder (f16) in a temporary
//! directory; `full-shape` does so at WordLlama l3-supercat's shape
//! (128,256 x 1024, f16, 263 MB). `folder` runs on a WordLlama folder you
//! provide (`tokenizer.json` and one `.safetensors`); TEXTS, a file of one
//! text a line, gives real texts for the lookups (synthetic words
//! otherwise). Nothing is downloaded and nothing is written outside a
//! temporary directory, unless `IKAM_E466_STORE=DIR` names an empty folder
//! to hold an on-disk store in place of the in-memory one.
//! `IKAM_E466_QUICK=1` runs the sharing measures at one block size and one
//! pattern; `IKAM_E466_PATTERNS=scattered,appended` (any of scattered,
//! zipf, contiguous, appended) runs only the sharing measures, for those.
//! One JSON line per measure on stdout.

use std::alloc::{GlobalAlloc, Layout, System};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use candle_core::{DType, Device, Tensor};
use ikam_kernel::embed::EmbedError;
use ikam_kernel::embed_graph::{
    EmbedGraph, L2, Lookup, Pool, Pooling, Table, Tokenize, WordLlamaOptions, synthetic, wordllama,
    wordllama_table_spec,
};
use ikam_kernel::embed_table::{GraphRows, Rows, TableLayout, safetensors_table};
use ikam_kernel::{FsStore, MemStore, Repo, SharedStore, Store};
use serde_json::json;

struct Counting;
static HEAP: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = HEAP.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        HEAP.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, size) };
        if !q.is_null() {
            HEAP.fetch_sub(layout.size(), Relaxed);
            let now = HEAP.fetch_add(size, Relaxed) + size;
            PEAK.fetch_max(now, Relaxed);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Run `f`, returning its value, seconds and the heap's peak above where
/// it started (MB).
fn measure<T>(f: impl FnOnce() -> T) -> (T, f64, f64) {
    let base = HEAP.load(Relaxed);
    PEAK.store(base, Relaxed);
    let at = Instant::now();
    let v = f();
    let secs = at.elapsed().as_secs_f64();
    (v, secs, (PEAK.load(Relaxed) - base) as f64 / 1e6)
}

fn ms(s: f64) -> f64 {
    (s * 1e5).round() / 100.0
}

fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y).map(|(p, q)| (p - q).abs()))
        .fold(0.0, f32::max)
}

/// A store the measures can make empty: in memory, or a fresh folder
/// under `IKAM_E466_STORE`.
trait Fresh: Store + Send + Sync + Sized + 'static {
    fn fresh() -> Self;
}

impl Fresh for MemStore {
    fn fresh() -> Self {
        MemStore::default()
    }
}

static STORES: AtomicUsize = AtomicUsize::new(0);

impl Fresh for FsStore {
    fn fresh() -> Self {
        let root = std::env::var_os("IKAM_E466_STORE").unwrap();
        let n = STORES.fetch_add(1, Relaxed);
        FsStore::open(PathBuf::from(root).join(format!("s{n:03}"))).unwrap()
    }
}

fn new_repo<T: Fresh>() -> Repo<SharedStore<T>> {
    Repo::new(SharedStore::new(T::fresh()))
}

fn reader<T: Fresh>(repo: &Repo<SharedStore<T>>) -> Arc<Mutex<Repo<SharedStore<T>>>> {
    Arc::new(Mutex::new(Repo::new(repo.store().clone())))
}

fn store_bytes<T: Fresh>(r: &Repo<SharedStore<T>>) -> usize {
    let s = r.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.read(i).unwrap().len())
        .sum()
}

/// Ids `1..vocab` from a Zipf law over the id (s = 1): a stand-in for
/// BPE vocabularies, whose low ids are the frequent tokens.
struct Zipf(Vec<f64>);

impl Zipf {
    fn new(vocab: usize) -> Zipf {
        let mut acc = 0.0;
        let cdf = (1..vocab)
            .map(|i| {
                acc += 1.0 / i as f64;
                acc
            })
            .collect::<Vec<_>>();
        let total = acc;
        Zipf(cdf.into_iter().map(|c| c / total).collect())
    }
    fn words(&self, seed: u64, n: usize) -> String {
        let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let u = (s >> 11) as f64 / (1u64 << 53) as f64;
                format!("w{}", 1 + self.0.partition_point(|c| *c < u))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Texts for one batch: synthetic words drawn uniformly or by Zipf, or
/// lines of a texts file.
#[derive(Clone)]
enum Texts {
    Uniform(usize),
    Zipf(Arc<Zipf>),
    Lines(Arc<Vec<String>>),
}

impl Texts {
    fn name(&self) -> &'static str {
        match self {
            Texts::Uniform(_) => "uniform",
            Texts::Zipf(_) => "zipf",
            Texts::Lines(_) => "lines",
        }
    }
    /// Batch `k`: 32 texts of 64 words.
    fn batch(&self, k: u64) -> Vec<String> {
        (0..32u64)
            .map(|i| match self {
                Texts::Uniform(vocab) => synthetic::words(1 + k * 32 + i, 64, *vocab),
                Texts::Zipf(z) => z.words(1 + k * 32 + i, 64),
                Texts::Lines(l) => l[((k * 32 + i) as usize) % l.len()].clone(),
            })
            .collect()
    }
}

/// The table's rows read from the file as tokens need them (`pread`, no
/// cache): a lazy file path, to set the graph's lazy path against.
struct FileRows {
    file: std::fs::File,
    offset: u64,
    dtype: DType,
    rows: usize,
    dims: usize,
}

impl FileRows {
    fn open(path: &Path, name: &str) -> FileRows {
        let file = std::fs::File::open(path).unwrap();
        let mut n = [0u8; 8];
        file.read_exact_at(&mut n, 0).unwrap();
        let n = u64::from_le_bytes(n);
        let mut head = vec![0u8; n as usize];
        file.read_exact_at(&mut head, 8).unwrap();
        let head: serde_json::Value = serde_json::from_slice(&head).unwrap();
        let t = &head[name];
        let dtype = match t["dtype"].as_str().unwrap() {
            "F16" => DType::F16,
            "BF16" => DType::BF16,
            "F32" => DType::F32,
            d => panic!("{d}"),
        };
        let shape: Vec<usize> = t["shape"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as usize)
            .collect();
        FileRows {
            file,
            offset: 8 + n + t["data_offsets"][0].as_u64().unwrap(),
            dtype,
            rows: shape[0],
            dims: shape[1],
        }
    }
}

impl Rows for FileRows {
    fn rows(&self) -> usize {
        self.rows
    }
    fn cols(&self) -> usize {
        self.dims
    }
    fn gather(&self, ids: &[u32]) -> Result<Vec<f32>, EmbedError> {
        let row = self.dims * self.dtype.size_in_bytes();
        let mut buf = vec![0u8; ids.len() * row];
        for (k, &i) in ids.iter().enumerate() {
            self.file.read_exact_at(
                &mut buf[k * row..][..row],
                self.offset + i as u64 * row as u64,
            )?;
        }
        let t = Tensor::from_raw_buffer(&buf, self.dtype, &[ids.len(), self.dims], &Device::Cpu)?;
        Ok(t.to_dtype(DType::F32)?.flatten_all()?.to_vec1()?)
    }
}

/// The model folder under test.
struct Model {
    dir: PathBuf,
    file: String,
    tensor: String,
    bytes: Vec<u8>,
    dtype: DType,
    rows: usize,
    dims: usize,
}

impl Model {
    fn open(dir: &Path) -> Model {
        let file = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .find(|n| n.ends_with(".safetensors"))
            .expect("a .safetensors file");
        let raw = std::fs::read(dir.join(&file)).unwrap();
        let st = candle_core::safetensors::SliceSafetensors::new(&raw).unwrap();
        let tensor = st
            .tensors()
            .into_iter()
            .filter(|(_, v)| v.shape().len() == 2)
            .max_by_key(|(_, v)| v.data().len())
            .map(|(n, _)| n)
            .expect("a 2-d tensor");
        let (bytes, dtype, rows, dims) = safetensors_table(&raw, &tensor).unwrap();
        Model {
            dir: dir.to_path_buf(),
            file,
            tensor,
            bytes,
            dtype,
            rows,
            dims,
        }
    }

    fn raw_mb(&self) -> f64 {
        self.bytes.len() as f64 / 1e6
    }
}

fn o(dims: Option<usize>) -> WordLlamaOptions {
    WordLlamaOptions {
        dims,
        ..Default::default()
    }
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// Embed batch 0 (cold), batch 0 again (warm) and batch 1 (next).
fn batches(g: &EmbedGraph, texts: &Texts) -> (Vec<Vec<f32>>, [f64; 3], f64) {
    let (b0, b1) = (texts.batch(0), texts.batch(1));
    let (want, cold, peak) = measure(|| g.embed(&refs(&b0), 0).unwrap());
    let (_, warm, _) = measure(|| g.embed(&refs(&b0), 0).unwrap());
    let (_, next, _) = measure(|| g.embed(&refs(&b1), 0).unwrap());
    (want, [cold, warm, next], peak)
}

fn lazy<T: Fresh>(
    repo: &Arc<Mutex<Repo<SharedStore<T>>>>,
    m: &Model,
    root: &ikam_kernel::Id,
    dims: Option<usize>,
    narrow: bool,
) -> (EmbedGraph, Arc<GraphRows<SharedStore<T>>>) {
    let spec = wordllama_table_spec(&m.dir, root, &o(dims), narrow).unwrap();
    let mut opened = None;
    let g = EmbedGraph::from_spec_with(&spec, &m.dir, &mut |root: &ikam_kernel::Id, cols| {
        let rows = Arc::new(GraphRows::open(repo.clone(), root, cols)?);
        opened = Some(rows.clone());
        Ok(Table::Rows(Box::new(rows)))
    })
    .unwrap();
    (g, opened.unwrap())
}

/// Load time, peak and lookups of the file path, the pread file path and
/// the stored table at each block size, read whole and piece by piece.
fn loads<T: Fresh>(m: &Model, kinds: &[Texts]) {
    let (file, secs, peak) = measure(|| wordllama(&m.dir, &o(None)).unwrap());
    println!(
        "{}",
        json!({"measure": "load", "arm": "file", "ms": ms(secs), "peak_mb": peak, "raw_mb": m.raw_mb()})
    );
    let mut want = Vec::new();
    for t in kinds {
        let (v, [cold, warm, next], peak) = batches(&file, t);
        println!(
            "{}",
            json!({"measure": "batch32", "arm": "file", "texts": t.name(), "cold_ms": ms(cold),
                   "warm_ms": ms(warm), "next_ms": ms(next), "peak_mb": peak})
        );
        want.push(v);
    }

    // The file read row by row as tokens need them.
    let tok = std::fs::read(m.dir.join("tokenizer.json")).unwrap();
    let (pread, open_s, _) = measure(|| {
        let rows = FileRows::open(&m.dir.join(&m.file), &m.tensor);
        let params = format!("file={}\nrows=pread", m.file);
        EmbedGraph::new(vec![
            Box::new(Tokenize::new("tokenizer.json", &tok, 512, false).unwrap()),
            Box::new(Lookup::from_table(Table::Rows(Box::new(rows)), params, Vec::new()).unwrap()),
            Box::new(Pool(Pooling::Mean)),
            Box::new(L2),
        ])
        .unwrap()
    });
    for (t, w) in kinds.iter().zip(&want) {
        let (v, [cold, warm, next], peak) = batches(&pread, t);
        println!(
            "{}",
            json!({"measure": "batch32", "arm": "file_pread", "texts": t.name(), "open_ms": ms(open_s),
                   "cold_ms": ms(cold), "warm_ms": ms(warm), "next_ms": ms(next), "peak_mb": peak,
                   "max_diff": max_diff(&v, w)})
        );
    }

    for block in [64, 256, 1024] {
        let mut repo = new_repo::<T>();
        let l = TableLayout {
            rows: block,
            bands: Vec::new(),
        };
        let (root, put_s, put_peak) = measure(|| {
            repo.put_table(&m.bytes, m.rows, m.dims, m.dtype, &l)
                .unwrap()
        });
        let stored = store_bytes(&repo);
        let pieces = repo.graph_nodes(&root).unwrap().len() - 1;
        println!(
            "{}",
            json!({"measure": "put", "block": block, "ms": ms(put_s), "peak_mb": put_peak,
                   "pieces": pieces, "stored_mb": stored as f64 / 1e6,
                   "stored_over_raw": stored as f64 / m.bytes.len() as f64})
        );
        let spec = wordllama_table_spec(&m.dir, &root, &o(None), false).unwrap();
        let (whole, secs, peak) = measure(|| {
            EmbedGraph::from_spec_with(&spec, &m.dir, &mut repo.table_resolver()).unwrap()
        });
        println!(
            "{}",
            json!({"measure": "load", "arm": "graph_whole", "block": block, "ms": ms(secs),
                   "peak_mb": peak, "id_differs_from_file": whole.id() != file.id()})
        );
        for (t, w) in kinds.iter().zip(&want) {
            let (v, [cold, warm, next], peak) = batches(&whole, t);
            println!(
                "{}",
                json!({"measure": "batch32", "arm": "graph_whole", "block": block, "texts": t.name(),
                       "cold_ms": ms(cold), "warm_ms": ms(warm), "next_ms": ms(next),
                       "peak_mb": peak, "max_diff": max_diff(&v, w)})
            );
        }
        drop(whole);
        let shared = reader(&repo);
        for (t, w) in kinds.iter().zip(&want) {
            let ((g, rows), open_s, _) = measure(|| lazy(&shared, m, &root, None, false));
            let b0 = t.batch(0);
            let (v, cold, peak) = measure(|| g.embed(&refs(&b0), 0).unwrap());
            let (p0, b0r) = rows.reads();
            let (_, warm, _) = measure(|| g.embed(&refs(&b0), 0).unwrap());
            let b1 = t.batch(1);
            let (_, next, _) = measure(|| g.embed(&refs(&b1), 0).unwrap());
            let (p1, b1r) = rows.reads();
            println!(
                "{}",
                json!({"measure": "batch32", "arm": "graph_lazy", "block": block, "texts": t.name(),
                       "open_ms": ms(open_s), "cold_ms": ms(cold), "warm_ms": ms(warm),
                       "next_ms": ms(next), "peak_mb": peak, "pieces": pieces,
                       "cold_pieces_read": p0, "cold_mb_read": b0r as f64 / 1e6,
                       "next_pieces_read": p1 - p0, "next_mb_read": (b1r - b0r) as f64 / 1e6,
                       "max_diff": max_diff(&v, w), "id_equals_whole": g.id() == wordllama_id(m, &repo, &root)})
            );
        }
    }
}

fn wordllama_id<T: Fresh>(
    m: &Model,
    repo: &Repo<SharedStore<T>>,
    root: &ikam_kernel::Id,
) -> String {
    let spec = wordllama_table_spec(&m.dir, root, &o(None), false).unwrap();
    EmbedGraph::from_spec_with(&spec, &m.dir, &mut repo.table_resolver())
        .unwrap()
        .id()
        .to_string()
}

/// Matryoshka widths: a banded table read only as far as a width needs.
fn bands<T: Fresh>(m: &Model, kinds: &[Texts]) {
    let d = m.dims;
    let ends: Vec<usize> = [d / 16, d / 8, d / 4, d / 2, d]
        .into_iter()
        .filter(|e| *e > 0)
        .collect();
    let mut repo = new_repo::<T>();
    let l = TableLayout {
        rows: 256,
        bands: ends.clone(),
    };
    let (root, put_s, _) = measure(|| {
        repo.put_table(&m.bytes, m.rows, m.dims, m.dtype, &l)
            .unwrap()
    });
    let stored = store_bytes(&repo);
    println!(
        "{}",
        json!({"measure": "put", "block": 256, "bands": ends, "ms": ms(put_s),
               "pieces": repo.graph_nodes(&root).unwrap().len() - 1,
               "stored_mb": stored as f64 / 1e6, "stored_over_raw": stored as f64 / m.bytes.len() as f64})
    );
    let shared = reader(&repo);
    for width in [d / 16, d / 4, d] {
        let file = wordllama(&m.dir, &o(Some(width))).unwrap();
        let spec = wordllama_table_spec(&m.dir, &root, &o(Some(width)), true).unwrap();
        let (whole, secs, peak) = measure(|| {
            EmbedGraph::from_spec_with(&spec, &m.dir, &mut repo.table_resolver()).unwrap()
        });
        let (_, fsecs, fpeak) = measure(|| wordllama(&m.dir, &o(Some(width))).unwrap());
        println!(
            "{}",
            json!({"measure": "load", "arm": "graph_whole_narrow", "dims": width, "ms": ms(secs),
                   "peak_mb": peak, "file_ms": ms(fsecs), "file_peak_mb": fpeak})
        );
        drop(whole);
        for t in kinds {
            let b0 = t.batch(0);
            let want = file.embed(&refs(&b0), 0).unwrap();
            let (g, rows) = lazy(&shared, m, &root, Some(width), true);
            let (v, cold, peak) = measure(|| g.embed(&refs(&b0), 0).unwrap());
            let (p, b) = rows.reads();
            println!(
                "{}",
                json!({"measure": "batch32", "arm": "graph_lazy_narrow", "dims": width,
                       "texts": t.name(), "cold_ms": ms(cold), "peak_mb": peak,
                       "pieces_read": p, "mb_read": b as f64 / 1e6, "max_diff": max_diff(&v, &want),
                       "id_differs_from_truncate": g.id() != lazy(&shared, m, &root, Some(width), false).0.id()})
            );
        }
    }
}

/// Stored bytes as f16 and as f32.
fn types<T: Fresh>(m: &Model) {
    let t = Tensor::from_raw_buffer(&m.bytes, m.dtype, &[m.rows, m.dims], &Device::Cpu).unwrap();
    for dtype in [m.dtype, DType::F32] {
        let bytes = if dtype == m.dtype {
            m.bytes.clone()
        } else {
            t.to_dtype(DType::F32)
                .unwrap()
                .flatten_all()
                .unwrap()
                .to_vec1::<f32>()
                .unwrap()
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect()
        };
        let mut repo = new_repo::<T>();
        let l = TableLayout::default();
        repo.put_table(&bytes, m.rows, m.dims, dtype, &l).unwrap();
        let stored = store_bytes(&repo);
        println!(
            "{}",
            json!({"measure": "dtype", "dtype": format!("{dtype:?}"), "block": 256,
                   "raw_mb": bytes.len() as f64 / 1e6, "stored_mb": stored as f64 / 1e6,
                   "stored_over_raw": stored as f64 / bytes.len() as f64})
        );
    }
}

/// Rows to change: `frac` of them, scattered uniformly, scattered by the
/// Zipf law (a fine-tune touches frequent tokens), or one contiguous run.
fn changed(rows: usize, frac: f64, pattern: &str, z: &Zipf) -> Vec<usize> {
    let n = ((rows as f64 * frac).round() as usize).max(1);
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut pick = std::collections::BTreeSet::new();
    match pattern {
        "contiguous" => pick.extend(rows / 3..rows / 3 + n),
        "scattered" => {
            while pick.len() < n {
                pick.insert((next() % rows as u64) as usize);
            }
        }
        "zipf" => {
            while pick.len() < n.min(rows - 1) {
                let u = (next() >> 11) as f64 / (1u64 << 53) as f64;
                pick.insert(1 + z.0.partition_point(|c| *c < u));
            }
        }
        p => panic!("{p}"),
    }
    pick.into_iter().collect()
}

/// A second version of the table: `frac` of its rows changed (every value
/// in a changed row moves by its last bit), or `frac` more rows appended.
fn version(m: &Model, frac: f64, pattern: &str, z: &Zipf) -> (Vec<u8>, usize) {
    let row = m.dims * m.dtype.size_in_bytes();
    let size = m.dtype.size_in_bytes();
    if pattern == "appended" {
        let extra = ((m.rows as f64 * frac).round() as usize).max(1);
        // New rows drawn like the synthetic table's (normal, in its type).
        let t = Tensor::randn(0f32, 1.0, (extra, m.dims), &Device::Cpu)
            .unwrap()
            .to_dtype(m.dtype)
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rows.safetensors");
        candle_core::safetensors::save(&std::collections::HashMap::from([("x", t)]), &path)
            .unwrap();
        let (rows, ..) = safetensors_table(&std::fs::read(&path).unwrap(), "x").unwrap();
        assert_eq!(rows.len(), extra * row);
        let mut v = m.bytes.clone();
        v.extend_from_slice(&rows);
        return (v, m.rows + extra);
    }
    let mut v = m.bytes.clone();
    for r in changed(m.rows, frac, pattern, z) {
        for x in v[r * row..][..row].chunks_mut(size) {
            x[0] ^= 1;
        }
    }
    (v, m.rows)
}

/// A safetensors file holding `bytes` as the one tensor `name`.
fn safetensors_file(bytes: &[u8], dtype: DType, rows: usize, dims: usize, name: &str) -> Vec<u8> {
    let head = json!({name: {"dtype": format!("{dtype:?}").to_uppercase(),
                             "shape": [rows, dims], "data_offsets": [0, bytes.len()]}})
    .to_string();
    let mut f = (head.len() as u64).to_le_bytes().to_vec();
    f.extend_from_slice(head.as_bytes());
    f.extend_from_slice(bytes);
    f
}

/// Bytes a second version adds next to the first: the table as pieces at
/// each block size (stored plain, or planned so a piece may be slices of
/// earlier ones), against the file stored as one content (the slice
/// search at the default read weight; none at the heavy one).
fn sharing<T: Fresh>(m: &Model, quick: bool) {
    let z = Zipf::new(m.rows);
    let blocks: &[usize] = if quick { &[256] } else { &[64, 256, 1024] };
    let all = ["scattered", "zipf", "contiguous", "appended"];
    let only = std::env::var("IKAM_E466_PATTERNS").ok();
    let patterns: Vec<&str> = match &only {
        Some(p) => all
            .into_iter()
            .filter(|a| p.split(',').any(|x| x == *a))
            .collect(),
        None if quick => vec!["scattered"],
        None => all.to_vec(),
    };
    for &frac in &[0.01, 0.10] {
        for &pattern in &patterns {
            let (v2, rows2) = version(m, frac, pattern, &z);
            for &block in blocks {
                let l = TableLayout {
                    rows: block,
                    bands: Vec::new(),
                };
                for planned in [false, true] {
                    let put = |repo: &mut Repo<SharedStore<T>>, b: &[u8], rows| {
                        if planned {
                            repo.put_table_planned(b, rows, m.dims, m.dtype, &l)
                        } else {
                            repo.put_table(b, rows, m.dims, m.dtype, &l)
                        }
                        .unwrap()
                    };
                    let mut repo = new_repo::<T>();
                    let (_, secs1, _) = measure(|| put(&mut repo, &m.bytes, m.rows));
                    let one = store_bytes(&repo);
                    let (root, secs, _) = measure(|| put(&mut repo, &v2, rows2));
                    let added = store_bytes(&repo) - one;
                    // Reading the second version whole, and one batch's
                    // pieces of it.
                    let (_, rsecs, _) = measure(|| repo.table_rows(&root, None).unwrap());
                    let shared = reader(&repo);
                    let (g, _) = lazy(&shared, m, &root, None, false);
                    let b0 = Texts::Zipf(Arc::new(Zipf::new(rows2))).batch(0);
                    let (_, lsecs, _) = measure(|| g.embed(&refs(&b0), 0).unwrap());
                    println!(
                        "{}",
                        json!({"measure": "sharing", "arm": if planned { "graph_planned" } else { "graph" },
                               "block": block, "pattern": pattern, "frac": frac,
                               "v1_mb": one as f64 / 1e6, "added_mb": added as f64 / 1e6,
                               "added_over_v1": added as f64 / one as f64, "put1_ms": ms(secs1),
                               "put2_ms": ms(secs), "read2_ms": ms(rsecs), "lazy2_zipf_batch_ms": ms(lsecs)})
                    );
                }
            }
            let f1 = safetensors_file(&m.bytes, m.dtype, m.rows, m.dims, &m.tensor);
            let f2 = safetensors_file(&v2, m.dtype, rows2, m.dims, &m.tensor);
            for (weight, name) in [(0.001, "default"), (48.8, "heavy")] {
                let mut repo = new_repo::<T>();
                repo.read_weight = weight;
                repo.put_content(&f1).unwrap();
                let one = store_bytes(&repo);
                let (put, secs, _) = measure(|| repo.put_content(&f2).unwrap());
                let added = store_bytes(&repo) - one;
                let (back, rsecs, _) = measure(|| repo.read_content(&put.id).unwrap());
                assert!(back == f2);
                println!(
                    "{}",
                    json!({"measure": "sharing", "arm": format!("file_{name}_weight"), "pattern": pattern,
                           "frac": frac, "v1_mb": one as f64 / 1e6, "added_mb": added as f64 / 1e6,
                           "added_over_v1": added as f64 / one as f64, "put2_ms": ms(secs),
                           "read2_ms": ms(rsecs)})
                );
            }
        }
    }
}

fn run<T: Fresh>(m: &Model, kinds: &[Texts], quick: bool) {
    // `IKAM_E466_PATTERNS=a,b` runs only the sharing measures, for those
    // patterns.
    if std::env::var_os("IKAM_E466_PATTERNS").is_none() {
        loads::<T>(m, kinds);
        bands::<T>(m, kinds);
        types::<T>(m);
    }
    sharing::<T>(m, quick);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quick = std::env::var_os("IKAM_E466_QUICK").is_some();
    let tmp = tempfile::tempdir().unwrap();
    let (dir, lines) = match args.first().map(String::as_str) {
        Some("synth") => {
            let vocab = args.get(1).map_or(32_000, |v| v.parse().unwrap());
            let dims = args.get(2).map_or(512, |v| v.parse().unwrap());
            synthetic::wordllama_folder(tmp.path(), vocab, dims, DType::F16, "wl.safetensors")
                .unwrap();
            (tmp.path().to_path_buf(), None)
        }
        Some("full-shape") => {
            synthetic::wordllama_folder(tmp.path(), 128_256, 1024, DType::F16, "wl.safetensors")
                .unwrap();
            (tmp.path().to_path_buf(), None)
        }
        Some("folder") => {
            let lines = args.get(2).map(|p| {
                Arc::new(
                    std::fs::read_to_string(p)
                        .unwrap()
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>(),
                )
            });
            (PathBuf::from(&args[1]), lines)
        }
        _ => {
            eprintln!(
                "usage: e466_graph_tables synth [VOCAB DIMS] | full-shape | folder DIR [TEXTS]"
            );
            std::process::exit(2);
        }
    };
    let m = Model::open(&dir);
    println!(
        "{}",
        json!({"measure": "model", "rows": m.rows, "dims": m.dims, "dtype": format!("{:?}", m.dtype),
               "raw_mb": m.raw_mb()})
    );
    let kinds = match lines {
        Some(l) => vec![Texts::Lines(l)],
        None => vec![
            Texts::Uniform(m.rows),
            Texts::Zipf(Arc::new(Zipf::new(m.rows))),
        ],
    };
    if std::env::var_os("IKAM_E466_STORE").is_some() {
        run::<FsStore>(&m, &kinds, quick);
    } else {
        run::<MemStore>(&m, &kinds, quick);
    }
}
