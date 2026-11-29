//! E464: embedders as graphs of stages. On synthetic weights built here
//! (no model is downloaded): WordLlama's graph equals a plain loop, E387's
//! BERT as a graph equals `Embedder::embed`, ids change with any node, a
//! spec read back from a store builds the same embedder, and a corpus
//! re-embedded after a few documents change runs only those documents.
//! E469: new WordLlama specs add in f64 by default, bit for bit a plain
//! loop with f64 sums, and take any order, candle's included, by name.
#![cfg(feature = "embed")]

use std::collections::BTreeMap;
use std::path::Path;

use candle_core::{DType, Device};
use candle_nn::{VarBuilder, VarMap};
use candle_transformers::models::bert::{BertModel, Config};
use ikam_kernel::embed::{EmbedError, Embedder};
use ikam_kernel::embed_graph::{
    CorpusOptions, EmbedGraph, L2, OrderedL2, OrderedMean, Pool, Pooling, Role, Stage, SumOrder,
    TextEmbedder, Tokenize, Truncate, WORDLLAMA_ORDER, WORDLLAMA_ORDERS, WordLlamaOptions, bert,
    bert_spec, synthetic, with_order, wordllama, wordllama_spec,
};
use ikam_kernel::{Arg, Id, MemStore, Node, Repo, Target};
use tokenizers::Tokenizer;
use tokenizers::models::wordpiece::WordPiece;
use tokenizers::normalizers::BertNormalizer;
use tokenizers::pre_tokenizers::bert::BertPreTokenizer;
use tokenizers::processors::bert::BertProcessing;

const VOCAB: usize = 300;
const DIMS: usize = 96;

fn folder(dtype: DType) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    synthetic::wordllama_folder(dir.path(), VOCAB, DIMS, dtype, "wl.safetensors").unwrap();
    dir
}

/// WordLlama by hand: each text alone, the mean of its tokens' rows, the
/// first `dims`, unit length (zeros for a text with no tokens).
fn plain(dir: &Path, texts: &[&str], dims: usize) -> Vec<Vec<f32>> {
    let map = candle_core::safetensors::load(dir.join("wl.safetensors"), &Device::Cpu).unwrap();
    let table: Vec<Vec<f32>> = map["embedding"]
        .to_dtype(DType::F32)
        .unwrap()
        .to_vec2()
        .unwrap();
    let mut tok = Tokenizer::from_file(dir.join("tokenizer.json")).unwrap();
    tok.with_truncation(Some(tokenizers::TruncationParams {
        max_length: 512,
        ..Default::default()
    }))
    .unwrap();
    texts
        .iter()
        .map(|t| {
            let ids = tok.encode(*t, false).unwrap().get_ids().to_vec();
            let mut v = vec![0f32; DIMS];
            for &i in &ids {
                for (a, b) in v.iter_mut().zip(&table[i as usize]) {
                    *a += b;
                }
            }
            let n = ids.len().max(1) as f32;
            let mut v: Vec<f32> = v.iter().take(dims).map(|x| x / n).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm);
            }
            v
        })
        .collect()
}

/// [`plain`] with its sums in f64 (E469's `f64` order): each column's sum
/// of the tokens' rows and the sum of squares (of f32 squares) added in
/// f64 and rounded to f32 once, then the same division and square root.
fn plain_f64(dir: &Path, texts: &[&str], dims: usize) -> Vec<Vec<f32>> {
    let map = candle_core::safetensors::load(dir.join("wl.safetensors"), &Device::Cpu).unwrap();
    let table: Vec<Vec<f32>> = map["embedding"]
        .to_dtype(DType::F32)
        .unwrap()
        .to_vec2()
        .unwrap();
    let mut tok = Tokenizer::from_file(dir.join("tokenizer.json")).unwrap();
    tok.with_truncation(Some(tokenizers::TruncationParams {
        max_length: 512,
        ..Default::default()
    }))
    .unwrap();
    texts
        .iter()
        .map(|t| {
            let ids = tok.encode(*t, false).unwrap().get_ids().to_vec();
            let mut v = vec![0f64; DIMS];
            for &i in &ids {
                for (a, b) in v.iter_mut().zip(&table[i as usize]) {
                    *a += f64::from(*b);
                }
            }
            let n = ids.len().max(1) as f32;
            let mut v: Vec<f32> = v.iter().take(dims).map(|x| *x as f32 / n).collect();
            let norm = (v.iter().fold(0f64, |a, x| a + f64::from(x * x)) as f32).sqrt();
            if norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm);
            }
            v
        })
        .collect()
}

