//! E538: a blocks view's rows reordered by recursive graph bisection, an
//! option.
//!
//! The blocks layout (E531) numbers rows in key order, so a term's
//! postings are spread over the rows wherever its rows' keys fall. Row
//! numbers given by recursive graph bisection (BP, Dhulipala et al., KDD
//! 2016) put rows that share terms near each other: the rows are split in
//! two, rows are swapped between the halves while that lowers the
//! estimated bits of the gaps in every term's postings, and each half is
//! split again until a part holds `leaf` rows or fewer. A term's gaps get
//! smaller, and a block of its postings holds rows more alike, so its
//! bounds (E530) say more about it. Mackenzie et al. (ECIR 2019) reproduced
//! it: 10 to 25% fewer bits a posting than natural order on Gov2,
//! ClueWeb09 and Wikipedia, with 20 rounds, splits down to about 32 rows
//! (depth log n - 5) and only lists of 4,096 postings or more counted;
//! neither paper measured query speed.
//!
//! Measured here (E538): the log-gap bits fall 15 to 45%, but E531 packs
//! a block at its widest gap and BP makes gaps uneven, so the stored view
//! is within 2% of key order's, builds take longer and queries (which turn
//! rows back into key order through two maps) are slower. It is kept for a
//! coding that rewards small gaps, such as patched gaps.
//!
//! The estimate is the paper's log-gap model: a term with `d` of a part's
//! `n` rows costs about `d * log2(n / (d + 1))` bits there. A row's gain
//! from moving to the other half is the fall in that cost, summed over
//! its terms; each round, both halves are sorted by gain and the best
//! pairs are swapped while their gains together are above zero.
//!
//! The order is a function of the rows' terms and key order alone: logs
//! come from a series of additions, multiplications and divisions, which
//! IEEE 754 rounds the same on every machine (the platform's `log2` may
//! not, E409), sorts break ties by key order, and halves split in key
//! order. Threads change how fast, not the order.

/// How rows are numbered in a blocks view (E538, an option; key order by
/// default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// In key order (E531, as before).
    #[default]
    Keys,
    /// By recursive graph bisection.
    Bisection(Bisection),
}

/// Recursive graph bisection's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bisection {
    /// Rounds of swaps at each split (at most; a split stops when a round
    /// swaps nothing).
    pub iters: usize,
    /// A part of this many rows or fewer is not split; its rows stay in
    /// key order.
    pub leaf: usize,
    /// Terms held by fewer rows than this are left out of the cost (a
    /// term in one row costs the same on either side of an even split).
    pub min_df: usize,
}

impl Default for Bisection {
    fn default() -> Self {
        Bisection {
            iters: 20,
            leaf: 32,
            min_df: 2,
        }
    }
}

impl Order {
    /// The order's name, as a search spec writes it.
    pub fn name(self) -> &'static str {
        match self {
            Order::Keys => "keys",
            Order::Bisection(_) => "bisection",
        }
    }
}

/// `log2(x)` for `x >= 1` by additions, multiplications and divisions
/// only, so every IEEE 754 machine gives the same bits: `x = m * 2^e` with
/// `m` in [1, 2), and `ln m = 2 atanh((m - 1) / (m + 1))` by its series
/// (the ratio is below 1/3, so 24 terms are past f64's precision).
fn log2(x: f64) -> f64 {
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let m = f64::from_bits((bits & ((1u64 << 52) - 1)) | (1023u64 << 52));
    let z = (m - 1.0) / (m + 1.0);
    let z2 = z * z;
    let (mut term, mut sum) = (z, 0.0f64);
    for k in 0..24 {
        sum += term / (2 * k + 1) as f64;
        term *= z2;
    }
    e as f64 + 2.0 * sum / std::f64::consts::LN_2
}

/// The rows' terms, as a forward index: row `i`'s term numbers are
/// `terms[at[i]..at[i + 1]]`, each once.
pub(crate) struct Forward {
    pub at: Vec<usize>,
    pub terms: Vec<u32>,
    /// One more than the largest term number.
    pub n_terms: usize,
}

impl Forward {
    fn row(&self, r: u32) -> &[u32] {
        &self.terms[self.at[r as usize]..self.at[r as usize + 1]]
    }

    fn rows(&self) -> usize {
        self.at.len() - 1
    }
}

/// Per thread: how many rows of each half hold each term.
struct Degrees {
    left: Vec<u32>,
    right: Vec<u32>,
}

/// The order bisection gives rows, each row its term numbers (in any
/// order, each once): the `i`-th of the result is the row placed `i`-th.
/// A blocks view orders its rows this way with rows numbered in key order
/// and terms numbered as first seen; benches use it to see what an order
/// does to gaps.
pub fn bisection_order(rows: &[Vec<u32>], p: &Bisection) -> Vec<u32> {
    let mut at = Vec::with_capacity(rows.len() + 1);
    let mut terms = Vec::new();
    at.push(0);
    for r in rows {
        terms.extend_from_slice(r);
        at.push(terms.len());
    }
    let n_terms = terms.iter().map(|&t| t as usize + 1).max().unwrap_or(0);
    order(&Forward { at, terms, n_terms }, p)
}

