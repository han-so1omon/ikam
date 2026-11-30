//! E534: vector search inside a filter (`filters.rs`) against filtering
//! after search, on E532's cluster index.
//!
//! Each filter passes a share of the rows, from half to 0.1%, either by a
//! hash of the row (not tied to the vectors) or as the rows leaning
//! furthest along one random direction (tied to them, so most queries are
//! far from every passing row). The database holds the vectors under `v/`
//! and an empty marker row `f/NAME/` + suffix for each passing row, and
//! keeps counts of two segments (E233) unless `COUNTS=0`. For each filter
//! and plan: recall@10 against the exact top 10 of the passing rows,
//! query p50 and p99 (best of `ROUNDS`, the store in memory) and what a
//! query reads. Plans: `post` (the index's top `k` times `widen_cap`, kept
//! where they pass), `exact` (every passing row scored; skipped above
//! `EXACT_MAX` passing), `inside` (auto with `exact_below` 0: wider probes,
//! the nearest lists, candidates asked about), `passing` (the same, only
//! lists holding a passing row) and `auto` (`EXACT_BELOW`, `CHOOSE`,
//! `LISTS`); `PLANS` names the ones to run (default all).
//!
//! `cargo run --release --example vector_filters -- synthetic ROWS DIM`
//! (E389's rows) or `-- files DIR DIM` (DIR/docs.f32 and DIR/queries.f32,
//! unit f32 vectors, as `experiments/vector-codes/lsa.py` writes them).
//! `SHARES=0.5,0.1,0.01,0.001`, `PROBES=16`, `RESCORE=100`,
//! `LIST_ROWS=1000`, `WIDEN_CAP=8`, `EXACT_BELOW=2000`, `CHOOSE=bytes`,
//! `LISTS=nearest`,
//! `EXACT_MAX=50000`, `QUERIES=200` (the first of a file's), `ROUNDS=3`,
//! `COUNTS=2`.

#[path = "db_common/mod.rs"]
mod db_common;

use std::time::Instant;

use db_common::Counting;
use ikam_kernel::clusters::{ClusterIndex, ClusterSpec};
use ikam_kernel::filters::{Choose, Filter, FilterSpec, Lists, Plan, Ran};
use ikam_kernel::vectors::{dot, from_f32s, to_f32s};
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

/// E389's rows and queries: unit vectors near one of 1,000 centres.
fn synthetic(rows: usize, dim: usize, queries: usize) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let mut rng = Rng(5340);
    let centres: Vec<Vec<f32>> = (0..1000)
        .map(|_| unit((0..dim).map(|_| rng.gauss()).collect()))
        .collect();
    let point = |rng: &mut Rng| {
        let c = &centres[rng.next() as usize % centres.len()];
        unit(c.iter().map(|x| x + 0.05 * rng.gauss()).collect())
    };
    let vs = (0..rows).map(|_| point(&mut rng)).collect();
    let qs = (0..queries).map(|_| point(&mut rng)).collect();
    (vs, qs)
}

fn read(path: &str, dim: usize) -> Vec<Vec<f32>> {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    to_f32s(&b).chunks_exact(dim).map(<[f32]>::to_vec).collect()
}

fn env<T: std::str::FromStr>(var: &str, default: T) -> T {
    std::env::var(var).map_or(default, |s| s.parse().ok().expect(var))
}

fn at(t: &[f64], q: f64) -> f64 {
    t[((t.len() - 1) as f64 * q).round() as usize]
}

fn key(i: usize) -> String {
    format!("{i:07}")
}

