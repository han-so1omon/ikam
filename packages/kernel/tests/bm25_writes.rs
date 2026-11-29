//! E536: how a BM25 view's chunks are stored (`Bm25Spec::writes`) changes
//! no graph: a live view built, updated and folded with each setting has
//! the same roots after every round and the same results, its store
//! checks clean (and, written plain, reads the same after a repack), and
//! the repository's own write settings are back after each call.

use ikam_kernel::bm25::{Blocks, Bm25Live, Bm25Spec, Layout, Writes};
use ikam_kernel::{Db, Event, MemStore, Repo};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn text(&mut self) -> String {
        let len = 1 + self.next() % 80;
        (0..len)
            .map(|_| {
                let u = (self.next() % 1_000_000) as f64 / 1_000_000.0;
                format!("w{}", (500.0 * u.powi(3)) as usize)
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn bits(v: &[(String, f32)]) -> Vec<(String, u32)> {
    v.iter().map(|(s, f)| (s.clone(), f.to_bits())).collect()
}

/// A database of 600 rows and eight rounds of edits after it: new texts,
/// removals and new keys.
fn chain(repo: &mut Repo<MemStore>) -> Vec<Db> {
    let mut rng = Lcg(536);
    let mut db = repo.db_empty().unwrap();
    let rows: Vec<Event> = (0..600)
        .map(|i| {
            Event::upsert(
                &format!("t/{i:04}"),
                rng.text().as_bytes(),
                &format!("r{i}"),
            )
        })
        .collect();
    db = repo.db_append(&db, &rows).unwrap();
    let mut out = vec![db];
    for round in 0..8 {
        let edits: Vec<Event> = (0..40)
            .map(|j| {
                let k = format!("t/{:04}", rng.next() % 600);
                let id = format!("u{round}.{j}");
                match j % 8 {
                    0 => Event::remove(&k, false, &id),
                    1 => Event::upsert(&format!("{k}.{round}"), rng.text().as_bytes(), &id),
                    _ => Event::upsert(&k, rng.text().as_bytes(), &id),
                }
            })
            .collect();
        let next = repo.db_append(out.last().unwrap(), &edits).unwrap();
        out.push(next);
    }
    out
}

/// Each query's rows and score bits.
type Results = Vec<Vec<(String, u32)>>;

const QUERIES: &[&str] = &["w0", "w1 w2", "w0 w3 w9 w40", "w100 w7", "missing"];

/// The view after each round, and its results at the end, for `spec`
/// on a repository set as `tune` sets it.
fn run(
    spec: &Bm25Spec,
    tune: impl Fn(&mut Repo<MemStore>),
) -> (Vec<Bm25Live>, Results, Repo<MemStore>) {
    let mut repo = Repo::new(MemStore::default());
    let dbs = chain(&mut repo);
    tune(&mut repo);
    let kept = (repo.object_templates, repo.plain_hot_writes);
    // Folds past 100 marked rows: three or four in the eight rounds.
    let mut v = repo.bm25_live_build_spec(&dbs[0], "t/", 100, spec).unwrap();
    assert_eq!((repo.object_templates, repo.plain_hot_writes), kept);
    let mut views = vec![v];
    for w in dbs.windows(2) {
        v = repo
            .bm25_live_update_spec(&v, &w[0], &w[1], "t/", spec)
            .unwrap();
        assert_eq!((repo.object_templates, repo.plain_hot_writes), kept);
        views.push(v);
    }
    assert!(
        views.windows(2).filter(|w| w[0].base != w[1].base).count() >= 2,
        "the rounds fold"
    );
    // Kept on a ref, as `db serve --keep-search` keeps it, so a repack
    // keeps what it reads.
    repo.bm25_live_save("search/t", dbs.last().unwrap(), &v)
        .unwrap();
    let got = QUERIES
        .iter()
        .map(|q| bits(&repo.bm25_live_search_spec(&v, q, 10, spec).unwrap()))
        .collect();
    (views, got, repo)
}

#[test]
fn planned_by_default() {
    assert_eq!(Bm25Spec::default().writes, Writes::Planned);
    for w in [Writes::Planned, Writes::Slices, Writes::Plain] {
        assert_eq!(Writes::from_name(w.name()), Some(w));
    }
    assert_eq!(Writes::from_name("fast"), None);
}

#[test]
fn every_setting_gives_the_same_views_and_results() {
    for layout in [Layout::Records, Layout::Blocks(Blocks::default())] {
        let spec = |writes| Bm25Spec {
            layout,
            writes,
            ..Bm25Spec::default()
        };
        let (want_views, want, _) = run(&spec(Writes::Planned), |_| {});
        for w in [Writes::Planned, Writes::Slices, Writes::Plain] {
            // Today's default write settings, and `db serve --live`'s
            // (no templates), which `planned` keeps.
            for live in [false, true] {
                let (views, got, mut repo) = run(&spec(w), |r| {
                    if live {
                        r.object_templates = false;
                        r.set_seed_scope(Some(Vec::new()));
                        r.replace_hints = true;
                    }
                });
                assert_eq!(views, want_views, "{layout:?} {w:?} live {live}");
                assert_eq!(got, want, "{layout:?} {w:?} live {live}");
                assert!(repo.fsck().unwrap().is_empty());
                // Plain chunks are planned only by a later pass: one
                // reads the same after it.
                if live || w != Writes::Plain {
                    continue;
                }
                repo.repack().unwrap();
                assert!(repo.fsck().unwrap().is_empty());
                let v = views.last().unwrap();
                let back: Vec<_> = QUERIES
                    .iter()
                    .map(|q| bits(&repo.bm25_live_search_spec(v, q, 10, &spec(w)).unwrap()))
                    .collect();
                assert_eq!(back, want, "{layout:?} {w:?} after a repack");
            }
        }
    }
}
