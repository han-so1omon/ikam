//! E500: OfficeQA Pro V2's pages and questions embedded by ikam's own
//! embedder (E464's graph of stages), as a vector set for
//! experiments/officeqa/officeqa_bench.py.
//!
//!   cargo run --release --features embed --example e500_officeqa_embed -- \
//!       MODEL_DIR DATA_DIR NAME [--dims D] [--max-tokens N]
//!
//! MODEL_DIR is a model folder as `TextEmbedder::open` takes it (for
//! WordLlama: `tokenizer.json` and one `.safetensors`). DATA_DIR is
//! prepare.py's output: pages.tsv (`key<TAB>text`, newlines as U+001E) and
//! queries.tsv (the question last). Writes DATA_DIR/vectors/NAME/ with
//! pages.f32 and queries.f32 (one unit f32 vector a row, little-endian, in
//! the files' order) and vectors.json.
//!
//! Without --max-tokens the embedder is `TextEmbedder::open(MODEL_DIR,
//! dims)`, the entry point as it stands (WordLlama cut at 512 tokens).
//! With it, a WordLlama graph cut at N tokens instead (Python's WordLlama
//! does not cut, so a large N is the one to compare with it), with no
//! prefixes, as the entry point. Texts are embedded shortest first, in
//! batches of 32, so a batch pads to little; each text's vector does not
//! depend on its batch. Pages are also counted in tokens, to say how many
//! the cut shortens. One JSON line on stdout. Nothing is downloaded.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use ikam_kernel::embed_graph::{Role, TextEmbedder, Tokenize, WordLlamaOptions, wordllama};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: MODEL_DIR DATA_DIR NAME [--dims D] [--max-tokens N]");
        std::process::exit(2);
    }
    let (model, data, name) = (Path::new(&args[0]), Path::new(&args[1]), &args[2]);
    let mut dims = None;
    let mut max_tokens = None;
    let mut rest = args[3..].iter();
    while let Some(a) = rest.next() {
        let v = rest.next().and_then(|v| v.parse::<usize>().ok());
        match (a.as_str(), v) {
            ("--dims", Some(v)) => dims = Some(v),
            ("--max-tokens", Some(v)) => max_tokens = Some(v),
            _ => {
                eprintln!("bad argument {a}");
                std::process::exit(2);
            }
        }
    }

    let t = Instant::now();
    let embedder = match max_tokens {
        None => TextEmbedder::open(model, dims).expect("open model folder"),
        Some(n) => {
            let o = WordLlamaOptions {
                dims,
                max_tokens: n,
                special: false,
                ..WordLlamaOptions::default()
            };
            TextEmbedder {
                graph: wordllama(model, &o).expect("open WordLlama folder"),
                query_prefix: String::new(),
                passage_prefix: String::new(),
                batch: 32,
            }
        }
    };
    let open_s = t.elapsed().as_secs_f64();

    let read = |file: &str| std::fs::read_to_string(data.join(file)).expect(file);
    let pages: Vec<String> = read("pages.tsv")
        .lines()
        .map(|l| {
            l.split_once('\t')
                .map_or("", |x| x.1)
                .replace('\u{1e}', "\n")
        })
        .collect();
    let queries: Vec<String> = read("queries.tsv")
        .lines()
        .map(|l| l.splitn(4, '\t').nth(3).unwrap_or("").to_string())
        .collect();

    let out = data.join("vectors").join(name);
    std::fs::create_dir_all(&out).expect("vectors folder");
    let t = Instant::now();
    write_vectors(&embedder, &pages, Role::Passage, &out.join("pages.f32"));
    let pages_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    write_vectors(&embedder, &queries, Role::Query, &out.join("queries.f32"));
    let queries_s = t.elapsed().as_secs_f64();

    let cut = max_tokens.unwrap_or(512);
    let (over, p50, p95, max) = token_counts(model, &pages, cut);
    let meta = format!(
        concat!(
            "{{\"model\": \"ikam E464 graph ({name})\", \"dim\": {dim}, ",
            "\"graph_id\": \"{id}\", \"max_tokens\": {cut}, \"parity\": \"{parity}\"}}"
        ),
        name = name,
        dim = embedder.dims(),
        id = embedder.id(),
        cut = cut,
        parity = parity_group(model, embedder.dims()),
    );
    std::fs::write(out.join("vectors.json"), meta).expect("vectors.json");
    println!(
        concat!(
            "{{\"vectors\": \"{name}\", \"dim\": {dim}, \"max_tokens\": {cut}, ",
            "\"pages\": {pages}, \"queries\": {queries}, \"open_s\": {open:.2}, ",
            "\"pages_s\": {ps:.1}, \"pages_per_s\": {pps:.0}, \"queries_s\": {qs:.2}, ",
            "\"pages_over_cut\": {over}, \"page_tokens_p50\": {p50}, ",
            "\"page_tokens_p95\": {p95}, \"page_tokens_max\": {max}, \"graph_id\": \"{id}\"}}"
        ),
        name = name,
        dim = embedder.dims(),
        cut = cut,
        pages = pages.len(),
        queries = queries.len(),
        open = open_s,
        ps = pages_s,
        pps = pages.len() as f64 / pages_s.max(1e-9),
        qs = queries_s,
        over = over,
        p50 = p50,
        p95 = p95,
        max = max,
        id = embedder.id(),
    );
}

/// The parity group a Python vector set of the same model writes
/// (prepare.py): the model folder's WordLlama kind, by its safetensors
/// file name, at this width.
fn parity_group(model: &Path, dims: usize) -> String {
    let st = std::fs::read_dir(model)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(".safetensors"))
        .unwrap_or_default();
    let kind = st.split('_').next().unwrap_or("model");
    format!("wordllama-{kind}-{dims}")
}

/// Pages longer than `cut` tokens, and the 50th, 95th percentile and
/// largest page length, counted by the folder's `tokenizer.json` without
/// special tokens (zeros when the folder has none).
fn token_counts(model: &Path, pages: &[String], cut: usize) -> (usize, usize, usize, usize) {
    let Ok(bytes) = std::fs::read(model.join("tokenizer.json")) else {
        return (0, 0, 0, 0);
    };
    let tok = Tokenize::new("tokenizer.json", &bytes, 1 << 30, false).expect("tokenizer");
    let mut n: Vec<usize> = pages
        .iter()
        .map(|p| tok.ids(p).expect("tokenize").len())
        .collect();
    n.sort_unstable();
    let at = |q: f64| {
        n.get(((n.len() as f64 - 1.0) * q) as usize)
            .copied()
            .unwrap_or(0)
    };
    (
        n.iter().filter(|&&k| k > cut).count(),
        at(0.5),
        at(0.95),
        at(1.0),
    )
}

/// Embed `texts` shortest first and write their vectors in `texts`' order.
fn write_vectors(e: &TextEmbedder, texts: &[String], role: Role, path: &Path) {
    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|&i| texts[i].len());
    let dim = e.dims();
    let mut rows = vec![0f32; texts.len() * dim];
    let chunk = e.batch.max(1) * 64;
    for part in order.chunks(chunk) {
        let refs: Vec<&str> = part.iter().map(|&i| texts[i].as_str()).collect();
        let vecs = e.embed(&refs, role).expect("embed");
        for (&i, v) in part.iter().zip(vecs) {
            assert_eq!(v.len(), dim);
            rows[i * dim..(i + 1) * dim].copy_from_slice(&v);
        }
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).expect("vector file"));
    for x in rows {
        f.write_all(&x.to_le_bytes()).expect("write");
    }
    f.flush().expect("flush");
}