/// A share as a percentage, to a tenth.
fn pct(share: f64) -> f64 {
    (share * 1000.0).round() / 10.0
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// A filter: its name, what it is, the share asked for and the rows it
/// passes (ascending).
struct Rows {
    name: String,
    tied: bool,
    share: f64,
    pass: Vec<u32>,
}

fn filters(vs: &[Vec<f32>], shares: &[f64]) -> Vec<Rows> {
    let n = vs.len();
    let mut out = Vec::new();
    for (j, &share) in shares.iter().enumerate() {
        let pct = format!("{}", pct(share)).replace('.', "_");
        let cut = (share * u64::MAX as f64) as u64;
        let pass = (0..n as u32)
            .filter(|&i| mix((j as u64) << 32 | i as u64) < cut)
            .collect();
        out.push(Rows {
            name: format!("hash{pct}"),
            tied: false,
            share,
            pass,
        });
        let mut rng = Rng(534 + j as u64);
        let dir = unit((0..vs[0].len()).map(|_| rng.gauss()).collect());
        let mut by: Vec<(f32, u32)> = vs
            .iter()
            .enumerate()
            .map(|(i, v)| (dot(v, &dir), i as u32))
            .collect();
        by.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut pass: Vec<u32> = by[..((share * n as f64).round() as usize).max(1)]
            .iter()
            .map(|x| x.1)
            .collect();
        pass.sort_unstable();
        out.push(Rows {
            name: format!("dir{pct}"),
            tied: true,
            share,
            pass,
        });
    }
    out
}

/// The exact top 10 of each query among `rows`.
fn truth(vs: &[Vec<f32>], rows: &[u32], qs: &[Vec<f32>]) -> Vec<Vec<String>> {
    let per = qs.len().div_ceil(4).max(1);
    std::thread::scope(|s| {
        let hs: Vec<_> = qs
            .chunks(per)
            .map(|qs| {
                s.spawn(move || {
                    qs.iter()
                        .map(|q| {
                            let mut sc: Vec<(f32, u32)> =
                                rows.iter().map(|&i| (dot(q, &vs[i as usize]), i)).collect();
                            sc.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                            sc.truncate(10);
                            sc.into_iter()
                                .map(|t| format!("v/{}", key(t.1 as usize)))
                                .collect()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

#[derive(Default)]
struct Run {
    recall: f64,
    p50: f64,
    p99: f64,
    kb: f64,
    lists: f64,
    asked: f64,
    /// Queries that ran each plan: post, exact, inside.
    ran: [usize; 3],
}

#[allow(clippy::too_many_arguments)]
fn run(
    repo: &Repo<Counting>,
    idx: &ClusterIndex,
    db: &Db,
    qs: &[Vec<f32>],
    want: &[Vec<String>],
    s: &ClusterSpec,
    f: &Filter,
    fs: &FilterSpec,
    rounds: usize,
) -> Run {
    let mut times = vec![f64::MAX; qs.len()];
    let mut r = Run::default();
    let (mut hit, mut of, mut bytes) = (0usize, 0usize, 0u64);
    for round in 0..rounds {
        for (i, q) in qs.iter().enumerate() {
            repo.store().take();
            let t = Instant::now();
            let (got, done) = idx
                .search_filtered(repo, db, "v/", q, 10, s, f, fs)
                .unwrap();
            times[i] = times[i].min(t.elapsed().as_secs_f64() * 1e3);
            let io = repo.store().take();
            if round == 0 {
                hit += got.iter().filter(|g| want[i].contains(&g.0)).count();
                of += want[i].len();
                bytes += io.bytes;
                r.lists += done.read.lists as f64;
                r.asked += done.read.asked as f64;
                r.ran[match done.ran {
                    Ran::Post => 0,
                    Ran::Exact => 1,
                    Ran::Inside => 2,
                }] += 1;
            }
        }
    }
    times.sort_by(f64::total_cmp);
    let n = qs.len() as f64;
    r.recall = hit as f64 / of.max(1) as f64;
    r.p50 = at(&times, 0.5);
    r.p99 = at(&times, 0.99);
    r.kb = bytes as f64 / n / 1024.0;
    r.lists /= n;
    r.asked /= n;
    r
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "synthetic ROWS DIM | files DIR DIM";
    let dim: usize = args.get(2).expect(usage).parse().expect(usage);
    let nq: usize = env("QUERIES", 200);
    let (vs, mut qs) = match args.first().map(String::as_str) {
        Some("synthetic") => synthetic(args[1].parse().expect(usage), dim, nq),
        Some("files") => (
            read(&format!("{}/docs.f32", args[1]), dim),
            read(&format!("{}/queries.f32", args[1]), dim),
        ),
        _ => panic!("{usage}"),
    };
    qs.truncate(nq);
    let shares: Vec<f64> = std::env::var("SHARES")
        .unwrap_or("0.5,0.1,0.01,0.001".into())
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    let base = ClusterSpec {
        list_rows: env("LIST_ROWS", 1000),
        probes: env("PROBES", 16),
        rescore: env("RESCORE", 100),
        threads: 4,
        ..ClusterSpec::default()
    };
    let widen_cap: usize = env("WIDEN_CAP", FilterSpec::WIDEN_CAP);
    let exact_below: usize = env("EXACT_BELOW", FilterSpec::EXACT_BELOW);
    let exact_max: usize = env("EXACT_MAX", 50_000);
    let rounds: usize = env("ROUNDS", 3);
    let depth: u32 = env("COUNTS", 2);
    let lists = Lists::from_name(&std::env::var("LISTS").unwrap_or("nearest".into()))
        .expect("LISTS is nearest or passing");
    let choose = std::env::var("CHOOSE").map_or(FilterSpec::default().choose, |c| {
        Choose::from_name(&c).expect("CHOOSE is count or bytes")
    });
    let only: Option<Vec<String>> = std::env::var("PLANS")
        .ok()
        .map(|p| p.split(',').map(str::to_string).collect());
    let fl = filters(&vs, &shares);

    let mut repo = Repo::new(Counting::default());
    let mut db: Db = repo.db_empty().unwrap();
    for (p, chunk) in vs.chunks(20_000).enumerate() {
        let events: Vec<Event> = chunk
            .iter()
            .enumerate()
            .map(|(j, v)| {
                let i = p * 20_000 + j;
                Event::upsert(&format!("v/{}", key(i)), &from_f32s(v), &format!("r{i}"))
            })
            .collect();
        db = repo.db_append(&db, &events).unwrap();
    }
    let b0 = repo.store().stored();
    for f in &fl {
        for (p, chunk) in f.pass.chunks(20_000).enumerate() {
            let events: Vec<Event> = chunk
                .iter()
                .map(|&i| {
                    let k = key(i as usize);
                    Event::upsert(
                        &format!("f/{}/{k}", f.name),
                        b"",
                        &format!("{}.{p}.{k}", f.name),
                    )
                })
                .collect();
            db = repo.db_append(&db, &events).unwrap();
        }
    }
    let marks = repo.store().stored() - b0;
    let b1 = repo.store().stored();
    if depth > 0 {
        db = repo.db_keep_counts(&db, depth).unwrap();
    }
    let counts = repo.store().stored() - b1;
    let t = Instant::now();
    let c = repo.clusters_build(&db, "v/", &base).unwrap();
    let build = t.elapsed().as_secs_f64();
    let st = repo.clusters_stats(&c).unwrap();
    let idx = repo.clusters_load(&c).unwrap();
    println!(
        "{} rows of {dim} dimensions, {} queries; E532's index: list_rows {}, {} lists, built in {build:.1} s; probes {}, rescore {}; widen_cap {widen_cap}, exact_below {exact_below}, choose {}, lists {}; marker rows {:.1} MB, counts view ({depth} segments) {:.1} MB.",
        vs.len(),
        qs.len(),
        base.list_rows,
        st.lists,
        base.probes,
        base.rescore,
        choose.name(),
        lists.name(),
        marks as f64 / 1e6,
        counts as f64 / 1e6
    );
    // Unfiltered, for reference.
    let all: Vec<u32> = (0..vs.len() as u32).collect();
    let want = truth(&vs, &all, &qs);
    let mut times = Vec::new();
    let mut hit = 0;
    for (i, q) in qs.iter().enumerate() {
        let t = Instant::now();
        let got = idx.search(&repo, &db, q, 10, &base).unwrap();
        times.push(t.elapsed().as_secs_f64() * 1e3);
        hit += got.iter().filter(|g| want[i].contains(&g.0)).count();
    }
    times.sort_by(f64::total_cmp);
    println!(
        "Unfiltered: recall@10 {:.3}, p50 {:.2} ms, p99 {:.2} ms.",
        hit as f64 / (10 * qs.len()) as f64,
        at(&times, 0.5),
        at(&times, 0.99)
    );
    println!();
    println!(
        "| filter | passing | plan | recall@10 | p50 ms | p99 ms | KB read | lists read | rows asked | ran (post/exact/inside) |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for f in &fl {
        let want = truth(&vs, &f.pass, &qs);
        let filter = Filter::new(vec![format!("f/{}/", f.name)]).unwrap();
        let spec = |plan, exact_below, choose, lists| FilterSpec {
            plan,
            exact_below,
            choose,
            widen_cap,
            lists,
        };
        let count = Choose::Count;
        let plans = [
            ("post", spec(Plan::Post, 0, count, Lists::Nearest)),
            ("exact", spec(Plan::Exact, 0, count, Lists::Nearest)),
            ("inside", spec(Plan::Auto, 0, count, Lists::Nearest)),
            ("passing", spec(Plan::Auto, 0, count, Lists::Passing)),
            ("auto", spec(Plan::Auto, exact_below, choose, lists)),
        ];
        for (name, fs) in plans {
            if name == "exact" && f.pass.len() > exact_max
                || only.as_ref().is_some_and(|o| !o.iter().any(|p| p == name))
            {
                continue;
            }
            let r = run(&repo, &idx, &db, &qs, &want, &base, &filter, &fs, rounds);
            let line = format!(
                "| {} {}% | {} | {name} | {:.3} | {:.2} | {:.2} | {:.0} | {:.1} | {:.0} | {}/{}/{} |",
                if f.tied { "tied" } else { "hash" },
                pct(f.share),
                f.pass.len(),
                r.recall,
                r.p50,
                r.p99,
                r.kb,
                r.lists,
                r.asked,
                r.ran[0],
                r.ran[1],
                r.ran[2]
            );
            eprintln!("{line}");
            println!("{line}");
        }
    }
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        println!();
        println!("{l}");
    }
}