fn bits(v: &[Vec<f32>]) -> Vec<Vec<u32>> {
    v.iter()
        .map(|r| r.iter().map(|x| x.to_bits()).collect())
        .collect()
}

fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| {
            assert_eq!(x.len(), y.len());
            x.iter().zip(y).map(|(p, q)| (p - q).abs())
        })
        .fold(0.0, f32::max)
}

fn texts() -> Vec<String> {
    let mut t: Vec<String> = (0..9)
        .map(|i| synthetic::words(i, 3 + 7 * i as usize, VOCAB))
        .collect();
    t.push(String::new());
    t.push("w0 unknown words".into());
    t.push(synthetic::words(99, 700, VOCAB)); // truncated at 512
    t
}

#[test]
fn wordllama_graph_equals_a_plain_loop_alone_and_in_batch() {
    for dtype in [DType::F32, DType::F16] {
        let dir = folder(dtype);
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        for dims in [None, Some(64), Some(16)] {
            let g = wordllama(
                dir.path(),
                &WordLlamaOptions {
                    dims,
                    ..Default::default()
                },
            )
            .unwrap();
            let d = dims.unwrap_or(DIMS);
            assert_eq!(g.dims(), d);
            let want = plain(dir.path(), &texts, d);
            for batch in [0, 1, 5] {
                let got = g.embed(&texts, batch).unwrap();
                let diff = max_diff(&got, &want);
                assert!(diff < 1e-5, "{dtype:?} dims {d} batch {batch}: {diff}");
            }
            let empty = g.embed(&[""], 1).unwrap();
            assert!(empty[0].iter().all(|x| *x == 0.0), "no tokens: zeros");
            assert!(g.embed(&[], 4).unwrap().is_empty());
        }
    }
}

#[test]
fn new_wordllama_specs_add_in_f64_bit_for_bit() {
    // E469 owner choice 1, Nov 29: "f64 sum".
    assert_eq!(WORDLLAMA_ORDER, SumOrder::Wide);
    assert_eq!(WordLlamaOptions::default().order, Some(SumOrder::Wide));
    assert_eq!(WordLlamaOptions::default().order_word(), "f64");
    let owned = texts();
    let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
    for dtype in [DType::F32, DType::F16] {
        let dir = folder(dtype);
        for dims in [None, Some(64), Some(16)] {
            let o = WordLlamaOptions {
                dims,
                ..Default::default()
            };
            let spec = wordllama_spec(dir.path(), &o).unwrap();
            // The order is written into the spec, so it is in the id.
            let param = |kind: &str| {
                let n = spec.iter().find(|n| n.label.ends_with(kind)).unwrap();
                match &n.target {
                    Target::Inline(b) => String::from_utf8(b.clone()).unwrap(),
                    _ => panic!("{kind}: not inline"),
                }
            };
            assert_eq!(param(" pool"), "by=mean\norder=f64");
            assert_eq!(param(" l2"), "order=f64");
            let g = wordllama(dir.path(), &o).unwrap();
            assert_eq!(g.spec(), spec);
            let want = bits(&plain_f64(dir.path(), &texts, dims.unwrap_or(DIMS)));
            for batch in [0, 1, 5] {
                assert_eq!(
                    bits(&g.embed(&texts, batch).unwrap()),
                    want,
                    "{dtype:?} {dims:?} batch {batch}"
                );
            }
        }
    }
}