/// The rows (numbered in key order) in the order bisection gives: the
/// `i`-th row of the result is the key-order row placed `i`-th.
pub(crate) fn order(fwd: &Forward, p: &Bisection) -> Vec<u32> {
    // Terms held by fewer than `min_df` rows are dropped from the cost.
    let mut df = vec![0u32; fwd.n_terms];
    for &t in &fwd.terms {
        df[t as usize] += 1;
    }
    let keep = |t: u32| df[t as usize] as usize >= p.min_df.max(1);
    let mut at = Vec::with_capacity(fwd.at.len());
    let mut terms = Vec::new();
    at.push(0);
    for r in 0..fwd.rows() {
        terms.extend(fwd.row(r as u32).iter().copied().filter(|&t| keep(t)));
        at.push(terms.len());
    }
    let kept = Forward {
        at,
        terms,
        n_terms: fwd.n_terms,
    };
    let n = kept.rows();
    let logs: Vec<f64> = (0..=n + 1).map(|x| log2(x.max(1) as f64)).collect();
    let mut ids: Vec<u32> = (0..n as u32).collect();
    let threads = threads();
    let mut deg = Degrees {
        left: vec![0; kept.n_terms],
        right: vec![0; kept.n_terms],
    };
    split(&mut ids, &kept, &logs, p, &mut deg, threads);
    ids
}

fn threads() -> usize {
    if cfg!(target_arch = "wasm32") {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// The bits the log-gap model gives `d` of a part's `n` rows.
fn cost(d: u32, n: usize, logs: &[f64]) -> f64 {
    if d == 0 {
        return 0.0;
    }
    d as f64 * (logs[n] - logs[d as usize + 1])
}

/// Split `ids` in two, swap rows between the halves while it lowers the
/// cost, and split each half again, `threads` at a time.
fn split(
    ids: &mut [u32],
    fwd: &Forward,
    logs: &[f64],
    p: &Bisection,
    deg: &mut Degrees,
    threads: usize,
) {
    if ids.len() <= p.leaf.max(1) {
        ids.sort_unstable();
        return;
    }
    let mid = ids.len() / 2;
    let (n1, n2) = (mid, ids.len() - mid);
    {
        let (l, r) = ids.split_at_mut(mid);
        for &v in l.iter() {
            for &t in fwd.row(v) {
                deg.left[t as usize] += 1;
            }
        }
        for &v in r.iter() {
            for &t in fwd.row(v) {
                deg.right[t as usize] += 1;
            }
        }
        let mut gl: Vec<(f64, u32)> = Vec::with_capacity(n1);
        let mut gr: Vec<(f64, u32)> = Vec::with_capacity(n2);
        for _ in 0..p.iters {
            gl.clear();
            gr.clear();
            // A row's gain: the cost before its move less the cost after.
            for &v in l.iter() {
                let mut g = 0.0f64;
                for &t in fwd.row(v) {
                    let (a, b) = (deg.left[t as usize], deg.right[t as usize]);
                    g += cost(a, n1, logs) - cost(a - 1, n1, logs) + cost(b, n2, logs)
                        - cost(b + 1, n2, logs);
                }
                gl.push((g, v));
            }
            for &v in r.iter() {
                let mut g = 0.0f64;
                for &t in fwd.row(v) {
                    let (a, b) = (deg.left[t as usize], deg.right[t as usize]);
                    g += cost(b, n2, logs) - cost(b - 1, n2, logs) + cost(a, n1, logs)
                        - cost(a + 1, n1, logs);
                }
                gr.push((g, v));
            }
            let by_gain = |x: &(f64, u32), y: &(f64, u32)| y.0.total_cmp(&x.0).then(x.1.cmp(&y.1));
            gl.sort_unstable_by(by_gain);
            gr.sort_unstable_by(by_gain);
            let mut swaps = 0;
            for i in 0..n1.min(n2) {
                if gl[i].0 + gr[i].0 <= 0.0 {
                    break;
                }
                let (a, b) = (gl[i].1, gr[i].1);
                for &t in fwd.row(a) {
                    deg.left[t as usize] -= 1;
                    deg.right[t as usize] += 1;
                }
                for &t in fwd.row(b) {
                    deg.right[t as usize] -= 1;
                    deg.left[t as usize] += 1;
                }
                gl[i].1 = b;
                gr[i].1 = a;
                swaps += 1;
            }
            for (slot, &(_, v)) in l.iter_mut().zip(&gl) {
                *slot = v;
            }
            for (slot, &(_, v)) in r.iter_mut().zip(&gr) {
                *slot = v;
            }
            if swaps == 0 {
                break;
            }
        }
        // Back to zero for the next part; each half splits in key order.
        for &v in l.iter() {
            for &t in fwd.row(v) {
                deg.left[t as usize] = 0;
            }
        }
        for &v in r.iter() {
            for &t in fwd.row(v) {
                deg.right[t as usize] = 0;
            }
        }
        l.sort_unstable();
        r.sort_unstable();
    }
    let (l, r) = ids.split_at_mut(mid);
    if threads > 1 && l.len() > 4096 {
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut own = Degrees {
                    left: vec![0; fwd.n_terms],
                    right: vec![0; fwd.n_terms],
                };
                split(r, fwd, logs, p, &mut own, threads / 2);
            });
            split(l, fwd, logs, p, deg, threads - threads / 2);
        });
    } else {
        split(l, fwd, logs, p, deg, 1);
        split(r, fwd, logs, p, deg, 1);
    }
}

