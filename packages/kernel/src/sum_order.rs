//! Orders for adding up `f32` numbers (E469).
//!
//! A sum of floats depends on the order of its additions, so an order is
//! part of what a graph computes: it is a spec setting, and another order
//! is another graph (another id). Each order here is defined on the
//! sequence `x(0), …, x(n-1)` alone, never on the machine, its vector
//! width or its thread count, so a given order gives the same bits on any
//! IEEE 754 machine that rounds to nearest. Code that computes one of
//! these orders differently (a compiled kernel, another language) must
//! give these bits; the tests check that it does.
//!
//! - [`SumOrder::Sequential`]: the plain loop, from `+0.0` in index order.
//! - [`SumOrder::Lanes8`]: eight running sums, `x(j)` into sum `j mod 8`,
//!   combined as `((s0+s1)+(s2+s3))+((s4+s5)+(s6+s7))`. Eight independent
//!   sums are what vector units add at once, so a compiler can use them
//!   without changing a bit, on any vector width.
//! - [`SumOrder::Pairwise`]: blocks of up to 128 summed as `Lanes8`, larger
//!   ranges split in two at a multiple of 8 and the halves added, after
//!   NumPy's scheme (Higham 1993: the error grows as `log n`, not `n`).
//! - [`SumOrder::Neumaier`]: the plain loop with a running compensation
//!   (Neumaier 1974), as accurate as summing in twice the precision for
//!   most inputs.
//! - [`SumOrder::Wide`]: the plain loop in `f64`, rounded to `f32` once.
//! - [`SumOrder::Binned`]: every number rounded to a grid set by the
//!   largest magnitude (`2^-32` of it), then the grid values added in
//!   `f64`. Those additions are exact for fewer than `2^20` numbers, so the
//!   result is the same for any order of the numbers, any split across
//!   threads and any tree: a compiled kernel may reorder them freely. This
//!   is the one-bin case of Ahrens, Demmel and Nguyen's reproducible
//!   summation (ACM TOMS 2020), with a fixed headroom so the grid does not
//!   depend on how many numbers there are (padding cannot change it). An
//!   infinite or NaN number leaves no grid, and gives the plain loop's sum.

/// How a sum of `f32` numbers is ordered. See the module notes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SumOrder {
    #[default]
    Sequential,
    Lanes8,
    Pairwise,
    Neumaier,
    Wide,
    Binned,
}

/// [`SumOrder::Binned`]'s grid lies `52 - BINNED_HEADROOM` bits below the
/// largest magnitude's exponent; its additions are exact for fewer than
/// `2^BINNED_HEADROOM` numbers.
pub const BINNED_HEADROOM: i32 = 20;

/// [`SumOrder::Pairwise`]'s largest block.
pub const PAIRWISE_BLOCK: usize = 128;

impl SumOrder {
    pub const ALL: [SumOrder; 6] = [
        SumOrder::Sequential,
        SumOrder::Lanes8,
        SumOrder::Pairwise,
        SumOrder::Neumaier,
        SumOrder::Wide,
        SumOrder::Binned,
    ];

    /// The order's name in a spec's parameters.
    pub fn name(self) -> &'static str {
        match self {
            SumOrder::Sequential => "sequential",
            SumOrder::Lanes8 => "lanes8",
            SumOrder::Pairwise => "pairwise",
            SumOrder::Neumaier => "neumaier",
            SumOrder::Wide => "f64",
            SumOrder::Binned => "binned",
        }
    }

    pub fn parse(s: &str) -> Option<SumOrder> {
        SumOrder::ALL.into_iter().find(|o| o.name() == s)
    }

    /// True when every order of the same numbers gives the same bits (for
    /// fewer than `2^BINNED_HEADROOM` numbers).
    pub fn order_free(self) -> bool {
        self == SumOrder::Binned
    }

    /// The sum of `x(0), …, x(n-1)` in this order.
    #[inline]
    pub fn sum(self, n: usize, x: impl Fn(usize) -> f32) -> f32 {
        match self {
            SumOrder::Sequential => (0..n).fold(0f32, |a, j| a + x(j)),
            SumOrder::Lanes8 => lanes8(0, n, &x),
            SumOrder::Pairwise => pairwise(0, n, &x),
            SumOrder::Neumaier => neumaier(n, &x),
            SumOrder::Wide => (0..n).fold(0f64, |a, j| a + f64::from(x(j))) as f32,
            SumOrder::Binned => binned(n, &x),
        }
    }

    /// The sum of a slice in this order.
    pub fn sum_slice(self, v: &[f32]) -> f32 {
        self.sum(v.len(), |j| v[j])
    }
}

