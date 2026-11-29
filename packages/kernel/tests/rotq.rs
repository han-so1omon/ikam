//! E462: rotated low-bit codes (`rotq`) as a vector index rescored exactly.

use std::collections::{BTreeMap, BTreeSet};

use ikam_kernel::rotq::RotqIndex;
use ikam_kernel::vectors::dot_lanes;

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

fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|a| a * a).sum::<f32>().sqrt();
    v.iter_mut().for_each(|a| *a /= n);
    v
}

/// Unit vectors in 50 clusters, with a direction every row shares when
/// `shared` (as static embedders' vectors do).
fn rows(n: usize, dim: usize, seed: u64, shared: bool) -> Vec<(String, Vec<f32>)> {
    let mut st = 99;
    let cents: Vec<Vec<f32>> = (0..50)
        .map(|_| unit((0..dim).map(|_| normal(&mut st)).collect()))
        .collect();
    let mean = unit((0..dim).map(|_| normal(&mut st)).collect());
    let mut st = seed;
    (0..n)
        .map(|i| {
            let c = &cents[(splitmix(&mut st) % 50) as usize];
            let mut v: Vec<f32> = c.iter().map(|a| a + 0.06 * normal(&mut st)).collect();
            if shared {
                v = unit(v)
                    .iter()
                    .zip(&mean)
                    .map(|(a, m)| 0.55 * a + m)
                    .collect();
            }
            (format!("r/{i:05}"), unit(v))
        })
        .collect()
}

fn exact(rows: &BTreeMap<String, Vec<f32>>, q: &[f32], k: usize) -> Vec<(String, f32)> {
    let mut s: Vec<(String, f32)> = rows
        .iter()
        .map(|(k, v)| (k.clone(), dot_lanes(q, v)))
        .collect();
    s.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    s.truncate(k);
    s
}

fn recall(
    ix: &RotqIndex,
    rows: &BTreeMap<String, Vec<f32>>,
    qs: &[Vec<f32>],
    rescore: usize,
) -> f64 {
    let mut hit = 0;
    for q in qs {
        let truth: BTreeSet<String> = exact(rows, q, 10).into_iter().map(|p| p.0).collect();
        let got = ix.search(q, 10, rescore, |k| rows.get(k).cloned());
        hit += got.iter().filter(|(k, _)| truth.contains(k)).count();
    }
    hit as f64 / (10 * qs.len()) as f64
}

#[test]
fn codes_rescored_recall_the_exact_top_ten() {
    let dim = 128;
    for shared in [false, true] {
        let data = rows(4000, dim, 1, shared);
        let map: BTreeMap<String, Vec<f32>> = data.iter().cloned().collect();
        let qs: Vec<Vec<f32>> = rows(40, dim, 2, shared).into_iter().map(|p| p.1).collect();
        let mut mean = vec![0f32; dim];
        for (_, v) in &data {
            mean.iter_mut()
                .zip(v)
                .for_each(|(a, b)| *a += b / data.len() as f32);
        }
        for (bits, rescore, line) in [(1, 200, 0.97), (2, 100, 0.98), (4, 50, 0.99), (8, 20, 0.99)]
        {
            let mut ix = RotqIndex::new(dim, bits);
            if shared {
                ix = ix.with_center(mean.clone());
            }
            ix.extend(data.clone(), 3);
            let r = recall(&ix, &map, &qs, rescore);
            assert!(r >= line, "{bits} bits, shared {shared}: {r}");
            // Without a rescore, the codes alone order rows coarsely;
            // more bits order them better.
            let alone = recall(&ix, &map, &qs, 0);
            assert!(alone > 0.2, "{bits} bits alone: {alone}");
        }
        // Rescoring every row is the exact scan: same keys, same scores.
        let mut ix = RotqIndex::new(dim, 1);
        ix.extend(data.clone(), 1);
        for q in &qs[..5] {
            assert_eq!(
                ix.search(q, 10, data.len(), |k| map.get(k).cloned()),
                exact(&map, q, 10)
            );
        }
        // Reading the rows to rescore in one call answers the same.
        let mut ix = RotqIndex::new(dim, 4);
        ix.extend(data.clone(), 2);
        for q in &qs[..5] {
            let batch = ix.search_batch(q, 10, 50, |keys| {
                let mut found: Vec<_> = (keys.into_iter())
                    .filter_map(|k| map.get(&k).map(|v| (k, v.clone())))
                    .collect();
                found.reverse();
                found
            });
            assert_eq!(batch, ix.search(q, 10, 50, |k| map.get(k).cloned()));
        }
    }
}

#[test]
fn centring_helps_one_bit_codes_of_shared_direction_rows() {
    let dim = 128;
    let data = rows(4000, dim, 3, true);
    let map: BTreeMap<String, Vec<f32>> = data.iter().cloned().collect();
    let qs: Vec<Vec<f32>> = rows(40, dim, 4, true).into_iter().map(|p| p.1).collect();
    let mut mean = vec![0f32; dim];
    for (_, v) in &data {
        mean.iter_mut()
            .zip(v)
            .for_each(|(a, b)| *a += b / data.len() as f32);
    }
    let mut plain = RotqIndex::new(dim, 1);
    plain.extend(data.clone(), 1);
    let mut centred = RotqIndex::new(dim, 1).with_center(mean);
    centred.extend(data, 1);
    // The estimate's error scales with |x - c| and |q - c|, both smaller
    // about the centre of rows that share a direction.
    let rmse = |ix: &RotqIndex| {
        let mut e = 0f64;
        for q in &qs {
            let p = ix.prepare(q);
            for (i, (k, v)) in map.iter().enumerate().take(500) {
                let pos = (0..ix.len() as u32).find(|&j| ix.key(j) == k).unwrap();
                let _ = i;
                e += f64::from(ix.estimate(&p, pos) - dot_lanes(q, v)).powi(2);
            }
        }
        (e / (500 * qs.len()) as f64).sqrt()
    };
    let (ep, ec) = (rmse(&plain), rmse(&centred));
    assert!(ec < 0.7 * ep, "centred {ec}, plain {ep}");
    let (p, c) = (
        recall(&plain, &map, &qs, 50),
        recall(&centred, &map, &qs, 50),
    );
    assert!(c >= p, "centred {c}, plain {p}");
}