#[test]
fn a_wordllama_spec_takes_any_order_by_name() {
    let dir = folder(DType::F32);
    // The words are candle's, then every built order's name.
    let mut names = vec!["candle"];
    names.extend(SumOrder::ALL.iter().map(|q| q.name()));
    assert_eq!(WORDLLAMA_ORDERS.to_vec(), names);
    let mut candle = WordLlamaOptions::default();
    candle.set_order("candle").unwrap();
    assert_eq!(candle.order, None);
    let e464 = wordllama_spec(dir.path(), &candle).unwrap();
    // Candle's is E464's spec as it was: its pool and l2 name no order.
    let text = |s: &[Node], kind: &str| match &s
        .iter()
        .find(|n| n.label.ends_with(kind))
        .unwrap()
        .target
    {
        Target::Inline(b) => String::from_utf8(b.clone()).unwrap(),
        _ => panic!("{kind}: not inline"),
    };
    assert_eq!(text(&e464, " pool"), Pool(Pooling::Mean).params());
    assert_eq!(text(&e464, " l2"), L2.params());
    let owned = texts();
    let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut ids = std::collections::BTreeSet::new();
    for w in WORDLLAMA_ORDERS {
        let mut o = WordLlamaOptions::default();
        o.set_order(w).unwrap();
        assert_eq!(o.order_word(), w);
        let spec = wordllama_spec(dir.path(), &o).unwrap();
        if let Some(q) = o.order {
            assert_eq!(text(&spec, " pool"), OrderedMean(q).params(), "{w}");
            assert_eq!(text(&spec, " l2"), OrderedL2(q).params(), "{w}");
            assert_eq!(spec, with_order(&e464, q), "{w}");
        }
        let g = wordllama(dir.path(), &o).unwrap();
        // A stored spec read back builds the same embedder, order and all.
        let mut repo = Repo::new(MemStore::default());
        let root = repo.put_graph(spec.clone()).unwrap();
        let back = EmbedGraph::from_spec(&repo.graph_nodes(&root).unwrap(), dir.path()).unwrap();
        assert_eq!(back.id(), g.id(), "{w}");
        assert_eq!(back.embed(&texts, 3).unwrap(), g.embed(&texts, 3).unwrap());
        assert!(
            max_diff(
                &g.embed(&texts, 4).unwrap(),
                &plain(dir.path(), &texts, DIMS)
            ) < 1e-5
        );
        assert!(ids.insert(g.id().to_string()), "{w}: its own id");
    }
    // An unknown word is refused and changes nothing.
    for w in ["", "F64", "fast", "kahan", "f32"] {
        let mut o = WordLlamaOptions::default();
        assert!(o.set_order(w).is_err(), "{w:?}");
        assert_eq!(o.order, Some(WORDLLAMA_ORDER));
    }
}

#[test]
fn cls_and_max_pooling_equal_a_plain_loop() {
    let dir = folder(DType::F32);
    let full = wordllama(dir.path(), &WordLlamaOptions::default()).unwrap();
    let tok = std::fs::read(dir.path().join("tokenizer.json")).unwrap();
    let map =
        candle_core::safetensors::load(dir.path().join("wl.safetensors"), &Device::Cpu).unwrap();
    let table: Vec<Vec<f32>> = map["embedding"].to_vec2().unwrap();
    let owned = texts();
    let texts: Vec<&str> = owned[..9].iter().map(String::as_str).collect();
    for by in [Pooling::Cls, Pooling::Max] {
        let lookup = full
            .stages()
            .iter()
            .position(|s| s.kind() == "lookup")
            .unwrap();
        // Same lookup, another pooling: rebuild from the spec with `by`.
        let mut spec = full.spec();
        let pool = spec
            .iter_mut()
            .find(|n| n.label.ends_with(" pool"))
            .unwrap();
        pool.target = Target::Inline(Pool(by).params().into_bytes());
        let g = EmbedGraph::from_spec(&spec, dir.path()).unwrap();
        assert_eq!(g.prefix_id(lookup + 1), full.prefix_id(lookup + 1));
        assert_ne!(g.id(), full.id());
        let t = Tokenize::new("tokenizer.json", &tok, 512, false).unwrap();
        let want: Vec<Vec<f32>> = texts
            .iter()
            .map(|x| {
                let ids = t.ids(x).unwrap();
                let rows: Vec<&Vec<f32>> = ids.iter().map(|i| &table[*i as usize]).collect();
                let v: Vec<f32> = match by {
                    Pooling::Cls => rows[0].clone(),
                    _ => (0..DIMS)
                        .map(|j| rows.iter().map(|r| r[j]).fold(f32::MIN, f32::max))
                        .collect(),
                };
                let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                v.iter().map(|x| x / n).collect()
            })
            .collect();
        let diff = max_diff(&g.embed(&texts, 4).unwrap(), &want);
        assert!(diff < 1e-5, "{by:?}: {diff}");
    }
}