/// The log-gap bits of postings in `order` (each term's rows' gaps,
/// `log2(gap + 1)` each), for tests and benches.
#[cfg(test)]
pub(crate) fn gap_bits(fwd: &Forward, order: &[u32]) -> f64 {
    let mut pos = vec![0u32; order.len()];
    for (i, &r) in order.iter().enumerate() {
        pos[r as usize] = i as u32;
    }
    let mut lists: Vec<Vec<u32>> = vec![Vec::new(); fwd.n_terms];
    for (r, &at) in pos.iter().enumerate().take(fwd.rows()) {
        for &t in fwd.row(r as u32) {
            lists[t as usize].push(at);
        }
    }
    let mut bits = 0.0;
    for mut l in lists {
        l.sort_unstable();
        let mut prev = 0u32;
        for (i, &x) in l.iter().enumerate() {
            let gap = if i == 0 { x } else { x - prev };
            bits += log2(gap as f64 + 1.0);
            prev = x;
        }
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fwd(rows: &[Vec<u32>]) -> Forward {
        let mut at = vec![0];
        let mut terms = Vec::new();
        let mut n_terms = 0;
        for r in rows {
            let mut r = r.clone();
            r.sort_unstable();
            r.dedup();
            n_terms = n_terms.max(r.iter().map(|&t| t as usize + 1).max().unwrap_or(0));
            terms.extend(r);
            at.push(terms.len());
        }
        Forward { at, terms, n_terms }
    }

    #[test]
    fn logs_are_close_to_the_platforms() {
        for x in [1.0, 2.0, 3.0, 7.0, 1000.0, 123_457.0, 4e9] {
            assert!((log2(x) - f64::log2(x)).abs() < 1e-12, "{x}");
        }
        assert_eq!(log2(1.0), 0.0);
        assert_eq!(log2(1024.0), 10.0);
    }

    /// Rows from 16 topics, each row 12 of its topic's 40 words, topics
    /// interleaved in key order: bisection should put each topic's rows
    /// together, as well as numbering them by topic would.
    #[test]
    fn interleaved_topics_come_together() {
        let mut x = 538u64;
        let mut next = move || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u32
        };
        let n = 16384u32;
        let rows: Vec<Vec<u32>> = (0..n)
            .map(|i| (0..12).map(|_| (i % 16) * 40 + next() % 40).collect())
            .collect();
        let f = fwd(&rows);
        let p = Bisection::default();
        let o = order(&f, &p);
        let mut seen = o.clone();
        seen.sort_unstable();
        assert_eq!(seen, (0..n).collect::<Vec<_>>());
        let keys: Vec<u32> = (0..n).collect();
        let mut by_topic = keys.clone();
        by_topic.sort_by_key(|&r| (r % 16, r));
        let (bp, k, t) = (
            gap_bits(&f, &o),
            gap_bits(&f, &keys),
            gap_bits(&f, &by_topic),
        );
        assert!(bp < k * 0.5 && bp < t * 1.05, "{bp} {k} {t}");
        // Each run of 1024 rows is (nearly) one topic.
        for run in o.chunks(1024) {
            let mut c = [0usize; 16];
            run.iter().for_each(|&r| c[r as usize % 16] += 1);
            assert!(*c.iter().max().unwrap() >= 980, "{c:?}");
        }
        // The same order again, and with one thread.
        assert_eq!(order(&f, &p), o);
        let mut ids: Vec<u32> = (0..n).collect();
        let logs: Vec<f64> = (0..=n as usize + 1)
            .map(|x| log2(x.max(1) as f64))
            .collect();
        let mut d = Degrees {
            left: vec![0; f.n_terms],
            right: vec![0; f.n_terms],
        };
        split(&mut ids, &f, &logs, &p, &mut d, 1);
        assert_eq!(ids, o);
    }

    #[test]
    fn small_and_empty_parts_keep_key_order() {
        let f = fwd(&[vec![1], vec![0], vec![1], vec![]]);
        let p = Bisection {
            leaf: 4,
            ..Bisection::default()
        };
        assert_eq!(order(&f, &p), vec![0, 1, 2, 3]);
        let f = fwd(&[]);
        assert_eq!(order(&f, &p), Vec::<u32>::new());
        // No term shared by two rows: nothing to gain, key order stays.
        let f = fwd(&(0..100u32).map(|i| vec![i]).collect::<Vec<_>>());
        let p = Bisection {
            leaf: 1,
            ..Bisection::default()
        };
        assert_eq!(order(&f, &p), (0..100).collect::<Vec<_>>());
    }
}
