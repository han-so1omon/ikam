//! E468: an embed graph's stages lowered to compiled kernels. The
//! plain-loop-order `pool` and `l2` give E464's plain loop bit for bit
//! (candle's are within 1e-6 of it); with lowering on, a graph
//! runs its lookup, pool, truncate and l2 as one kernel with the same bits
//! and the same ids, so a corpus embedded either way has the same root.
//! E469: every sum order is a spec setting of `pool` and `l2`, another
//! graph with another id, and each order but pairwise lowers with its
//! stages' bits, the f64 order of new WordLlama specs among them. The
//! kernel tests skip, saying so, where MLIR's tools are
//! not found.
#![cfg(all(feature = "embed", feature = "lower"))]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use candle_core::{DType, Device};
use ikam_kernel::embed_graph::{
    CorpusOptions, EmbedGraph, SumOrder, WordLlamaOptions, sequential, synthetic, with_order,
    wordllama, wordllama_spec,
};
use ikam_kernel::{Arg, Id, MemStore, Node, Repo, Target};
use tokenizers::Tokenizer;

const VOCAB: usize = 300;
const DIMS: usize = 96;

fn folder(dtype: DType) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    synthetic::wordllama_folder(dir.path(), VOCAB, DIMS, dtype, "wl.safetensors").unwrap();
    dir
}

/// E464's plain loop: each text alone.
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
            let norm = v.iter().fold(0f32, |a, x| a + x * x).sqrt();
            if norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm);
            }
            v
        })
        .collect()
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

fn bits(v: &[Vec<f32>]) -> Vec<Vec<u32>> {
    v.iter()
        .map(|r| r.iter().map(|x| x.to_bits()).collect())
        .collect()
}

fn seq_graph(dir: &Path, dims: Option<usize>) -> EmbedGraph {
    let o = WordLlamaOptions {
        dims,
        ..Default::default()
    };
    let spec = sequential(&wordllama_spec(dir, &o).unwrap());
    EmbedGraph::from_spec(&spec, dir).unwrap()
}

#[test]
fn sequential_stages_are_the_plain_loop_bit_for_bit() {
    for dtype in [DType::F32, DType::F16] {
        let dir = folder(dtype);
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        for dims in [None, Some(64), Some(16)] {
            let g = seq_graph(dir.path(), dims);
            let want = bits(&plain(dir.path(), &texts, dims.unwrap_or(DIMS)));
            for batch in [0, 1, 5] {
                assert_eq!(
                    bits(&g.embed(&texts, batch).unwrap()),
                    want,
                    "{dtype:?} {dims:?}"
                );
            }
            let o = WordLlamaOptions {
                dims,
                ..Default::default()
            };
            assert_ne!(
                g.id(),
                wordllama(dir.path(), &o).unwrap().id(),
                "another embedder"
            );
        }
    }
}

#[test]
fn sequential_specs_read_back_and_are_checked() {
    let dir = folder(DType::F32);
    let spec = sequential(&wordllama_spec(dir.path(), &WordLlamaOptions::default()).unwrap());
    let g = EmbedGraph::from_spec(&spec, dir.path()).unwrap();
    assert_eq!(g.spec(), spec);
    let mut repo = Repo::new(MemStore::default());
    let root = repo.put_graph(spec.clone()).unwrap();
    let back = EmbedGraph::from_spec(&repo.graph_nodes(&root).unwrap(), dir.path()).unwrap();
    assert_eq!(back.id(), g.id());
    // Only the mean has a sequential order; an unknown order is refused.
    for (k, text) in [
        (2, "by=max\norder=sequential"),
        (2, "by=mean\norder=fast"),
        (3, "order=fast"),
    ] {
        let mut bad = spec.clone();
        bad[k].target = Target::Inline(text.as_bytes().to_vec());
        assert!(EmbedGraph::from_spec(&bad, dir.path()).is_err(), "{text}");
    }
}

