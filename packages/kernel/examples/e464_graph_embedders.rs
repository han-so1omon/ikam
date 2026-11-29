//! E464: embedders as graphs of stages, measured against direct
//! implementations, with corpus re-embedding through derivations.
//!
//!   cargo run --release --features embed --example e464_graph_embedders -- synth [VOCAB DIMS DOCS]
//!   cargo run --release --features embed --example e464_graph_embedders -- full-shape
//!   cargo run --release --features embed --example e464_graph_embedders -- bert-shape [TEXTS]
//!   cargo run --release --features embed --example e464_graph_embedders -- folder MODEL_DIR [DOCS]
//!
//! `synth` builds a random WordLlama-shaped folder (a word vocabulary of
//! VOCAB, a VOCAB x DIMS matrix) in a temporary directory; `full-shape`
//! does so at WordLlama l3-supercat's shape (128,256 x 1024, f16);
//! `bert-shape` compares E387's embedder with its graph on random weights
//! of bge-small's shape. `folder` runs on a model folder you provide (a
//! WordLlama folder: `tokenizer.json` and one `.safetensors`; or a BERT
//! folder as E387 reads it). Nothing is downloaded. Texts are synthetic
//! words (`w1 w2 ...`), which a real tokenizer splits as it splits any text.
//! One JSON line per measure on stdout.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use candle_core::{DType, Device};
use ikam_kernel::embed::Embedder;
use ikam_kernel::embed_graph::{
    CorpusOptions, Tokenize, WordLlamaOptions, bert, synthetic, wordllama,
};
use ikam_kernel::{Arg, Id, MemStore, Node, Repo, Store, Target};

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
/// it started.
fn measure<T>(f: impl FnOnce() -> T) -> (T, f64, usize) {
    let base = HEAP.load(Relaxed);
    PEAK.store(base, Relaxed);
    let at = Instant::now();
    let v = f();
    (v, at.elapsed().as_secs_f64(), PEAK.load(Relaxed) - base)
}

fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y).map(|(p, q)| (p - q).abs()))
        .fold(0.0, f32::max)
}

/// E452's fast store options (E261 plain hot writes, E294 read cache,
/// E138 read memo) when `IKAM_E464_FAST` is set; the defaults otherwise.
fn new_repo() -> Repo<MemStore> {
    let mut r = Repo::new(MemStore::default());
    if std::env::var_os("IKAM_E464_FAST").is_some() {
        r.plain_hot_writes = true;
        r.read_cache = 512 << 20;
        r.read_memo = true;
    }
    r
}

fn store_bytes(r: &Repo<MemStore>) -> usize {
    let s = r.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.read(i).unwrap().len())
        .sum()
}

/// WordLlama by hand: each text's token rows summed in a plain loop.
struct Direct {
    tok: Tokenize,
    table: Vec<f32>,
    width: usize,
}

impl Direct {
    fn open(dir: &Path, file: &str, max_tokens: usize) -> Direct {
        let tok = std::fs::read(dir.join("tokenizer.json")).unwrap();
        let tok = Tokenize::new("tokenizer.json", &tok, max_tokens, false).unwrap();
        let map = candle_core::safetensors::load(dir.join(file), &Device::Cpu).unwrap();
        let t = map
            .values()
            .find(|t| t.rank() == 2)
            .unwrap()
            .to_dtype(DType::F32)
            .unwrap();
        let width = t.dims2().unwrap().1;
        let table = t.flatten_all().unwrap().to_vec1().unwrap();
        Direct { tok, table, width }
    }

    fn embed(&self, texts: &[&str], dims: usize) -> Vec<Vec<f32>> {
        texts
            .iter()
            .map(|t| {
                let ids = self.tok.ids(t).unwrap();
                let mut v = vec![0f32; dims];
                for &i in &ids {
                    let row = &self.table[i as usize * self.width..][..dims];
                    for (a, b) in v.iter_mut().zip(row) {
                        *a += b;
                    }
                }
                let n = ids.len().max(1) as f32;
                v.iter_mut().for_each(|x| *x /= n);
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    v.iter_mut().for_each(|x| *x /= norm);
                }
                v
            })
            .collect()
    }
}

