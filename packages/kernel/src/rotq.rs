//! Rotated low-bit vector codes (E462), after TurboQuant (Zandieh et al.,
//! 2025, arXiv 2504.19874) and RaBitQ / Extended RaBitQ (Gao and Long,
//! 2024, arXiv 2405.12497; Gao et al., arXiv 2409.09913): a vector index
//! that keeps each row as a code of `bits` bits a dimension (1 to 8) and
//! scores a query against every code with integer popcounts, then rescores
//! the best candidates with their exact vectors.
//!
//! - A fixed random rotation (sign flips, a permutation and Walsh-Hadamard
//!   transforms over power-of-two blocks of the dimension, `ROUNDS` times;
//!   orthogonal, so dot products are kept) spreads every vector's energy
//!   evenly over its coordinates, so one uniform grid fits every row
//!   whatever the embedder's coordinates look like. No training: a code
//!   depends only on its own vector, the seed and an optional centre.
//! - A row `x` is coded as its rotated direction `r / |r|` (`r = R(x - c)`,
//!   `c` the centre or zero) rounded on a grid of `2^bits` levels at the
//!   scale that brings the code closest in angle to it (for one bit, the
//!   signs). With the code's levels `u` (centred on zero) a row keeps one
//!   factor, `|r| / <u, r/|r|>`, and the sum of its levels (and with a
//!   centre `<x - c, c>`): the dot product `<x, q>` is estimated as
//!   `<c, q> + <x - c, c> + factor * <u, R(q - c)>` (RaBitQ's estimator,
//!   unbiased over rotations; without a centre, `factor * <u, R(q)>`).
//! - The query is rotated once and rounded to `query_bits` bits a
//!   coordinate, so `<u, R(q)>` is a sum of popcounts of the code's bit
//!   planes against the query's.
//!
//! Codes are an index, never a stored form: results are rescored with the
//! exact vectors (`search`), and a caller that keeps no vectors reads them
//! back from where they are stored. Opt-in: nothing in the kernel builds
//! one unless a caller asks.

use std::cmp::Ordering;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use crate::vectors::dot_lanes;

/// Rounds of sign flip, permutation and block Hadamard in a rotation.
pub const ROUNDS: usize = 4;

/// The seed rotations use unless a caller gives another.
pub const SEED: u64 = 0x4531_3436_32d1_7a5e;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut x = *state;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A fixed orthogonal transform of `dim` coordinates.
#[derive(Clone, Debug)]
pub struct Rotation {
    dim: usize,
    /// Per round: a sign a coordinate and a permutation.
    signs: Vec<Vec<f32>>,
    perms: Vec<Vec<u32>>,
    /// Power-of-two blocks covering `0..dim` (its binary digits).
    blocks: Vec<(usize, usize)>,
}

/// In-place Walsh-Hadamard transform of a power-of-two slice, scaled by
/// `1/sqrt(len)` so it is orthogonal.
fn fwht(x: &mut [f32]) {
    let n = x.len();
    let mut h = 1;
    while h < n {
        for i in (0..n).step_by(2 * h) {
            for j in i..i + h {
                let (a, b) = (x[j], x[j + h]);
                x[j] = a + b;
                x[j + h] = a - b;
            }
        }
        h *= 2;
    }
    if n > 1 {
        let s = 1.0 / (n as f32).sqrt();
        x.iter_mut().for_each(|v| *v *= s);
    }
}

