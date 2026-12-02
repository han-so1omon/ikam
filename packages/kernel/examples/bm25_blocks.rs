//! E531: a live view's postings as blocks against records (E329): bytes
//! stored, build time, store reads and bytes a query, query time without
//! and with the read cache, update and fold time, query time on the live
//! view with the most rows marked (the round before a fold), and whether
//! every result is the same to the bit.
//!
//! `cargo run --release --example bm25_blocks -- readmes DIR` (DIR from
//! `experiments/bm25-pruning/readmes.py`, as E530's),
//! `cargo run --release --example bm25_blocks -- zipf ROWS` (E530's
//! synthetic rows) or `... -- topics ROWS` (E538: synthetic rows that each
//! draw most of their words from one of many topics, keys in no topic's
//! order). `BLOCK_GROUPS=4096,16384,65536` sets the blocks layouts' group
//! sizes, `ORDERS=keys,bisection` how their rows are numbered (E538;
//! `BISECTION=rounds,leaf,min_df`, default 20,32,2), `GAPS=packed,patched`
//! how their blocks' gaps are stored (E539), `PRUNINGS=none,maxscore`
//! the prunings timed; `UPDATES=0` leaves out the update rounds,
//! `QUERIES=N` keeps each set's first N queries (0, none) and `RECORDS=0`
//! leaves out the records layout (the first layout is then the one the
//! others are checked against). Each layout is built in a copy of the same
//! store, so none shares a content. `BITS=1` builds no view: it prints
//! what each order does to the postings' bits, under the log-gap model and
//! bitpacked as blocks of 128 keep them (gaps, tf and lengths apart), and
//! two other codings: gaps patched (each block packed at the width that
//! costs least, larger gaps kept apart with their places, as PFor does;
//! estimated, and built since E539 as `GAPS=patched`) and lengths less the
//! block's smallest (not built).

#[path = "db_common/mod.rs"]
mod db_common;

use std::collections::HashMap;
use std::time::Instant;

use db_common::Counting;
use ikam_kernel::bm25::{
    Bisection, Blocks, Bm25Live, Bm25Spec, Gaps, Layout, Order, Pruning, bisection_order, terms,
};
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

