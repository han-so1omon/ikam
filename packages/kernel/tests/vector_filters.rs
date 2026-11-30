//! E534: vector search inside a filter (`filters.rs`). Scoring the passing
//! items exactly answers as a filtered exact scan does, keys and score
//! bits, for one prefix and for two; a cluster index read whole answers
//! that way inside the filter, reading the nearest lists or only those
//! holding a passing row, with int8 or 1-bit codes (E533), after a build
//! and after rounds of edits to rows and to the filter's keys; asking about candidates a batch at a time
//! keeps the same candidates as knowing the passing set; filtering after
//! search keeps only passing rows; `Auto` scores exactly when few pass,
//! or with `choose: bytes` when that reads fewer bytes; and with few lists read, searching inside the filter finds more of the
//! filtered top 10 than filtering after.

use std::collections::{BTreeSet, HashSet};

use ikam_kernel::clusters::{Admit, ClusterSpec, Clusters, Codes, Where};
use ikam_kernel::filters::{Choose, Filter, FilterSpec, Lists, Plan, Ran};
use ikam_kernel::vectors::{dot, dot_lanes, from_f32s, to_f32s};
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
        list_rows: 40,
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

fn filter(ps: &[&str]) -> Filter {
    Filter::new(ps.iter().map(|p| p.to_string()).collect()).unwrap()
}

/// The exact top `k` of the rows under `v/` whose suffix is under every
/// prefix of `ps`, by a scan of every row.
fn scan(repo: &Repo<MemStore>, db: &Db, ps: &[&str], q: &[f32], k: usize) -> Vec<(String, u32)> {
    let all = repo.db_scan(db).unwrap();
    let keys: HashSet<&str> = all.iter().map(|(k, _)| k.as_str()).collect();
    let mut got: Vec<(String, f32)> = all
        .iter()
        .filter(|(key, _)| {
            key.strip_prefix("v/")
                .is_some_and(|s| ps.iter().all(|p| keys.contains(format!("{p}{s}").as_str())))
        })
        .map(|(key, v)| (key.clone(), dot_lanes(q, &to_f32s(v))))
        .collect();
    got.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    got.truncate(k);
    bits(got)
}

fn bits(l: Vec<(String, f32)>) -> Vec<(String, u32)> {
    l.into_iter().map(|(k, s)| (k, s.to_bits())).collect()
}

/// Rows `v/NNNN` near 12 centres, and the filter's keys: `f/odd/` for odd
/// rows (half, not tied to the vectors), `f/top/` for rows leaning along
/// one direction (about a tenth, tied to them), and `f/few/` for one row
/// in 40.
struct Set {
    rng: Lcg,
    cs: Vec<Vec<f32>>,
    dir: Vec<f32>,
}

impl Set {
    fn new(seed: u64) -> Set {
        let mut rng = Lcg(seed);
        let cs = centres(&mut rng, 12);
        let dir = unit((0..DIM).map(|_| rng.gauss()).collect());
        Set { rng, cs, dir }
    }

    /// The events writing row `i` with a new vector and its filter keys.
    fn row(&mut self, i: usize, id: &str) -> Vec<Event> {
        let v = near(&mut self.rng, &self.cs);
        let key = format!("{i:04}");
        let mut ev = vec![Event::upsert(&format!("v/{key}"), &from_f32s(&v), id)];
        let mark = |p: &str, on: bool| {
            let k = format!("f/{p}/{key}");
            if on {
                Event::upsert(&k, b"", &format!("{id}.{p}"))
            } else {
                Event::remove(&k, false, &format!("{id}.{p}"))
            }
        };
        ev.push(mark("odd", i % 2 == 1));
        ev.push(mark("top", dot(&v, &self.dir) > 0.55));
        ev.push(mark("few", i % 40 == 7));
        ev
    }
}

fn append(repo: &mut Repo<MemStore>, db: &Db, ev: &[Event]) -> Db {
    repo.db_append(db, ev).unwrap()
}

const FILTERS: &[&[&str]] = &[
    &["f/odd/"],
    &["f/top/"],
    &["f/few/"],
    &["f/odd/", "f/top/"],
    &["f/none/"],
];

fn queries(set: &mut Set, n: usize) -> Vec<Vec<f32>> {
    (0..n).map(|_| near(&mut set.rng, &set.cs)).collect()
}