fn corpus(repo: &mut Repo<MemStore>, docs: &BTreeMap<String, String>) -> Id {
    let nodes = docs
        .iter()
        .map(|(label, text)| Node {
            label: label.clone(),
            target: Target::Content(Arg::Whole(repo.put_content(text.as_bytes()).unwrap().id)),
            edges: Vec::new(),
        })
        .collect();
    repo.put_graph(nodes).unwrap()
}

fn texts(n: usize, words: usize, vocab: usize, seed: u64) -> Vec<String> {
    (0..n)
        .map(|i| synthetic::words(seed + i as u64, words, vocab))
        .collect()
}

/// Graph against direct, at each width.
fn speed(dir: &Path, file: &str, vocab: usize, width: usize, n: usize, words: usize) {
    let owned = texts(n, words, vocab, 1);
    let t: Vec<&str> = owned.iter().map(String::as_str).collect();
    let (direct, open_d, mem_d) = measure(|| Direct::open(dir, file, 512));
    println!(
        "{{\"measure\":\"open\",\"impl\":\"direct\",\"seconds\":{open_d:.3},\"peak_bytes\":{mem_d}}}"
    );
    let mut dims = vec![width];
    dims.extend([512, 256, 128, 64].into_iter().filter(|d| *d < width));
    for d in dims {
        let o = WordLlamaOptions {
            dims: (d < width).then_some(d),
            ..e464()
        };
        let (g, open_g, mem_g) = measure(|| wordllama(dir, &o).unwrap());
        if d == width {
            println!(
                "{{\"measure\":\"open\",\"impl\":\"graph\",\"seconds\":{open_g:.3},\"peak_bytes\":{mem_g}}}"
            );
        }
        let (want, sd, md) = measure(|| direct.embed(&t, d));
        for batch in [1, 32] {
            let (got, sg, mg) = measure(|| g.embed(&t, batch).unwrap());
            println!(
                "{{\"measure\":\"speed\",\"dims\":{d},\"texts\":{n},\"words\":{words},\"batch\":{batch},\"graph_ms_per_1k\":{:.1},\"direct_ms_per_1k\":{:.1},\"graph_peak\":{mg},\"direct_peak\":{md},\"max_abs_diff\":{:e}}}",
                sg * 1000.0 * 1000.0 / n as f64,
                sd * 1000.0 * 1000.0 / n as f64,
                max_diff(&got, &want)
            );
        }
    }
}

/// E464's WordLlama spec: candle's sums, as measured then (new specs add in
/// f64 since E469).
fn e464() -> WordLlamaOptions {
    WordLlamaOptions {
        order: None,
        ..Default::default()
    }
}