const CONFIG: &str = r#"{"vocab_size": 48, "hidden_size": 32, "num_hidden_layers": 2,
 "num_attention_heads": 4, "intermediate_size": 64, "hidden_act": "gelu",
 "hidden_dropout_prob": 0.0, "max_position_embeddings": 64, "type_vocab_size": 2,
 "initializer_range": 0.02, "layer_norm_eps": 1e-12, "pad_token_id": 0,
 "classifier_dropout": null, "model_type": "bert"}"#;

/// E387's test model: a random 2-layer BERT and a word-piece tokenizer.
fn tiny_bert(dir: &Path) {
    std::fs::write(dir.join("config.json"), CONFIG).unwrap();
    let cfg: Config = serde_json::from_str(CONFIG).unwrap();
    let vm = VarMap::new();
    let vb = VarBuilder::from_varmap(&vm, DType::F32, &Device::Cpu);
    BertModel::load(vb, &cfg).unwrap();
    vm.save(dir.join("model.safetensors")).unwrap();
    let words = "[PAD] [UNK] [CLS] [SEP] [MASK] the a of to and in is it for on with as was at by an be this that from or are not file search graph store text query row data vector word fast slow kernel ikam".split(' ');
    let vocab = dir.join("vocab.txt");
    std::fs::write(&vocab, words.collect::<Vec<_>>().join("\n")).unwrap();
    let wp = WordPiece::from_file(vocab.to_str().unwrap())
        .unk_token("[UNK]".into())
        .build()
        .unwrap();
    let mut t = Tokenizer::new(wp);
    t.with_normalizer(Some(BertNormalizer::default()));
    t.with_pre_tokenizer(Some(BertPreTokenizer));
    t.with_post_processor(Some(BertProcessing::new(
        ("[SEP]".into(), 3),
        ("[CLS]".into(), 2),
    )));
    t.save(dir.join("tokenizer.json"), false).unwrap();
}

#[test]
fn bert_as_a_graph_equals_the_e387_embedder() {
    let dir = tempfile::tempdir().unwrap();
    tiny_bert(dir.path());
    let e = Embedder::open(dir.path(), None, 512).unwrap();
    let g = bert(dir.path(), 512).unwrap();
    let kinds: Vec<&str> = g.stages().iter().map(|s| s.kind()).collect();
    assert_eq!(kinds, ["tokenize", "lookup", "bert-encoder", "pool", "l2"]);
    assert_eq!(g.dims(), e.dims);
    let long = "the file store ".repeat(40);
    let texts = [
        "the kernel is fast",
        "a graph of rows and data",
        "search",
        "unknown zebra words",
        long.as_str(),
    ];
    let want = e.embed(&texts).unwrap();
    for batch in [0, 1, 2] {
        let diff = max_diff(&g.embed(&texts, batch).unwrap(), &want);
        assert!(diff < 1e-5, "batch {batch}: {diff}");
    }
    // A whole batch as E387 runs it is the same arithmetic: equal bits.
    assert_eq!(g.embed(&texts, 0).unwrap(), want);
    let q = TextEmbedder::open(dir.path(), None).unwrap();
    assert_eq!(q.id(), g.id());
    let query = q.embed(&["search"], Role::Query).unwrap();
    assert!(max_diff(&query, &[e.embed_query("search").unwrap()]) < 1e-5);
    let passage = q.embed(&["search"], Role::Passage).unwrap();
    assert!(max_diff(&passage, &want[2..3]) < 1e-5);
}

