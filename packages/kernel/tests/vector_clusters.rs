//! E532: the cluster index (`clusters.rs`). Reading every list and
//! rescoring every candidate answers as an exact scan does, keys and score
//! bits, after a build and after every round of edits (new rows, removed
//! rows, changed rows, rows from a shifted distribution), whether lists
//! are written whole at every change, kept as changes in the log until
//! they split, or in between; the index checks clean each time (every row
//! in one to `replicas` lists, its code its row's, lists within their
//! bounds, the table, log and rows graph agreeing); threads do not change
//! a build; an emptied index and rows too alike to split do not break it.

use ikam_kernel::clusters::{ClusterSpec, Clusters};
use ikam_kernel::vectors::{dot, from_f32s};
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
    /// About normal (Irwin-Hall of four).
    fn gauss(&mut self) -> f32 {
        (0..4)
            .map(|_| (self.next() % 1_000_000) as f32 / 1_000_000.0)
            .sum::<f32>()
            - 2.0
    }
}

const DIM: usize = 16;

fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let n = dot(&v, &v).sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

fn centres(rng: &mut Lcg, n: usize) -> Vec<Vec<f32>> {
    (0..n)
        .map(|_| unit((0..DIM).map(|_| rng.gauss()).collect()))
        .collect()
}

fn near(rng: &mut Lcg, cs: &[Vec<f32>]) -> Vec<f32> {
    let c = &cs[rng.next() as usize % cs.len()];
    unit(c.iter().map(|x| x + 0.15 * rng.gauss()).collect())
}

fn spec() -> ClusterSpec {
    ClusterSpec {
        list_rows: 60,
        replicas: 2,
        slack: 0.1,
        probes: usize::MAX,
        rescore: usize::MAX,
        reassign: 4,
        fold: 0.2,
        threads: 1,
        ..ClusterSpec::default()
    }
}

/// The exact top `k` of the rows under `v/` (scored as the server's exact
/// index scores them), ties to the smaller key.
fn exact(repo: &Repo<MemStore>, db: &Db, q: &[f32], k: usize) -> Vec<(String, u32)> {
    let mut all: Vec<(String, f32)> = repo
        .db_prefix(db, "v/", usize::MAX, false)
        .unwrap()
        .into_iter()
        .map(|(key, v)| {
            let s = ikam_kernel::vectors::dot_lanes(q, &ikam_kernel::vectors::to_f32s(&v));
            (key, s)
        })
        .collect();
    all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    all.truncate(k);
    all.into_iter().map(|(k, s)| (k, s.to_bits())).collect()
}

fn found(
    repo: &Repo<MemStore>,
    c: &Clusters,
    db: &Db,
    q: &[f32],
    k: usize,
    s: &ClusterSpec,
) -> Vec<(String, u32)> {
    repo.clusters_load(c)
        .unwrap()
        .search(repo, db, q, k, s)
        .unwrap()
        .into_iter()
        .map(|(k, s)| (k, s.to_bits()))
        .collect()
}

/// Every row read and rescored gives the exact answer, and the index is
/// sound.
fn sound(
    repo: &Repo<MemStore>,
    c: &Clusters,
    db: &Db,
    qs: &[Vec<f32>],
    s: &ClusterSpec,
    what: &str,
) {
    let bad = repo.clusters_check(c, db, "v/", s).unwrap();
    assert!(bad.is_empty(), "{what}: {bad:?}");
    for q in qs {
        assert_eq!(
            found(repo, c, db, q, 10, s),
            exact(repo, db, q, 10),
            "{what}"
        );
    }
}

#[test]
fn reading_every_list_answers_as_a_scan_through_every_change() {
    // Lists written whole at every change, folded after a fifth of
    // `list_rows` changes, and kept in the log until they split.
    for fold in [0.0, 0.2, 1e6] {
        rounds(&ClusterSpec { fold, ..spec() });
    }
}

