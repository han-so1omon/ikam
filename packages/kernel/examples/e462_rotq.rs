//! E462: rotated low-bit codes (`rotq`, after TurboQuant and RaBitQ) for
//! vector search, against an exact scan, E253's int8 codes and E332/E334's
//! graph, on synthetic unit vectors.
//!
//! `cargo run --release --example e462_rotq -- SET ROWS DIM MODES [QUERIES]`
//!
//! - SET: `clusters` (E389's rows: 1,000 centroids plus noise, cosine about
//!   0.7 to their centroid), `aniso` (the same with a direction every row
//!   shares, mean cosine about 0.6 to the mean, as E331 found static
//!   embedders' vectors), or `uniform` (no structure).
//! - MODES, comma separated: `exact`, `int8`, `rotq` (1, 2, 4 and 8 bits,
//!   rescoring 0 to 500 candidates; `rotqc` codes about the mean of a
//!   sample of rows), `hnsw` (m 16, ef_build 100, lanes, 4 threads; f32
//!   vectors and E334's int8 codes), `store` (the best settings rescored
//!   from a MemStore database by `db_get` a row, and by one `db_get_many`
//!   as `db serve` does).
//!
//! Recall@10 against the exact top 10; query times are the median over 3
//! passes of each pass's median over the queries, one query at a time on
//! one thread. Nothing is read from outside the example.

use std::collections::BTreeSet;
use std::time::Instant;

use ikam_kernel::hnsw::HnswIndex;
use ikam_kernel::rotq::RotqIndex;
use ikam_kernel::vectors::{code_dot_lanes, dot_lanes, from_f32s, quantize};
use ikam_kernel::{Event, MemStore, Repo};

