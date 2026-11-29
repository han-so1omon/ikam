//! E532: the cluster index (`clusters.rs`) on E389's rows: unit vectors of
//! 384 f32s in 1,000 clusters (a centre plus noise 0.05 on each value,
//! cosine about 0.7 to it). For each `list_rows`: build time, lists and
//! their sizes, how many lists a row is in, what a loaded index keeps in
//! memory, and for each `probes` and `rescore` recall@10 against an exact
//! scan, query p50 and p99 (best of three, the store in memory) and what a
//! query reads. Then the cost of 1,000 new rows, and drift: an index built
//! on half the rows, the other half (from centres moved away from the
//! first) added in ten rounds, against an IVF view whose centroids stay
//! where they were trained (`ivf_update`).
//!
//! `cargo run --release --example vector_clusters -- [rows] [dim]`;
//! `LIST_ROWS=500,1000,2000`, `PROBES=4,8,16,32,64`, `RESCORE=100`,
//! `REPLICAS=2`, `FOLD=0.1`, `WRITES=planned|slices|plain`, `THREADS=4`,
//! `LIVE=1` (the repository set as `db serve --live` sets it), `IVF=1` and
//! `DRIFT=1` (0 skips them) choose what is run. Synthetic rows only.

#[path = "db_common/mod.rs"]
mod db_common;

use std::time::Instant;

use db_common::Counting;
use ikam_kernel::bm25::Writes;
use ikam_kernel::clusters::{ClusterSpec, Clusters};
use ikam_kernel::vectors::{Assign, dot, from_f32s, kmeans_with};
use ikam_kernel::{Db, Event, Repo};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn unit(&mut self) -> f64 {
        (self.next() as f64 + 0.5) / (1u64 << 53) as f64
    }
    /// Standard normal (Box-Muller).
    fn gauss(&mut self) -> f32 {
        let (a, b) = (self.unit(), self.unit());
        ((-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()) as f32
    }
}

fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let n = dot(&v, &v).sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

struct Data {
    dim: usize,
    centres: Vec<Vec<f32>>,
}

impl Data {
    fn new(rng: &mut Rng, n: usize, dim: usize) -> Data {
        Data {
            dim,
            centres: (0..n)
                .map(|_| unit((0..dim).map(|_| rng.gauss()).collect()))
                .collect(),
        }
    }
    /// The same centres, each moved to cosine about `cos` from where it was.
    fn moved(&self, rng: &mut Rng, cos: f32) -> Data {
        let s = (1.0 - cos * cos).sqrt();
        Data {
            dim: self.dim,
            centres: self
                .centres
                .iter()
                .map(|c| {
                    let r = unit((0..self.dim).map(|_| rng.gauss()).collect());
                    let off = dot(&r, c);
                    let r = unit(r.iter().zip(c).map(|(r, c)| r - off * c).collect());
                    unit(c.iter().zip(&r).map(|(c, r)| cos * c + s * r).collect())
                })
                .collect(),
        }
    }
    fn point(&self, rng: &mut Rng) -> Vec<f32> {
        let c = &self.centres[rng.next() as usize % self.centres.len()];
        unit(c.iter().map(|x| x + 0.05 * rng.gauss()).collect())
    }
}

fn list<T>(var: &str, default: &str, f: impl Fn(&str) -> T) -> Vec<T> {
    std::env::var(var)
        .unwrap_or(default.into())
        .split(',')
        .map(f)
        .collect()
}

fn at(t: &[f64], q: f64) -> f64 {
    t[((t.len() - 1) as f64 * q).round() as usize]
}

fn key(i: usize) -> String {
    format!("v/{i:07}")
}

/// Append `vecs` as rows `start..` in pages.
fn append(repo: &mut Repo<Counting>, db: &Db, start: usize, vecs: &[Vec<f32>]) -> Db {
    let mut db = *db;
    for (p, chunk) in vecs.chunks(20_000).enumerate() {
        let events: Vec<Event> = chunk
            .iter()
            .enumerate()
            .map(|(j, v)| {
                let i = start + p * 20_000 + j;
                Event::upsert(&key(i), &from_f32s(v), &format!("r{i}"))
            })
            .collect();
        db = repo.db_append(&db, &events).unwrap();
    }
    db
}

