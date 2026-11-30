//! E533: 1-bit codes (`rabitq.rs`) against int8 codes, for choosing the
//! candidates a query rescores with exact vectors.
//!
//! First a flat scan of every row: for each code, bytes a row, the time to
//! score every row's code (one thread, the codes in memory), and
//! recall@10 against an exact scan when the best `RESCORE` are rescored.
//! 1-bit codes are taken against the mean of all rows, of the exact
//! vectors and of their int8 codes (as the cluster index codes them).
//! Then (`INDEX=1`, the default) E532's cluster index built twice, with
//! int8 and with 1-bit codes: the same lists, what each stores, and for
//! each `PROBES` and `RESCORE` recall@10, query p50 and p99 (best of
//! three, the store in memory) and what a query reads.
//!
//! `cargo run --release --example vector_codes -- synthetic ROWS DIM`
//! (E389's rows: unit vectors in 1,000 clusters, cosine about 0.7 to their
//! centre) or `-- files DIR DIM` (DIR/docs.f32 and DIR/queries.f32, unit
//! f32 vectors, as `experiments/vector-codes/lsa.py` writes them).
//! `RESCORE=20,50,100,200`, `PROBES=8,16,32`, `LIST_ROWS=1000`,
//! `QUERIES=200` (synthetic), `SEED=533` and `INDEX=0` choose what is run.

#[path = "db_common/mod.rs"]
mod db_common;

use std::time::Instant;

use db_common::Counting;
use ikam_kernel::clusters::{ClusterSpec, Codes};
use ikam_kernel::rabitq::{Block, Planes, Query, Rotation, code_len};
use ikam_kernel::vectors::{code_dot_lanes, dot, dot_lanes, from_f32s, quantize, to_f32s};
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
    let mut rng = Rng(5330);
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

/// The best `n` of `scores` (row, score), ties to the smaller row.
fn best(mut scores: Vec<(f32, u32)>, n: usize) -> Vec<(f32, u32)> {
    let n = n.min(scores.len());
    let by = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    if n > 0 && n < scores.len() {
        scores.select_nth_unstable_by(n - 1, by);
    }
    scores.truncate(n);
    scores.sort_by(by);
    scores
}