/// Re-embedding a corpus where 1% and 10% of the documents changed.
fn reuse(dir: &Path, vocab: usize, docs_n: usize, words: usize) {
    let g = wordllama(dir, &e464()).unwrap();
    let mut docs: BTreeMap<String, String> = texts(docs_n, words, vocab, 10)
        .into_iter()
        .enumerate()
        .map(|(i, t)| (format!("doc/{i:06}"), t))
        .collect();
    let mut repo = new_repo();
    let v1 = corpus(&mut repo, &docs);
    let o = CorpusOptions::default();
    let before = store_bytes(&repo);
    let (a, s, _) = measure(|| repo.embed_corpus(&g, &v1, None, &o).unwrap());
    let added = store_bytes(&repo) - before;
    println!(
        "{{\"measure\":\"corpus\",\"step\":\"v1 full\",\"docs\":{docs_n},\"embedded\":{},\"seconds\":{s:.3},\"store_added\":{added},\"per_doc\":{:.0}}}",
        a.stats.embedded,
        added as f64 / docs_n as f64
    );
    let (hit, s, _) = measure(|| repo.embed_corpus(&g, &v1, None, &o).unwrap());
    assert!(hit.stats.hit);
    println!(
        "{{\"measure\":\"corpus\",\"step\":\"rerun\",\"hit\":true,\"us\":{:.1}}}",
        s * 1e6
    );
    let mut prev = v1;
    for (round, pct) in [1usize, 10].into_iter().enumerate() {
        let k = docs_n * pct / 100;
        for j in 0..k {
            let i = (j * 7919 + round * 31) % docs_n;
            docs.insert(
                format!("doc/{i:06}"),
                synthetic::words(1_000_000 + (round * docs_n + j) as u64, words, vocab),
            );
        }
        let v = corpus(&mut repo, &docs);
        let before = store_bytes(&repo);
        let (b, s, _) = measure(|| repo.embed_corpus(&g, &v, Some(&prev), &o).unwrap());
        let added = store_bytes(&repo) - before;
        let mut fresh = new_repo();
        let vf = corpus(&mut fresh, &docs);
        let (full, sf, _) = measure(|| fresh.embed_corpus(&g, &vf, None, &o).unwrap());
        println!(
            "{{\"measure\":\"corpus\",\"step\":\"{pct}% changed\",\"changed\":{k},\"embedded\":{},\"reused\":{},\"reuse\":{:.4},\"seconds\":{s:.3},\"full_seconds\":{sf:.3},\"speedup\":{:.1},\"store_added\":{added},\"same_root_as_full\":{}}}",
            b.stats.embedded,
            b.stats.reused,
            b.stats.reused as f64 / b.stats.docs as f64,
            sf / s,
            full.output == b.output
        );
        prev = v;
    }
    // Matryoshka widths from kept pooled vectors.
    let mut repo = new_repo();
    let v1 = corpus(&mut repo, &docs);
    let width = g.dims();
    let mut widths = vec![width];
    widths.extend([512, 256, 128, 64].into_iter().filter(|d| *d < width));
    let keep = CorpusOptions {
        keep: g.pooled_at(),
        ..Default::default()
    };
    for d in widths {
        let gd = wordllama(
            dir,
            &WordLlamaOptions {
                dims: Some(d),
                ..e464()
            },
        )
        .unwrap();
        let before = store_bytes(&repo);
        let (r, s, _) = measure(|| repo.embed_corpus(&gd, &v1, None, &keep).unwrap());
        let added = store_bytes(&repo) - before;
        let mut alone = new_repo();
        let va = corpus(&mut alone, &docs);
        let (p, sp, _) = measure(|| alone.embed_corpus(&gd, &va, None, &o).unwrap());
        println!(
            "{{\"measure\":\"matryoshka\",\"dims\":{d},\"embedded\":{},\"resumed\":{},\"seconds\":{s:.3},\"from_scratch_seconds\":{sp:.3},\"store_added\":{added},\"same_root\":{}}}",
            r.stats.embedded,
            r.stats.resumed,
            p.output == r.output
        );
    }
}

fn synth(vocab: usize, width: usize, docs: usize, dtype: DType, n: usize) {
    let dir = tempfile::tempdir().unwrap();
    let (_, s, _) = measure(|| {
        synthetic::wordllama_folder(dir.path(), vocab, width, dtype, "wordllama.safetensors")
            .unwrap()
    });
    println!(
        "{{\"measure\":\"folder\",\"vocab\":{vocab},\"dims\":{width},\"dtype\":\"{dtype:?}\",\"seconds\":{s:.2},\"bytes\":{}}}",
        std::fs::metadata(dir.path().join("wordllama.safetensors"))
            .unwrap()
            .len()
    );
    speed(dir.path(), "wordllama.safetensors", vocab, width, n, 64);
    if docs > 0 {
        reuse(dir.path(), vocab, docs, 64);
    }
}

const BGE_SMALL_SHAPE: &str = r#"{"vocab_size": 30522, "hidden_size": 384, "num_hidden_layers": 12,
 "num_attention_heads": 12, "intermediate_size": 1536, "hidden_act": "gelu",
 "hidden_dropout_prob": 0.1, "max_position_embeddings": 512, "type_vocab_size": 2,
 "initializer_range": 0.02, "layer_norm_eps": 1e-12, "pad_token_id": 0,
 "classifier_dropout": null, "model_type": "bert"}"#;