#[test]
fn ids_change_with_any_node_and_specs_round_trip_through_a_store() {
    let dir = folder(DType::F32);
    let o = |dims, max_tokens, special| WordLlamaOptions {
        dims,
        max_tokens,
        special,
        ..Default::default()
    };
    let base = wordllama(dir.path(), &o(Some(64), 512, false)).unwrap();
    let same = wordllama(dir.path(), &o(Some(64), 512, false)).unwrap();
    assert_eq!(base.id(), same.id());
    let mut ids = vec![base.id().to_string()];
    let mut others = vec![
        o(Some(32), 512, false),
        o(None, 512, false),
        o(Some(64), 64, false),
        o(Some(64), 512, true),
    ];
    // E469: every other order of the sums, candle's included.
    for w in WORDLLAMA_ORDERS.iter().filter(|w| **w != "f64") {
        let mut other = o(Some(64), 512, false);
        other.set_order(w).unwrap();
        others.push(other);
    }
    for other in others {
        ids.push(wordllama(dir.path(), &other).unwrap().id().to_string());
    }
    // Truncations share every stage before the truncation.
    let full = wordllama(dir.path(), &o(None, 512, false)).unwrap();
    let pooled = base.pooled_at().unwrap();
    assert_eq!(base.prefix_id(pooled), full.prefix_id(pooled));
    // The tokenizer, then the weights.
    let tok = dir.path().join("tokenizer.json");
    let mut t = std::fs::read_to_string(&tok).unwrap();
    t.push('\n');
    std::fs::write(&tok, &t).unwrap();
    ids.push(
        wordllama(dir.path(), &o(Some(64), 512, false))
            .unwrap()
            .id()
            .to_string(),
    );
    synthetic::wordllama_folder(dir.path(), VOCAB, DIMS, DType::F32, "wl.safetensors").unwrap();
    std::fs::write(&tok, &t).unwrap();
    ids.push(
        wordllama(dir.path(), &o(Some(64), 512, false))
            .unwrap()
            .id()
            .to_string(),
    );
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");

    // A spec stored as a graph and read back builds the same embedder.
    let g = wordllama(dir.path(), &o(Some(64), 512, false)).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let root = repo.put_graph(g.spec()).unwrap();
    let back = EmbedGraph::from_spec(&repo.graph_nodes(&root).unwrap(), dir.path()).unwrap();
    assert_eq!(back.id(), g.id());
    let x = ["w1 w2 w3", "w9"];
    assert_eq!(back.embed(&x, 0).unwrap(), g.embed(&x, 0).unwrap());
    // Other weights under the same name are refused by the pin.
    let spec = wordllama_spec(dir.path(), &o(Some(64), 512, false)).unwrap();
    synthetic::wordllama_folder(dir.path(), VOCAB, DIMS, DType::F32, "wl.safetensors").unwrap();
    std::fs::write(&tok, &t).unwrap();
    assert!(matches!(
        EmbedGraph::from_spec(&spec, dir.path()),
        Err(EmbedError::Pin { .. })
    ));
    // An unknown kind, a reordered chain and parameters out of order.
    let mut bad = spec.clone();
    bad[2].label = "02 median".into();
    assert!(EmbedGraph::from_spec(&bad, dir.path()).is_err());
    let mut swapped = spec.clone();
    swapped.swap(0, 1);
    swapped[0].label = "00 lookup".into();
    swapped[1].label = "01 tokenize".into();
    assert!(EmbedGraph::from_spec(&swapped, dir.path()).is_err());
    let mut unordered = spec.clone();
    if let Target::Inline(p) = &spec[0].target {
        let mut lines: Vec<&str> = std::str::from_utf8(p).unwrap().lines().collect();
        lines.reverse();
        unordered[0].target = Target::Inline(lines.join("\n").into_bytes());
    }
    assert!(EmbedGraph::from_spec(&unordered, dir.path()).is_err());
    // Chains that do not go from texts to vectors.
    assert!(EmbedGraph::new(vec![Box::new(L2)]).is_err());
    let tokb = std::fs::read(&tok).unwrap();
    let tz = || Box::new(Tokenize::new("tokenizer.json", &tokb, 16, false).unwrap());
    assert!(EmbedGraph::new(vec![tz()]).is_err());
    assert!(EmbedGraph::new(vec![tz(), Box::new(Pool(Pooling::Mean))]).is_err());
    assert!(EmbedGraph::new(vec![tz(), Box::new(Truncate(8))]).is_err());
    // A BERT spec names its encoder's config, so a changed config is a new id.
    let bdir = tempfile::tempdir().unwrap();
    tiny_bert(bdir.path());
    let b = bert_spec(bdir.path(), 512).unwrap();
    assert_eq!(b.len(), 5);
    let b1 = bert(bdir.path(), 512).unwrap().id().to_string();
    assert_ne!(b1, bert(bdir.path(), 16).unwrap().id());
    let cfg = bdir.path().join("config.json");
    std::fs::write(&cfg, CONFIG.replace("1e-12", "1e-11")).unwrap();
    assert_ne!(b1, bert(bdir.path(), 512).unwrap().id());
}

