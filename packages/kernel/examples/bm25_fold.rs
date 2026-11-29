//! E536: how a live BM25 view's chunks are stored (`Bm25Spec::writes`):
//! build, update and fold time, bytes stored, and query time and store
//! reads after the rounds, for each setting, on a repository with today's
//! default write settings and on one set as `db serve --live` sets it
//! (`--no-object-templates --edit-index`). Every view's roots and top 10
//! are checked against the first setting's.
//!
//! `cargo run --release --example bm25_fold -- readmes DIR` (DIR from
//! `experiments/bm25-pruning/readmes.py`, as E530's) or
//! `cargo run --release --example bm25_fold -- zipf ROWS` (E530's
//! synthetic rows). `REPOS=default,live`, `LAYOUTS=records,blocks` and
//! `WRITES=planned,slices,plain` choose what is run. Each run is in a
//! copy of the same store, so none shares a content, and the update
//! rounds are E531's: 1% of rows a round, folded past 5% marked.

#[path = "db_common/mod.rs"]
mod db_common;

use std::time::Instant;

use db_common::Counting;
use ikam_kernel::bm25::{Blocks, Bm25Live, Bm25Spec, Layout, Writes, terms};
use ikam_kernel::{Db, Event, Repo};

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

/// Rows as (key, text), and queries.
type Bench = (Vec<(String, String)>, Vec<String>);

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
    let queries = (0..300)
        .map(|_| {
            (0..4)
                .map(|_| word(&mut rng, 0.6))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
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
    let queries = std::fs::read_to_string(format!("{dir}/queries.tsv"))
        .unwrap()
        .lines()
        .map(|l| l.splitn(5, '\t').nth(4).unwrap().to_string())
        .collect();
    (docs, queries)
}

/// Each query's rows and score bits.
type Results = Vec<Vec<(String, u32)>>;

fn bits(v: &[(String, f32)]) -> Vec<(String, u32)> {
    v.iter().map(|(s, f)| (s.clone(), f.to_bits())).collect()
}

/// A value at a quantile of sorted values.
fn at(t: &[f64], q: f64) -> f64 {
    t[((t.len() - 1) as f64 * q).round() as usize]
}

fn list<T>(var: &str, default: &str, f: impl Fn(&str) -> T) -> Vec<T> {
    std::env::var(var)
        .unwrap_or(default.into())
        .split(',')
        .map(f)
        .collect()
}

/// A repository on `store` with `db serve`'s write settings: today's
/// defaults, or those `--live` sets.
fn repo(store: Counting, live: bool) -> Repo<Counting> {
    let mut r = Repo::new(store);
    if live {
        r.object_templates = false;
        r.set_seed_scope(Some(Vec::new()));
        r.replace_hints = true;
    }
    r
}

fn main() {
    let mut args = std::env::args().skip(1);
    let kind = args.next().expect("readmes DIR | zipf ROWS");
    let arg = args.next().expect("DIR or ROWS");
    let t = Instant::now();
    let (docs, queries) = match kind.as_str() {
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
    let repos = list("REPOS", "default,live", |r| match r {
        "default" => false,
        "live" => true,
        _ => panic!("REPOS: default, live"),
    });
    let layouts = list("LAYOUTS", "records,blocks", |l| match l {
        "records" => Layout::Records,
        "blocks" => Layout::Blocks(Blocks::default()),
        _ => panic!("LAYOUTS: records, blocks"),
    });
    let writes = list("WRITES", "planned,slices,plain", |w| {
        Writes::from_name(w).expect("WRITES: planned, slices, plain")
    });

    let mut base_repo = Repo::new(Counting::default());
    let mut db = base_repo.db_empty().unwrap();
    for chunk in docs.chunks(50_000) {
        let events: Vec<Event> = chunk
            .iter()
            .map(|(k, t)| Event::upsert(&format!("t/{k}"), t.as_bytes(), &format!("t{k}")))
            .collect();
        db = base_repo.db_append(&db, &events).unwrap();
    }
    let mut rng = Lcg(5310);
    let texts: Vec<String> = (0..2000.min(rows))
        .map(|_| docs[rng.next() as usize % rows].1.clone())
        .collect();
    let per = (rows / 100).max(10);
    let merge_rows = (rows / 20).max(1000).min(rows / 2);
    let mut chain: Vec<Db> = vec![db];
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
        let next = base_repo.db_append(chain.last().unwrap(), &edits).unwrap();
        chain.push(next);
    }
    drop(docs);
    let base = base_repo.store().copy();
    drop(base_repo);
    let queries: Vec<String> = queries.into_iter().take(300).collect();

    let mut out = Vec::new();
    // Per layout: the first run's roots after each round, and its top 10.
    let mut want: Vec<Option<(Vec<Bm25Live>, Results)>> = vec![None; layouts.len()];
    let mut all_same = true;
    for &live in &repos {
        for (li, &layout) in layouts.iter().enumerate() {
            for &w in &writes {
                let spec = Bm25Spec {
                    layout,
                    writes: w,
                    ..Bm25Spec::default()
                };
                let lname = match layout {
                    Layout::Records => "records",
                    Layout::Blocks(_) => "blocks 64K",
                };
                let rname = if live { "live" } else { "default" };
                let mut r = repo(base.copy(), live);
                let b0 = r.store().stored();
                let t = Instant::now();
                let v = r
                    .bm25_live_build_spec(&db, "t/", merge_rows, &spec)
                    .unwrap();
                let build = t.elapsed().as_secs_f64();
                let b1 = r.store().stored();
                let (mut ups, mut folds) = (Vec::new(), Vec::new());
                let mut views = vec![v];
                let mut v = v;
                for c in chain.windows(2) {
                    let t = Instant::now();
                    let next = r
                        .bm25_live_update_spec(&v, &c[0], &c[1], "t/", &spec)
                        .unwrap();
                    let ms = t.elapsed().as_secs_f64() * 1e3;
                    if next.base != v.base {
                        folds.push(ms);
                    } else {
                        ups.push(ms);
                    }
                    v = next;
                    views.push(v);
                }
                let b2 = r.store().stored();
                let mut best = vec![f64::MAX; queries.len()];
                let mut got = Vec::new();
                let (mut reads, mut kb) = (0u64, 0u64);
                for round in 0..3 {
                    for (i, q) in queries.iter().enumerate() {
                        r.store().take();
                        let t = Instant::now();
                        let res = r.bm25_live_search_spec(&v, q, 10, &spec).unwrap();
                        best[i] = best[i].min(t.elapsed().as_secs_f64() * 1e3);
                        let io = r.store().take();
                        if round == 0 {
                            got.push(bits(&res));
                            reads += io.reads;
                            kb += io.bytes;
                        }
                    }
                }
                best.sort_by(f64::total_cmp);
                let same = match &want[li] {
                    None => {
                        want[li] = Some((views.clone(), got.clone()));
                        true
                    }
                    Some((wv, wg)) => *wv == views && *wg == got,
                };
                all_same &= same;
                let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len().max(1) as f64;
                let n = queries.len() as f64;
                let line = format!(
                    "| {rname} | {lname} | {} | {build:.1} | {:.1} | {:.0} | {} | {:.0} | {:.1} | {:.3} | {:.3} | {:.1} | {:.0} | {same} |",
                    w.name(),
                    (b1 - b0) as f64 / 1e6,
                    mean(&ups),
                    folds.len(),
                    mean(&folds),
                    (b2 - b1) as f64 / 1e6,
                    at(&best, 0.5),
                    at(&best, 0.99),
                    reads as f64 / n,
                    kb as f64 / n / 1024.0,
                );
                eprintln!("{line}");
                out.push(line);
            }
        }
    }
    println!(
        "Updates: {} rounds of {per} edited rows, folded past {merge_rows} marked rows; {} queries at k=10 on the view after them.",
        chain.len() - 1,
        queries.len()
    );
    println!();
    println!(
        "| repository | layout | writes | build s | build MB | update ms (mean) | folds | fold ms | updates MB | query p50 ms | query p99 ms | reads | KB read | same |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    out.iter().for_each(|l| println!("{l}"));
    println!();
    println!(
        "Every view's roots after every round, and its top 10, the same as the first setting's: {all_same}."
    );
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(l) = s.lines().find(|l| l.starts_with("VmHWM"))
    {
        eprintln!("{l}");
    }
}