/// The tree that combines eight running sums.
#[inline]
pub fn tree8(s: &[f32; 8]) -> f32 {
    ((s[0] + s[1]) + (s[2] + s[3])) + ((s[4] + s[5]) + (s[6] + s[7]))
}

#[inline]
fn lanes8(lo: usize, n: usize, x: &impl Fn(usize) -> f32) -> f32 {
    let mut s = [0f32; 8];
    let full = n - n % 8;
    let mut j = 0;
    while j < full {
        for (k, a) in s.iter_mut().enumerate() {
            *a += x(lo + j + k);
        }
        j += 8;
    }
    for (k, a) in s.iter_mut().enumerate().take(n - full) {
        *a += x(lo + full + k);
    }
    tree8(&s)
}

fn pairwise(lo: usize, n: usize, x: &impl Fn(usize) -> f32) -> f32 {
    if n <= PAIRWISE_BLOCK {
        return lanes8(lo, n, x);
    }
    let h = n / 2 / 8 * 8;
    pairwise(lo, h, x) + pairwise(lo + h, n - h, x)
}

#[inline]
fn neumaier(n: usize, x: &impl Fn(usize) -> f32) -> f32 {
    let (mut s, mut c) = (0f32, 0f32);
    for j in 0..n {
        let v = x(j);
        let t = s + v;
        if s.abs() >= v.abs() {
            c += (s - t) + v;
        } else {
            c += (v - t) + s;
        }
        s = t;
    }
    // An infinite or NaN running sum stays as it is (its compensation
    // would be NaN).
    if s.abs() < f32::INFINITY { s + c } else { s }
}

/// The larger of `m` and `|v|`, NaN once either is NaN (MLIR's
/// `arith.maximumf`), so a NaN number reaches [`SumOrder::Binned`]'s
/// fallback.
#[inline]
pub fn absmax(m: f32, v: f32) -> f32 {
    let a = v.abs();
    if a > m || a.is_nan() { a } else { m }
}

/// `1.5 * 2^(e + BINNED_HEADROOM)`, where `2^e <= m < 2^(e+1)` (`e = -127`
/// for a subnormal `m`).
#[inline]
pub fn binned_shift(m: f32) -> f64 {
    let be = ((m.to_bits() >> 23) & 0xff) as i32;
    let e = if be == 0 { -127 } else { be - 127 };
    let k = (e + BINNED_HEADROOM + 1023) as u64;
    f64::from_bits((k << 52) | (1 << 51))
}

#[inline]
fn binned(n: usize, x: &impl Fn(usize) -> f32) -> f32 {
    // The largest magnitude, NaN-sticky. A maximum does not depend on the
    // order, so eight running maxima give the same number as one.
    let body = n / 8 * 8;
    let mut lanes = [0f32; 8];
    for j in (0..body).step_by(8) {
        for (l, m) in lanes.iter_mut().enumerate() {
            *m = absmax(*m, x(j + l));
        }
    }
    let mut m = lanes.iter().fold(0f32, |a, &v| absmax(a, v));
    for j in body..n {
        m = absmax(m, x(j));
    }
    if !m.is_finite() {
        // An infinite or NaN number: no grid fits, so the plain loop's inf
        // or NaN.
        return (0..n).fold(0f32, |a, j| a + x(j));
    }
    if m == 0.0 {
        return 0.0;
    }
    let sigma = binned_shift(m);
    let on_grid = |j: usize| (f64::from(x(j)) + sigma) - sigma;
    let mut s = 0f64;
    if n < 1 << BINNED_HEADROOM {
        // Fewer than 2^20 grid values of at most 2^(e+1) each stay below
        // 2^53 grid steps, so every partial sum is exact and eight running
        // sums give the same bits as one.
        let mut lanes = [0f64; 8];
        for j in (0..body).step_by(8) {
            for (l, a) in lanes.iter_mut().enumerate() {
                *a += on_grid(j + l);
            }
        }
        s = lanes.iter().sum();
        for j in body..n {
            s += on_grid(j);
        }
    } else {
        for j in 0..n {
            s += on_grid(j);
        }
    }
    s as f32
}