#[test]
fn each_order_is_its_own_graph() {
    let dir = folder(DType::F32);
    let spec = wordllama_spec(dir.path(), &WordLlamaOptions::default()).unwrap();
    assert_eq!(with_order(&spec, SumOrder::Sequential), sequential(&spec));
    let owned = texts();
    let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut ids = Vec::new();
    for q in SumOrder::ALL {
        let s = with_order(&spec, q);
        let g = EmbedGraph::from_spec(&s, dir.path()).unwrap();
        assert_eq!(g.spec(), s);
        assert_eq!(
            with_order(&s, SumOrder::Lanes8),
            with_order(&spec, SumOrder::Lanes8)
        );
        let pool = s.iter().find(|n| n.label.ends_with(" pool")).unwrap();
        assert_eq!(
            pool.target,
            Target::Inline(format!("by=mean\norder={}", q.name()).into_bytes())
        );
        ids.push(g.id().to_string());
        // Batching never changes a bit, in any order.
        let one = bits(&g.embed(&texts, 1).unwrap());
        assert_eq!(bits(&g.embed(&texts, 0).unwrap()), one, "{q:?}");
        assert_eq!(bits(&g.embed(&texts, 5).unwrap()), one, "{q:?}");
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), SumOrder::ALL.len());
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod lowered {
    use super::*;
    use ikam_kernel::lower::embed::Lowering;
    use ikam_kernel::lower::jit::{Jit, JitOptions};

    fn jit() -> Option<Arc<Jit>> {
        match Jit::new(JitOptions::default()) {
            Ok(j) => Some(Arc::new(j)),
            Err(e) => {
                eprintln!("skipped: {e}");
                None
            }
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

    #[test]
    fn a_lowered_graph_gives_the_stages_bits_and_ids() {
        let Some(j) = jit() else {
            return;
        };
        let dir = folder(DType::F16);
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        for dims in [None, Some(64), Some(16)] {
            let g = seq_graph(dir.path(), dims);
            let mut l = seq_graph(dir.path(), dims);
            l.set_lowering(Some(Lowering::new(j.clone())));
            assert_eq!(l.id(), g.id());
            for batch in [0, 1, 5] {
                assert_eq!(
                    bits(&l.embed(&texts, batch).unwrap()),
                    bits(&g.embed(&texts, batch).unwrap())
                );
            }
            let s = l.lowering().unwrap().stats();
            assert_eq!(
                (s.kernels, s.verified, s.mismatches, s.fallbacks),
                (1, 1, 0, 0),
                "{s:?}"
            );
            assert!(s.kernel_batches >= 1 + 12 + 3);
            // From the pooled vectors on: truncate and l2 as a kernel.
            let at = g.pooled_at().unwrap();
            let pooled = g.embed_upto(at, &texts, 0).unwrap();
            assert_eq!(
                bits(&l.embed_from(at, &pooled).unwrap()),
                bits(&g.embed_from(at, &pooled).unwrap())
            );
            assert_eq!(l.lowering().unwrap().stats().kernels, 2);
        }
    }

    #[test]
    fn each_order_lowers_with_its_stages_bits_but_pairwise() {
        let Some(j) = jit() else {
            return;
        };
        let dir = folder(DType::F16);
        let spec = wordllama_spec(
            dir.path(),
            &WordLlamaOptions {
                dims: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        for q in SumOrder::ALL {
            let s = with_order(&spec, q);
            let g = EmbedGraph::from_spec(&s, dir.path()).unwrap();
            let mut l = EmbedGraph::from_spec(&s, dir.path()).unwrap();
            l.set_lowering(Some(Lowering::new(j.clone())));
            assert_eq!(l.id(), g.id());
            for batch in [0, 5] {
                assert_eq!(
                    bits(&l.embed(&texts, batch).unwrap()),
                    bits(&g.embed(&texts, batch).unwrap()),
                    "{q:?}"
                );
            }
            let st = l.lowering().unwrap().stats();
            if q == SumOrder::Pairwise {
                assert_eq!((st.kernels, st.kernel_batches), (0, 0), "{st:?}");
            } else {
                assert_eq!(
                    (st.kernels, st.mismatches, st.fallbacks),
                    (1, 0, 0),
                    "{q:?} {st:?}"
                );
            }
        }
    }

    #[test]
    fn candles_pool_keeps_its_stages() {
        let Some(j) = jit() else {
            return;
        };
        let dir = folder(DType::F32);
        let o = WordLlamaOptions {
            order: None,
            ..Default::default()
        };
        let g = wordllama(dir.path(), &o).unwrap();
        let mut l = wordllama(dir.path(), &o).unwrap();
        l.set_lowering(Some(Lowering::new(j)));
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        assert_eq!(
            bits(&l.embed(&texts, 4).unwrap()),
            bits(&g.embed(&texts, 4).unwrap())
        );
        let s = l.lowering().unwrap().stats();
        assert_eq!(
            (s.kernels, s.kernel_batches),
            (0, 0),
            "candle's mean is not lowered"
        );
    }

    #[test]
    fn the_default_f64_order_lowers_with_its_stages_bits() {
        let Some(j) = jit() else {
            return;
        };
        let dir = folder(DType::F32);
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        for dims in [None, Some(16)] {
            let o = WordLlamaOptions {
                dims,
                ..Default::default()
            };
            let g = wordllama(dir.path(), &o).unwrap();
            let mut l = wordllama(dir.path(), &o).unwrap();
            l.set_lowering(Some(Lowering::new(j.clone())));
            assert_eq!(l.id(), g.id());
            assert_eq!(
                bits(&l.embed(&texts, 4).unwrap()),
                bits(&g.embed(&texts, 4).unwrap()),
                "{dims:?}"
            );
            let s = l.lowering().unwrap().stats();
            assert_eq!(s.kernels, 1, "{dims:?}: one kernel");
            assert_eq!(s.mismatches, 0, "{dims:?}");
        }
    }

    #[test]
    fn a_corpus_embedded_lowered_has_the_same_root() {
        let Some(j) = jit() else {
            return;
        };
        let dir = folder(DType::F32);
        let docs: BTreeMap<String, String> = (0..120)
            .map(|i| {
                (
                    format!("doc/{i:04}"),
                    synthetic::words(i, 5 + i as usize % 40, VOCAB),
                )
            })
            .collect();
        let g = seq_graph(dir.path(), Some(64));
        let mut l = seq_graph(dir.path(), Some(64));
        l.set_lowering(Some(Lowering::new(j)));
        let o = CorpusOptions {
            batch: 16,
            ..Default::default()
        };
        let mut a = Repo::new(MemStore::default());
        let ca = corpus(&mut a, &docs);
        let ra = a.embed_corpus(&g, &ca, None, &o).unwrap();
        let mut b = Repo::new(MemStore::default());
        let cb = corpus(&mut b, &docs);
        let rb = b.embed_corpus(&l, &cb, None, &o).unwrap();
        assert_eq!(rb.output, ra.output);
        assert!(l.lowering().unwrap().stats().kernel_batches > 0);
        // The lowered graph finds the stages' result in the memo.
        assert!(a.embed_corpus(&l, &ca, None, &o).unwrap().stats.hit);
    }
}
