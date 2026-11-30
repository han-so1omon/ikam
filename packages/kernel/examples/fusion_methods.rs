//! E535: fusion methods (`fusion::FusionSpec`): min-max convex, weighted
//! RRF and DBSF, each tuned per task and at one setting for every task,
//! plus how deep the lists are read and a window of rows scored again
//! with missing scores filled in. BM25 is the kernel's (E324, default
//! weights); vectors are scanned exactly, so only the fusion differs.
//!
//! `cargo run --release --example fusion_methods -- DIR [VECTORS...]`
//!
//! DIR holds `experiments/fusion-methods/pypi.py`'s `docs.tsv` and
//! `queries.tsv` (task, id, split, relevant keys, text) and, for each name
//! in VECTORS (default `lsa-64 lsa-384`), `DIR/NAME/docs.f32` and
//! `queries.f32` (`experiments/fusion-methods/lsa.py`). Every task and
//! vector set is a case; settings are chosen on the dev queries and
//! scored on the test ones. Nothing from DIR is committed.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use ikam_kernel::fusion::{FusionSpec, Method};
use ikam_kernel::vectors::{dot, to_f32s};
use ikam_kernel::{Event, MemStore, Repo};

type Ranked = Vec<(String, f32)>;

const READ: usize = 200;

struct Query {
    task: String,
    dev: bool,
    rel: BTreeSet<String>,
    text: String,
}

/// One query's lists, read to `READ`.
struct Lists {
    keyword: Ranked,
    vector: Ranked,
    /// The query's vector.
    qv: Vec<f32>,
}

fn ndcg10(ranked: &[(String, f32)], rel: &BTreeSet<String>) -> f64 {
    let dcg: f64 = ranked
        .iter()
        .take(10)
        .enumerate()
        .filter(|(_, r)| rel.contains(&r.0))
        .map(|(i, _)| 1.0 / ((i + 2) as f64).log2())
        .sum();
    let ideal: f64 = (0..rel.len().min(10))
        .map(|i| 1.0 / ((i + 2) as f64).log2())
        .sum();
    dcg / ideal
}

fn recall100(ranked: &[(String, f32)], rel: &BTreeSet<String>) -> f64 {
    let got = ranked
        .iter()
        .take(100)
        .filter(|r| rel.contains(&r.0))
        .count();
    got as f64 / rel.len().min(100) as f64
}

fn read_f32s(path: &str, dim: usize) -> Vec<Vec<f32>> {
    to_f32s(&std::fs::read(path).unwrap())
        .chunks_exact(dim)
        .map(<[f32]>::to_vec)
        .collect()
}

/// Mean and standard error.
fn stats(v: &[f64]) -> (f64, f64) {
    let n = v.len().max(1) as f64;
    let m = v.iter().sum::<f64>() / n;
    let var = v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
    (m, (var / n).sqrt())
}

#[derive(Clone, Copy, PartialEq)]
enum Fill {
    None,
    Vector,
    Both,
}