fn splitmix(st: &mut u64) -> u64 {
    *st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut x = *st;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn normal(st: &mut u64) -> f32 {
    let u1 = ((splitmix(st) >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
    let u2 = ((splitmix(st) >> 11) as f64) / (1u64 << 53) as f64;
    ((-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()) as f32
}

fn unit(v: &mut [f32]) {
    let n = v.iter().map(|a| a * a).sum::<f32>().sqrt();
    v.iter_mut().for_each(|a| *a /= n);
}

struct Gen {
    set: String,
    dim: usize,
    cents: Vec<Vec<f32>>,
    mean: Vec<f32>,
}

impl Gen {
    fn new(set: &str, dim: usize) -> Gen {
        let mut st = 3890;
        let mut g = |n: usize| -> Vec<Vec<f32>> {
            (0..n)
                .map(|_| {
                    let mut v: Vec<f32> = (0..dim).map(|_| normal(&mut st)).collect();
                    unit(&mut v);
                    v
                })
                .collect()
        };
        let cents = g(1000);
        let mean = g(1).pop().unwrap();
        Gen {
            set: set.to_string(),
            dim,
            cents,
            mean,
        }
    }

    fn row(&self, st: &mut u64) -> Vec<f32> {
        let mut v: Vec<f32> = (0..self.dim).map(|_| normal(st)).collect();
        match self.set.as_str() {
            "uniform" => {}
            "clusters" | "aniso" => {
                let c = &self.cents[(splitmix(st) % 1000) as usize];
                // E389: centroid plus noise 0.05 a coordinate at 384 dims.
                let noise = 0.05 * (384.0 / self.dim as f32).sqrt();
                for (a, b) in v.iter_mut().zip(c) {
                    *a = b + noise * *a;
                }
                if self.set == "aniso" {
                    unit(&mut v);
                    for (a, m) in v.iter_mut().zip(&self.mean) {
                        *a = 0.55 * *a + 1.0 * m;
                    }
                }
            }
            s => panic!("unknown set {s}"),
        }
        unit(&mut v);
        v
    }
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    xs[xs.len() / 2]
}

/// The median over 3 passes of the median query time (µs), and the
/// answers of the last pass.
fn timed<F: FnMut(&[f32]) -> Vec<String>>(qs: &[Vec<f32>], mut f: F) -> (f64, Vec<Vec<String>>) {
    let mut passes = Vec::new();
    let mut answers = Vec::new();
    for _ in 0..3 {
        let mut ts = Vec::with_capacity(qs.len());
        answers.clear();
        for q in qs {
            let t = Instant::now();
            let a = f(q);
            ts.push(t.elapsed().as_secs_f64() * 1e6);
            answers.push(a);
        }
        passes.push(median(ts));
    }
    (median(passes), answers)
}

fn recall(truth: &[BTreeSet<String>], got: &[Vec<String>]) -> f64 {
    let hit: usize = truth
        .iter()
        .zip(got)
        .map(|(t, g)| g.iter().take(10).filter(|k| t.contains(*k)).count())
        .sum();
    hit as f64 / (10 * truth.len()) as f64
}

fn top_exact(flat: &[f32], dim: usize, keys: &[String], q: &[f32], k: usize) -> Vec<String> {
    let mut s: Vec<(f32, usize)> = flat
        .chunks_exact(dim)
        .enumerate()
        .map(|(i, v)| (dot_lanes(q, v), i))
        .collect();
    let by = |a: &(f32, usize), b: &(f32, usize)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    s.select_nth_unstable_by(k - 1, by);
    s.truncate(k);
    s.sort_by(by);
    s.into_iter().map(|(_, i)| keys[i].clone()).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let set = args[0].as_str();
    let n: usize = args[1].parse().unwrap();
    let dim: usize = args[2].parse().unwrap();
    let modes: Vec<&str> = args[3].split(',').collect();
    let nq: usize = args.get(4).map_or(200, |a| a.parse().unwrap());
    let threads = 4;
    let g = Gen::new(set, dim);
    let t = Instant::now();
    let mut st = 4620;
    let mut flat = Vec::with_capacity(n * dim);
    for _ in 0..n {
        flat.extend(g.row(&mut st));
    }
    let keys: Vec<String> = (0..n).map(|i| format!("v/{i:07}")).collect();
    let mut qst = 4621;
    let qs: Vec<Vec<f32>> = (0..nq).map(|_| g.row(&mut qst)).collect();
    let row = |i: usize| &flat[i * dim..][..dim];
    let mean: Vec<f32> = {
        let mut m = vec![0f32; dim];
        let step = (n / 4096).max(1);
        let mut c = 0;
        for i in (0..n).step_by(step) {
            for (a, b) in m.iter_mut().zip(row(i)) {
                *a += b;
            }
            c += 1;
        }
        m.iter_mut().for_each(|a| *a /= c as f32);
        m
    };
    let mcos: f32 = (0..n.min(2000))
        .map(|i| dot_lanes(&mean, row(i)))
        .sum::<f32>()
        / n.min(2000) as f32
        / mean.iter().map(|a| a * a).sum::<f32>().sqrt();
    println!(
        "# set {set} rows {n} dim {dim} queries {nq}; generated in {:.1} s; mean cosine to the mean {mcos:.3}; f32 {} MB",
        t.elapsed().as_secs_f64(),
        n * dim * 4 / 1_000_000
    );
    let truth: Vec<BTreeSet<String>> = qs
        .iter()
        .map(|q| top_exact(&flat, dim, &keys, q, 10).into_iter().collect())
        .collect();
    println!("| index | bytes a row | index MB | build s | rescored | p50 µs | recall@10 |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    let line = |name: &str, br: usize, build: f64, resc: &str, us: f64, r: f64| {
        println!(
            "| {name} | {br} | {:.1} | {build:.2} | {resc} | {us:.0} | {r:.4} |",
            (br * n) as f64 / 1e6
        );
    };
    if modes.contains(&"exact") {
        let (us, got) = timed(&qs, |q| top_exact(&flat, dim, &keys, q, 10));
        line(
            "exact f32 scan",
            dim * 4,
            0.0,
            "-",
            us,
            recall(&truth, &got),
        );
    }
    if modes.contains(&"int8") {
        let t = Instant::now();
        let codes: Vec<u8> = (0..n).flat_map(|i| quantize(row(i))).collect();
        let build = t.elapsed().as_secs_f64();
        for resc in [10, 50, 100, 200] {
            let (us, got) = timed(&qs, |q| {
                let mut s: Vec<(f32, usize)> = codes
                    .chunks_exact(dim)
                    .enumerate()
                    .map(|(i, c)| (code_dot_lanes(q, c), i))
                    .collect();
                let by =
                    |a: &(f32, usize), b: &(f32, usize)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
                s.select_nth_unstable_by(resc - 1, by);
                s.truncate(resc);
                let mut r: Vec<(f32, usize)> = s
                    .into_iter()
                    .map(|(_, i)| (dot_lanes(q, row(i)), i))
                    .collect();
                r.sort_by(by);
                r.into_iter()
                    .take(10)
                    .map(|(_, i)| keys[i].clone())
                    .collect()
            });
            let name = "int8 flat (E253 codes)";
            line(
                name,
                dim,
                build,
                &resc.to_string(),
                us,
                recall(&truth, &got),
            );
        }
    }
    let rotq_modes: Vec<(&str, bool)> = [("rotq", false), ("rotqc", true)]
        .into_iter()
        .filter(|(m, _)| modes.contains(m))
        .collect();
    let mut best: Option<RotqIndex> = None;
    let pre: usize = std::env::var("PREFILTER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    for (m, centred) in rotq_modes {
        for (bits, prefilter) in [
            (1u32, 0),
            (2, 0),
            (2, pre),
            (4, 0),
            (4, pre),
            (8, 0),
            (8, pre),
        ] {
            let mut ix = RotqIndex::new(dim, bits).with_prefilter(prefilter);
            if centred {
                ix = ix.with_center(mean.clone());
            }
            let rows: Vec<(String, Vec<f32>)> =
                (0..n).map(|i| (keys[i].clone(), row(i).to_vec())).collect();
            let t = Instant::now();
            ix.extend(rows, threads);
            let build = t.elapsed().as_secs_f64();
            let resc_list: &[usize] = match bits {
                1 => &[0, 50, 100, 200, 500],
                2 => &[0, 20, 50, 100, 200],
                _ => &[0, 10, 20, 50, 100],
            };
            for &resc in resc_list {
                let (us, got) = timed(&qs, |q| {
                    ix.search(q, 10, resc, |k| {
                        let i: usize = k[2..].parse().unwrap();
                        Some(row(i).to_vec())
                    })
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect()
                });
                let name = format!(
                    "{m} {bits} bit{}{}",
                    if bits > 1 { "s" } else { "" },
                    if prefilter > 0 {
                        format!(", top plane first ({prefilter})")
                    } else {
                        String::new()
                    }
                );
                line(
                    &name,
                    ix.row_bytes(),
                    build,
                    &resc.to_string(),
                    us,
                    recall(&truth, &got),
                );
            }
            if bits == 1 && !centred {
                let t = Instant::now();
                let mut one = RotqIndex::new(dim, bits);
                one.extend(
                    (0..n.min(100_000))
                        .map(|i| (keys[i].clone(), row(i).to_vec()))
                        .collect(),
                    1,
                );
                println!(
                    "# rotq 1 bit, one thread: {:.2} s for {} rows",
                    t.elapsed().as_secs_f64(),
                    n.min(100_000)
                );
            }
            if bits == 4 && prefilter > 0 && centred == (set == "aniso") {
                best = Some(ix);
            }
        }
    }
    if modes.contains(&"hnsw") {
        for codes in [false, true] {
            let mut h = HnswIndex::new(dim, 16, 100)
                .with_lanes(true)
                .with_threads(threads)
                .with_codes(codes);
            let t = Instant::now();
            h.extend((0..n).map(|i| (keys[i].clone(), row(i).to_vec())));
            let build = t.elapsed().as_secs_f64();
            let links = h.encode().len();
            for ef in [80, 160, 320] {
                let (us, got) = timed(&qs, |q| {
                    h.search(q, 10, ef).into_iter().map(|(k, _)| k).collect()
                });
                let name = if codes {
                    format!("hnsw int8 codes (E334) ef {ef}")
                } else {
                    format!("hnsw f32 (E332) ef {ef}")
                };
                let br = links / n + if codes { dim } else { dim * 4 };
                line(&name, br, build, "-", us, recall(&truth, &got));
            }
        }
    }
    if modes.contains(&"store") {
        let ix = best.expect("store needs rotq (4 bits, top plane first)");
        let mut repo = Repo::new(MemStore::default());
        let mut db = repo.db_empty().unwrap();
        let t = Instant::now();
        for start in (0..n).step_by(4096) {
            let evs: Vec<Event> = (start..(start + 4096).min(n))
                .map(|i| Event::upsert(&keys[i], &from_f32s(row(i)), &format!("s{i}")))
                .collect();
            db = repo.db_append(&db, &evs).unwrap();
        }
        println!("# store loaded in {:.1} s", t.elapsed().as_secs_f64());
        for resc in [10, 20, 50, 100] {
            let (us, got) = timed(&qs, |q| {
                ix.search(q, 10, resc, |k| {
                    repo.db_get(&db, k)
                        .ok()
                        .flatten()
                        .map(|b| ikam_kernel::vectors::to_f32s(&b))
                })
                .into_iter()
                .map(|(k, _)| k)
                .collect()
            });
            let name = format!(
                "rotq{} 4 bits, top plane first ({pre}), rescored from the store",
                if set == "aniso" { "c" } else { "" }
            );
            line(
                &name,
                ix.row_bytes(),
                0.0,
                &resc.to_string(),
                us,
                recall(&truth, &got),
            );
            // The same rows read in one `db_get_many`, as `db serve` does.
            let (us, got) = timed(&qs, |q| {
                ix.search_batch(q, 10, resc, |keys| {
                    let keys: BTreeSet<String> = keys.into_iter().collect();
                    (repo.db_get_many(&db, &keys).unwrap().into_iter())
                        .map(|(k, b)| (k, ikam_kernel::vectors::to_f32s(&b)))
                        .collect()
                })
                .into_iter()
                .map(|(k, _)| k)
                .collect()
            });
            line(
                &format!("{name} in one read"),
                ix.row_bytes(),
                0.0,
                &resc.to_string(),
                us,
                recall(&truth, &got),
            );
        }
    }
}
