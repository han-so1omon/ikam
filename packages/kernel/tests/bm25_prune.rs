//! E530: pruned BM25 search gives the full search's rows and scores, to
//! the bit, for any weights, `k` and query, and on a live view kept by
//! updates; and it scores fewer postings.

use ikam_kernel::bm25::{Bm25, Pruning};
use ikam_kernel::{Event, MemStore, Repo};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    /// A word, common ones far more often (about Zipf's).
    fn word(&mut self, vocab: usize) -> String {
        let u = (self.next() % 1_000_000) as f64 / 1_000_000.0;
        format!("w{}", (vocab as f64 * u.powi(4)) as usize)
    }
}

fn text(rng: &mut Lcg, vocab: usize) -> String {
    let len = 1 + rng.next() % 120;
    (0..len)
        .map(|_| rng.word(vocab))
        .collect::<Vec<_>>()
        .join(" ")
}

fn bits(v: &[(String, f32)]) -> Vec<(String, u32)> {
    v.iter().map(|(s, f)| (s.clone(), f.to_bits())).collect()
}

fn queries(rng: &mut Lcg, vocab: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![
        "w0".into(),
        "w0 w1 w2".into(),
        "w0 w0 w3".into(),
        "missing w5".into(),
        "".into(),
        "w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12".into(),
    ];
    for _ in 0..30 {
        let n = 1 + rng.next() % 8;
        out.push(
            (0..n)
                .map(|_| rng.word(vocab))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    out
}

#[test]
fn pruned_search_is_the_full_search_to_the_bit() {
    let vocab = 600;
    let mut rng = Lcg(530);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let mut events = Vec::new();
    for i in 0..2500 {
        // Some rows share a text, so scores tie and keys decide.
        let t = if i % 50 == 7 {
            "w0 w1 w2 w3".to_string()
        } else {
            text(&mut rng, vocab)
        };
        let k = format!("t/{:05}", rng.next() % 100_000);
        events.push(Event::upsert(&k, t.as_bytes(), &format!("e{i}")));
    }
    let db = repo.db_append(&empty, &events).unwrap();
    let id = repo.bm25_build(&db, "t/").unwrap();
    let qs = queries(&mut rng, vocab);
    let mut scored = (0, 0, 0);
    for (k1, b) in [(0.9, 0.4), (1.2, 0.9), (0.5, 0.0), (2.0, 1.0), (1.2, 0.75)] {
        let load = |p: Pruning| -> Bm25 {
            repo.bm25_load(&id)
                .unwrap()
                .with_weights(k1, b)
                .with_pruning(p)
        };
        let (full, max, block) = (
            load(Pruning::None),
            load(Pruning::MaxScore),
            load(Pruning::BlockMax),
        );
        for q in &qs {
            for k in [0, 1, 2, 10, 100, 5000] {
                let (want, all) = full.search_counted(q, k);
                for idx in [&max, &block] {
                    let (got, c) = idx.search_counted(q, k);
                    assert_eq!(
                        bits(&got),
                        bits(&want),
                        "{:?} {q:?} k={k} ({k1}, {b})",
                        idx.pruning()
                    );
                    assert_eq!(c.postings, all.postings, "{q:?}");
                    assert!(c.scored <= c.postings, "{q:?}");
                }
                if k == 10 {
                    scored.0 += all.scored;
                    scored.1 += max.search_counted(q, k).1.scored;
                    scored.2 += block.search_counted(q, k).1.scored;
                }
            }
        }
    }
    // Pruning scores fewer postings at k = 10, block-max fewest.
    assert!(scored.1 < scored.0 && scored.2 <= scored.1, "{scored:?}");
}

#[test]
fn weights_without_bounds_score_everything() {
    let mut rng = Lcg(7);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let events: Vec<Event> = (0..300)
        .map(|i| {
            Event::upsert(
                &format!("t/{i:03}"),
                text(&mut rng, 80).as_bytes(),
                &format!("e{i}"),
            )
        })
        .collect();
    let db = repo.db_append(&empty, &events).unwrap();
    let id = repo.bm25_build(&db, "t/").unwrap();
    // b above 1 lets a longer row score more: no bound holds, so every
    // posting is scored, and the answer is the same.
    let full = repo.bm25_load(&id).unwrap().with_weights(1.0, 1.5);
    let pruned = repo
        .bm25_load(&id)
        .unwrap()
        .with_weights(1.0, 1.5)
        .with_pruning(Pruning::BlockMax);
    for q in queries(&mut rng, 80) {
        let (want, _) = full.search_counted(&q, 10);
        let (got, c) = pruned.search_counted(&q, 10);
        assert_eq!(bits(&got), bits(&want), "{q:?}");
        assert_eq!(c.scored, c.postings);
    }
}

#[test]
fn pruned_live_view_is_the_full_search_to_the_bit() {
    let vocab = 300;
    let mut rng = Lcg(5301);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let events: Vec<Event> = (0..900)
        .map(|i| {
            let k = format!("doc/{i:04}");
            Event::upsert(&k, text(&mut rng, vocab).as_bytes(), &k)
        })
        .collect();
    let mut db = repo.db_append(&empty, &events).unwrap();
    let mut live = repo.bm25_live_build(&db, "doc/", 200).unwrap();
    let qs = queries(&mut rng, vocab);
    for round in 0..6 {
        for q in &qs {
            for k in [1, 3, 10, 100, 2000] {
                let want = repo.bm25_live_search(&live, q, k).unwrap();
                for p in [Pruning::MaxScore, Pruning::BlockMax] {
                    let (got, c) = repo.bm25_live_search_with(&live, q, k, p).unwrap();
                    assert_eq!(bits(&got), bits(&want), "{round} {p:?} {q:?} k={k}");
                    assert!(c.scored <= c.postings);
                }
            }
        }
        let mut edits = Vec::new();
        for j in 0..60 {
            let key = format!("doc/{:04}", rng.next() % 1000);
            if j % 4 == 0 {
                edits.push(Event::remove(&key, false, &format!("r{round}{j}")));
            } else {
                let t = text(&mut rng, vocab);
                edits.push(Event::upsert(&key, t.as_bytes(), &format!("u{round}{j}")));
            }
        }
        let next = repo.db_append(&db, &edits).unwrap();
        live = repo.bm25_live_update(&live, &db, &next, "doc/").unwrap();
        db = next;
    }
}

#[test]
fn pruning_names_round_trip() {
    for p in [Pruning::None, Pruning::MaxScore, Pruning::BlockMax] {
        assert_eq!(Pruning::from_name(p.name()), Some(p));
    }
    assert_eq!(Pruning::from_name("wand"), None);
    assert_eq!(Pruning::default(), Pruning::None);
}

/// E530 in a search spec (E501): a spec's pruning gives the spec's own
/// search, to the bit, with its weights, split terms and df cut.
#[test]
fn a_spec_with_pruning_searches_as_without() {
    use ikam_kernel::bm25::{Bm25Spec, Split};
    let vocab = 200;
    let mut rng = Lcg(5302);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let events: Vec<Event> = (0..700)
        .map(|i| {
            let k = format!("doc/{i:04}");
            let t = format!("{} fy{}", text(&mut rng, vocab), 1990 + i % 30);
            Event::upsert(&k, t.as_bytes(), &k)
        })
        .collect();
    let db = repo.db_append(&empty, &events).unwrap();
    let spec = Bm25Spec {
        k1: 1.2,
        b: 0.75,
        split: vec![Split::LetterDigit],
        max_df: Some(0.5),
        ..Bm25Spec::default()
    };
    let live = repo.bm25_live_build_spec(&db, "doc/", 100, &spec).unwrap();
    let mut qs = queries(&mut rng, vocab);
    qs.push("fy2001 w3 w40".into());
    for q in &qs {
        for k in [1, 10, 100] {
            let want = repo.bm25_live_search_spec(&live, q, k, &spec).unwrap();
            for p in [Pruning::MaxScore, Pruning::BlockMax] {
                let s = Bm25Spec {
                    pruning: p,
                    ..spec.clone()
                };
                let got = repo.bm25_live_search_spec(&live, q, k, &s).unwrap();
                assert_eq!(bits(&got), bits(&want), "{p:?} {q:?} k={k}");
            }
        }
    }
}