/// Every filter's exact plan, and the cluster index read whole inside it
/// (either way of choosing lists), answer as the scan does; filtering
/// after search keeps only passing rows, scored exactly, best first.
fn check(
    repo: &Repo<MemStore>,
    c: &Clusters,
    s: &ClusterSpec,
    db: &Db,
    qs: &[Vec<f32>],
    what: &str,
) {
    let idx = repo.clusters_load(c).unwrap();
    for ps in FILTERS {
        let f = filter(ps);
        for q in qs {
            let want = scan(repo, db, ps, q, 10);
            let (got, n) = repo.vectors_filtered_exact(db, "v/", &f, q, 10).unwrap();
            assert_eq!(bits(got), want, "{what} {ps:?} exact");
            assert!(n >= want.len(), "{what} {ps:?}");
            for lists in [Lists::Nearest, Lists::Passing] {
                let fs = FilterSpec {
                    plan: Plan::Auto,
                    exact_below: 0,
                    choose: Choose::Count,
                    lists,
                    ..FilterSpec::default()
                };
                let (got, done) = idx
                    .search_filtered(repo, db, "v/", q, 10, s, &f, &fs)
                    .unwrap();
                assert_eq!(bits(got), want, "{what} {ps:?} {lists:?}");
                // Nothing passing is at most exact_below (0).
                let ran = if n == 0 { Ran::Exact } else { Ran::Inside };
                assert_eq!(done.ran, ran, "{what} {ps:?}");
            }
            let fs = FilterSpec::default();
            let (got, done) = idx
                .search_filtered(repo, db, "v/", q, 10, s, &f, &fs)
                .unwrap();
            assert_eq!(done.ran, Ran::Post);
            let all = scan(repo, db, ps, q, usize::MAX);
            let got = bits(got);
            assert!(got.iter().all(|r| all.contains(r)), "{what} {ps:?} post");
            assert!(
                got.windows(2)
                    .all(|w| f32::from_bits(w[0].1) >= f32::from_bits(w[1].1))
            );
        }
    }
}

#[test]
fn inside_the_filter_answers_as_a_filtered_scan_through_edits() {
    // Lists scored by int8 codes and by 1-bit codes (E533).
    for codes in [Codes::Int8, Codes::Rabitq { seed: 534 }] {
        through_edits(ClusterSpec { codes, ..spec() });
    }
}

fn through_edits(s: ClusterSpec) {
    let mut set = Set::new(534);
    let mut repo = Repo::new(MemStore::default());
    let mut db = repo.db_empty().unwrap();
    let mut ev = Vec::new();
    for i in 0..600 {
        ev.extend(set.row(i, &format!("a{i}")));
    }
    db = append(&mut repo, &db, &ev);
    let mut c = repo.clusters_build(&db, "v/", &s).unwrap();
    let qs = queries(&mut set, 6);
    let codes = s.codes;
    check(&repo, &c, &s, &db, &qs, &format!("{codes:?} built"));
    // Rows added, changed and removed, and filter keys with them.
    for round in 0..4 {
        let mut ev = Vec::new();
        for j in 0..90 {
            let id = format!("r{round}.{j}");
            match j % 3 {
                0 => {
                    let i = (j * 7 + round * 13) % 600;
                    ev.push(Event::remove(&format!("v/{i:04}"), false, &id));
                }
                1 => ev.extend(set.row((j * 11 + round * 5) % 600, &id)),
                _ => ev.extend(set.row(600 + round * 90 + j, &id)),
            }
        }
        let old = db;
        db = append(&mut repo, &db, &ev);
        c = repo.clusters_update(&c, &old, &db, "v/", &s).unwrap();
        assert!(repo.clusters_check(&c, &db, "v/", &s).unwrap().is_empty());
        check(&repo, &c, &s, &db, &qs, &format!("{codes:?} round {round}"));
    }
}

#[test]
fn asking_a_batch_at_a_time_keeps_the_candidates_a_passing_set_does() {
    let mut set = Set::new(5341);
    let mut repo = Repo::new(MemStore::default());
    let db = repo.db_empty().unwrap();
    let mut ev = Vec::new();
    for i in 0..800 {
        ev.extend(set.row(i, &format!("a{i}")));
    }
    let db = append(&mut repo, &db, &ev);
    let s = ClusterSpec {
        probes: 3,
        rescore: 12,
        ..spec()
    };
    let c = repo.clusters_build(&db, "v/", &s).unwrap();
    let idx = repo.clusters_load(&c).unwrap();
    for ps in FILTERS {
        let f = filter(ps);
        let pass: HashSet<String> = repo
            .filter_suffixes(&db, &f)
            .unwrap()
            .into_iter()
            .map(|s| format!("v/{s}"))
            .collect();
        let ask = |keys: &[String]| repo.filter_pass(&db, &f, "v/", keys);
        for q in queries(&mut set, 5) {
            for probes in [1, 3, 9] {
                let (a, ra) = idx
                    .search_where(
                        &repo,
                        &db,
                        &q,
                        5,
                        &s,
                        &Where {
                            probes: Some(probes),
                            lists: None,
                            admit: Admit::Ask(&ask),
                        },
                    )
                    .unwrap();
                let (b, rb) = idx
                    .search_where(
                        &repo,
                        &db,
                        &q,
                        5,
                        &s,
                        &Where {
                            probes: Some(probes),
                            lists: None,
                            admit: Admit::Set(&pass),
                        },
                    )
                    .unwrap();
                assert_eq!(bits(a), bits(b), "{ps:?} {probes}");
                assert_eq!(ra.rescored, rb.rescored, "{ps:?} {probes}");
                assert_eq!(ra.lists, rb.lists);
                // Asked about only as many as it took to find enough.
                assert!(ra.asked <= ra.scored);
            }
        }
    }
}