/// E538: rows in topics, as a real collection's are, keys in no topic's
/// order: each row has one of `rows / 200` topics and takes 70% of its
/// words from that topic's 2,000, the rest from 200,000 shared ones (both
/// Zipf-like); queries take most of their words from one topic.
fn topics(rows: usize) -> Bench {
    let n_topics = (rows / 200).max(2);
    let (own, shared) = (2_000usize, 200_000usize);
    let mut rng = Lcg(538);
    let zipf = |rng: &mut Lcg, n: usize, skew: f64| {
        (((n as f64).powf(rng.unit().powf(skew)) - 1.0) as usize).min(n - 1)
    };
    let word = |rng: &mut Lcg, topic: usize, p_own: f64, skew: f64| {
        if rng.unit() < p_own {
            format!("t{topic}w{}", zipf(rng, own, skew))
        } else {
            format!("w{}", zipf(rng, shared, skew))
        }
    };
    let docs = (0..rows)
        .map(|i| {
            let topic = rng.next() as usize % n_topics;
            let len = 5 + (rng.unit().powi(2) * 300.0) as usize;
            let t = (0..len)
                .map(|_| word(&mut rng, topic, 0.7, 1.0))
                .collect::<Vec<_>>()
                .join(" ");
            (format!("{i:08}"), t)
        })
        .collect();
    let mut queries = Vec::new();
    for n in [2usize, 4, 8] {
        let q = (0..300)
            .map(|_| {
                let topic = rng.next() as usize % n_topics;
                (0..n)
                    .map(|_| word(&mut rng, topic, 0.8, 0.6))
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

/// E538: each order's postings bits, as `BITS=1` prints them. Rows are
/// numbered in key order and terms as first seen, as a blocks view does.
fn order_bits(docs: &[(String, String)], p: Bisection) {
    let mut by_key: Vec<usize> = (0..docs.len()).collect();
    by_key.sort_by(|&a, &b| docs[a].0.cmp(&docs[b].0));
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut rows: Vec<Vec<u32>> = Vec::with_capacity(docs.len());
    let mut post: Vec<Vec<(u32, u32, u32)>> = Vec::new();
    for (row, &i) in by_key.iter().enumerate() {
        let mut t: Vec<String> = terms(&docs[i].1).collect();
        let len = t.len() as u32;
        t.sort_unstable();
        let mut r = Vec::new();
        let mut j = 0;
        while j < t.len() {
            let mut e = j;
            while e < t.len() && t[e] == t[j] {
                e += 1;
            }
            let next = ids.len() as u32;
            let id = *ids.entry(t[j].clone()).or_insert(next);
            if id as usize == post.len() {
                post.push(Vec::new());
            }
            post[id as usize].push((row as u32, (e - j) as u32, len));
            r.push(id);
            j = e;
        }
        rows.push(r);
    }
    let t = Instant::now();
    let bp = bisection_order(&rows, &p);
    let secs = t.elapsed().as_secs_f64();
    let n: usize = post.iter().map(Vec::len).sum();
    let keys: Vec<u32> = (0..rows.len() as u32).collect();
    println!(
        "| order | order s | log-gap bits a posting | gap bits | tf bits | length bits | packed MB | patched gap bits | length less smallest bits |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for (name, order, s) in [("keys", &keys, 0.0), ("bisection", &bp, secs)] {
        let mut pos = vec![0u32; order.len()];
        for (i, &r) in order.iter().enumerate() {
            pos[r as usize] = i as u32;
        }
        let width = |m: u32| (32 - m.leading_zeros()) as f64;
        let (mut log_gap, mut bits) = (0.0f64, [0.0f64; 3]);
        let (mut patched, mut less_min) = (0.0f64, 0.0f64);
        let mut gaps: Vec<u32> = Vec::with_capacity(128);
        for list in &post {
            let mut l: Vec<(u32, u32, u32)> = list
                .iter()
                .map(|&(r, tf, dl)| (pos[r as usize], tf, dl))
                .collect();
            l.sort_unstable();
            let mut base = 0u32;
            for c in l.chunks(128) {
                let mut prev: Option<u32> = None;
                let mut m = [0u32; 3];
                let mut dl_min = u32::MAX;
                gaps.clear();
                for &(r, tf, dl) in c {
                    let g = match prev {
                        None => r - base,
                        Some(p) => r - p - 1,
                    };
                    log_gap += ((g + 1) as f64).log2();
                    prev = Some(r);
                    gaps.push(g);
                    dl_min = dl_min.min(dl);
                    m = [m[0].max(g), m[1].max(tf - 1), m[2].max(dl)];
                }
                for k in 0..3 {
                    bits[k] += c.len() as f64 * width(m[k]);
                }
                less_min += c.len() as f64 * width(m[2] - dl_min);
                // Each width b: every gap in b bits, those that do not fit
                // their high bits and a 7-bit place apart, a byte for b.
                let w = width(m[0]) as u32;
                patched += (0..=w)
                    .map(|b| {
                        let e = gaps.iter().filter(|&&g| b < 32 && g >> b != 0).count();
                        (c.len() as u32 * b + e as u32 * (w - b + 7) + 8) as f64
                    })
                    .fold(f64::MAX, f64::min);
                base = prev.unwrap() + 1;
            }
        }
        let a = |x: f64| x / n as f64;
        println!(
            "| {name} | {s:.1} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1} | {:.2} | {:.2} |",
            a(log_gap),
            a(bits[0]),
            a(bits[1]),
            a(bits[2]),
            bits.iter().sum::<f64>() / 8e6,
            a(patched),
            a(less_min)
        );
    }
    println!();
    println!("{} rows, {} terms, {n} postings.", rows.len(), post.len());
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
    let kind = args.next().expect("readmes DIR | zipf ROWS | topics ROWS");
    let arg = args.next().expect("DIR or ROWS");
    let t = Instant::now();
    let (docs, mut sets) = match kind.as_str() {
        "readmes" => readmes(&arg),
        "zipf" => zipf(arg.parse().unwrap()),
        "topics" => topics(arg.parse().unwrap()),
        _ => panic!("readmes DIR | zipf ROWS | topics ROWS"),
    };
    let rows = docs.len();
    let words: usize = docs.iter().map(|d| terms(&d.1).count()).sum();
    eprintln!(
        "{rows} rows, {:.0} terms a row, made in {:.1}s",
        words as f64 / rows as f64,
        t.elapsed().as_secs_f64()
    );
    if std::env::var("BITS").is_ok_and(|v| v == "1") {
        let bp: Vec<usize> = std::env::var("BISECTION")
            .unwrap_or("20,32,2".into())
            .split(',')
            .map(|g| g.parse().unwrap())
            .collect();
        order_bits(
            &docs,
            Bisection {
                iters: bp[0],
                leaf: bp[1],
                min_df: bp[2],
            },
        );
        return;
    }
    let groups: Vec<usize> = std::env::var("BLOCK_GROUPS")
        .unwrap_or("4096,16384,65536".into())
        .split(',')
        .map(|g| g.parse().unwrap())
        .collect();
    let bp: Vec<usize> = std::env::var("BISECTION")
        .unwrap_or("20,32,2".into())
        .split(',')
        .map(|g| g.parse().unwrap())
        .collect();
    let bp = Bisection {
        iters: bp[0],
        leaf: bp[1],
        min_df: bp[2],
    };
    let orders: Vec<Order> = std::env::var("ORDERS")
        .unwrap_or("keys".into())
        .split(',')
        .map(|o| match o {
            "keys" => Order::Keys,
            "bisection" => Order::Bisection(bp),
            _ => panic!("ORDERS: keys, bisection"),
        })
        .collect();
    let gaps: Vec<Gaps> = std::env::var("GAPS")
        .unwrap_or("packed".into())
        .split(',')
        .map(|g| match g {
            "packed" => Gaps::Packed,
            "patched" => Gaps::Patched,
            _ => panic!("GAPS: packed, patched"),
        })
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

    if let Some(n) = std::env::var("QUERIES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        sets.iter_mut().for_each(|(_, q)| q.truncate(n));
    }
    let mut layouts: Vec<(String, Bm25Spec)> = Vec::new();
    if std::env::var("RECORDS").map_or(true, |v| v != "0") {
        layouts.push(("records".into(), Bm25Spec::default()));
    }
    for &g in &groups {
        for &order in &orders {
            for &gaps in &gaps {
                let spec = Bm25Spec {
                    layout: Layout::Blocks(Blocks {
                        group_bytes: g,
                        order,
                        gaps,
                        ..Blocks::default()
                    }),
                    ..Bm25Spec::default()
                };
                let by = match order {
                    Order::Keys => "",
                    Order::Bisection(_) => " bisection",
                };
                let gp = match gaps {
                    Gaps::Packed => "",
                    Gaps::Patched => " patched",
                };
                layouts.push((format!("blocks {}K{by}{gp}", g / 1024), spec));
            }
        }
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
            "| {name} | {s:.1} | {:.2} | {} |",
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