/// The exact sum of `x`, rounded once to the nearest `f32` (ties to even),
/// for measuring the other orders. Every finite `f32` is an integer times
/// `2^-149`, so the sum is kept exactly as a 384-bit integer (room for
/// `2^100` numbers); an infinite or NaN input gives the plain loop's sum.
pub fn exact(x: &[f32]) -> f32 {
    if x.iter().any(|v| !v.is_finite()) {
        return SumOrder::Sequential.sum_slice(x);
    }
    let mut acc = [0u64; 6];
    for &v in x {
        let b = v.to_bits();
        let field = (b >> 23) & 0xff;
        let frac = u64::from(b & 0x7f_ffff);
        let (mant, pos) = if field == 0 {
            (frac, 0)
        } else {
            (frac | 1 << 23, field as usize - 1)
        };
        if mant != 0 {
            add_shifted(&mut acc, mant, pos, b >> 31 == 1);
        }
    }
    let neg = acc[5] >> 63 == 1;
    if neg {
        let mut carry = 1u64;
        for l in acc.iter_mut() {
            let (s, c) = (!*l).overflowing_add(carry);
            *l = s;
            carry = u64::from(c);
        }
    }
    let bit = |i: usize| acc[i / 64] >> (i % 64) & 1 == 1;
    let Some(h) = (0..384).rev().find(|&i| bit(i)) else {
        return 0.0;
    };
    let mag = if h < 24 {
        let v: u64 = (0..24).filter(|&i| bit(i)).map(|i| 1u64 << i).sum();
        v as f64 * 2f64.powi(-149)
    } else {
        let mut shift = h - 23;
        let mut m: u64 = (0..24).filter(|&i| bit(shift + i)).map(|i| 1u64 << i).sum();
        let round = bit(shift - 1);
        let sticky = (0..shift - 1).any(bit);
        if round && (sticky || m & 1 == 1) {
            m += 1;
            if m == 1 << 24 {
                m >>= 1;
                shift += 1;
            }
        }
        m as f64 * 2f64.powi(shift as i32 - 149)
    };
    let f = mag as f32;
    if neg { -f } else { f }
}

/// `acc += mant * 2^pos` (or `-=` when `neg`), two's complement.
fn add_shifted(acc: &mut [u64; 6], mant: u64, pos: usize, neg: bool) {
    let (l, s) = (pos / 64, pos % 64);
    let mut add = [0u64; 6];
    add[l] = mant << s;
    if s > 40 && l + 1 < 6 {
        add[l + 1] = mant >> (64 - s);
    }
    if neg {
        let mut borrow = false;
        for (a, d) in acc.iter_mut().zip(add) {
            let (x, b1) = a.overflowing_sub(d);
            let (x, b2) = x.overflowing_sub(u64::from(borrow));
            *a = x;
            borrow = b1 || b2;
        }
    } else {
        let mut carry = false;
        for (a, d) in acc.iter_mut().zip(add) {
            let (x, c1) = a.overflowing_add(d);
            let (x, c2) = x.overflowing_add(u64::from(carry));
            *a = x;
            carry = c1 || c2;
        }
    }
}

