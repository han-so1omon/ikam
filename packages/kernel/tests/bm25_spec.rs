//! E501: a BM25 view built and searched with a spec given at run time.
//! The default spec gives the views and score bits as before; any other
//! spec scores as the formula does over the terms it gives, built in one
//! pass or kept up by edits; a spec kept on a ref comes back with its data.

use std::collections::{BTreeMap, BTreeSet};

use ikam_kernel::bm25::{Analyzer, Bm25Spec, Split};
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
}

fn spec_terms(spec: &Bm25Spec, text: &str) -> Vec<String> {
    let mut v = Vec::new();
    spec.terms_into(text, &mut v);
    v
}

/// The formula row by row, over the terms `spec` gives each row (its
/// context's, then its value's) and the query terms it keeps.
fn naive(spec: &Bm25Spec, rows: &BTreeMap<String, String>, query: &str) -> Vec<(String, f32)> {
    let docs: Vec<Vec<String>> = rows
        .iter()
        .map(|(k, v)| {
            let mut d = spec_terms(spec, spec.context_of(k).unwrap_or(""));
            d.extend(spec_terms(spec, v));
            d
        })
        .collect();
    let n = docs.len() as f32;
    let avg = docs.iter().map(|d| d.len() as f32).sum::<f32>() / n;
    let q: BTreeSet<String> = spec_terms(spec, query)
        .into_iter()
        .filter(|t| !spec.drop.contains(t))
        .collect();
    let (k1, b) = (spec.k1, spec.b);
    let mut out = Vec::new();
    for ((key, _), d) in rows.iter().zip(&docs) {
        let mut s = 0.0;
        let mut any = false;
        for t in &q {
            let df = docs.iter().filter(|d| d.contains(t)).count();
            if spec.max_df.is_some_and(|f| df as f32 > f * n) {
                continue;
            }
            let tf = d.iter().filter(|x| *x == t).count() as f32;
            if tf == 0.0 {
                continue;
            }
            any = true;
            let df = df as f32;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            s += idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * d.len() as f32 / avg));
        }
        if any {
            out.push((key.clone(), s));
        }
    }
    out
}

fn close(got: &[(String, f32)], want: &[(String, f32)], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}");
    let w: BTreeMap<&String, f32> = want.iter().map(|(k, s)| (k, *s)).collect();
    for (k, s) in got {
        assert!((w[k] - s).abs() < 1e-4, "{what} {k} {s} {}", w[k]);
    }
}

#[test]
fn terms_split_stem_and_keep_whole() {
    let mut s = Bm25Spec::default();
    assert!(s.is_default());
    assert_eq!(spec_terms(&s, "FY2020 total"), ["fy2020", "total"]);
    s.split = vec![Split::LetterDigit];
    assert!(!s.is_default());
    assert_eq!(
        spec_terms(&s, "FY2020 1940s x"),
        ["fy", "2020", "1940", "s", "x"]
    );
    s.keep_whole = true;
    assert_eq!(spec_terms(&s, "FY2020 x"), ["fy2020", "fy", "2020", "x"]);
    s.stem = Analyzer::Plural;
    assert_eq!(spec_terms(&s, "bonds2020"), ["bonds2020", "bond", "2020"]);
    assert_eq!(Split::named("letter-digit"), Some(Split::LetterDigit));
    assert_eq!(Split::named("other"), None);
    assert_eq!(Analyzer::named("porter"), Some(Analyzer::Porter));
}

#[test]
fn drop_words_are_analyzed_like_queries() {
    let mut s = Bm25Spec {
        split: vec![Split::LetterDigit],
        ..Bm25Spec::default()
    };
    s.drop_words("# instruction words\nWhat the  FY2020\nwas # not this: total\n");
    let want: BTreeSet<String> = ["what", "the", "fy", "2020", "was"]
        .iter()
        .map(|x| x.to_string())
        .collect();
    assert_eq!(s.drop, want);
    let q: Vec<String> = s
        .query_terms("What was the total in FY2020?")
        .into_iter()
        .collect();
    assert_eq!(q, ["in", "total"]);
}

#[test]
fn context_takes_the_longest_prefix() {
    let mut s = Bm25Spec::default();
    s.context.insert("p/".into(), "all".into());
    s.context.insert("p/doc1/".into(), "bulletin 1941".into());
    s.context.insert("p/doc1/3".into(), "third".into());
    assert_eq!(s.context_of("p/doc1/3"), Some("third"));
    assert_eq!(s.context_of("p/doc1/2"), Some("bulletin 1941"));
    assert_eq!(s.context_of("p/doc2/1"), Some("all"));
    assert_eq!(s.context_of("q/x"), None);
    s.context.insert("é/".into(), "accent".into());
    assert_eq!(s.context_of("é/x"), Some("accent"));
}