fn label(s: &FusionSpec) -> String {
    match s.method {
        Method::Rrf => format!("rrf k {} alpha {:.1}", s.rrf_k, s.alpha),
        m => format!("{} alpha {:.1}", m.name(), s.alpha),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("DIR");
    let mut sets: Vec<String> = args.collect();
    if sets.is_empty() {
        sets = vec!["lsa-64".into(), "lsa-384".into()];
    }
    let docs: Vec<(String, String)> = std::fs::read_to_string(format!("{dir}/docs.tsv"))
        .unwrap()
        .lines()
        .map(|l| {
            let (k, t) = l.split_once('\t').unwrap();
            (k.to_string(), t.replace('\u{1e}', "\n"))
        })
        .collect();
    let queries: Vec<Query> = std::fs::read_to_string(format!("{dir}/queries.tsv"))
        .unwrap()
        .lines()
        .map(|l| {
            let f: Vec<&str> = l.splitn(5, '\t').collect();
            Query {
                task: f[0].into(),
                dev: f[2] == "dev",
                rel: f[3].split(',').map(String::from).collect(),
                text: f[4].into(),
            }
        })
        .collect();
    let mut repo = Repo::new(MemStore::default());
    let empty = repo.db_empty().unwrap();
    let events: Vec<Event> = docs
        .iter()
        .map(|(k, t)| Event::upsert(&format!("t/{k}"), t.as_bytes(), &format!("t{k}")))
        .collect();
    let db = repo.db_append(&empty, &events).unwrap();
    let bid = repo.bm25_build(&db, "t/").unwrap();
    let bm25 = repo.bm25_load(&bid).unwrap();
    let unprefix = |l: Vec<(String, f32)>| -> Ranked {
        l.into_iter()
            .map(|(k, s)| (k.trim_start_matches("t/").to_string(), s))
            .collect()
    };
    let t = Instant::now();
    let keyword: Vec<Ranked> = queries
        .iter()
        .map(|q| unprefix(bm25.search(&q.text, READ)))
        .collect();
    let tasks: Vec<String> = {
        let mut t: Vec<String> = queries.iter().map(|q| q.task.clone()).collect();
        t.dedup();
        let mut seen = BTreeSet::new();
        t.retain(|x| seen.insert(x.clone()));
        t
    };
    let count = |task: &str, dev: bool| {
        queries
            .iter()
            .filter(|q| q.task == task && q.dev == dev)
            .count()
    };
    println!(
        "{} READMEs; {} queries ({}); BM25 for all in {:.1} s.\n",
        docs.len(),
        queries.len(),
        tasks
            .iter()
            .map(|t| format!("{t} {} dev / {} test", count(t, true), count(t, false)))
            .collect::<Vec<_>>()
            .join(", "),
        t.elapsed().as_secs_f64()
    );

    // Every setting tried.
    let base = FusionSpec::default();
    let alphas: Vec<f32> = (0..=10).map(|i| i as f32 / 10.0).collect();
    let mut grid: Vec<FusionSpec> = Vec::new();
    for m in [Method::Convex, Method::Dbsf] {
        for &a in &alphas {
            grid.push(FusionSpec {
                method: m,
                alpha: a,
                ..base
            });
        }
    }
    for k in [1.0, 2.0, 5.0, 10.0, 20.0, 60.0, 100.0] {
        for &a in &alphas[2..=8] {
            grid.push(FusionSpec {
                method: Method::Rrf,
                alpha: a,
                rrf_k: k,
                ..base
            });
        }
    }

    // Per case: per query lists, then every setting's scores.
    struct Case {
        name: String,
        lists: Vec<(usize, Lists)>,
        dvec: std::rc::Rc<Vec<Vec<f32>>>,
        index: std::rc::Rc<HashMap<String, usize>>,
    }
    let index: std::rc::Rc<HashMap<String, usize>> = std::rc::Rc::new(
        docs.iter()
            .enumerate()
            .map(|(i, d)| (d.0.clone(), i))
            .collect(),
    );
    let mut cases: Vec<Case> = Vec::new();
    for set in &sets {
        let raw = std::fs::read(format!("{dir}/{set}/docs.f32")).unwrap();
        let dim = raw.len() / 4 / docs.len();
        let dvec = std::rc::Rc::new(read_f32s(&format!("{dir}/{set}/docs.f32"), dim));
        let qvec = read_f32s(&format!("{dir}/{set}/queries.f32"), dim);
        assert_eq!(qvec.len(), queries.len(), "{set}: one vector a query");
        for task in &tasks {
            let mut lists = Vec::new();
            for (i, q) in queries.iter().enumerate() {
                if &q.task != task {
                    continue;
                }
                let mut near: Vec<(f32, usize)> = dvec
                    .iter()
                    .enumerate()
                    .map(|(j, v)| (dot(&qvec[i], v), j))
                    .collect();
                let by = |a: &(f32, usize), b: &(f32, usize)| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| docs[a.1].0.cmp(&docs[b.1].0))
                };
                near.select_nth_unstable_by(READ - 1, by);
                near.truncate(READ);
                near.sort_by(by);
                lists.push((
                    i,
                    Lists {
                        keyword: keyword[i].clone(),
                        vector: near
                            .into_iter()
                            .map(|(s, j)| (docs[j].0.clone(), s))
                            .collect(),
                        qv: qvec[i].clone(),
                    },
                ));
            }
            cases.push(Case {
                name: format!("{task}, {set}"),
                lists,
                dvec: dvec.clone(),
                index: index.clone(),
            });
        }
    }
    // A case's mean nDCG@10 and R@100 for a setting, on dev or test.
    let eval = |c: &Case, s: &FusionSpec, dev: bool, fill: Fill| -> (Vec<f64>, Vec<f64>) {
        let (mut n, mut r) = (Vec::new(), Vec::new());
        for (i, l) in &c.lists {
            let q = &queries[*i];
            if q.dev != dev {
                continue;
            }
            // Every row's BM25 score (no query term: 0), read only to fill.
            let fk = |ks: &[String]| {
                let all: HashMap<String, f32> = unprefix(bm25.search(&q.text, docs.len()))
                    .into_iter()
                    .collect();
                Ok(ks
                    .iter()
                    .map(|k| Some(*all.get(k).unwrap_or(&0.0)))
                    .collect())
            };
            let fv = |ks: &[String]| {
                Ok(ks
                    .iter()
                    .map(|k| c.index.get(k).map(|&j| dot(&l.qv, &c.dvec[j])))
                    .collect())
            };
            let out = match fill {
                Fill::None => s.fuse(&l.keyword, &l.vector),
                Fill::Vector => s
                    .fuse_filled(&l.keyword, &l.vector, None, Some(&fv))
                    .unwrap(),
                Fill::Both => s
                    .fuse_filled(&l.keyword, &l.vector, Some(&fk), Some(&fv))
                    .unwrap(),
            };
            n.push(ndcg10(&out, &q.rel));
            r.push(recall100(&out, &q.rel));
        }
        (n, r)
    };
    let mean = |v: &[f64]| stats(v).0;
    // One list alone, on test: (nDCG@10, R@100).
    let alone = |c: &Case, keyword: bool| -> (f64, f64) {
        let (mut n, mut r) = (Vec::new(), Vec::new());
        for (i, l) in &c.lists {
            let q = &queries[*i];
            if !q.dev {
                let list = if keyword { &l.keyword } else { &l.vector };
                n.push(ndcg10(list, &q.rel));
                r.push(recall100(list, &q.rel));
            }
        }
        (mean(&n), mean(&r))
    };
    let t = Instant::now();
    // dev nDCG of every setting in every case.
    let dev: Vec<Vec<f64>> = cases
        .iter()
        .map(|c| {
            grid.iter()
                .map(|s| mean(&eval(c, s, true, Fill::None).0))
                .collect()
        })
        .collect();
    eprintln!(
        "grid of {} settings on dev in {:.1} s",
        grid.len(),
        t.elapsed().as_secs_f64()
    );
    let best_in = |ci: usize, m: Method| -> usize {
        (0..grid.len())
            .filter(|&g| grid[g].method == m)
            .max_by(|&a, &b| dev[ci][a].total_cmp(&dev[ci][b]).then_with(|| b.cmp(&a)))
            .unwrap()
    };
    let tuned_convex: Vec<usize> = (0..cases.len())
        .map(|ci| best_in(ci, Method::Convex))
        .collect();
    // One setting a method: the least worst loss on dev against each case's
    // tuned convex.
    let one = |m: Method| -> usize {
        (0..grid.len())
            .filter(|&g| grid[g].method == m)
            .min_by(|&a, &b| {
                let worst = |g: usize| {
                    (0..cases.len())
                        .map(|ci| dev[ci][tuned_convex[ci]] - dev[ci][g])
                        .fold(f64::MIN, f64::max)
                };
                worst(a).total_cmp(&worst(b)).then_with(|| a.cmp(&b))
            })
            .unwrap()
    };
    let find = |s: FusionSpec| grid.iter().position(|g| *g == s).unwrap();
    let defaults = [
        find(FusionSpec {
            method: Method::Convex,
            alpha: 0.5,
            ..base
        }),
        find(FusionSpec {
            method: Method::Rrf,
            alpha: 0.5,
            rrf_k: 60.0,
            ..base
        }),
        find(FusionSpec {
            method: Method::Dbsf,
            alpha: 0.5,
            ..base
        }),
    ];
    let ones = [one(Method::Convex), one(Method::Rrf), one(Method::Dbsf)];

    // Table 1: each case, test nDCG@10.
    println!(
        "Test nDCG@10 (standard error of the tuned convex in brackets); tuned = best on dev for that case:\n"
    );
    println!(
        "| case | BM25 | vectors | convex tuned (alpha) | rrf tuned | dbsf tuned | convex 0.5 | rrf k 60 | dbsf 0.5 | {} | {} | {} |",
        label(&grid[ones[0]]),
        label(&grid[ones[1]]),
        label(&grid[ones[2]])
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    let mut worst: HashMap<usize, f64> = HashMap::new();
    for (ci, c) in cases.iter().enumerate() {
        let test = |g: usize| mean(&eval(c, &grid[g], false, Fill::None).0);
        let (tc, se) = stats(&eval(c, &grid[tuned_convex[ci]], false, Fill::None).0);
        let mut row = format!(
            "| {} | {:.3} | {:.3} | {:.3} ± {:.3} ({:.1}) |",
            c.name,
            alone(c, true).0,
            alone(c, false).0,
            tc,
            se,
            grid[tuned_convex[ci]].alpha
        );
        for m in [Method::Rrf, Method::Dbsf] {
            let g = best_in(ci, m);
            row += &format!(
                " {:.3} ({}) |",
                test(g),
                label(&grid[g]).replace(" alpha ", " ")
            );
        }
        for &g in defaults.iter().chain(&ones) {
            let v = test(g);
            let l = worst.entry(g).or_insert(f64::MIN);
            *l = l.max(tc - v);
            row += &format!(" {v:.3} |");
        }
        println!("{row}");
    }
    println!();
    for &g in defaults.iter().chain(&ones) {
        println!(
            "- {}: worst test loss against each case's tuned convex {:.3}",
            label(&grid[g]),
            worst[&g]
        );
    }

    // Table 2: recall@100, the same settings.
    println!("\nTest recall@100 (topic and framework; known items have one relevant row):\n");
    println!(
        "| case | BM25 | vectors | convex tuned | convex 0.5 | rrf k 60 | dbsf 0.5 | {} | {} | {} |",
        label(&grid[ones[0]]),
        label(&grid[ones[1]]),
        label(&grid[ones[2]])
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (ci, c) in cases.iter().enumerate() {
        let r = |g: usize| mean(&eval(c, &grid[g], false, Fill::None).1);
        let mut row = format!(
            "| {} | {:.3} | {:.3} | {:.3} |",
            c.name,
            alone(c, true).1,
            alone(c, false).1,
            r(tuned_convex[ci])
        );
        for &g in defaults.iter().chain(&ones) {
            row += &format!(" {:.3} |", r(g));
        }
        println!("{row}");
    }

    // Table 3: depth and window, at each method's one setting.
    println!(
        "\nDepth and window at each method's one setting, mean test nDCG@10 over cases (worst loss against tuned convex):\n"
    );
    println!(
        "| setting | depth 50 | depth 100 | depth 200 | window 20, vector filled | window 100, vector filled | window 100, both filled |"
    );
    println!("|---|---|---|---|---|---|---|");
    for &g in &ones {
        let s = grid[g];
        let at = |s: FusionSpec, fill: Fill| {
            let mut sum = 0.0;
            let mut w = f64::MIN;
            for (ci, c) in cases.iter().enumerate() {
                let v = mean(&eval(c, &s, false, fill).0);
                let tc = mean(&eval(c, &grid[tuned_convex[ci]], false, Fill::None).0);
                sum += v;
                w = w.max(tc - v);
            }
            format!("{:.3} ({:.3})", sum / cases.len() as f64, w)
        };
        let mut row = format!("| {} |", label(&s));
        for d in [50, 100, 200] {
            row += &format!(" {} |", at(FusionSpec { depth: d, ..s }, Fill::None));
        }
        if s.method == Method::Rrf {
            row += " no window | no window | no window |";
        } else {
            row += &format!(" {} |", at(FusionSpec { window: 20, ..s }, Fill::Vector));
            row += &format!(" {} |", at(FusionSpec { window: 100, ..s }, Fill::Vector));
            row += &format!(" {} |", at(FusionSpec { window: 100, ..s }, Fill::Both));
        }
        println!("{row}");
    }

    // How often a window moves the top 10, at each score method's one setting.
    println!();
    for &g in &ones {
        let s = grid[g];
        if s.method == Method::Rrf {
            continue;
        }
        for (w, fill) in [(20, Fill::Vector), (100, Fill::Vector), (100, Fill::Both)] {
            let (mut moved, mut all) = (0, 0);
            for c in &cases {
                for (i, l) in &c.lists {
                    let q = &queries[*i];
                    if q.dev {
                        continue;
                    }
                    let plain = s.fuse(&l.keyword, &l.vector);
                    let ws = FusionSpec { window: w, ..s };
                    let fk = |ks: &[String]| {
                        let all: HashMap<String, f32> = unprefix(bm25.search(&q.text, docs.len()))
                            .into_iter()
                            .collect();
                        Ok(ks
                            .iter()
                            .map(|k| Some(*all.get(k).unwrap_or(&0.0)))
                            .collect())
                    };
                    let fv = |ks: &[String]| {
                        Ok(ks
                            .iter()
                            .map(|k| c.index.get(k).map(|&j| dot(&l.qv, &c.dvec[j])))
                            .collect())
                    };
                    let out = match fill {
                        Fill::Both => ws.fuse_filled(&l.keyword, &l.vector, Some(&fk), Some(&fv)),
                        _ => ws.fuse_filled(&l.keyword, &l.vector, None, Some(&fv)),
                    }
                    .unwrap();
                    let top = |l: &[(String, f32)]| {
                        l.iter().take(10).map(|x| x.0.clone()).collect::<Vec<_>>()
                    };
                    moved += usize::from(top(&out) != top(&plain));
                    all += 1;
                }
            }
            let what = if fill == Fill::Both {
                "both filled"
            } else {
                "vector filled"
            };
            println!(
                "- {}, window {w}, {what}: the top 10 changes for {moved} of {all} test queries",
                label(&s)
            );
        }
    }

    // Time to fuse two lists of 100.
    let c = &cases[0];
    for &g in &ones {
        let s = grid[g];
        let t = Instant::now();
        let mut n = 0;
        for _ in 0..5 {
            for (_, l) in &c.lists {
                std::hint::black_box(s.fuse(&l.keyword, &l.vector));
                n += 1;
            }
        }
        println!(
            "\n- {}: {:.1} µs to fuse two lists of 100",
            label(&s),
            t.elapsed().as_secs_f64() * 1e6 / n as f64
        );
    }
}