fn rounds(s: &ClusterSpec) {
    let what = |w: &str| format!("fold {}: {w}", s.fold);
    let mut rng = Lcg(532);
    let a = centres(&mut rng, 12);
    let b = centres(&mut rng, 12);
    let mut repo = Repo::new(MemStore::default());
    let mut db = repo.db_empty().unwrap();
    let rows: Vec<Event> = (0..1500)
        .map(|i| {
            Event::upsert(
                &format!("v/{i:05}"),
                &from_f32s(&near(&mut rng, &a)),
                &format!("r{i}"),
            )
        })
        .collect();
    db = repo.db_append(&db, &rows).unwrap();
    let qs: Vec<Vec<f32>> = (0..20)
        .map(|i| near(&mut rng, if i % 2 == 0 { &a } else { &b }))
        .collect();
    let mut c = repo.clusters_build(&db, "v/", s).unwrap();
    sound(&repo, &c, &db, &qs, s, &what("build"));
    let st = repo.clusters_stats(&c).unwrap();
    assert!(st.lists >= 1500 / 120, "{st:?}");
    assert!(st.placed >= st.rows && st.rows == 1500, "{st:?}");
    // Rounds: rows from the shifted distribution, removals, changes, and
    // a row outside the prefix (left alone).
    let mut n = 1500;
    for round in 0..10 {
        let mut edits = Vec::new();
        for j in 0..150 {
            let id = format!("u{round}.{j}");
            match j % 6 {
                0 => edits.push(Event::remove(
                    &format!("v/{:05}", rng.next() % n),
                    false,
                    &id,
                )),
                1 => edits.push(Event::upsert(
                    &format!("v/{:05}", rng.next() % n),
                    &from_f32s(&near(&mut rng, &b)),
                    &id,
                )),
                _ => {
                    edits.push(Event::upsert(
                        &format!("v/{n:05}"),
                        &from_f32s(&near(&mut rng, &b)),
                        &id,
                    ));
                    n += 1;
                }
            }
        }
        edits.push(Event::upsert(
            &format!("w/{round}"),
            b"not a vector",
            &format!("w{round}"),
        ));
        let next = repo.db_append(&db, &edits).unwrap();
        c = repo.clusters_update(&c, &db, &next, "v/", s).unwrap();
        db = next;
        sound(&repo, &c, &db, &qs, s, &what(&format!("round {round}")));
    }
    // The log holds changes only where lists are not written whole.
    let logged = repo.graph_nodes(&c.delta).unwrap().len();
    assert_eq!(
        logged == 0,
        s.fold == 0.0,
        "{}",
        what(&format!("{logged} changes in the log"))
    );
    // An update with no change under the prefix keeps the index.
    let next = repo
        .db_append(&db, &[Event::upsert("w/x", b"x", "wx")])
        .unwrap();
    assert_eq!(repo.clusters_update(&c, &db, &next, "v/", s).unwrap(), c);
    // A few probes find most of the exact top 10 on this data.
    let few = ClusterSpec {
        probes: 3,
        rescore: 40,
        ..*s
    };
    let hit: usize = qs
        .iter()
        .map(|q| {
            let want = exact(&repo, &next, q, 10);
            found(&repo, &c, &next, q, 10, &few)
                .iter()
                .filter(|h| want.contains(h))
                .count()
        })
        .sum();
    assert!(
        hit >= 150,
        "{}",
        what(&format!("recall@10 at 3 probes: {hit}/200"))
    );
}

#[test]
fn threads_do_not_change_a_build() {
    let mut rng = Lcg(5320);
    let a = centres(&mut rng, 8);
    let mut repo = Repo::new(MemStore::default());
    let db = repo.db_empty().unwrap();
    let rows: Vec<Event> = (0..2000)
        .map(|i| {
            Event::upsert(
                &format!("v/{i:05}"),
                &from_f32s(&near(&mut rng, &a)),
                &format!("r{i}"),
            )
        })
        .collect();
    let db = repo.db_append(&db, &rows).unwrap();
    let one = repo.clusters_build(&db, "v/", &spec()).unwrap();
    let four = repo
        .clusters_build(
            &db,
            "v/",
            &ClusterSpec {
                threads: 4,
                ..spec()
            },
        )
        .unwrap();
    assert_eq!(one, four);
}

#[test]
fn an_emptied_index_and_alike_rows_keep_working() {
    let mut rng = Lcg(5321);
    let a = centres(&mut rng, 4);
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    // Nothing under the prefix: no lists, no answers.
    let c = repo.clusters_build(&empty, "v/", &spec()).unwrap();
    assert_eq!(repo.clusters_stats(&c).unwrap().lists, 0);
    assert!(found(&repo, &c, &empty, &a[0], 5, &spec()).is_empty());
    // Rows arrive into an empty index.
    let rows: Vec<Event> = (0..300)
        .map(|i| {
            Event::upsert(
                &format!("v/{i:04}"),
                &from_f32s(&near(&mut rng, &a)),
                &format!("r{i}"),
            )
        })
        .collect();
    let db = repo.db_append(&empty, &rows).unwrap();
    let c = repo
        .clusters_update(&c, &empty, &db, "v/", &spec())
        .unwrap();
    sound(&repo, &c, &db, &a, &spec(), "filled");
    // Every row goes.
    let gone: Vec<Event> = (0..300)
        .map(|i| Event::remove(&format!("v/{i:04}"), false, &format!("g{i}")))
        .collect();
    let none = repo.db_append(&db, &gone).unwrap();
    let c = repo.clusters_update(&c, &db, &none, "v/", &spec()).unwrap();
    assert_eq!(repo.clusters_stats(&c).unwrap().lists, 0);
    assert!(
        repo.clusters_check(&c, &none, "v/", &spec())
            .unwrap()
            .is_empty()
    );
    // 400 copies of one vector cannot be split: the update ends, and every
    // copy is still found.
    let same = from_f32s(&a[1]);
    let rows: Vec<Event> = (0..400)
        .map(|i| Event::upsert(&format!("v/{i:04}"), &same, &format!("s{i}")))
        .collect();
    let db = repo.db_append(&none, &rows).unwrap();
    let c = repo.clusters_update(&c, &none, &db, "v/", &spec()).unwrap();
    let all = repo
        .clusters_load(&c)
        .unwrap()
        .search(&repo, &db, &a[1], 400, &spec())
        .unwrap();
    assert_eq!(all.len(), 400);
    let c = repo.clusters_build(&db, "v/", &spec()).unwrap();
    assert_eq!(
        found(&repo, &c, &db, &a[1], 7, &spec()),
        exact(&repo, &db, &a[1], 7)
    );
}