/// Every spec field, alone and together, built in one pass and kept up by
/// edits, scores as the formula does; the default spec's views and scores
/// are the plain API's, bit for bit.
#[test]
fn views_built_and_kept_with_a_spec_equal_the_formula() {
    let words = [
        "FY2020", "fy", "2020", "revenue", "bonds", "the", "total", "a", "café", "rare", "x1y2",
    ];
    let mut rng = Lcg(5);
    let text = |rng: &mut Lcg| {
        let n = 1 + rng.next() % 25;
        (0..n)
            .map(|_| words[(rng.next() % words.len() as u64) as usize])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut rows: BTreeMap<String, String> = (0..150)
        .map(|i| (format!("p/d{}/{i:03}", i % 7), text(&mut rng)))
        .collect();
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let mut events: Vec<Event> = rows
        .iter()
        .map(|(k, v)| Event::upsert(k, v.as_bytes(), k))
        .collect();
    events.push(Event::upsert("other/x", b"rare rare rare", "o"));
    let mut db = repo.db_append(&empty, &events).unwrap();

    let mut context = BTreeMap::new();
    context.insert("p/d1/".to_string(), "bulletin 1941 rare".to_string());
    context.insert("p/d2/".to_string(), "FY1950 revenue".to_string());
    let mut drop_spec = Bm25Spec::default();
    drop_spec.drop_words("the a");
    let specs = [
        Bm25Spec::default(),
        Bm25Spec {
            k1: 1.2,
            b: 0.75,
            ..Bm25Spec::default()
        },
        Bm25Spec {
            split: vec![Split::LetterDigit],
            ..Bm25Spec::default()
        },
        Bm25Spec {
            split: vec![Split::LetterDigit],
            keep_whole: true,
            stem: Analyzer::Plural,
            ..Bm25Spec::default()
        },
        drop_spec,
        Bm25Spec {
            max_df: Some(0.3),
            ..Bm25Spec::default()
        },
        Bm25Spec {
            context: context.clone(),
            ..Bm25Spec::default()
        },
        Bm25Spec {
            k1: 1.2,
            b: 0.75,
            split: vec![Split::LetterDigit],
            max_df: Some(0.5),
            context,
            ..Bm25Spec::default()
        },
    ];
    let queries = [
        "FY2020 revenue",
        "2020",
        "the total",
        "bulletin",
        "rare café",
        "1950 bonds",
        "x1y2",
        "missing",
    ];
    let mut lives: Vec<_> = specs
        .iter()
        .map(|s| repo.bm25_live_build_spec(&db, "p/", 20, s).unwrap())
        .collect();
    let plain = repo.bm25_live_build(&db, "p/", 20).unwrap();
    assert_eq!(plain, lives[0], "default spec: the plain view");
    for round in 0..4 {
        for (s, live) in specs.iter().zip(&lives) {
            let built = repo.bm25_view_build_spec(&db, "p/", s).unwrap();
            for q in queries {
                let want = naive(s, &rows, q);
                let what = format!("round {round} {s:?} {q}");
                close(
                    &repo.bm25_view_search_spec(&built, q, 1000, s).unwrap(),
                    &want,
                    &what,
                );
                close(
                    &repo.bm25_live_search_spec(live, q, 1000, s).unwrap(),
                    &want,
                    &what,
                );
            }
        }
        for q in queries {
            let bits = |v: Vec<(String, f32)>| -> Vec<(String, u32)> {
                v.into_iter().map(|(k, s)| (k, s.to_bits())).collect()
            };
            assert_eq!(
                bits(repo.bm25_live_search(&lives[0], q, 1000).unwrap()),
                bits(
                    repo.bm25_live_search_spec(&lives[0], q, 1000, &specs[0])
                        .unwrap()
                ),
                "{q}"
            );
        }
        let mut edits = Vec::new();
        for j in 0..12 {
            let i = rng.next() % 180;
            let key = format!("p/d{}/{i:03}", i % 7);
            if j % 4 == 0 {
                rows.remove(&key);
                edits.push(Event::remove(&key, false, &format!("r{round}{j}")));
            } else {
                let t = text(&mut rng);
                rows.insert(key.clone(), t.clone());
                edits.push(Event::upsert(&key, t.as_bytes(), &format!("u{round}{j}")));
            }
        }
        let next = repo.db_append(&db, &edits).unwrap();
        for (s, live) in specs.iter().zip(lives.iter_mut()) {
            *live = repo
                .bm25_live_update_spec(live, &db, &next, "p/", s)
                .unwrap();
        }
        db = next;
    }
}

#[test]
fn a_kept_spec_comes_back_with_its_data() {
    let mut repo = Repo::new(MemStore::default());
    assert!(repo.bm25_spec_load("specs/search/x").unwrap().is_none());
    let words = repo.put_content(b"the a of").unwrap().id;
    let table = repo.put_content(b"p/d1/\tbulletin 1941\n").unwrap().id;
    let text = format!(
        "{{\"drop\":\"{}\",\"context\":\"{}\"}}",
        words.to_hex(),
        table.to_hex()
    );
    let id = repo
        .bm25_spec_save("specs/search/x", text.as_bytes(), &[words, table, words])
        .unwrap();
    let (got, bytes) = repo.bm25_spec_load("specs/search/x").unwrap().unwrap();
    assert_eq!((got, bytes.as_slice()), (id, text.as_bytes()));
    // Saving again replaces the spec on the ref.
    let id2 = repo.bm25_spec_save("specs/search/x", b"{}", &[]).unwrap();
    assert_ne!(id, id2);
    assert_eq!(
        repo.bm25_spec_load("specs/search/x").unwrap().unwrap().0,
        id2
    );
}
