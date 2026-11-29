//! E531: a live view's postings as blocks against records (E329): bytes
//! stored, build time, store reads and bytes a query, query time without
//! and with the read cache, update and fold time, query time on the live
//! view with the most rows marked (the round before a fold), and whether
//! every result is the same to the bit.
//!
//! `cargo run --release --example bm25_blocks -- readmes DIR` (DIR from
//! `experiments/bm25-pruning/readmes.py`, as E530's) or
//! `cargo run --release --example bm25_blocks -- zipf ROWS` (E530's
//! synthetic rows). `BLOCK_GROUPS=4096,16384,65536` sets the blocks layouts'
//! group sizes, `PRUNINGS=none,maxscore` the prunings timed; `UPDATES=0`
//! leaves out the update rounds and `QUERIES=0` the queries. Each layout is
//! built in a copy of the same store, so none shares a content.

#[path = "db_common/mod.rs"]
mod db_common;

use std::time::Instant;

use db_common::Counting;
use ikam_kernel::bm25::{Blocks, Bm25Live, Bm25Spec, Layout, Pruning, terms};
use ikam_kernel::{Db, Event, Repo, Store};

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

/// A value at a quantile of sorted values.
fn at(t: &[f64], q: f64) -> f64 {
    t[((t.len() - 1) as f64 * q).round() as usize]
}

struct Row {
    p50: f64,
    p99: f64,
    reads: f64,
    kb: f64,
    same: usize,
}