/// The graph id chain of a spec, as `embed_graph` documents it: from
/// BLAKE3 of the root, each stage hashes the id before it, its kind and its
/// parameters.
fn chain_of(spec: &[Node]) -> String {
    const ROOT: &[u8] = b"ikam-embed-graph/1\0";
    let mut nodes: Vec<&Node> = spec.iter().collect();
    nodes.sort_by(|a, b| a.label.cmp(&b.label));
    let mut id = blake3::hash(ROOT).to_hex().to_string();
    for n in nodes {
        let kind = n.label.split_once(' ').unwrap().1;
        let Target::Inline(params) = &n.target else {
            panic!("inline parameters")
        };
        let mut h = blake3::Hasher::new();
        h.update(ROOT).update(id.as_bytes());
        for part in [kind.as_bytes(), params] {
            h.update(&(part.len() as u64).to_le_bytes()).update(part);
        }
        id = h.finalize().to_hex().to_string();
    }
    id
}

/// `spec` with stage `i`'s parameter `key` set to `value` (None: removed).
fn with_param(spec: &[Node], i: usize, key: &str, value: Option<&str>) -> Vec<Node> {
    let mut out = spec.to_vec();
    let Target::Inline(p) = &spec[i].target else {
        panic!("inline parameters")
    };
    let mut kv: BTreeMap<String, String> = std::str::from_utf8(p)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    match value {
        Some(v) => kv.insert(key.into(), v.into()),
        None => kv.remove(key),
    };
    let text: Vec<String> = kv.iter().map(|(k, v)| format!("{k}={v}")).collect();
    out[i].target = Target::Inline(text.join("\n").into_bytes());
    out
}

/// The owner's rule (E464 follow-up): the graph that is exactly E387's BERT
/// stores its vectors under E387's `Embedder::id`, computed as E387 does;
/// any other graph keeps its chain id, which is never an E387 id.
#[test]
fn the_bert_graph_has_e387s_id_and_no_other_graph_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    tiny_bert(path);
    // 512 and 100 are capped at the model's 64 positions, as E387 caps them.
    let lengths = [512, 100, 64, 16, 8];
    let e387: Vec<String> = (lengths.iter())
        .map(|&m| Embedder::open(path, None, m).unwrap().id)
        .collect();
    for (&m, want) in lengths.iter().zip(&e387) {
        let g = bert(path, m).unwrap();
        assert_eq!(g.id(), want, "max_tokens {m}");
        assert_eq!(g.prefix_id(g.stages().len()), want);
        // Not the chain: the chain's last id is replaced, its prefixes kept.
        let spec = bert_spec(path, m).unwrap();
        assert_ne!(chain_of(&spec), *want);
        assert_eq!(g.prefix_id(4), chain_of(&spec[..4]));
    }
    assert_eq!(TextEmbedder::open(path, None).unwrap().id(), e387[0]);
    // Read back from a store, the spec is the same embedder with the same id.
    let spec = bert_spec(path, 512).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let root = repo.put_graph(spec.clone()).unwrap();
    let back = EmbedGraph::from_spec(&repo.graph_nodes(&root).unwrap(), path).unwrap();
    assert_eq!(back.id(), e387[0]);

    // Any changed stage or parameter: a chain id, not E387's.
    std::fs::copy(path.join("tokenizer.json"), path.join("words.json")).unwrap();
    std::fs::copy(path.join("config.json"), path.join("model.json")).unwrap();
    let mut variants = vec![
        ("pool by mean", with_param(&spec, 3, "by", Some("mean"))),
        (
            "no special tokens",
            with_param(&spec, 0, "special", Some("0")),
        ),
        (
            "max_tokens past the positions",
            with_param(&spec, 0, "max_tokens", Some("100")),
        ),
        (
            "another tokenizer file name",
            with_param(&spec, 0, "file", Some("words.json")),
        ),
        (
            "another config file name",
            with_param(&spec, 2, "config", Some("model.json")),
        ),
        (
            "another norm eps",
            with_param(&spec, 1, "eps", Some("1e-11")),
        ),
        ("no token types", with_param(&spec, 1, "type", None)),
        ("no l2", spec[..4].to_vec()),
    ];
    let mut truncated = spec[..4].to_vec();
    truncated.push(Node {
        label: "04 truncate".into(),
        target: Target::Inline(Truncate(16).params().into_bytes()),
        edges: Vec::new(),
    });
    let mut l2 = spec[4].clone();
    l2.label = "05 l2".into();
    truncated.push(l2);
    variants.push(("a truncation", truncated));
    let mut seen = std::collections::BTreeSet::new();
    for (what, v) in &variants {
        let g = EmbedGraph::from_spec(v, path).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(g.id(), chain_of(v), "{what}");
        assert!(!e387.iter().any(|e| e == g.id()), "{what}");
        assert!(seen.insert(g.id().to_string()), "{what}");
    }
    // Another folder's E387 id is its own (other weights).
    let other = tempfile::tempdir().unwrap();
    tiny_bert(other.path());
    let o = bert(other.path(), 512).unwrap();
    assert_eq!(o.id(), Embedder::open(other.path(), None, 512).unwrap().id);
    assert_ne!(o.id(), e387[0]);
}

