//! 1-bit codes of vectors (E533), after RaBitQ (Gao and Long, SIGMOD
//! 2024). A vector `o` is coded against a centre `c`: its residual
//! `r = o - c` is scaled to unit length, turned by a fixed random rotation
//! `P` (seeded), and kept as one bit a dimension (the sign of each turned
//! component), with two f32s: `|r|` and `f`, the dot product of the unit
//! residual with the sign vector the bits stand for. A query `q` is turned
//! once by the same rotation; its dot product with `o` is then estimated as
//!
//! ```text
//! <o, q> ≈ <c, q> + |r| · <x, P q> / f
//! ```
//!
//! where `x` is the sign vector (each component ±1/√D). The estimate is
//! unbiased and its error shrinks as `D` grows (tested below; the paper's
//! bound was not checked here); it is close enough to choose candidates,
//! which the caller rescores with their exact vectors.
//! A code is `⌈D/8⌉ + 8` bytes: 56 for 384 dimensions, where an int8 code
//! is 384.
//!
//! `<x, P q>` is a sum over a code's set bits, read from a table built once
//! a query: for each byte of a code, the sum of the turned query's
//! components for each of the 256 ways its bits can be set ([`Query`]).
//! Or ([`Planes`]) the turned query is rounded to a few
//! bits a component, kept as bit planes, and the sum is counted with
//! AND and popcount, a 64-bit word at a time; the rounding adds a little
//! error.
//!
//! The rotation is rounds of random sign flips, each followed by the
//! normalized Walsh-Hadamard transform of the first `p` components, and
//! again of the last `p`, where `p` is the largest power of two at most
//! `D`: orthogonal for any `D`, and `D log D` to apply, where a random
//! orthogonal matrix takes `D²`.
//!
//! Opt-in: nothing codes vectors this way unless a caller asks
//! (`ClusterSpec::codes`, E533).

use crate::Error;

/// Rounds of sign flips and transforms in a rotation.
const ROUNDS: usize = 3;

/// A fixed random rotation of `dim`-component vectors.
#[derive(Clone, Debug, PartialEq)]
pub struct Rotation {
    dim: usize,
    /// The largest power of two at most `dim`.
    p: usize,
    seed: u64,
    /// Per round, two sets of `dim` signs (±1).
    signs: Vec<f32>,
}

/// splitmix64: the seed's stream of bits.
fn mix(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The normalized Walsh-Hadamard transform of `x` in place; `x.len()` a
/// power of two. Orthogonal: lengths and dot products are kept.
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
    let s = 1.0 / (n as f32).sqrt();
    x.iter_mut().for_each(|v| *v *= s);
}