impl Rotation {
    /// The rotation of `dim` coordinates for `seed`.
    pub fn new(dim: usize, seed: u64) -> Rotation {
        let mut st = seed ^ (dim as u64).wrapping_mul(0xa076_1d64_78bd_642f);
        let mut signs = Vec::with_capacity(ROUNDS);
        let mut perms = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            signs.push(
                (0..dim)
                    .map(|_| {
                        if splitmix(&mut st) & 1 == 0 {
                            1.0
                        } else {
                            -1.0
                        }
                    })
                    .collect(),
            );
            let mut p: Vec<u32> = (0..dim as u32).collect();
            for i in (1..dim).rev() {
                let j = (splitmix(&mut st) % (i as u64 + 1)) as usize;
                p.swap(i, j);
            }
            perms.push(p);
        }
        let mut blocks = Vec::new();
        let mut start = 0;
        for bit in (0..usize::BITS).rev() {
            let len = 1usize << bit;
            if dim & len != 0 {
                blocks.push((start, len));
                start += len;
            }
        }
        Rotation {
            dim,
            signs,
            perms,
            blocks,
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// `x` rotated (`x.len()` must be `dim`).
    pub fn apply(&self, x: &[f32]) -> Vec<f32> {
        assert_eq!(x.len(), self.dim, "a vector of the rotation's dimension");
        let mut cur: Vec<f32> = x.to_vec();
        let mut next = vec![0f32; self.dim];
        for (s, p) in self.signs.iter().zip(&self.perms) {
            for (n, &j) in next.iter_mut().zip(p) {
                *n = cur[j as usize] * s[j as usize];
            }
            for &(start, len) in &self.blocks {
                fwht(&mut next[start..start + len]);
            }
            std::mem::swap(&mut cur, &mut next);
        }
        cur
    }
}

/// One row's code: `bits` bit planes of `words` u64s, its factor and the
/// sum of its levels.
struct Code {
    planes: Vec<u64>,
    factor: f32,
    csum: u32,
    /// `<x - c, c>` with a centre (E462: queries are centred too).
    off: f32,
    /// The factor and level sum of the top bit plane read as a 1-bit code.
    factor1: f32,
    csum1: u32,
}

/// A query prepared for scoring: rotated, rounded to `query_bits` planes.
pub struct Prepared {
    planes: Vec<u64>,
    lo: f32,
    delta: f32,
    /// `sum(R(q))`, and `<c, q>`.
    qsum: f32,
    cq: f32,
}

/// Rows kept as rotated codes, in memory.
pub struct RotqIndex {
    dim: usize,
    bits: u32,
    query_bits: u32,
    words: usize,
    rot: Rotation,
    center: Option<Vec<f32>>,
    keys: Vec<String>,
    pos: HashMap<String, u32>,
    codes: Vec<u64>,
    factors: Vec<f32>,
    csums: Vec<u32>,
    /// Per row `<x - c, c>`, with a centre only.
    offs: Vec<f32>,
    /// With more than one bit: each row's top plane as a 1-bit code
    /// (its factor and level sum), for `with_prefilter`.
    factors1: Vec<f32>,
    csums1: Vec<u32>,
    prefilter: usize,
}

#[derive(Clone, Copy, PartialEq)]
struct Est(f32, u32);
impl Eq for Est {}
impl PartialOrd for Est {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Est {
    /// Higher estimate first; ties by position.
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0).then_with(|| o.1.cmp(&self.1))
    }
}

/// The query bits used unless a caller sets them: 4 for codes of 1 or 2
/// bits (RaBitQ's choice for 1-bit codes), more for wider codes, so the
/// query's rounding stays below the code's.
pub fn default_query_bits(bits: u32) -> u32 {
    (bits + 3).clamp(4, 8)
}

impl RotqIndex {
    /// An empty index for vectors of `dim`, `bits` bits a dimension (1 to
    /// 8), the default seed, no centre.
    pub fn new(dim: usize, bits: u32) -> RotqIndex {
        assert!((1..=8).contains(&bits), "1 to 8 bits a dimension");
        RotqIndex {
            dim,
            bits,
            query_bits: default_query_bits(bits),
            words: dim.div_ceil(64),
            rot: Rotation::new(dim, SEED),
            center: None,
            keys: Vec::new(),
            pos: HashMap::new(),
            codes: Vec::new(),
            factors: Vec::new(),
            csums: Vec::new(),
            offs: Vec::new(),
            factors1: Vec::new(),
            csums1: Vec::new(),
            prefilter: 0,
        }
    }

    /// Set before rows are added: the query's bits a coordinate (1 to 8).
    pub fn with_query_bits(mut self, b: u32) -> Self {
        assert!(self.is_empty() && (1..=8).contains(&b));
        self.query_bits = b;
        self
    }