/// Each query run `rounds` times, its best time kept; store reads and
/// bytes from the first round.
fn run(
    repo: &Repo<Counting>,
    queries: &[String],
    rounds: usize,
    want: Option<&[Vec<(String, u32)>]>,
    search: impl Fn(&Repo<Counting>, &str) -> Vec<(String, f32)>,
) -> (Row, Vec<Vec<(String, u32)>>) {
    let mut best = vec![f64::MAX; queries.len()];
    let mut out = Vec::new();
    let (mut reads, mut bytes) = (0u64, 0u64);
    for round in 0..rounds {
        for (i, q) in queries.iter().enumerate() {
            repo.store().take();
            let t = Instant::now();
            let r = search(repo, q);
            best[i] = best[i].min(t.elapsed().as_secs_f64() * 1e3);
            let io = repo.store().take();
            if round == 0 {
                out.push(bits(&r));
                reads += io.reads;
                bytes += io.bytes;
            }
        }
    }
    let same = match want {
        Some(w) => w.iter().zip(&out).filter(|(a, b)| a == b).count(),
        None => queries.len(),
    };
    best.sort_by(f64::total_cmp);
    let n = queries.len() as f64;
    (
        Row {
            p50: at(&best, 0.5),
            p99: at(&best, 0.99),
            reads: reads as f64 / n,
            kb: bytes as f64 / n / 1024.0,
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
    let rows = docs.len();
    let words: usize = docs.iter().map(|d| terms(&d.1).count()).sum();
    eprintln!(
        "{rows} rows, {:.0} terms a row, made in {:.1}s",
        words as f64 / rows as f64,
        t.elapsed().as_secs_f64()
    );
    let groups: Vec<usize> = std::env::var("BLOCK_GROUPS")
        .unwrap_or("4096,16384,65536".into())
        .split(',')
        .map(|g| g.parse().unwrap())
        .collect();
    let updates = std::env::var("UPDATES").map(|v| v != "0").unwrap_or(true);
    let prunings: Vec<Pruning> = std::env::var("PRUNINGS")
        .unwrap_or("none,maxscore".into())
        .split(',')
        .map(|p| Pruning::from_name(p).expect("PRUNINGS: none, maxscore, block-max"))
        .collect();
    let mut repo = Repo::new(Counting::default());
    let empty = repo.db_empty().unwrap();
    let mut db = empty;
    for chunk in docs.chunks(50_000) {
        let events: Vec<Event> = chunk
            .iter()
            .map(|(k, t)| Event::upsert(&format!("t/{k}"), t.as_bytes(), &format!("t{k}")))
            .collect();
        db = repo.db_append(&db, &events).unwrap();
    }
    // The update rounds, the same for each layout: 1% of rows a round,
    // most of them new texts for rows there, some removed, some new keys
    // between the old ones; a fold past 5% of rows marked, as served.
    let mut rng = Lcg(5310);
    let texts: Vec<String> = (0..2000.min(rows))
        .map(|_| docs[rng.next() as usize % rows].1.clone())
        .collect();
    let per = (rows / 100).max(10);
    let merge_rows = (rows / 20).max(1000).min(rows / 2);
    let mut chain: Vec<Db> = vec![db];
    if updates {
        // Rounds enough for one fold.
        for round in 0..merge_rows / per + 2 {
            let edits: Vec<Event> = (0..per)
                .map(|j| {
                    let k = &docs[rng.next() as usize % rows].0;
                    let id = format!("u{round}.{j}");
                    let t = texts[j % texts.len()].as_bytes();
                    match j % 10 {
                        0 => Event::remove(&format!("t/{k}"), false, &id),
                        1 => Event::upsert(&format!("t/{k}.{round}"), t, &id),
                        _ => Event::upsert(&format!("t/{k}"), t, &id),
                    }
                })
                .collect();
            let next = repo.db_append(chain.last().unwrap(), &edits).unwrap();
            chain.push(next);
        }
    }
    drop(docs);
    let base = repo.store().copy();
    drop(repo);

    let mut layouts: Vec<(String, Bm25Spec)> = vec![("records".into(), Bm25Spec::default())];
    for &g in &groups {
        let spec = Bm25Spec {
            layout: Layout::Blocks(Blocks {
                group_bytes: g,
                ..Blocks::default()
            }),
            ..Bm25Spec::default()
        };
        layouts.push((format!("blocks {}K", g / 1024), spec));
    }
    let mut built = Vec::new();
    let mut queries = Vec::new();
    let mut updated = Vec::new();
    let mut want: Vec<Vec<Vec<(String, u32)>>> = Vec::new();
    let mut last: Vec<Vec<Vec<(String, u32)>>> = Vec::new();
    let mut marked_queries = Vec::new();
    let mut want_marked: Vec<Vec<Vec<(String, u32)>>> = Vec::new();
    for (li, (name, spec)) in layouts.iter().enumerate() {
        // Each layout in a store of its own, so no content is shared.
        let mut repo = Repo::new(base.copy());
        let (b0, n0) = (
            repo.store().stored(),
            repo.store().inner.ids().unwrap().len(),
        );
        let t = Instant::now();
        let v = repo
            .bm25_live_build_spec(&db, "t/", usize::MAX, spec)
            .unwrap();
        let s = t.elapsed().as_secs_f64();
        let (b1, n1) = (
            repo.store().stored(),
            repo.store().inner.ids().unwrap().len(),
        );
        built.push(format!(
            "| {name} | {s:.1} | {:.1} | {} |",
            (b1 - b0) as f64 / 1e6,
            n1 - n0
        ));
        eprintln!("{name}: built in {s:.1}s");
        let mut at = 0;
        let sets_run = if std::env::var("QUERIES").is_ok_and(|v| v == "0") {
            &sets[..0]
        } else {
            &sets[..]
        };
        for (set, qs) in sets_run {
            for k in [10usize, 100] {
                for &p in &prunings {
                    let s = Bm25Spec {
                        pruning: p,
                        ..spec.clone()
                    };
                    let search = |r: &Repo<Counting>, q: &str| {
                        r.bm25_live_search_spec(&v, q, k, &s).unwrap()
                    };
                    repo.read_cache = 0;
                    let w = (li > 0).then(|| want[at].as_slice());
                    let (r, out) = run(&repo, qs, 3, w, search);
                    repo.read_cache = 1 << 30;
                    run(&repo, qs, 1, None, search);
                    let (c, _) = run(&repo, qs, 3, None, search);
                    repo.read_cache = 0;
                    queries.push((
                        at,
                        format!(
                            "| {set} ({}) | {k} | {name} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.1} | {:.0} | {}/{} |",
                            qs.len(),
                            p.name(),
                            r.p50,
                            r.p99,
                            c.p50,
                            c.p99,
                            r.reads,
                            r.kb,
                            r.same,
                            qs.len()
                        ),
                    ));
                    if li == 0 {
                        want.push(out);
                    }
                    at += 1;
                }
            }
        }
        if updates {
            let mut v = Bm25Live { merge_rows, ..v };
            let b0 = repo.store().stored();
            let (mut plain, mut folds) = (Vec::new(), Vec::new());
            // The view with the most rows marked: the one before a fold.
            let mut held = v;
            for w in chain.windows(2) {
                let t = Instant::now();
                let next = repo
                    .bm25_live_update_spec(&v, &w[0], &w[1], "t/", spec)
                    .unwrap();
                let ms = t.elapsed().as_secs_f64() * 1e3;
                if next.base != v.base {
                    folds.push(ms);
                } else {
                    plain.push(ms);
                    held = next;
                }
                v = next;
            }
            eprintln!("{name}: updated");
            let mut at = 0;
            for (set, qs) in sets_run {
                for &p in &prunings {
                    let s = Bm25Spec {
                        pruning: p,
                        ..spec.clone()
                    };
                    let search = |r: &Repo<Counting>, q: &str| {
                        r.bm25_live_search_spec(&held, q, 10, &s).unwrap()
                    };
                    let w = (li > 0).then(|| want_marked[at].as_slice());
                    let (r, out) = run(&repo, qs, 3, w, search);
                    marked_queries.push((
                        at,
                        format!(
                            "| {set} ({}) | {name} | {} | {:.3} | {:.3} | {:.1} | {:.0} | {}/{} |",
                            qs.len(),
                            p.name(),
                            r.p50,
                            r.p99,
                            r.reads,
                            r.kb,
                            r.same,
                            qs.len()
                        ),
                    ));
                    if li == 0 {
                        want_marked.push(out);
                    }
                    at += 1;
                }
            }
            let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len().max(1) as f64;
            let all: f64 = plain.iter().chain(&folds).sum();
            updated.push(format!(
                "| {name} | {:.1} | {} | {:.0} | {:.3} | {:.1} |",
                mean(&plain),
                folds.len(),
                mean(&folds),
                all / (per * (chain.len() - 1)) as f64,
                (repo.store().stored() - b0) as f64 / 1e6
            ));
            last.push(
                sets[0]
                    .1
                    .iter()
                    .take(100)
                    .map(|q| bits(&repo.bm25_live_search_spec(&v, q, 10, spec).unwrap()))
                    .collect(),
            );
        }
    }
    println!("| layout | build s | stored MB | objects |");
    println!("|---|---|---|---|");
    built.iter().for_each(|l| println!("{l}"));
    println!();
    println!(
        "| queries | k | layout | pruning | p50 ms | p99 ms | cached p50 ms | cached p99 ms | reads | KB read | same |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    queries.sort_by_key(|q| q.0);
    queries.iter().for_each(|q| println!("{}", q.1));
    if updates {
        println!();
        println!(
            "Updates: {} rounds of {per} edited rows, folded past {merge_rows} marked rows.",
            chain.len() - 1
        );
        println!();
        println!(
            "| layout | update ms (mean) | folds | fold ms (mean) | ms a row edited | stored MB added |"
        );
        println!("|---|---|---|---|---|---|");
        updated.iter().for_each(|l| println!("{l}"));
        let same = last.iter().all(|l| *l == last[0]);
        println!();
        println!("After the rounds, every layout's top 10 the same to the bit: {same}.");
        if !marked_queries.is_empty() {
            println!();
            println!("Queries at k=10 on the view before the fold (the most rows marked):");
            println!();
            println!("| queries | layout | pruning | p50 ms | p99 ms | reads | KB read | same |");
            println!("|---|---|---|---|---|---|---|---|");
            marked_queries.sort_by_key(|q| q.0);
            marked_queries.iter().for_each(|q| println!("{}", q.1));
        }
    }
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        eprintln!("{l}");
    }
}