/// The exact top 10 of each query among `vecs` (rows 0..).
fn truth(vecs: &[Vec<f32>], queries: &[Vec<f32>]) -> Vec<Vec<String>> {
    let threads = 4;
    let per = queries.len().div_ceil(threads);
    std::thread::scope(|s| {
        let hs: Vec<_> = queries
            .chunks(per)
            .map(|qs| {
                s.spawn(move || {
                    qs.iter()
                        .map(|q| {
                            let mut top: Vec<(f32, usize)> = Vec::with_capacity(11);
                            for (i, v) in vecs.iter().enumerate() {
                                let sc = dot(q, v);
                                if top.len() < 10 || sc > top[9].0 {
                                    top.push((sc, i));
                                    top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                                    top.truncate(10);
                                }
                            }
                            top.into_iter().map(|t| key(t.1)).collect()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

struct Run {
    recall: f64,
    p50: f64,
    p99: f64,
    reads: f64,
    kb: f64,
}

/// Recall@10, best-of-three times and the first round's reads for `search`.
fn run(
    repo: &Repo<Counting>,
    queries: &[Vec<f32>],
    want: &[Vec<String>],
    mut search: impl FnMut(&[f32]) -> Vec<(String, f32)>,
) -> Run {
    let mut best = vec![f64::MAX; queries.len()];
    let (mut hit, mut reads, mut bytes) = (0usize, 0u64, 0u64);
    for round in 0..3 {
        for (i, q) in queries.iter().enumerate() {
            repo.store().take();
            let t = Instant::now();
            let got = search(q);
            best[i] = best[i].min(t.elapsed().as_secs_f64() * 1e3);
            let io = repo.store().take();
            if round == 0 {
                hit += got.iter().filter(|g| want[i].contains(&g.0)).count();
                reads += io.reads;
                bytes += io.bytes;
            }
        }
    }
    best.sort_by(f64::total_cmp);
    let n = queries.len() as f64;
    Run {
        recall: hit as f64 / (10.0 * n),
        p50: at(&best, 0.5),
        p99: at(&best, 0.99),
        reads: reads as f64 / n,
        kb: bytes as f64 / n / 1024.0,
    }
}

/// A repository with today's default write settings, or (`LIVE=1`) those
/// `db serve --live` sets.
fn new_repo() -> Repo<Counting> {
    let mut r = Repo::new(Counting::default());
    if std::env::var("LIVE").is_ok_and(|s| s == "1") {
        r.object_templates = false;
        r.set_seed_scope(Some(Vec::new()));
        r.replace_hints = true;
    }
    r
}

fn mb(b: usize) -> f64 {
    b as f64 / 1e6
}

fn main() {
    let args: Vec<usize> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let (rows, dim) = (
        args.first().copied().unwrap_or(100_000),
        args.get(1).copied().unwrap_or(384),
    );
    let list_rows = list("LIST_ROWS", "1000", |s| s.parse::<usize>().unwrap());
    let probes = list("PROBES", "4,8,16,32,64", |s| s.parse::<usize>().unwrap());
    let rescores = list("RESCORE", "100", |s| s.parse::<usize>().unwrap());
    let replicas: usize = std::env::var("REPLICAS").map_or(2, |s| s.parse().unwrap());
    let threads: usize = std::env::var("THREADS").map_or(4, |s| s.parse().unwrap());
    let drift = std::env::var("DRIFT").map_or(true, |s| s != "0");
    let fold: f32 = std::env::var("FOLD").map_or(0.1, |s| s.parse().unwrap());
    let writes = Writes::from_name(&std::env::var("WRITES").unwrap_or("plain".into()))
        .expect("WRITES: planned, slices, plain");
    let spec = |lr: usize| ClusterSpec {
        list_rows: lr,
        replicas,
        fold,
        writes,
        threads,
        ..ClusterSpec::default()
    };

    let mut rng = Rng(5320);
    let a = Data::new(&mut rng, 1000, dim);
    let t = Instant::now();
    let vecs: Vec<Vec<f32>> = (0..rows).map(|_| a.point(&mut rng)).collect();
    let queries: Vec<Vec<f32>> = (0..200).map(|_| a.point(&mut rng)).collect();
    let mut repo = new_repo();
    let empty = repo.db_empty().unwrap();
    let db = append(&mut repo, &empty, 0, &vecs);
    let want = truth(&vecs, &queries);
    eprintln!(
        "{rows} rows of {dim}, loaded in {:.1}s",
        t.elapsed().as_secs_f64()
    );

    println!(
        "| list_rows | build s | lists | min list | max list | lists a row is in | resident MB | stored MB | probes | rescore | recall@10 | p50 ms | p99 ms | reads | KB read |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    let mut kept: Option<(ClusterSpec, Clusters)> = None;
    for &lr in &list_rows {
        let s = spec(lr);
        let b0 = repo.store().stored();
        let t = Instant::now();
        let c = repo.clusters_build(&db, "v/", &s).unwrap();
        let build = t.elapsed().as_secs_f64();
        let stored = repo.store().stored() - b0;
        let st = repo.clusters_stats(&c).unwrap();
        let idx = repo.clusters_load(&c).unwrap();
        // The table names every list's content: two builds alike have one.
        eprintln!("list_rows {lr}: table {}", &c.table.to_hex()[..16]);
        for &p in &probes {
            for &rs in &rescores {
                let q = ClusterSpec {
                    probes: p,
                    rescore: rs,
                    ..s
                };
                let r = run(&repo, &queries, &want, |v| {
                    idx.search(&repo, &db, v, 10, &q).unwrap()
                });
                let line = format!(
                    "| {lr} | {build:.1} | {} | {} | {} | {:.2} | {:.2} | {:.0} | {p} | {rs} | {:.3} | {:.2} | {:.2} | {:.1} | {:.0} |",
                    st.lists,
                    st.min_list,
                    st.max_list,
                    st.placed as f64 / st.rows.max(1) as f64,
                    mb(st.resident),
                    mb(stored),
                    r.recall,
                    r.p50,
                    r.p99,
                    r.reads,
                    r.kb
                );
                eprintln!("{line}");
                println!("{line}");
            }
        }
        if kept.is_none() {
            kept = Some((s, c));
        }
    }
    println!();

    // 1,000 new rows into the first index.
    let (s, c) = kept.unwrap();
    let fresh: Vec<Vec<f32>> = (0..1000).map(|_| a.point(&mut rng)).collect();
    let next = append(&mut repo, &db, rows, &fresh);
    let b0 = repo.store().stored();
    let t = Instant::now();
    let c2 = repo.clusters_update(&c, &db, &next, "v/", &s).unwrap();
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let stored = repo.store().stored() - b0;
    let st = repo.clusters_stats(&c2).unwrap();
    let lists = repo.clusters_stats(&c).unwrap().lists;
    println!(
        "1,000 new rows: the cluster index (list_rows {}) updates in {ms:.0} ms and stores {:.2} MB ({} lists after, were {lists}; largest {}).",
        s.list_rows,
        mb(stored),
        st.lists,
        st.max_list,
    );
    // The same rows into an IVF view with as many lists (`IVF=0` skips
    // it: 7.5 minutes at 1M rows).
    if std::env::var("IVF").map_or(true, |s| s != "0") {
        let how = Assign {
            lanes: true,
            threads,
        };
        let sample: Vec<Vec<f32>> = vecs
            .iter()
            .step_by((rows / (lists * 40).max(10_000)).max(1))
            .cloned()
            .collect();
        let cents = kmeans_with(&sample, lists, 8, how);
        let ivf = repo.ivf_build_with(&db, "v/", &cents, dim, how).unwrap();
        let i0 = repo.store().stored();
        let t = Instant::now();
        repo.ivf_update(&ivf, &db, &next, "v/").unwrap();
        println!(
            "The same rows into an IVF view of {lists} lists: {:.0} ms and {:.2} MB.",
            t.elapsed().as_secs_f64() * 1e3,
            mb(repo.store().stored() - i0),
        );
    }
    drop(vecs);
    drop(repo);
    if drift {
        drift_run(rows, dim, &a, &s, &probes);
    }
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        eprintln!("{l}");
    }
}

/// Built on half the rows from `a`, the rest from moved centres added in
/// ten rounds; the cluster index updated each round against an IVF view
/// with centroids trained on the first half.
fn drift_run(rows: usize, dim: usize, a: &Data, s: &ClusterSpec, probes: &[usize]) {
    let mut rng = Rng(5329);
    let b = a.moved(&mut rng, 0.5);
    let half = rows / 2;
    let mut vecs: Vec<Vec<f32>> = (0..half).map(|_| a.point(&mut rng)).collect();
    let mut repo = new_repo();
    let empty = repo.db_empty().unwrap();
    let mut db = append(&mut repo, &empty, 0, &vecs);
    let mut c = repo.clusters_build(&db, "v/", s).unwrap();
    let lists0 = repo.clusters_stats(&c).unwrap().lists;
    // IVF: as many lists, trained on an even sample of the first half.
    let sample: Vec<Vec<f32>> = vecs
        .iter()
        .step_by((half / (lists0 * 40).max(10_000)).max(1))
        .cloned()
        .collect();
    let how = Assign {
        lanes: true,
        threads: s.threads,
    };
    let cents = kmeans_with(&sample, lists0, 8, how);
    let mut ivf = repo.ivf_build_with(&db, "v/", &cents, dim, how).unwrap();
    let per = (rows - half) / 10;
    let (mut c_ms, mut i_ms, mut c_b, mut i_b) = (0.0, 0.0, 0usize, 0usize);
    for round in 0..10 {
        let add: Vec<Vec<f32>> = (0..per).map(|_| b.point(&mut rng)).collect();
        let next = append(&mut repo, &db, vecs.len(), &add);
        vecs.extend(add);
        let b0 = repo.store().stored();
        let t = Instant::now();
        c = repo.clusters_update(&c, &db, &next, "v/", s).unwrap();
        c_ms += t.elapsed().as_secs_f64() * 1e3;
        let b1 = repo.store().stored();
        let t = Instant::now();
        ivf = repo.ivf_update(&ivf, &db, &next, "v/").unwrap();
        i_ms += t.elapsed().as_secs_f64() * 1e3;
        c_b += b1 - b0;
        i_b += repo.store().stored() - b1;
        db = next;
        eprintln!("drift round {round}: {} rows", vecs.len());
    }
    let queries: Vec<Vec<f32>> = (0..200).map(|_| b.point(&mut rng)).collect();
    let want = truth(&vecs, &queries);
    let st = repo.clusters_stats(&c).unwrap();
    let idx = repo.clusters_load(&c).unwrap();
    let ivx = repo.ivf_load(&ivf, &db).unwrap().with_lanes(true);
    let mut sizes = vec![0usize; lists0];
    for n in repo.graph_nodes(&ivf.lists).unwrap() {
        sizes[n.label[..6].parse::<usize>().unwrap()] += 1;
    }
    let sizes = (
        sizes.iter().copied().min().unwrap_or(0),
        sizes.iter().copied().max().unwrap_or(0),
    );
    println!();
    println!(
        "Drift: built on {half} rows, then {} rows from centres moved to cosine 0.5 added in 10 rounds; queries from the moved centres.",
        rows - half
    );
    println!(
        "Cluster index: {} lists after (were {lists0}), {}..{} rows a list; the updates took {:.1} s and stored {:.0} MB. IVF: {lists0} lists, {}..{} rows a list; {:.1} s and {:.0} MB.",
        st.lists,
        st.min_list,
        st.max_list,
        c_ms / 1e3,
        mb(c_b),
        sizes.0,
        sizes.1,
        i_ms / 1e3,
        mb(i_b)
    );
    println!();
    println!("| index | probes | recall@10 | p50 ms | p99 ms | reads | KB read |");
    println!("|---|---|---|---|---|---|---|");
    for &p in probes {
        let q = ClusterSpec { probes: p, ..*s };
        let r = run(&repo, &queries, &want, |v| {
            idx.search(&repo, &db, v, 10, &q).unwrap()
        });
        let line = format!(
            "| clusters | {p} | {:.3} | {:.2} | {:.2} | {:.1} | {:.0} |",
            r.recall, r.p50, r.p99, r.reads, r.kb
        );
        eprintln!("{line}");
        println!("{line}");
        let r = run(&repo, &queries, &want, |v| {
            ivx.search(&repo, &db, v, 10, p, s.rescore).unwrap()
        });
        let line = format!(
            "| IVF, centroids kept | {p} | {:.3} | {:.2} | {:.2} | {:.1} | {:.0} |",
            r.recall, r.p50, r.p99, r.reads, r.kb
        );
        eprintln!("{line}");
        println!("{line}");
    }
}