#[test]
fn edits_give_the_index_a_fresh_build_gives() {
    let dim = 64;
    let mut data: BTreeMap<String, Vec<f32>> = rows(3000, dim, 5, false).into_iter().collect();
    let mut ix = RotqIndex::new(dim, 2);
    ix.extend(data.clone().into_iter().collect(), 2);
    let mut st = 77;
    for round in 0..3 {
        let keys: Vec<String> = data.keys().cloned().collect();
        for _ in 0..200 {
            let k = &keys[(splitmix(&mut st) % keys.len() as u64) as usize];
            if splitmix(&mut st).is_multiple_of(3) {
                data.remove(k);
                assert!(ix.remove(k) || !data.contains_key(k));
            } else {
                let v = unit((0..dim).map(|_| normal(&mut st)).collect());
                ix.set(k.clone(), &v);
                data.insert(k.clone(), v);
            }
        }
        for i in 0..50 {
            let k = format!("n/{round}/{i}");
            let v = unit((0..dim).map(|_| normal(&mut st)).collect());
            ix.set(k.clone(), &v);
            data.insert(k, v);
        }
        assert!(!ix.remove("not/a/key"));
        assert_eq!(ix.len(), data.len());
        let mut fresh = RotqIndex::new(dim, 2);
        fresh.extend(data.clone().into_iter().collect(), 1);
        let qs: Vec<Vec<f32>> = rows(20, dim, 100 + round, false)
            .into_iter()
            .map(|p| p.1)
            .collect();
        for q in &qs {
            // Estimates are a function of each row alone: the same scores,
            // so the same answers, as a fresh build; and no removed row.
            let a = ix.search(q, 10, 0, |_| None);
            let b = fresh.search(q, 10, 0, |_| None);
            assert_eq!(a, b);
            assert!(a.iter().all(|(k, _)| data.contains_key(k)));
            let got = ix.search(q, 10, data.len(), |k| data.get(k).cloned());
            assert_eq!(got, exact(&data, q, 10));
        }
    }
}

#[test]
fn threads_and_sizes() {
    let dim = 100; // not a power of two: blocks of 64, 32 and 4
    let data = rows(5000, dim, 6, false);
    let mut one = RotqIndex::new(dim, 4);
    one.extend(data.clone(), 1);
    let mut four = RotqIndex::new(dim, 4);
    four.extend(data.clone(), 4);
    let q = &data[17].1;
    assert_eq!(
        one.search(q, 20, 0, |_| None),
        four.search(q, 20, 0, |_| None)
    );
    // The row itself is found first from its code alone.
    assert_eq!(one.search(q, 1, 0, |_| None)[0].0, data[17].0);
    // 4 bits of 100 dimensions: 4 planes of 2 words, 8 bytes of factor
    // and level sum, and 8 of the top plane's.
    assert_eq!(one.row_bytes(), 4 * 2 * 8 + 8 + 8);
    assert_eq!(one.code_bytes(), 5000 * one.row_bytes());
    // A zero vector, and a query of zeros, are scored without failing.
    let mut z = RotqIndex::new(dim, 1);
    z.set("z".into(), &vec![0.0; dim]);
    z.set("a".into(), &data[0].1);
    assert_eq!(z.search(&data[0].1, 1, 0, |_| None)[0].0, "a");
    assert_eq!(z.search(&vec![0.0; dim], 2, 0, |_| None).len(), 2);
}

#[test]
fn the_top_plane_first_keeps_the_whole_codes_answers() {
    let dim = 128;
    let data = rows(4000, dim, 8, true);
    let map: BTreeMap<String, Vec<f32>> = data.iter().cloned().collect();
    let qs: Vec<Vec<f32>> = rows(40, dim, 9, true).into_iter().map(|p| p.1).collect();
    for bits in [2, 4, 8] {
        let mut whole = RotqIndex::new(dim, bits);
        whole.extend(data.clone(), 2);
        // Every row through the first stage: the same as no first stage.
        let mut all = RotqIndex::new(dim, bits).with_prefilter(data.len());
        all.extend(data.clone(), 2);
        let mut pre = RotqIndex::new(dim, bits).with_prefilter(400);
        pre.extend(data.clone(), 2);
        assert_eq!(pre.row_bytes(), whole.row_bytes());
        for q in &qs {
            assert_eq!(
                all.search(q, 10, 0, |_| None),
                whole.search(q, 10, 0, |_| None)
            );
        }
        let (a, b) = (recall(&whole, &map, &qs, 50), recall(&pre, &map, &qs, 50));
        assert!(
            b >= a - 0.02 && b >= 0.9,
            "{bits} bits: whole {a}, top plane first {b}"
        );
    }
}