/// The exact top 10 of each query.
fn truth(vs: &[Vec<f32>], qs: &[Vec<f32>]) -> Vec<Vec<u32>> {
    let per = qs.len().div_ceil(4).max(1);
    std::thread::scope(|s| {
        let hs: Vec<_> = qs
            .chunks(per)
            .map(|qs| {
                s.spawn(move || {
                    qs.iter()
                        .map(|q| {
                            let sc = vs
                                .iter()
                                .enumerate()
                                .map(|(i, v)| (dot(q, v), i as u32))
                                .collect();
                            best(sc, 10).into_iter().map(|t| t.1).collect()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

/// A flat scan's scores for a query.
type Scorer<'a> = Box<dyn Fn(&[f32]) -> Vec<(f32, u32)> + 'a>;

struct Flat {
    /// Per rescore count, recall@10.
    recall: Vec<f64>,
    /// Scoring every row, ms a query (mean) and ns a row.
    ms: f64,
    ns: f64,
}

fn flat(
    vs: &[Vec<f32>],
    qs: &[Vec<f32>],
    want: &[Vec<u32>],
    rescores: &[usize],
    score: &Scorer,
) -> Flat {
    let mut hits = vec![0usize; rescores.len()];
    let mut t = 0f64;
    for (q, w) in qs.iter().zip(want) {
        let s = Instant::now();
        let sc = score(q);
        t += s.elapsed().as_secs_f64();
        let top = best(sc, *rescores.iter().max().unwrap());
        for (h, &r) in hits.iter_mut().zip(rescores) {
            let again: Vec<(f32, u32)> = top[..r.min(top.len())]
                .iter()
                .map(|&(_, i)| (dot(q, &vs[i as usize]), i))
                .collect();
            *h += best(again, 10).iter().filter(|g| w.contains(&g.1)).count();
        }
    }
    let n = qs.len() as f64;
    Flat {
        recall: hits.iter().map(|&h| h as f64 / (10.0 * n)).collect(),
        ms: t / n * 1e3,
        ns: t / n / vs.len() as f64 * 1e9,
    }
}

struct Run {
    recall: f64,
    p50: f64,
    p99: f64,
    reads: f64,
    kb: f64,
}

fn run(
    repo: &Repo<Counting>,
    qs: &[Vec<f32>],
    want: &[Vec<u32>],
    mut search: impl FnMut(&[f32]) -> Vec<(String, f32)>,
) -> Run {
    let mut times = vec![f64::MAX; qs.len()];
    let (mut hit, mut reads, mut bytes) = (0usize, 0u64, 0u64);
    for round in 0..3 {
        for (i, q) in qs.iter().enumerate() {
            repo.store().take();
            let t = Instant::now();
            let got = search(q);
            times[i] = times[i].min(t.elapsed().as_secs_f64() * 1e3);
            let io = repo.store().take();
            if round == 0 {
                let w: Vec<String> = want[i].iter().map(|&j| key(j as usize)).collect();
                hit += got.iter().filter(|g| w.contains(&g.0)).count();
                reads += io.reads;
                bytes += io.bytes;
            }
        }
    }
    times.sort_by(f64::total_cmp);
    let n = qs.len() as f64;
    Run {
        recall: hit as f64 / (10.0 * n),
        p50: at(&times, 0.5),
        p99: at(&times, 0.99),
        reads: reads as f64 / n,
        kb: bytes as f64 / n / 1024.0,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "synthetic ROWS DIM | files DIR DIM";
    let dim: usize = args.get(2).expect(usage).parse().expect(usage);
    let nq: usize = std::env::var("QUERIES").map_or(200, |s| s.parse().unwrap());
    let t = Instant::now();
    let (vs, qs) = match args.first().map(String::as_str) {
        Some("synthetic") => synthetic(args[1].parse().expect(usage), dim, nq),
        Some("files") => (
            read(&format!("{}/docs.f32", args[1]), dim),
            read(&format!("{}/queries.f32", args[1]), dim),
        ),
        _ => panic!("{usage}"),
    };
    let rescores = list("RESCORE", "20,50,100,200", |s| s.parse::<usize>().unwrap());
    let probes = list("PROBES", "8,16,32", |s| s.parse::<usize>().unwrap());
    let list_rows: usize = std::env::var("LIST_ROWS").map_or(1000, |s| s.parse().unwrap());
    let seed: u64 = std::env::var("SEED").map_or(Codes::SEED, |s| s.parse().unwrap());
    let want = truth(&vs, &qs);
    let mean_lean = {
        let mut m = vec![0f32; dim];
        vs.iter()
            .for_each(|v| m.iter_mut().zip(v).for_each(|(a, x)| *a += x));
        let n = vs.len() as f32;
        m.iter_mut().for_each(|a| *a /= n);
        m
    };
    eprintln!(
        "{} rows and {} queries of {dim}, ready in {:.1}s; their mean's length {:.3}",
        vs.len(),
        qs.len(),
        t.elapsed().as_secs_f64(),
        dot(&mean_lean, &mean_lean).sqrt()
    );

    // Flat scans.
    let rot = Rotation::new(dim, seed);
    let int8: Vec<Vec<u8>> = vs.iter().map(|v| quantize(v)).collect();
    let back: Vec<Vec<f32>> = int8
        .iter()
        .map(|c| c.iter().map(|&x| f32::from(x as i8) / 127.0).collect())
        .collect();
    let exact_bits = Block::of(&rot, vs.iter().map(Vec::as_slice));
    let int8_bits = Block::of(&rot, back.iter().map(Vec::as_slice));
    let cl = code_len(dim);
    // `planes` 0: the query's table of sums; else the query rounded to
    // that many bits and counted by popcounts.
    let bits_scorer = |b: &'static Block, planes: usize| -> Scorer<'static> {
        let rot = rot.clone();
        Box::new(move |q: &[f32]| {
            let cq = dot_lanes(&b.centre, q);
            let mut out = Vec::with_capacity(b.codes.len() / cl);
            if planes == 0 {
                Query::new(&rot, q).estimate_all(cq, &b.codes, &mut out);
            } else {
                Planes::new(&rot, q, planes).estimate_all(cq, &b.codes, &mut out);
            }
            out.into_iter()
                .enumerate()
                .map(|(i, s)| (s, i as u32))
                .collect()
        })
    };
    let exact_bits: &'static Block = Box::leak(Box::new(exact_bits));
    let int8_bits: &'static Block = Box::leak(Box::new(int8_bits));
    let arms: Vec<(&str, usize, Scorer)> = vec![
        (
            "f32 (exact)",
            dim * 4,
            Box::new(|q: &[f32]| {
                vs.iter()
                    .enumerate()
                    .map(|(i, v)| (dot_lanes(q, v), i as u32))
                    .collect()
            }),
        ),
        (
            "int8",
            dim,
            Box::new(|q: &[f32]| {
                int8.iter()
                    .enumerate()
                    .map(|(i, c)| (code_dot_lanes(q, c), i as u32))
                    .collect()
            }),
        ),
        ("1-bit, table", cl, bits_scorer(exact_bits, 0)),
        ("1-bit, query to 4 bits", cl, bits_scorer(exact_bits, 4)),
        ("1-bit of int8, table", cl, bits_scorer(int8_bits, 0)),
        (
            "1-bit of int8, query to 4 bits",
            cl,
            bits_scorer(int8_bits, 4),
        ),
    ];
    let heads: Vec<String> = rescores
        .iter()
        .map(|r| format!("recall@10, {r} rescored"))
        .collect();
    println!(
        "Flat scan of {} rows of {dim}, {} queries; 1-bit codes against the mean of all rows (seed {seed}).",
        vs.len(),
        qs.len()
    );
    println!();
    println!(
        "| codes | bytes a row | score ms a query | ns a row | {} |",
        heads.join(" | ")
    );
    println!("|---|---|---|---|{}", "---|".repeat(rescores.len()));
    for (name, bytes, score) in &arms {
        let f = flat(&vs, &qs, &want, &rescores, score);
        let r: Vec<String> = f.recall.iter().map(|r| format!("{r:.3}")).collect();
        let line = format!(
            "| {name} | {bytes} | {:.2} | {:.2} | {} |",
            f.ms,
            f.ns,
            r.join(" | ")
        );
        eprintln!("{line}");
        println!("{line}");
    }
    println!();
    if std::env::var("INDEX").is_ok_and(|s| s == "0") {
        return;
    }

    // E532's index, with each kind of code.
    let mut repo = Repo::new(Counting::default());
    let mut db: Db = repo.db_empty().unwrap();
    for (p, chunk) in vs.chunks(20_000).enumerate() {
        let events: Vec<Event> = chunk
            .iter()
            .enumerate()
            .map(|(j, v)| {
                let i = p * 20_000 + j;
                Event::upsert(&key(i), &from_f32s(v), &format!("r{i}"))
            })
            .collect();
        db = repo.db_append(&db, &events).unwrap();
    }
    let base = ClusterSpec {
        list_rows,
        threads: 4,
        ..ClusterSpec::default()
    };
    let mut built = Vec::new();
    let store = repo.store().copy();
    drop(repo);
    for codes in [Codes::Int8, Codes::Rabitq { seed }] {
        let s = ClusterSpec { codes, ..base };
        // Each in a copy of the database's store, so neither shares a
        // content with the other.
        let mut repo = Repo::new(store.copy());
        let b0 = repo.store().stored();
        let t = Instant::now();
        let c = repo.clusters_build(&db, "v/", &s).unwrap();
        let secs = t.elapsed().as_secs_f64();
        let stored = repo.store().stored() - b0;
        eprintln!(
            "{}: built in {secs:.1}s, {:.1} MB stored",
            codes.name(),
            stored as f64 / 1e6
        );
        built.push((s, c, secs, stored, repo));
    }
    let (a, b) = (&built[0].1, &built[1].1);
    let same = (a.centroids, a.delta, a.rows) == (b.centroids, b.delta, b.rows);
    let st = built[0].4.clusters_stats(a).unwrap();
    println!(
        "E532's index of the same rows (list_rows {list_rows}, {} lists, a row in {:.2} lists on average), built with each code; the same lists both ways: {same}.",
        st.lists,
        st.placed as f64 / st.rows.max(1) as f64
    );
    println!();
    println!(
        "| codes | build s | stored MB | probes | rescore | recall@10 | p50 ms | p99 ms | reads | KB read |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for &p in &probes {
        for &r in &rescores {
            for (s, c, secs, stored, repo) in &built {
                let idx = repo.clusters_load(c).unwrap();
                let q = ClusterSpec {
                    probes: p,
                    rescore: r,
                    ..*s
                };
                let res = run(repo, &qs, &want, |v| {
                    idx.search(repo, &db, v, 10, &q).unwrap()
                });
                let line = format!(
                    "| {} | {secs:.1} | {:.1} | {p} | {r} | {:.3} | {:.2} | {:.2} | {:.1} | {:.0} |",
                    s.codes.name(),
                    *stored as f64 / 1e6,
                    res.recall,
                    res.p50,
                    res.p99,
                    res.reads,
                    res.kb
                );
                eprintln!("{line}");
                println!("{line}");
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        eprintln!("{l}");
    }
}
