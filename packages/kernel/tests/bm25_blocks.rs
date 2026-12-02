//! E531: a view whose postings are blocks gives the records view's rows
//! and scores, to the bit, for any weights, `k`, query and pruning, and a
//! live view over a blocks base keeps doing so through updates, removals
//! and folds. E538: so does one whose rows are numbered by bisection.

use ikam_kernel::bm25::{Bisection, Blocks, Bm25Spec, Gaps, Layout, Order, Pruning, Split};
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
    for _ in 0..25 {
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

/// Small sizes, so lists span many blocks and groups; rows in key order
/// and by bisection (E538), with small parts and every term counted; each
/// with gaps packed and patched (E539).
fn layouts() -> Vec<Layout> {
    let small = Bisection {
        iters: 4,
        leaf: 3,
        min_df: 1,
    };
    let packed = vec![
        Layout::Blocks(Blocks::default()),
        Layout::Blocks(Blocks {
            block: 16,
            group_bytes: 64,
            keys: 7,
            order: Order::Keys,
            gaps: Gaps::Packed,
        }),
        Layout::Blocks(Blocks {
            block: 5,
            group_bytes: 300,
            keys: 1,
            order: Order::Keys,
            gaps: Gaps::Packed,
        }),
        Layout::Blocks(Blocks {
            order: Order::Bisection(Bisection::default()),
            ..Blocks::default()
        }),
        Layout::Blocks(Blocks {
            block: 16,
            group_bytes: 64,
            keys: 7,
            order: Order::Bisection(small),
            gaps: Gaps::Packed,
        }),
        Layout::Blocks(Blocks {
            block: 5,
            group_bytes: 300,
            keys: 1,
            order: Order::Bisection(small),
            gaps: Gaps::Packed,
        }),
    ];
    let patched: Vec<Layout> = packed
        .iter()
        .map(|l| match *l {
            Layout::Blocks(b) => Layout::Blocks(Blocks {
                gaps: Gaps::Patched,
                ..b
            }),
            l => l,
        })
        .collect();
    packed.into_iter().chain(patched).collect()
}

#[test]
fn a_blocks_view_is_the_records_view_to_the_bit() {
    let vocab = 500;
    let mut rng = Lcg(531);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let mut events = Vec::new();
    for i in 0..2000 {
        // Some rows share a text, so scores tie and keys decide.
        let t = if i % 40 == 7 {
            "w0 w1 w2 w3".to_string()
        } else {
            text(&mut rng, vocab)
        };
        let k = format!("t/{:05}", rng.next() % 100_000);
        events.push(Event::upsert(&k, t.as_bytes(), &format!("e{i}")));
    }
    let db = repo.db_append(&empty, &events).unwrap();
    let qs = queries(&mut rng, vocab);
    let records = repo.bm25_view_build(&db, "t/").unwrap();
    for (pack, layout) in [0, 4096]
        .into_iter()
        .flat_map(|p| layouts().into_iter().map(move |l| (p, l)))
    {
        repo.bm25_pack = pack;
        let spec = Bm25Spec {
            layout,
            ..Bm25Spec::default()
        };
        let v = repo.bm25_view_build_spec(&db, "t/", &spec).unwrap();
        for (k1, b) in [(0.9, 0.4), (1.2, 0.9), (0.5, 0.0), (2.0, 1.0)] {
            let plain = Bm25Spec {
                k1,
                b,
                ..Bm25Spec::default()
            };
            for q in &qs {
                for k in [1, 3, 10, 100, 5000] {
                    let want = repo.bm25_view_search_spec(&records, q, k, &plain).unwrap();
                    for p in [Pruning::None, Pruning::MaxScore, Pruning::BlockMax] {
                        let s = Bm25Spec {
                            pruning: p,
                            ..spec.clone()
                        };
                        let s = Bm25Spec { k1, b, ..s };
                        let got = repo.bm25_view_search_spec(&v, q, k, &s).unwrap();
                        assert_eq!(
                            bits(&got),
                            bits(&want),
                            "{pack} {layout:?} {p:?} {k1} {b} {q:?} k={k}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn a_live_view_over_blocks_follows_updates_to_the_bit() {
    let vocab = 300;
    let mut rng = Lcg(5311);
    for layout in layouts() {
        let mut repo = Repo::new(MemStore::default());
        let empty = repo.db_empty().unwrap();
        let events: Vec<Event> = (0..900)
            .map(|i| {
                let k = format!("doc/{:04}", i * 2);
                Event::upsert(&k, text(&mut rng, vocab).as_bytes(), &k)
            })
            .collect();
        let mut db = repo.db_append(&empty, &events).unwrap();
        let spec = Bm25Spec {
            layout,
            ..Bm25Spec::default()
        };
        // A fold every couple of rounds.
        let mut records = repo.bm25_live_build(&db, "doc/", 150).unwrap();
        let mut blocks = repo.bm25_live_build_spec(&db, "doc/", 150, &spec).unwrap();
        let qs = queries(&mut rng, vocab);
        let mut folds = 0;
        for round in 0..7 {
            for q in &qs {
                for k in [1, 10, 100, 2000] {
                    let want = repo.bm25_live_search(&records, q, k).unwrap();
                    let fresh = repo.bm25_view_build(&db, "doc/").unwrap();
                    assert_eq!(
                        bits(&repo.bm25_view_search(&fresh, q, k).unwrap()),
                        bits(&want)
                    );
                    for p in [Pruning::None, Pruning::MaxScore, Pruning::BlockMax] {
                        let s = Bm25Spec {
                            pruning: p,
                            ..spec.clone()
                        };
                        let got = repo.bm25_live_search_spec(&blocks, q, k, &s).unwrap();
                        assert_eq!(
                            bits(&got),
                            bits(&want),
                            "{layout:?} {round} {p:?} {q:?} k={k}"
                        );
                    }
                }
            }
            // Edits to base rows, to rows edited before, new keys between
            // and after the base's, and removals.
            let mut edits = Vec::new();
            for j in 0..70 {
                let key = format!("doc/{:04}", rng.next() % 2100);
                if j % 4 == 0 {
                    edits.push(Event::remove(&key, false, &format!("r{round}{j}")));
                } else {
                    let t = text(&mut rng, vocab);
                    edits.push(Event::upsert(&key, t.as_bytes(), &format!("u{round}{j}")));
                }
            }
            let next = repo.db_append(&db, &edits).unwrap();
            records = repo.bm25_live_update(&records, &db, &next, "doc/").unwrap();
            let before = blocks.base;
            blocks = repo
                .bm25_live_update_spec(&blocks, &db, &next, "doc/", &spec)
                .unwrap();
            folds += usize::from(blocks.base != before);
            db = next;
        }
        assert!(folds >= 2, "{folds}");
    }
}

/// E531 with E501's spec: weights, split terms and a df cut give the
/// records spec's search, to the bit.
#[test]
fn a_blocks_spec_searches_as_the_records_spec() {
    let vocab = 200;
    let mut rng = Lcg(5312);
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
        keep_whole: true,
        max_df: Some(0.5),
        ..Bm25Spec::default()
    };
    let orders = [Order::Keys, Order::Bisection(Bisection::default())];
    for (order, gaps) in orders
        .into_iter()
        .flat_map(|o| [(o, Gaps::Packed), (o, Gaps::Patched)])
    {
        let blocks_spec = Bm25Spec {
            layout: Layout::Blocks(Blocks {
                block: 32,
                group_bytes: 128,
                keys: 16,
                order,
                gaps,
            }),
            ..spec.clone()
        };
        let mut db = db;
        let mut rng = Lcg(5313);
        let mut records = repo.bm25_live_build_spec(&db, "doc/", 100, &spec).unwrap();
        let mut blocks = repo
            .bm25_live_build_spec(&db, "doc/", 100, &blocks_spec)
            .unwrap();
        let mut qs = queries(&mut rng, vocab);
        qs.push("fy2001 w3 w40".into());
        qs.push("fy fy1995".into());
        for round in 0..3 {
            for q in &qs {
                for k in [1, 10, 100] {
                    let want = repo.bm25_live_search_spec(&records, q, k, &spec).unwrap();
                    for p in [Pruning::None, Pruning::MaxScore, Pruning::BlockMax] {
                        let s = Bm25Spec {
                            pruning: p,
                            ..blocks_spec.clone()
                        };
                        let got = repo.bm25_live_search_spec(&blocks, q, k, &s).unwrap();
                        assert_eq!(bits(&got), bits(&want), "{round} {p:?} {q:?} k={k}");
                    }
                }
            }
            let edits: Vec<Event> = (0..40)
                .map(|j| {
                    let k = format!("doc/{:04}", rng.next() % 800);
                    let t = format!("{} fy{}", text(&mut rng, vocab), 1990 + j % 30);
                    Event::upsert(&k, t.as_bytes(), &format!("u{round}{j}"))
                })
                .collect();
            let next = repo.db_append(&db, &edits).unwrap();
            records = repo
                .bm25_live_update_spec(&records, &db, &next, "doc/", &spec)
                .unwrap();
            blocks = repo
                .bm25_live_update_spec(&blocks, &db, &next, "doc/", &blocks_spec)
                .unwrap();
            db = next;
        }
    }
}

/// E538: rows from a few topics, interleaved in key order, are numbered
/// apart from key order by bisection, the same way each build, and every
/// answer stays the key-order view's.
#[test]
fn bisection_renumbers_rows_the_same_way_each_time() {
    let mut rng = Lcg(538);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let events: Vec<Event> = (0..1500)
        .map(|i| {
            let topic = i % 6;
            let t: Vec<String> = (0..20)
                .map(|_| format!("x{topic}y{}", rng.next() % 40))
                .collect();
            let k = format!("doc/{i:05}");
            Event::upsert(&k, t.join(" ").as_bytes(), &k)
        })
        .collect();
    let db = repo.db_append(&empty, &events).unwrap();
    let spec = |order| Bm25Spec {
        layout: Layout::Blocks(Blocks {
            order,
            ..Blocks::default()
        }),
        ..Bm25Spec::default()
    };
    let keys = repo
        .bm25_view_build_spec(&db, "doc/", &spec(Order::Keys))
        .unwrap();
    let bp = spec(Order::Bisection(Bisection::default()));
    let a = repo.bm25_view_build_spec(&db, "doc/", &bp).unwrap();
    let b = repo.bm25_view_build_spec(&db, "doc/", &bp).unwrap();
    assert_eq!(a, b);
    assert_ne!(a, keys);
    // E539: patched gaps on top, a view of its own with the same answers.
    let patched = Bm25Spec {
        layout: Layout::Blocks(Blocks {
            order: Order::Bisection(Bisection::default()),
            gaps: Gaps::Patched,
            ..Blocks::default()
        }),
        ..Bm25Spec::default()
    };
    let ap = repo.bm25_view_build_spec(&db, "doc/", &patched).unwrap();
    assert_ne!(ap, a);
    let mut qs: Vec<String> = (0..6).map(|t| format!("x{t}y1 x{t}y2")).collect();
    qs.push("x0y1 x3y7 x5y39".into());
    for q in &qs {
        for k in [1, 10, 300] {
            let want = repo
                .bm25_view_search_spec(&keys, q, k, &spec(Order::Keys))
                .unwrap();
            for p in [Pruning::None, Pruning::MaxScore, Pruning::BlockMax] {
                for (v, s) in [(&a, &bp), (&ap, &patched)] {
                    let s = Bm25Spec {
                        pruning: p,
                        ..s.clone()
                    };
                    let got = repo.bm25_view_search_spec(v, q, k, &s).unwrap();
                    assert_eq!(bits(&got), bits(&want), "{p:?} {q:?} k={k}");
                }
            }
        }
    }
    assert_eq!(Order::default(), Order::Keys);
    assert_eq!(Blocks::default().gaps, Gaps::Packed);
}

#[test]
fn a_records_view_is_not_searched_as_blocks() {
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let db = repo
        .db_append(&empty, &[Event::upsert("doc/a", b"w1 w2", "a")])
        .unwrap();
    let v = repo.bm25_view_build(&db, "doc/").unwrap();
    let spec = Bm25Spec {
        layout: Layout::Blocks(Blocks::default()),
        ..Bm25Spec::default()
    };
    assert!(repo.bm25_view_search_spec(&v, "w1", 10, &spec).is_err());
    let b = repo.bm25_view_build_spec(&db, "doc/", &spec).unwrap();
    assert_ne!(b, v);
    assert_eq!(
        repo.bm25_view_search_spec(&b, "w1", 10, &spec).unwrap(),
        repo.bm25_view_search(&v, "w1", 10).unwrap()
    );
    // An empty prefix makes an empty view either way.
    let none = repo.bm25_view_build_spec(&db, "nothing/", &spec).unwrap();
    assert!(
        repo.bm25_view_search_spec(&none, "w1", 10, &spec)
            .unwrap()
            .is_empty()
    );
    assert_eq!(Layout::default(), Layout::Records);
}