impl SumOrder {
    /// `out[k]` = the sum of `rows(j)[k]` over `j`, in this order, for every
    /// `k < out.len()`; a `None` row (a masked position) counts as `+0.0`.
    /// Rows after the last present one are not counted, so padding never
    /// changes a sum. Equal, bit for bit, to [`SumOrder::sum`] of each
    /// column; computed a row at a time.
    pub fn sum_rows<'a>(
        self,
        n: usize,
        rows: impl Fn(usize) -> Option<&'a [f32]>,
        out: &mut [f32],
    ) {
        let d = out.len();
        let n = (0..n)
            .rev()
            .find(|&j| rows(j).is_some())
            .map_or(0, |j| j + 1);
        let add = |acc: &mut [f32], r: &[f32]| acc.iter_mut().zip(r).for_each(|(a, b)| *a += b);
        out.iter_mut().for_each(|a| *a = 0.0);
        match self {
            SumOrder::Sequential => (0..n).filter_map(&rows).for_each(|r| add(out, &r[..d])),
            SumOrder::Wide => {
                let mut acc = vec![0f64; d];
                for r in (0..n).filter_map(&rows) {
                    acc.iter_mut().zip(r).for_each(|(a, b)| *a += f64::from(*b));
                }
                out.iter_mut().zip(acc).for_each(|(o, a)| *o = a as f32);
            }
            SumOrder::Neumaier => {
                let mut c = vec![0f32; d];
                for r in (0..n).filter_map(&rows) {
                    for ((s, c), &v) in out.iter_mut().zip(c.iter_mut()).zip(r) {
                        let t = *s + v;
                        if s.abs() >= v.abs() {
                            *c += (*s - t) + v;
                        } else {
                            *c += (v - t) + *s;
                        }
                        *s = t;
                    }
                }
                out.iter_mut().zip(c).for_each(|(s, c)| {
                    if s.abs() < f32::INFINITY {
                        *s += c;
                    }
                });
            }
            SumOrder::Lanes8 => lanes8_rows(0, n, &rows, out),
            SumOrder::Pairwise => pairwise_rows(0, n, &rows, out),
            SumOrder::Binned => {
                let mut m = vec![0f32; d];
                for r in (0..n).filter_map(&rows) {
                    m.iter_mut().zip(r).for_each(|(m, v)| *m = absmax(*m, *v));
                }
                let sigma: Vec<f64> = m.iter().map(|&m| binned_shift(m)).collect();
                let mut s = vec![0f64; d];
                for r in (0..n).filter_map(&rows) {
                    add(out, &r[..d]);
                    for ((s, &g), &v) in s.iter_mut().zip(&sigma).zip(r) {
                        *s += (f64::from(v) + g) - g;
                    }
                }
                for ((o, &m), s) in out.iter_mut().zip(&m).zip(s) {
                    // An infinite or NaN largest magnitude keeps the plain sum
                    // in o.
                    if m == 0.0 {
                        *o = 0.0;
                    } else if m < f32::INFINITY {
                        *o = s as f32;
                    }
                }
            }
        }
    }
}

fn lanes8_rows<'a>(
    lo: usize,
    n: usize,
    rows: &impl Fn(usize) -> Option<&'a [f32]>,
    out: &mut [f32],
) {
    let d = out.len();
    let mut lanes = vec![0f32; 8 * d];
    for j in 0..n {
        if let Some(r) = rows(lo + j) {
            let l = &mut lanes[(j % 8) * d..][..d];
            l.iter_mut().zip(r).for_each(|(a, b)| *a += b);
        }
    }
    for (k, o) in out.iter_mut().enumerate() {
        let s: [f32; 8] = std::array::from_fn(|l| lanes[l * d + k]);
        *o = tree8(&s);
    }
}

fn pairwise_rows<'a>(
    lo: usize,
    n: usize,
    rows: &impl Fn(usize) -> Option<&'a [f32]>,
    out: &mut [f32],
) {
    if n <= PAIRWISE_BLOCK {
        return lanes8_rows(lo, n, rows, out);
    }
    let h = n / 2 / 8 * 8;
    let mut right = vec![0f32; out.len()];
    pairwise_rows(lo, h, rows, out);
    pairwise_rows(lo + h, n - h, rows, &mut right);
    out.iter_mut().zip(right).for_each(|(a, b)| *a += b);
}