fn corpus(repo: &mut Repo<MemStore>, docs: &BTreeMap<String, String>) -> Id {
    let mut nodes = Vec::new();
    for (label, text) in docs {
        let id = repo.put_content(text.as_bytes()).unwrap().id;
        nodes.push(Node {
            label: label.clone(),
            target: Target::Content(Arg::Whole(id)),
            edges: Vec::new(),
        });
    }
    // A node without text is not a document.
    nodes.push(Node {
        label: "zz-folder".into(),
        target: Target::None,
        edges: Vec::new(),
    });
    repo.put_graph(nodes).unwrap()
}

#[test]
fn a_corpus_re_embeds_only_changed_documents() {
    let dir = folder(DType::F32);
    let g = wordllama(dir.path(), &WordLlamaOptions::default()).unwrap();
    let mut docs: BTreeMap<String, String> = (0..200)
        .map(|i| (format!("doc/{i:04}"), synthetic::words(i, 20, VOCAB)))
        .collect();
    docs.insert("doc/dup".into(), docs["doc/0003"].clone());
    let mut repo = Repo::new(MemStore::default());
    let v1 = corpus(&mut repo, &docs);
    let o = CorpusOptions::default();
    let a = repo.embed_corpus(&g, &v1, None, &o).unwrap();
    assert_eq!(
        (a.stats.docs, a.stats.embedded, a.stats.reused),
        (201, 200, 0)
    );
    let got = repo.corpus_vectors(&a.output).unwrap();
    let texts: Vec<&str> = docs.values().map(String::as_str).collect();
    let want = g.embed(&texts, 0).unwrap();
    let got_v: Vec<Vec<f32>> = got.iter().map(|x| x.1.clone()).collect();
    assert_eq!(
        got.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
        docs.keys().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(max_diff(&got_v, &want) < 1e-6);
    // Again: a memo hit naming the same record.
    let again = repo.embed_corpus(&g, &v1, None, &o).unwrap();
    assert!(again.stats.hit);
    assert_eq!((again.output, again.record), (a.output, a.record));

    // Five texts change, one document goes, one comes.
    for i in [5, 50, 51, 120, 199] {
        docs.insert(format!("doc/{i:04}"), synthetic::words(1000 + i, 15, VOCAB));
    }
    docs.remove("doc/0010");
    docs.insert("doc/new".into(), synthetic::words(7, 9, VOCAB));
    let v2 = corpus(&mut repo, &docs);
    let b = repo.embed_corpus(&g, &v2, Some(&v1), &o).unwrap();
    assert_eq!(
        (b.stats.docs, b.stats.embedded, b.stats.reused),
        (201, 6, 195)
    );
    // The same root as embedding v2 from scratch in another store.
    let mut fresh = Repo::new(MemStore::default());
    let v2f = corpus(&mut fresh, &docs);
    assert_eq!(v2f, v2);
    let full = fresh.embed_corpus(&g, &v2f, None, &o).unwrap();
    assert_eq!(full.output, b.output);
    assert_eq!(full.stats.embedded, 200);
    // A previous version the memo does not know (for this graph): in full.
    let g64 = wordllama(
        dir.path(),
        &WordLlamaOptions {
            dims: Some(64),
            ..Default::default()
        },
    )
    .unwrap();
    let c = repo.embed_corpus(&g64, &v2, Some(&v1), &o).unwrap();
    assert_eq!((c.stats.embedded, c.stats.reused), (200, 0));
    assert_ne!(c.output, b.output, "another graph, other vectors");
    assert!(repo.fsck().unwrap().is_empty());
    assert!(repo.fsck_deep().unwrap().is_empty());
}

#[test]
fn kept_pooled_vectors_serve_another_matryoshka_width() {
    let dir = folder(DType::F32);
    let docs: BTreeMap<String, String> = (0..60)
        .map(|i| (format!("d{i:03}"), synthetic::words(i, 12, VOCAB)))
        .collect();
    let mut repo = Repo::new(MemStore::default());
    let v1 = corpus(&mut repo, &docs);
    let at = |d| {
        wordllama(
            dir.path(),
            &WordLlamaOptions {
                dims: Some(d),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let (g64, g16) = (at(64), at(16));
    let o = CorpusOptions {
        keep: g64.pooled_at(),
        ..Default::default()
    };
    let a = repo.embed_corpus(&g64, &v1, None, &o).unwrap();
    assert_eq!(
        (a.stats.embedded, a.stats.resumed, a.stats.records),
        (60, 60, 2)
    );
    let b = repo.embed_corpus(&g16, &v1, None, &o).unwrap();
    assert_eq!(
        (b.stats.embedded, b.stats.resumed, b.stats.records),
        (0, 60, 1)
    );
    let texts: Vec<&str> = docs.values().map(String::as_str).collect();
    for (g, r) in [(&g64, &a), (&g16, &b)] {
        let got: Vec<Vec<f32>> = repo
            .corpus_vectors(&r.output)
            .unwrap()
            .into_iter()
            .map(|x| x.1)
            .collect();
        assert!(max_diff(&got, &g.embed(&texts, 0).unwrap()) < 1e-6);
    }
    // Without keeping, the same output root.
    let mut plain = Repo::new(MemStore::default());
    let v1p = corpus(&mut plain, &docs);
    let p = plain
        .embed_corpus(&g16, &v1p, None, &CorpusOptions::default())
        .unwrap();
    assert_eq!(p.output, b.output);
    // An update with the kept stage: the pooled derivation updates too.
    let mut docs2 = docs.clone();
    docs2.insert("d007".into(), "w3 w4".into());
    let v2 = corpus(&mut repo, &docs2);
    let c = repo.embed_corpus(&g16, &v2, Some(&v1), &o).unwrap();
    assert_eq!(
        (c.stats.embedded, c.stats.resumed, c.stats.reused),
        (1, 1, 59)
    );
}

#[test]
fn the_entry_point_opens_a_wordllama_folder_at_a_width() {
    let dir = folder(DType::F16);
    let e = TextEmbedder::open(dir.path(), Some(32)).unwrap();
    assert_eq!(e.dims(), 32);
    let o = WordLlamaOptions {
        dims: Some(32),
        ..Default::default()
    };
    assert_eq!(e.id(), wordllama(dir.path(), &o).unwrap().id(), "f64 sums");
    let q = e.embed(&["w5 w6"], Role::Query).unwrap();
    let p = e.embed(&["w5 w6"], Role::Passage).unwrap();
    assert_eq!(q, p, "WordLlama has no prefixes");
    let n: f32 = q[0].iter().map(|x| x * x).sum();
    assert!((n - 1.0).abs() < 1e-5);
    assert!(TextEmbedder::open(dir.path(), Some(DIMS + 1)).is_err());
    let unrelated: Vec<Box<dyn Stage>> = Vec::new();
    assert!(EmbedGraph::new(unrelated).is_err());
}