fn bert_shape(n: usize) {
    use candle_nn::{VarBuilder, VarMap};
    use candle_transformers::models::bert::{BertModel, Config};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.json"), BGE_SMALL_SHAPE).unwrap();
    let cfg: Config = serde_json::from_str(BGE_SMALL_SHAPE).unwrap();
    let vm = VarMap::new();
    BertModel::load(VarBuilder::from_varmap(&vm, DType::F32, &Device::Cpu), &cfg).unwrap();
    vm.save(dir.path().join("model.safetensors")).unwrap();
    std::fs::write(
        dir.path().join("tokenizer.json"),
        synthetic::word_tokenizer(30522),
    )
    .unwrap();
    compare_bert(dir.path(), n, 30522);
}

fn compare_bert(dir: &Path, n: usize, vocab: usize) {
    let (e, so, mo) = measure(|| Embedder::open(dir, None, 512).unwrap());
    let (g, sg, mg) = measure(|| bert(dir, 512).unwrap());
    println!(
        "{{\"measure\":\"open\",\"model\":\"bert\",\"e387_seconds\":{so:.3},\"e387_peak\":{mo},\"graph_seconds\":{sg:.3},\"graph_peak\":{mg}}}"
    );
    for words in [16, 62] {
        let owned = texts(n, words, vocab, 3);
        let t: Vec<&str> = owned.iter().map(String::as_str).collect();
        // E387 embeds a call as one batch; the graph in batches of 32.
        let (want, se, me) = measure(|| {
            t.chunks(32)
                .flat_map(|c| e.embed(c).unwrap())
                .collect::<Vec<_>>()
        });
        let (got, sg, mg) = measure(|| g.embed(&t, 32).unwrap());
        println!(
            "{{\"measure\":\"bert\",\"texts\":{n},\"words\":{words},\"graph_ms_per_1k\":{:.0},\"e387_ms_per_1k\":{:.0},\"graph_peak\":{mg},\"e387_peak\":{me},\"max_abs_diff\":{:e},\"bit_equal\":{}}}",
            sg * 1e6 / n as f64,
            se * 1e6 / n as f64,
            max_diff(&got, &want),
            got == want
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize, d: usize| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(d);
    match args.first().map(String::as_str) {
        Some("synth") => synth(
            num(1, 32_000),
            num(2, 1024),
            num(3, 10_000),
            DType::F32,
            1000,
        ),
        Some("full-shape") => synth(128_256, 1024, 0, DType::F16, 1000),
        Some("bert-shape") => bert_shape(num(1, 128)),
        Some("folder") => {
            let dir = Path::new(args.get(1).expect("MODEL_DIR"));
            let docs = num(2, 2000);
            let g = ikam_kernel::embed_graph::TextEmbedder::open(dir, None).unwrap();
            println!(
                "{{\"measure\":\"model\",\"id\":\"{}\",\"dims\":{},\"stages\":{:?}}}",
                g.id(),
                g.dims(),
                g.graph
                    .stages()
                    .iter()
                    .map(|s| s.kind())
                    .collect::<Vec<_>>()
            );
            if dir.join("config.json").exists()
                && g.graph.stages().len() == 5
                && g.graph.stages()[2].kind() == "bert-encoder"
            {
                compare_bert(dir, 256, 1000);
            } else {
                let file = std::fs::read_dir(dir)
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .find(|n| n.ends_with(".safetensors"))
                    .unwrap();
                let width = g.dims();
                speed(dir, &file, 1000, width, 1000, 64);
                reuse(dir, 1000, docs, 64);
            }
        }
        _ => {
            eprintln!(
                "usage: e464_graph_embedders synth [VOCAB DIMS DOCS] | full-shape | bert-shape [TEXTS] | folder MODEL_DIR [DOCS]"
            );
            std::process::exit(2);
        }
    }
    // The process's peak resident memory (Linux).
    if let Ok(st) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = st.lines().find(|l| l.starts_with("VmHWM"))
    {
        let kb: String = l.chars().filter(char::is_ascii_digit).collect();
        println!("{{\"measure\":\"process\",\"peak_resident_kb\":{kb}}}");
    }
}