#[test]
fn auto_scores_exactly_when_few_pass_and_finds_more_than_after_search() {
    let mut set = Set::new(5342);
    let mut repo = Repo::new(MemStore::default());
    let db = repo.db_empty().unwrap();
    let mut ev = Vec::new();
    for i in 0..2000 {
        ev.extend(set.row(i, &format!("a{i}")));
    }
    let db = append(&mut repo, &db, &ev);
    let s = ClusterSpec {
        probes: 2,
        rescore: 20,
        ..spec()
    };
    let c = repo.clusters_build(&db, "v/", &s).unwrap();
    let idx = repo.clusters_load(&c).unwrap();
    let few = filter(&["f/few/"]);
    let top = filter(&["f/top/"]);
    let n_few = repo.filter_count(&db, &few).unwrap();
    assert_eq!(n_few, 50);
    let qs = queries(&mut set, 20);
    let auto = |exact_below, lists| FilterSpec {
        plan: Plan::Auto,
        exact_below,
        choose: Choose::Count,
        lists,
        ..FilterSpec::default()
    };
    // At or under exact_below: scored exactly, the filtered scan's answer.
    for q in &qs {
        let (got, done) = idx
            .search_filtered(&repo, &db, "v/", q, 10, &s, &few, &auto(50, Lists::Nearest))
            .unwrap();
        assert_eq!(done.ran, Ran::Exact);
        assert_eq!(done.passing, Some(50));
        assert_eq!(bits(got), scan(&repo, &db, &["f/few/"], q, 10));
        let (_, done) = idx
            .search_filtered(&repo, &db, "v/", q, 10, &s, &few, &auto(49, Lists::Nearest))
            .unwrap();
        assert_eq!(done.ran, Ran::Inside);
    }
    // With choose: bytes, also exact when the passing vectors are no more
    // bytes than the codes of the lists inside would read.
    let total = repo.db_count_prefix(&db, "v/").unwrap();
    let mut exact = 0;
    for (f, ps) in [(&few, &["f/few/"][..]), (&top, &["f/top/"][..])] {
        let n = repo.filter_count(&db, f).unwrap();
        let lists = s.probes * total.div_ceil(n).clamp(1, FilterSpec::WIDEN_CAP);
        let cheaper = n * DIM * 4 <= idx.code_bytes(lists, &s);
        let fs = FilterSpec {
            choose: Choose::Bytes,
            ..auto(0, Lists::Nearest)
        };
        let (got, done) = idx
            .search_filtered(&repo, &db, "v/", &qs[0], 10, &s, f, &fs)
            .unwrap();
        assert_eq!(done.ran, if cheaper { Ran::Exact } else { Ran::Inside });
        if cheaper {
            exact += 1;
            assert_eq!(bits(got), scan(&repo, &db, ps, &qs[0], 10));
        }
    }
    assert!(exact >= 1, "50 of 2,000 rows are fewer bytes than 16 lists");
    // Two lists read: inside the filter finds more of its top 10 than
    // filtering 80 rows after search, for rows tied to the vectors and not.
    for (f, ps) in [(&few, &["f/few/"][..]), (&top, &["f/top/"][..])] {
        let (mut post, mut near, mut passing) = (0, 0, 0);
        for q in &qs {
            let want: BTreeSet<String> = scan(&repo, &db, ps, q, 10)
                .into_iter()
                .map(|x| x.0)
                .collect();
            let hits = |fs: FilterSpec| {
                let (got, _) = idx
                    .search_filtered(&repo, &db, "v/", q, 10, &s, f, &fs)
                    .unwrap();
                got.iter().filter(|x| want.contains(&x.0)).count()
            };
            post += hits(FilterSpec::default());
            near += hits(auto(0, Lists::Nearest));
            passing += hits(auto(0, Lists::Passing));
        }
        assert!(near > post, "{ps:?}: inside {near}, after {post} of 200");
        assert!(
            passing >= near,
            "{ps:?}: passing lists {passing}, nearest {near}"
        );
    }
}

#[test]
fn a_filter_is_one_or_more_prefixes() {
    assert!(Filter::new(Vec::new()).is_err());
    assert!(Filter::new(vec!["a/".into(), String::new()]).is_err());
    let f = Filter::new(vec!["b/".into(), "a/".into(), "b/".into()]).unwrap();
    assert_eq!(f.prefixes(), ["a/", "b/"]);
    for p in [Plan::Post, Plan::Exact, Plan::Auto] {
        assert_eq!(Plan::from_name(p.name()), Some(p));
    }
    for l in [Lists::Nearest, Lists::Passing] {
        assert_eq!(Lists::from_name(l.name()), Some(l));
    }
    for c in [Choose::Count, Choose::Bytes] {
        assert_eq!(Choose::from_name(c.name()), Some(c));
    }
    assert_eq!(Plan::from_name("pre"), None);
}