impl Rotation {
    pub fn new(dim: usize, seed: u64) -> Rotation {
        let p = if dim == 0 {
            0
        } else {
            1usize << (usize::BITS - 1 - dim.leading_zeros())
        };
        let mut s = seed;
        let mut signs = Vec::with_capacity(ROUNDS * 2 * dim);
        let mut bits = 0u64;
        for i in 0..ROUNDS * 2 * dim {
            if i % 64 == 0 {
                bits = mix(&mut s);
            }
            signs.push(if (bits >> (i % 64)) & 1 == 1 {
                -1.0
            } else {
                1.0
            });
        }
        Rotation {
            dim,
            p,
            seed,
            signs,
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// `v` turned: `P v`.
    pub fn apply(&self, v: &[f32]) -> Vec<f32> {
        let (d, p) = (self.dim, self.p);
        let mut x = v.to_vec();
        for round in self.signs.chunks_exact(2 * d.max(1)) {
            let (a, b) = round.split_at(d);
            x.iter_mut().zip(a).for_each(|(v, s)| *v *= s);
            fwht(&mut x[..p]);
            x.iter_mut().zip(b).for_each(|(v, s)| *v *= s);
            fwht(&mut x[d - p..]);
        }
        x
    }
}

/// Bytes of a code of a `dim`-component vector.
pub fn code_len(dim: usize) -> usize {
    dim.div_ceil(8) + 8
}

/// Append the code of `v` against `centre` to `out`. A vector at the
/// centre is coded as no bits and a zero length (its estimate is
/// `<c, q>`).
pub fn encode(rot: &Rotation, centre: &[f32], v: &[f32], out: &mut Vec<u8>) {
    let d = rot.dim;
    let mut r: Vec<f32> = v.iter().zip(centre).map(|(a, b)| a - b).collect();
    let norm = r.iter().map(|x| x * x).sum::<f32>().sqrt();
    let start = out.len();
    out.resize(start + d.div_ceil(8), 0);
    let mut f = 1.0f32;
    if norm > 0.0 {
        r.iter_mut().for_each(|x| *x /= norm);
        let u = rot.apply(&r);
        for (i, x) in u.iter().enumerate() {
            if *x > 0.0 {
                out[start + i / 8] |= 1 << (i % 8);
            }
        }
        f = u.iter().map(|x| x.abs()).sum::<f32>() / (d as f32).sqrt();
        if f <= 0.0 {
            f = 1.0;
        }
    }
    out.extend_from_slice(&norm.to_le_bytes());
    out.extend_from_slice(&f.to_le_bytes());
}

/// A query turned and its table of sums, built once a query; any number
/// of centres' codes can be scored against it (with each centre's `<c, q>`).
pub struct Query {
    dim: usize,
    /// For each byte of a code, 256 sums of turned components.
    table: Vec<f32>,
    /// The sum of the turned query's components.
    sum: f32,
}

impl Query {
    pub fn new(rot: &Rotation, q: &[f32]) -> Query {
        let d = rot.dim;
        let mut t = rot.apply(q);
        let sum: f32 = t.iter().sum();
        t.resize(d.div_ceil(8) * 8, 0.0);
        let mut table = vec![0f32; d.div_ceil(8) * 256];
        for (j, chunk) in t.chunks_exact(8).enumerate() {
            let row = &mut table[j * 256..][..256];
            for v in 1..256usize {
                row[v] = row[v & (v - 1)] + chunk[v.trailing_zeros() as usize];
            }
        }
        Query { dim: d, table, sum }
    }

    /// The estimate of `<o, q>` for the code of `o` against a centre whose
    /// dot product with the query is `cq`.
    pub fn estimate(&self, cq: f32, code: &[u8]) -> f32 {
        let n = self.dim.div_ceil(8);
        let (bits, rest) = code.split_at(n);
        let norm = f32::from_le_bytes(rest[..4].try_into().unwrap());
        let f = f32::from_le_bytes(rest[4..8].try_into().unwrap());
        let mut acc = [0f32; 4];
        let mut chunks = bits.chunks_exact(4);
        let mut j = 0;
        for c in chunks.by_ref() {
            for l in 0..4 {
                acc[l] += self.table[(j + l) * 256 + c[l] as usize];
            }
            j += 4;
        }
        let mut s = acc.iter().sum::<f32>();
        for &b in chunks.remainder() {
            s += self.table[j * 256 + b as usize];
            j += 1;
        }
        let xq = (2.0 * s - self.sum) / (self.dim as f32).sqrt();
        cq + norm * xq / f
    }

    /// The estimates for codes back to back, appended to `out`.
    pub fn estimate_all(&self, cq: f32, codes: &[u8], out: &mut Vec<f32>) {
        let n = code_len(self.dim);
        out.extend(codes.chunks_exact(n).map(|c| self.estimate(cq, c)));
    }
}

/// A query turned and rounded to `bits` bits a component, kept as bit
/// planes: `<x, P q>` by popcounts, with the rounding's error on top of
/// the code's.
pub struct Planes {
    dim: usize,
    words: usize,
    bits: usize,
    /// For each 64-bit word of a code, `bits` planes: bit `i` of plane `k`
    /// is bit `k` of component `64 w + i` rounded.
    planes: Vec<u64>,
    lo: f32,
    step: f32,
    sum: f32,
}

impl Planes {
    pub fn new(rot: &Rotation, q: &[f32], bits: usize) -> Planes {
        let bits = bits.clamp(1, 8);
        let d = rot.dim;
        let t = rot.apply(q);
        let sum: f32 = t.iter().sum();
        let (lo, hi) = t
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), &x| (a.min(x), b.max(x)));
        let levels = ((1u32 << bits) - 1) as f32;
        let step = if hi > lo { (hi - lo) / levels } else { 1.0 };
        let lo = if d == 0 { 0.0 } else { lo };
        let words = d.div_ceil(64);
        let mut planes = vec![0u64; words * bits];
        for (i, &x) in t.iter().enumerate() {
            let v = ((x - lo) / step).round().clamp(0.0, levels) as u32;
            for k in 0..bits {
                if (v >> k) & 1 == 1 {
                    planes[(i / 64) * bits + k] |= 1 << (i % 64);
                }
            }
        }
        Planes {
            dim: d,
            words,
            bits,
            planes,
            lo,
            step,
            sum,
        }
    }