    /// Set before rows are added: another rotation seed.
    pub fn with_seed(mut self, seed: u64) -> Self {
        assert!(self.is_empty());
        self.rot = Rotation::new(self.dim, seed);
        self
    }

    /// Set before rows are added: code rows about `c` (for example the
    /// mean of a sample), which helps vectors that share a large common
    /// direction. Estimates are of the dot product with the row itself.
    pub fn with_center(mut self, c: Vec<f32>) -> Self {
        assert!(self.is_empty() && c.len() == self.dim);
        self.center = Some(c);
        self
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn bits(&self) -> u32 {
        self.bits
    }

    /// Bytes of the codes, factors and level sums (keys not counted).
    pub fn code_bytes(&self) -> usize {
        self.codes.len() * 8
            + (self.factors.len()
                + self.csums.len()
                + self.offs.len()
                + self.factors1.len()
                + self.csums1.len())
                * 4
    }

    /// Bytes a row's code takes.
    pub fn row_bytes(&self) -> usize {
        let one = if self.bits > 1 { 8 } else { 0 };
        self.bits as usize * self.words * 8 + if self.center.is_some() { 12 } else { 8 } + one
    }

    /// Score all rows by the top bit plane of their codes alone (a 1-bit
    /// code, as cheap to scan as one), then the best `m` by their whole
    /// codes (Extended RaBitQ's order). 0 (the default) scores every row's
    /// whole code. No effect at one bit.
    pub fn with_prefilter(mut self, m: usize) -> Self {
        self.prefilter = m;
        self
    }

    fn encode(&self, v: &[f32]) -> Code {
        assert_eq!(v.len(), self.dim, "a vector of the index's dimension");
        let x: Vec<f32> = match &self.center {
            Some(c) => v.iter().zip(c).map(|(a, b)| a - b).collect(),
            None => v.to_vec(),
        };
        let off = self
            .center
            .as_ref()
            .map_or(0.0, |c| c.iter().zip(&x).map(|(a, b)| a * b).sum());
        let r = self.rot.apply(&x);
        let norm = r.iter().map(|a| a * a).sum::<f32>().sqrt();
        let mut planes = vec![0u64; self.bits as usize * self.words];
        if norm == 0.0 || !norm.is_finite() {
            return Code {
                planes,
                factor: 0.0,
                csum: 0,
                off,
                factor1: 0.0,
                csum1: 0,
            };
        }
        let rh: Vec<f32> = r.iter().map(|a| a / norm).collect();
        let top = (1u32 << self.bits) - 1;
        let h = top as f32 / 2.0;
        let levels: Vec<u32> = if self.bits == 1 {
            rh.iter().map(|&a| u32::from(a > 0.0)).collect()
        } else {
            // The scale whose code is closest in angle to `rh`.
            let m = rh.iter().fold(0f32, |a, &b| a.max(b.abs()));
            let edge = (h + 0.5) / m;
            let grid = |t: f32| -> Vec<u32> {
                rh.iter()
                    .map(|&a| (a * t + h).round().clamp(0.0, top as f32) as u32)
                    .collect()
            };
            let cos = |c: &[u32]| -> f32 {
                let (mut ip, mut nn) = (0f32, 0f32);
                for (&l, &a) in c.iter().zip(&rh) {
                    let u = l as f32 - h;
                    ip += u * a;
                    nn += u * u;
                }
                if nn == 0.0 { -1.0 } else { ip / nn.sqrt() }
            };
            let mut best = grid(edge);
            let mut best_cos = cos(&best);
            for i in 4..=30 {
                let c = grid(edge * i as f32 * 0.05);
                let s = cos(&c);
                if s > best_cos {
                    best_cos = s;
                    best = c;
                }
            }
            best
        };
        let mut ip = 0f32;
        let mut csum = 0u32;
        for (i, (&l, &a)) in levels.iter().zip(&rh).enumerate() {
            ip += (l as f32 - h) * a;
            csum += l;
            for j in 0..self.bits as usize {
                if l >> j & 1 == 1 {
                    planes[j * self.words + i / 64] |= 1u64 << (i % 64);
                }
            }
        }
        let factor = if ip > 0.0 { norm / ip } else { 0.0 };
        // The top plane as a 1-bit code: levels -1/2 and 1/2.
        let top_bit = self.bits - 1;
        let (mut ip1, mut csum1) = (0f32, 0u32);
        for (&l, &a) in levels.iter().zip(&rh) {
            let b = l >> top_bit & 1;
            ip1 += (b as f32 - 0.5) * a;
            csum1 += b;
        }
        Code {
            planes,
            factor,
            csum,
            off,
            factor1: if ip1 > 0.0 { norm / ip1 } else { 0.0 },
            csum1,
        }
    }

    fn push(&mut self, key: String, c: Code) {
        self.pos.insert(key.clone(), self.keys.len() as u32);
        self.keys.push(key);
        self.codes.extend_from_slice(&c.planes);
        self.factors.push(c.factor);
        self.csums.push(c.csum);
        if self.center.is_some() {
            self.offs.push(c.off);
        }
        if self.bits > 1 {
            self.factors1.push(c.factor1);
            self.csums1.push(c.csum1);
        }
    }

    /// Add or replace the row `key`.
    pub fn set(&mut self, key: String, v: &[f32]) {
        self.remove(&key);
        let c = self.encode(v);
        self.push(key, c);
    }

    /// Add rows, coding them on `threads` threads (the same codes however
    /// many: a code depends only on its row). A key already present is
    /// replaced.
    pub fn extend(&mut self, rows: Vec<(String, Vec<f32>)>, threads: usize) {
        let threads = threads.max(1);
        let codes: Vec<Code> = if threads == 1 || rows.len() < 1024 {
            rows.iter().map(|(_, v)| self.encode(v)).collect()
        } else {
            let per = rows.len().div_ceil(threads);
            let me = &*self;
            std::thread::scope(|s| {
                let hs: Vec<_> = rows
                    .chunks(per)
                    .map(|ch| {
                        s.spawn(move || ch.iter().map(|(_, v)| me.encode(v)).collect::<Vec<Code>>())
                    })
                    .collect();
                hs.into_iter()
                    .flat_map(|h| match h.join() {
                        Ok(c) => c,
                        Err(e) => std::panic::resume_unwind(e),
                    })
                    .collect::<Vec<Code>>()
            })
        };
        for ((k, _), c) in rows.into_iter().zip(codes) {
            self.remove(&k);
            self.push(k, c);
        }
    }

    /// Remove the row `key`; false if it was not there.
    pub fn remove(&mut self, key: &str) -> bool {
        let Some(i) = self.pos.remove(key) else {
            return false;
        };
        let (i, last) = (i as usize, self.keys.len() - 1);
        let w = self.bits as usize * self.words;
        self.keys.swap_remove(i);
        self.factors.swap_remove(i);
        self.csums.swap_remove(i);
        if !self.offs.is_empty() {
            self.offs.swap_remove(i);
        }
        if !self.factors1.is_empty() {
            self.factors1.swap_remove(i);
            self.csums1.swap_remove(i);
        }
        if i != last {
            let (a, b) = self.codes.split_at_mut(last * w);
            a[i * w..][..w].copy_from_slice(&b[..w]);
            self.pos.insert(self.keys[i].clone(), i as u32);
        }
        self.codes.truncate(last * w);
        true
    }

    /// The key of position `i`.
    pub fn key(&self, i: u32) -> &str {
        &self.keys[i as usize]
    }

    /// The query `q` rotated and rounded for scoring.
    pub fn prepare(&self, q: &[f32]) -> Prepared {
        // With a centre, `<x, q> = <c, q> + <x - c, c> + <x - c, q - c>`:
        // the first is the query's, the second the row's (kept exactly),
        // and only the last is estimated, from the smaller `q - c`.
        let r = match &self.center {
            Some(c) => self
                .rot
                .apply(&q.iter().zip(c).map(|(a, b)| a - b).collect::<Vec<f32>>()),
            None => self.rot.apply(q),
        };
        let lo = r.iter().fold(f32::INFINITY, |a, &b| a.min(b));
        let hi = r.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b));
        let top = ((1u32 << self.query_bits) - 1) as f32;
        let delta = if hi > lo { (hi - lo) / top } else { 1.0 };
        let mut planes = vec![0u64; self.query_bits as usize * self.words];
        for (i, &a) in r.iter().enumerate() {
            let l = ((a - lo) / delta).round().clamp(0.0, top) as u32;
            for k in 0..self.query_bits as usize {
                if l >> k & 1 == 1 {
                    planes[k * self.words + i / 64] |= 1u64 << (i % 64);
                }
            }
        }
        let cq = self
            .center
            .as_ref()
            .map_or(0.0, |c| c.iter().zip(q).map(|(a, b)| a * b).sum());
        Prepared {
            planes,
            lo,
            delta,
            qsum: r.iter().sum(),
            cq,
        }
    }

    /// The estimated dot product of row `i` with a prepared query.
    pub fn estimate(&self, p: &Prepared, i: u32) -> f32 {
        let w = self.bits as usize * self.words;
        let code = &self.codes[i as usize * w..][..w];
        let s = popdot(code, &p.planes, self.words, self.bits, self.query_bits);
        self.finish(p, i as usize, s)
    }

    #[inline(always)]
    fn finish(&self, p: &Prepared, i: usize, s: u64) -> f32 {
        let h = ((1u32 << self.bits) - 1) as f32 / 2.0;
        let cdot = p.lo * self.csums[i] as f32 + p.delta * s as f32;
        let off = self.offs.get(i).copied().unwrap_or(0.0);
        p.cq + off + self.factors[i] * (cdot - h * p.qsum)
    }

    /// The `n` rows of highest estimate, best first (position, estimate).
    pub fn candidates(&self, q: &[f32], n: usize) -> Vec<(u32, f32)> {
        if n == 0 || self.is_empty() {
            return Vec::new();
        }
        let p = self.prepare(q);
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("popcnt") {
            // Safety: the CPU has popcnt, checked just above.
            return unsafe { self.scan_popcnt(&p, n) };
        }
        self.scan(&p, n)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "popcnt")]
    unsafe fn scan_popcnt(&self, p: &Prepared, n: usize) -> Vec<(u32, f32)> {
        self.scan(p, n)
    }

    #[inline(always)]
    fn scan(&self, p: &Prepared, n: usize) -> Vec<(u32, f32)> {
        let w = self.bits as usize * self.words;
        let (top, words) = ((self.bits as usize - 1) * self.words, self.words);
        let pre = self.bits > 1 && self.prefilter > 0;
        let mut heap: BinaryHeap<Reverse<Est>> =
            BinaryHeap::with_capacity(if pre { self.prefilter.max(n) } else { n } + 1);
        let keep = |heap: &mut BinaryHeap<Reverse<Est>>, e: Est, n: usize| {
            if heap.len() < n {
                heap.push(Reverse(e));
            } else if e > heap.peek().unwrap().0 {
                heap.pop();
                heap.push(Reverse(e));
            }
        };
        if pre {
            let m = self.prefilter.max(n);
            // The first stage reads the query's top 4 planes only (as a
            // 1-bit code's scan does), adding the mean of the planes left
            // out.
            let d = self.query_bits.saturating_sub(4);
            let (qtop, rest) = (
                &p.planes[d as usize * words..],
                (1u32 << d) as f32 / 2.0 - 0.5,
            );
            for (i, code) in self.codes.chunks_exact(w).enumerate() {
                let s = popdot(&code[top..top + words], qtop, words, 1, self.query_bits - d) << d;
                let c1 = self.csums1[i] as f32;
                let cdot = p.lo * c1 + p.delta * (s as f32 + rest * c1);
                let off = self.offs.get(i).copied().unwrap_or(0.0);
                let e = p.cq + off + self.factors1[i] * (cdot - 0.5 * p.qsum);
                keep(&mut heap, Est(e, i as u32), m);
            }
            let first: Vec<u32> = heap.drain().map(|r| r.0.1).collect();
            for i in first {
                let code = &self.codes[i as usize * w..][..w];
                let s = popdot(code, &p.planes, words, self.bits, self.query_bits);
                keep(&mut heap, Est(self.finish(p, i as usize, s), i), n);
            }
        } else {
            for (i, code) in self.codes.chunks_exact(w).enumerate() {
                let s = popdot(code, &p.planes, words, self.bits, self.query_bits);
                keep(&mut heap, Est(self.finish(p, i, s), i as u32), n);
            }
        }
        let mut out: Vec<Est> = heap.into_iter().map(|r| r.0).collect();
        out.sort_by(|a, b| b.cmp(a));
        out.into_iter().map(|e| (e.1, e.0)).collect()
    }

    /// The best `k` rows: the `rescore` (at least `k`) rows of highest
    /// estimate, scored again with their exact vectors from `exact` (a row
    /// it has no vector for is left out) by `dot_lanes`, best first, ties
    /// by key. With `rescore` 0, the estimates themselves.
    pub fn search(
        &self,
        q: &[f32],
        k: usize,
        rescore: usize,
        mut exact: impl FnMut(&str) -> Option<Vec<f32>>,
    ) -> Vec<(String, f32)> {
        if rescore == 0 {
            return self
                .candidates(q, k)
                .into_iter()
                .map(|(i, e)| (self.keys[i as usize].clone(), e))
                .collect();
        }
        let mut out: Vec<(String, f32)> = self
            .candidates(q, rescore.max(k))
            .into_iter()
            .filter_map(|(i, _)| {
                let key = &self.keys[i as usize];
                exact(key).map(|v| (key.clone(), dot_lanes(q, &v)))
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(k);
        out
    }

    /// `search`, with the rows to rescore read in one call: `exact` gets
    /// the candidates' keys and returns the rows it found, in any order
    /// (a store that keeps rows in batches reads each batch once). Rows of
    /// another length are left out.
    pub fn search_batch(
        &self,
        q: &[f32],
        k: usize,
        rescore: usize,
        exact: impl FnOnce(Vec<String>) -> Vec<(String, Vec<f32>)>,
    ) -> Vec<(String, f32)> {
        if rescore == 0 {
            return self.search(q, k, 0, |_| None);
        }
        let keys = (self.candidates(q, rescore.max(k)).into_iter())
            .map(|(i, _)| self.keys[i as usize].clone())
            .collect();
        let mut out: Vec<(String, f32)> = (exact(keys).into_iter())
            .filter(|(_, v)| v.len() == self.dim)
            .map(|(key, v)| {
                let s = dot_lanes(q, &v);
                (key, s)
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.dedup_by(|a, b| a.0 == b.0);
        out.truncate(k);
        out
    }
}

/// `sum_i level_i * qlevel_i` from bit planes: popcounts of each code
/// plane against each query plane, weighted by their bits. The common
/// widths are compiled with their plane counts fixed, so the loops unroll.
#[inline(always)]
fn popdot(code: &[u64], q: &[u64], words: usize, bits: u32, qbits: u32) -> u64 {
    match (bits, qbits) {
        (1, 4) => popdot_n::<1, 4>(code, q, words),
        (1, 5) => popdot_n::<1, 5>(code, q, words),
        (1, 6) => popdot_n::<1, 6>(code, q, words),
        (1, 7) => popdot_n::<1, 7>(code, q, words),
        (1, 8) => popdot_n::<1, 8>(code, q, words),
        (2, 4) => popdot_n::<2, 4>(code, q, words),
        (2, 5) => popdot_n::<2, 5>(code, q, words),
        (3, 6) => popdot_n::<3, 6>(code, q, words),
        (4, 7) => popdot_n::<4, 7>(code, q, words),
        (8, 8) => popdot_n::<8, 8>(code, q, words),
        _ => popdot_any(code, q, words, bits, qbits),
    }
}

#[inline(always)]
fn popdot_n<const B: usize, const Q: usize>(code: &[u64], q: &[u64], words: usize) -> u64 {
    let mut n = [[0u32; Q]; B];
    for w in 0..words {
        for (j, nj) in n.iter_mut().enumerate() {
            let c = code[j * words + w];
            for (k, nk) in nj.iter_mut().enumerate() {
                *nk += (c & q[k * words + w]).count_ones();
            }
        }
    }
    let mut s = 0u64;
    for (j, nj) in n.iter().enumerate() {
        for (k, &nk) in nj.iter().enumerate() {
            s += u64::from(nk) << (j + k);
        }
    }
    s
}

#[inline(always)]
fn popdot_any(code: &[u64], q: &[u64], words: usize, bits: u32, qbits: u32) -> u64 {
    let mut s = 0u64;
    for j in 0..bits as usize {
        let c = &code[j * words..][..words];
        for k in 0..qbits as usize {
            let qp = &q[k * words..][..words];
            let mut n = 0u32;
            for (a, b) in c.iter().zip(qp) {
                n += (a & b).count_ones();
            }
            s += u64::from(n) << (j + k);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(st: &mut u64) -> f32 {
        ((splitmix(st) >> 11) as f64 / (1u64 << 53) as f64) as f32 * 2.0 - 1.0
    }

    #[test]
    fn rotations_are_orthogonal_and_fixed() {
        let mut st = 7;
        for dim in [1, 2, 3, 64, 100, 384, 768] {
            let r = Rotation::new(dim, SEED);
            let a: Vec<f32> = (0..dim).map(|_| rnd(&mut st)).collect();
            let b: Vec<f32> = (0..dim).map(|_| rnd(&mut st)).collect();
            let (ra, rb) = (r.apply(&a), r.apply(&b));
            let d = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(p, q)| p * q).sum::<f32>();
            let scale = d(&a, &a).max(1.0);
            assert!((d(&a, &a) - d(&ra, &ra)).abs() < 1e-4 * scale, "{dim}");
            assert!((d(&a, &b) - d(&ra, &rb)).abs() < 1e-4 * scale, "{dim}");
            assert_eq!(ra, Rotation::new(dim, SEED).apply(&a));
            if dim > 3 {
                assert_ne!(ra, Rotation::new(dim, SEED + 1).apply(&a));
            }
        }
    }

    #[test]
    fn estimates_are_close_and_tighten_with_bits() {
        let dim = 256;
        let mut st = 11;
        let unit = |st: &mut u64| {
            let v: Vec<f32> = (0..dim).map(|_| rnd(st)).collect();
            let n = v.iter().map(|a| a * a).sum::<f32>().sqrt();
            v.iter().map(|a| a / n).collect::<Vec<f32>>()
        };
        let rows: Vec<Vec<f32>> = (0..400).map(|_| unit(&mut st)).collect();
        let qs: Vec<Vec<f32>> = (0..20).map(|_| unit(&mut st)).collect();
        let mut last = f32::INFINITY;
        for bits in [1, 2, 4, 8] {
            let mut ix = RotqIndex::new(dim, bits);
            for (i, v) in rows.iter().enumerate() {
                ix.set(format!("{i:04}"), v);
            }
            let (mut err, mut bias, mut n) = (0f32, 0f32, 0f32);
            for q in &qs {
                let p = ix.prepare(q);
                for (i, v) in rows.iter().enumerate() {
                    let t: f32 = v.iter().zip(q).map(|(a, b)| a * b).sum();
                    let e = ix.estimate(&p, i as u32) - t;
                    err += e * e;
                    bias += e;
                    n += 1.0;
                }
            }
            let rmse = (err / n).sqrt();
            // About the papers' 1/sqrt(dim) at one bit, halving a bit.
            assert!(rmse < 1.5 / (dim as f32).sqrt(), "{bits}: {rmse}");
            assert!((bias / n).abs() < 0.2 * rmse + 1e-3, "{bits}: bias");
            assert!(rmse < last * 0.8, "{bits}: {rmse} vs {last}");
            last = rmse;
        }
    }
}
