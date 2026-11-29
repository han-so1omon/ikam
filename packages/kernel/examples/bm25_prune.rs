//! E530: BM25's top k with and without pruning, on the loaded index and
//! the served live view: time a query, postings scored, and whether every
//! result is the same to the bit.
//!
//! `cargo run --release --example bm25_prune -- readmes DIR` (DIR from
//! `experiments/bm25-pruning/readmes.py`: each query a package's summary,
//! and its first two terms as a short query), or
//! `cargo run --release --example bm25_prune -- zipf ROWS` (synthetic rows
//! of words drawn about as Zipf's law has them, queries of 2, 4 and 8
//! words drawn less skewed).

use std::time::Instant;

use ikam_kernel::bm25::{Counts, Pruning, terms};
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
    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000_007) as f64 / 1_000_000_007.0
    }
}

/// Rows as (key, text), and named sets of queries.
type Bench = (Vec<(String, String)>, Vec<(String, Vec<String>)>);

fn zipf(rows: usize) -> Bench {
    let vocab = 200_000usize;
    let mut rng = Lcg(530);
    // Word r about as often as 1 / (r + 1): a sample of u^(1/(1-s)) with
    // s near 1 is too heavy, so ranks come from an inverse of the
    // harmonic sum, ln(r) ~ u ln(vocab).
    let word = |rng: &mut Lcg, skew: f64| {
        let r = ((vocab as f64).powf(rng.unit().powf(skew)) - 1.0) as usize;
        format!("w{}", r.min(vocab - 1))
    };
    let docs = (0..rows)
        .map(|i| {
            let len = 5 + (rng.unit().powi(2) * 300.0) as usize;
            let t = (0..len)
                .map(|_| word(&mut rng, 1.0))
                .collect::<Vec<_>>()
                .join(" ");
            (format!("{i:08}"), t)
        })
        .collect();
    let mut queries = Vec::new();
    for n in [2usize, 4, 8] {
        let q = (0..300)
            .map(|_| {
                (0..n)
                    .map(|_| word(&mut rng, 0.6))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        queries.push((format!("{n} words"), q));
    }
    (docs, queries)
}

fn readmes(dir: &str) -> Bench {
    let docs: Vec<(String, String)> = std::fs::read_to_string(format!("{dir}/docs.tsv"))
        .unwrap()
        .lines()
        .map(|l| {
            let (k, t) = l.split_once('\t').unwrap();
            (k.to_string(), t.replace('\u{1e}', "\n"))
        })
        .collect();
    let long: Vec<String> = std::fs::read_to_string(format!("{dir}/queries.tsv"))
        .unwrap()
        .lines()
        .map(|l| l.splitn(5, '\t').nth(4).unwrap().to_string())
        .collect();
    let short = long
        .iter()
        .map(|q| {
            let mut t: Vec<String> = Vec::new();
            for w in terms(q) {
                if !t.contains(&w) {
                    t.push(w);
                }
            }
            t.truncate(2);
            t.join(" ")
        })
        .collect();
    (
        docs,
        vec![
            ("2 terms".to_string(), short),
            ("summary".to_string(), long),
        ],
    )
}

fn bits(v: &[(String, f32)]) -> Vec<(String, u32)> {
    v.iter().map(|(s, f)| (s.clone(), f.to_bits())).collect()
}

/// Milliseconds at a quantile of sorted times.
fn at(t: &[f64], q: f64) -> f64 {
    t[((t.len() - 1) as f64 * q).round() as usize]
}

struct Row {
    p50: f64,
    p99: f64,
    mean: f64,
    scored: f64,
    postings: f64,
    skips: f64,
    same: usize,
}

/// Each query run `rounds` times, its best time kept.
fn run(
    queries: &[String],
    rounds: usize,
    want: Option<&[Vec<(String, u32)>]>,
    mut search: impl FnMut(&str) -> (Vec<(String, f32)>, Counts),
) -> (Row, Vec<Vec<(String, u32)>>) {
    let mut best = vec![f64::MAX; queries.len()];
    let mut out = Vec::new();
    let mut c = Counts::default();
    for round in 0..rounds {
        for (i, q) in queries.iter().enumerate() {
            let t = Instant::now();
            let (r, n) = search(q);
            best[i] = best[i].min(t.elapsed().as_secs_f64() * 1e3);
            if round == 0 {
                out.push(bits(&r));
                c.postings += n.postings;
                c.scored += n.scored;
                c.skips += n.skips;
            }
        }
    }
    let same = match want {
        Some(w) => w.iter().zip(&out).filter(|(a, b)| a == b).count(),
        None => queries.len(),
    };
    let mean = best.iter().sum::<f64>() / best.len() as f64;
    best.sort_by(f64::total_cmp);
    let n = queries.len() as f64;
    (
        Row {
            p50: at(&best, 0.5),
            p99: at(&best, 0.99),
            mean,
            scored: c.scored as f64 / n,
            postings: c.postings as f64 / n,
            skips: c.skips as f64 / n,
            same,
        },
        out,
    )
}

fn main() {
    let mut args = std::env::args().skip(1);
    let kind = args.next().expect("readmes DIR | zipf ROWS");
    let arg = args.next().expect("DIR or ROWS");
    let t = Instant::now();
    let (docs, sets) = match kind.as_str() {
        "readmes" => readmes(&arg),
        "zipf" => zipf(arg.parse().unwrap()),
        _ => panic!("readmes DIR | zipf ROWS"),
    };
    let words: usize = docs.iter().map(|d| terms(&d.1).count()).sum();
    eprintln!(
        "{} rows, {:.0} terms a row, made in {:.1}s",
        docs.len(),
        words as f64 / docs.len() as f64,
        t.elapsed().as_secs_f64()
    );
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let mut db = empty;
    for chunk in docs.chunks(50_000) {
        let events: Vec<Event> = chunk
            .iter()
            .map(|(k, t)| Event::upsert(&format!("t/{k}"), t.as_bytes(), &format!("t{k}")))
            .collect();
        db = repo.db_append(&db, &events).unwrap();
    }
    drop(docs);
    let t = Instant::now();
    let id = repo.bm25_build(&db, "t/").unwrap();
    eprintln!("index built in {:.1}s", t.elapsed().as_secs_f64());
    let full = repo.bm25_load(&id).unwrap();
    let t = Instant::now();
    let max = repo.bm25_load(&id).unwrap().with_pruning(Pruning::MaxScore);
    let made = t.elapsed().as_secs_f64();
    let block = repo.bm25_load(&id).unwrap().with_pruning(Pruning::BlockMax);
    println!(
        "loaded index: {} rows; bounds {:.1} MB, load and bounds {:.2}s",
        full.len(),
        max.bounds_bytes() as f64 / 1e6,
        made
    );
    let served = std::env::var("SERVED").map(|v| v != "0").unwrap_or(true);
    let live = served.then(|| {
        let t = Instant::now();
        let v = repo.bm25_live_build(&db, "t/", usize::MAX).unwrap();
        eprintln!("live view built in {:.1}s", t.elapsed().as_secs_f64());
        v
    });
    println!(
        "| path | queries | k | pruning | p50 ms | p99 ms | mean ms | postings | scored | skips | same |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (name, qs) in &sets {
        for k in [10usize, 100] {
            let line = |path: &str, mode: &str, r: &Row| {
                println!(
                    "| {path} | {name} ({}) | {k} | {mode} | {:.3} | {:.3} | {:.3} | {:.0} | {:.0} ({:.1}%) | {:.1} | {}/{} |",
                    qs.len(),
                    r.p50,
                    r.p99,
                    r.mean,
                    r.postings,
                    r.scored,
                    100.0 * r.scored / r.postings.max(1.0),
                    r.skips,
                    r.same,
                    qs.len()
                );
            };
            let (r, want) = run(qs, 3, None, |q| full.search_counted(q, k));
            line("loaded", "none", &r);
            for (idx, mode) in [(&max, "maxscore"), (&block, "block-max")] {
                let (r, _) = run(qs, 3, Some(&want), |q| idx.search_counted(q, k));
                line("loaded", mode, &r);
            }
            if let Some(v) = &live {
                let (r, want) = run(qs, 3, None, |q| {
                    let (r, mut c) = repo.bm25_live_search_with(v, q, k, Pruning::None).unwrap();
                    c.postings = full.search_counted(q, 0).1.postings;
                    c.scored = c.postings;
                    (r, c)
                });
                // The count above is not part of the served path's time.
                let (t, _) = run(qs, 3, None, |q| {
                    (repo.bm25_live_search(v, q, k).unwrap(), Counts::default())
                });
                line(
                    "served",
                    "none",
                    &Row {
                        p50: t.p50,
                        p99: t.p99,
                        mean: t.mean,
                        ..r
                    },
                );
                for p in [Pruning::MaxScore, Pruning::BlockMax] {
                    let (r, _) = run(qs, 3, Some(&want), |q| {
                        repo.bm25_live_search_with(v, q, k, p).unwrap()
                    });
                    line("served", p.name(), &r);
                }
            }
        }
    }
    // Peak memory, where the system says (Linux).
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        eprintln!("{l}");
    }
}