    /// As [`Query::estimate`].
    pub fn estimate(&self, cq: f32, code: &[u8]) -> f32 {
        match self.bits {
            4 => self.one::<4>(cq, code),
            8 => self.one::<8>(cq, code),
            _ => self.one::<0>(cq, code),
        }
    }

    /// The estimates for codes back to back, appended to `out`.
    pub fn estimate_all(&self, cq: f32, codes: &[u8], out: &mut Vec<f32>) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("popcnt") {
            // Safety: popcnt is present, checked just above.
            return unsafe { self.all_popcnt(cq, codes, out) };
        }
        self.all(cq, codes, out)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "popcnt")]
    unsafe fn all_popcnt(&self, cq: f32, codes: &[u8], out: &mut Vec<f32>) {
        self.all(cq, codes, out)
    }

    #[inline(always)]
    fn all(&self, cq: f32, codes: &[u8], out: &mut Vec<f32>) {
        let n = code_len(self.dim);
        out.reserve(codes.len() / n.max(1));
        // Plain loops: a closure would not be compiled with popcnt.
        match self.bits {
            4 => {
                for c in codes.chunks_exact(n) {
                    out.push(self.one::<4>(cq, c));
                }
            }
            8 => {
                for c in codes.chunks_exact(n) {
                    out.push(self.one::<8>(cq, c));
                }
            }
            _ => {
                for c in codes.chunks_exact(n) {
                    out.push(self.one::<0>(cq, c));
                }
            }
        }
    }

    /// One estimate, `B` bits a component (0: `self.bits`).
    #[inline(always)]
    fn one<const B: usize>(&self, cq: f32, code: &[u8]) -> f32 {
        let bits = if B == 0 { self.bits } else { B };
        let n = self.dim.div_ceil(8);
        let (b, rest) = code.split_at(n);
        let norm = f32::from_le_bytes(rest[..4].try_into().unwrap());
        let f = f32::from_le_bytes(rest[4..8].try_into().unwrap());
        let (mut count, mut acc) = (0u32, 0u32);
        let planes = &self.planes[..self.words * bits];
        for w in 0..self.words {
            let at = w * 8;
            let x = if at + 8 <= b.len() {
                u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
            } else {
                let mut t = [0u8; 8];
                t[..b.len() - at].copy_from_slice(&b[at..]);
                u64::from_le_bytes(t)
            };
            count += x.count_ones();
            let ps = &planes[w * bits..][..bits];
            for (k, p) in ps.iter().enumerate() {
                acc += (x & p).count_ones() << k;
            }
        }
        let s = self.lo * count as f32 + self.step * acc as f32;
        let xq = (2.0 * s - self.sum) / (self.dim as f32).sqrt();
        cq + norm * xq / f
    }
}

/// Codes of many vectors against one centre, with the centre and the
/// rotation's seed: what a list of a cluster index keeps (E533).
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub seed: u64,
    pub centre: Vec<f32>,
    /// Codes back to back, `code_len(dim)` bytes each.
    pub codes: Vec<u8>,
}

impl Block {
    /// The codes of `vs` against their mean.
    pub fn of<'a>(rot: &Rotation, vs: impl Iterator<Item = &'a [f32]> + Clone) -> Block {
        let d = rot.dim;
        let mut centre = vec![0f32; d];
        let mut n = 0usize;
        for v in vs.clone() {
            centre.iter_mut().zip(v).for_each(|(c, x)| *c += x);
            n += 1;
        }
        if n > 0 {
            centre.iter_mut().for_each(|c| *c /= n as f32);
        }
        let mut codes = Vec::with_capacity(n * code_len(d));
        for v in vs {
            encode(rot, &centre, v, &mut codes);
        }
        Block {
            seed: rot.seed,
            centre,
            codes,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.seed.to_le_bytes());
        for c in &self.centre {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&self.codes);
    }

    /// A block of `n` codes of `dim`-component vectors from the front of
    /// `b`, and what follows it.
    pub fn decode(b: &[u8], dim: usize, n: usize) -> Result<(Block, &[u8]), Error> {
        let need = 8 + dim * 4 + n * code_len(dim);
        if b.len() < need {
            return Err(Error::Decode("bit codes"));
        }
        let seed = u64::from_le_bytes(b[..8].try_into().unwrap());
        let centre = crate::vectors::to_f32s(&b[8..8 + dim * 4]);
        let codes = b[8 + dim * 4..need].to_vec();
        Ok((
            Block {
                seed,
                centre,
                codes,
            },
            &b[need..],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vectors::dot;

    struct Lcg(u64);
    impl Lcg {
        fn gauss(&mut self) -> f32 {
            let mut u = || {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
            };
            let (a, b) = (u(), u());
            ((-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()) as f32
        }
        fn unit(&mut self, d: usize) -> Vec<f32> {
            let v: Vec<f32> = (0..d).map(|_| self.gauss()).collect();
            let n = dot(&v, &v).sqrt();
            v.into_iter().map(|x| x / n).collect()
        }
    }

    #[test]
    fn a_rotation_keeps_lengths_and_dot_products_for_any_width() {
        let mut rng = Lcg(533);
        for d in [1, 2, 3, 8, 100, 256, 384, 1000] {
            let rot = Rotation::new(d, 7);
            let (a, b) = (rng.unit(d), rng.unit(d));
            let (ra, rb) = (rot.apply(&a), rot.apply(&b));
            assert!((dot(&ra, &ra) - 1.0).abs() < 1e-4, "{d}");
            assert!((dot(&ra, &rb) - dot(&a, &b)).abs() < 1e-4, "{d}");
            // The same seed turns the same way; another does not.
            assert_eq!(Rotation::new(d, 7).apply(&a), ra);
            if d >= 8 {
                assert_ne!(Rotation::new(d, 8).apply(&a), ra);
            }
        }
    }

    #[test]
    fn the_table_scores_as_the_sign_vector_does() {
        let mut rng = Lcg(5330);
        for d in [5, 64, 100, 384] {
            let rot = Rotation::new(d, 1);
            let c = rng.unit(d);
            let (v, q) = (rng.unit(d), rng.unit(d));
            let mut code = Vec::new();
            encode(&rot, &c, &v, &mut code);
            assert_eq!(code.len(), code_len(d));
            // The estimate as written out: <c,q> + |r| <x, Pq> / f.
            let r: Vec<f32> = v.iter().zip(&c).map(|(a, b)| a - b).collect();
            let norm = dot(&r, &r).sqrt();
            let u = rot.apply(&r.iter().map(|x| x / norm).collect::<Vec<_>>());
            let x: Vec<f32> = u
                .iter()
                .map(|&y| (if y > 0.0 { 1.0 } else { -1.0 }) / (d as f32).sqrt())
                .collect();
            let f = dot(&x, &u);
            let want = dot(&c, &q) + norm * dot(&x, &rot.apply(&q)) / f;
            let got = Query::new(&rot, &q).estimate(dot(&c, &q), &code);
            assert!((got - want).abs() < 1e-4, "{d}: {got} {want}");
        }
    }

    #[test]
    fn estimates_are_unbiased_and_their_error_shrinks_with_width() {
        // Over many pairs, the estimate's mean error is near zero and its
        // spread about 1/sqrt(D) of |r| |q|: smaller at 384 than at 64.
        let mut rng = Lcg(5331);
        let mut spread = Vec::new();
        for d in [64, 384] {
            let rot = Rotation::new(d, 2);
            let c = vec![0.0; d];
            let (mut sum, mut sq, n) = (0f64, 0f64, 2000);
            for _ in 0..n {
                let (v, q) = (rng.unit(d), rng.unit(d));
                let mut code = Vec::new();
                encode(&rot, &c, &v, &mut code);
                let e = (Query::new(&rot, &q).estimate(0.0, &code) - dot(&v, &q)) as f64;
                sum += e;
                sq += e * e;
            }
            let (mean, sd) = (sum / n as f64, (sq / n as f64).sqrt());
            assert!(
                mean.abs() < 3.0 * sd / (n as f64).sqrt() + 1e-3,
                "{d}: {mean}"
            );
            assert!(sd < 1.2 / (d as f64).sqrt(), "{d}: {sd}");
            spread.push(sd);
        }
        assert!(spread[1] < spread[0] / 2.0, "{spread:?}");
    }

    #[test]
    fn planes_count_what_the_table_sums_up_to_their_rounding() {
        // With 8 bits a component the planes' estimate is the table's to
        // within the rounding; with 4 it is still close.
        let mut rng = Lcg(5333);
        for d in [5, 64, 100, 384] {
            let rot = Rotation::new(d, 4);
            let c = rng.unit(d);
            let mut worst = [0f32; 2];
            for _ in 0..200 {
                let (v, q) = (rng.unit(d), rng.unit(d));
                let mut code = Vec::new();
                encode(&rot, &c, &v, &mut code);
                let cq = dot(&c, &q);
                let want = Query::new(&rot, &q).estimate(cq, &code);
                for (w, bits) in worst.iter_mut().zip([8, 4]) {
                    let got = Planes::new(&rot, &q, bits).estimate(cq, &code);
                    *w = w.max((got - want).abs());
                }
            }
            assert!(worst[0] < 0.02 && worst[1] < 0.2, "{d}: {worst:?}");
            assert!(worst[0] < worst[1], "{d}: {worst:?}");
        }
    }

    #[test]
    fn a_block_round_trips_and_a_vector_at_the_centre_scores_the_centre() {
        let mut rng = Lcg(5332);
        let d = 24;
        let rot = Rotation::new(d, 3);
        let vs: Vec<Vec<f32>> = (0..10).map(|_| rng.unit(d)).collect();
        let b = Block::of(&rot, vs.iter().map(Vec::as_slice));
        let mut bytes = Vec::new();
        b.encode(&mut bytes);
        bytes.push(9);
        let (back, rest) = Block::decode(&bytes, d, 10).unwrap();
        assert_eq!(back, b);
        assert_eq!(rest, &[9]);
        assert!(Block::decode(&bytes[..20], d, 10).is_err());
        let q = rng.unit(d);
        let mut code = Vec::new();
        encode(&rot, &b.centre, &b.centre, &mut code);
        let cq = dot(&b.centre, &q);
        assert_eq!(Query::new(&rot, &q).estimate(cq, &code), cq);
    }
}
