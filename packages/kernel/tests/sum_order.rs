//! E469: orders for adding up `f32` numbers. Each order is defined on the
//! sequence alone; `exact` is the correctly rounded sum the orders are
//! measured against; `binned` gives the same bits for any order of the
//! same numbers below its headroom and adds in index order above it; and
//! the row-at-a-time sums are each column's sum.

use ikam_kernel::sum_order::{PAIRWISE_BLOCK, SumOrder, absmax, exact, tree8};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn f(&mut self) -> f32 {
        (self.next() % 2001) as f32 / 1000.0 - 1.0
    }
    /// Numbers across sixty binades, so sums lose bits in every order.
    fn wide(&mut self) -> f32 {
        let k = (self.next() % 61) as i32 - 30;
        self.f() * 2f32.powi(k)
    }
    fn shuffle(&mut self, v: &mut [f32]) {
        for i in (1..v.len()).rev() {
            v.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
    }
}

fn ulps(a: f32, b: f32) -> u32 {
    let key = |x: f32| {
        let b = x.to_bits() as i32;
        if b < 0 { i32::MIN - b } else { b }
    };
    key(a).abs_diff(key(b))
}

#[test]
fn names_read_back() {
    for q in SumOrder::ALL {
        assert_eq!(SumOrder::parse(q.name()), Some(q));
    }
    assert_eq!(SumOrder::parse("fast"), None);
    assert_eq!(SumOrder::default(), SumOrder::Sequential);
    assert!(SumOrder::Binned.order_free());
    assert!(!SumOrder::Lanes8.order_free());
}

#[test]
fn exact_is_the_correctly_rounded_sum() {
    // Multiples of 2^-20 below 1 add exactly in f64, and one rounding to
    // f32 is then the correctly rounded sum.
    let mut rng = Rng(5);
    for n in [1, 2, 9, 100, 3000] {
        let x: Vec<f32> = (0..n)
            .map(|_| ((rng.next() % (1 << 21)) as i64 - (1 << 20)) as f32 / (1 << 20) as f32)
            .collect();
        let f64sum: f64 = x.iter().map(|&v| f64::from(v)).sum();
        assert_eq!(exact(&x).to_bits(), (f64sum as f32).to_bits(), "{n}");
    }
    let p = |k: i32| 2f32.powi(k);
    // Ties go to even; anything past the tie, however small, goes up.
    assert_eq!(exact(&[1.0, p(-24)]), 1.0);
    assert_eq!(exact(&[1.0 + p(-23), p(-24)]), 1.0 + p(-22));
    assert_eq!(exact(&[1.0, p(-24), p(-60)]), 1.0 + p(-23));
    assert_eq!(exact(&[1.0, p(-24), -p(-60)]), 1.0);
    // Cancellation the plain loop loses.
    assert_eq!(exact(&[1e30, 1.0, -1e30]), 1.0);
    assert_eq!(SumOrder::Sequential.sum_slice(&[1e30, 1.0, -1e30]), 0.0);
    // Subnormals, overflow, and inputs that are not finite.
    let tiny = f32::from_bits(1);
    assert_eq!(exact(&[tiny; 10]).to_bits(), 10);
    assert_eq!(exact(&[f32::MAX, f32::MAX]), f32::INFINITY);
    assert_eq!(exact(&[-f32::MAX, -f32::MAX]), f32::NEG_INFINITY);
    assert_eq!(exact(&[f32::MAX, -f32::MAX, 3.0]), 3.0);
    assert_eq!(exact(&[1.0, f32::INFINITY]), f32::INFINITY);
    assert!(exact(&[f32::NAN, 1.0]).is_nan());
    assert_eq!(exact(&[]).to_bits(), 0);
}

#[test]
fn lanes8_is_eight_running_sums() {
    let mut rng = Rng(3);
    for n in [0, 1, 7, 8, 9, 21, 64, 1001] {
        let x: Vec<f32> = (0..n).map(|_| rng.wide()).collect();
        let mut lanes = [0f32; 8];
        for (j, v) in x.iter().enumerate() {
            lanes[j % 8] += v;
        }
        assert_eq!(
            SumOrder::Lanes8.sum_slice(&x).to_bits(),
            tree8(&lanes).to_bits(),
            "{n}"
        );
    }
}

#[test]
fn pairwise_blocks_are_lanes8_and_split_in_halves() {
    let mut rng = Rng(4);
    for n in [0, 1, 8, 9, 127, PAIRWISE_BLOCK] {
        let x: Vec<f32> = (0..n).map(|_| rng.wide()).collect();
        assert_eq!(
            SumOrder::Pairwise.sum_slice(&x).to_bits(),
            SumOrder::Lanes8.sum_slice(&x).to_bits(),
            "{n}"
        );
    }
    // Above a block: the halves split at a multiple of 8, then added.
    let x: Vec<f32> = (0..1000).map(|_| rng.wide()).collect();
    let h = x.len() / 2 / 8 * 8;
    assert_eq!(h, 496);
    let want = SumOrder::Pairwise.sum_slice(&x[..h]) + SumOrder::Pairwise.sum_slice(&x[h..]);
    assert_eq!(SumOrder::Pairwise.sum_slice(&x).to_bits(), want.to_bits());
}

#[test]
fn binned_is_the_same_for_any_order() {
    let mut rng = Rng(9);
    let mut plain_moved = false;
    for n in [2, 17, 300, 5000] {
        let x: Vec<f32> = (0..n).map(|_| rng.wide()).collect();
        let want = SumOrder::Binned.sum_slice(&x).to_bits();
        let plain = SumOrder::Sequential.sum_slice(&x).to_bits();
        let mut y = x.clone();
        y.reverse();
        assert_eq!(SumOrder::Binned.sum_slice(&y).to_bits(), want);
        for _ in 0..20 {
            rng.shuffle(&mut y);
            assert_eq!(SumOrder::Binned.sum_slice(&y).to_bits(), want, "{n}");
            plain_moved |= SumOrder::Sequential.sum_slice(&y).to_bits() != plain;
        }
        // Padding with zeros changes no grid and no sum.
        y.extend([0.0; 37]);
        assert_eq!(SumOrder::Binned.sum_slice(&y).to_bits(), want);
    }
    assert!(plain_moved, "the plain loop does depend on the order");
}

/// Past `2^20` numbers the grid values no longer add exactly in f64, so
/// binned adds them in index order. This sum is built so the two differ:
/// 2^21 + 5 ones, then two numbers with a 2^-32 bit. The exact sum,
/// 2^21 + 5.125 + 2^-31, lies just above an f32 midpoint. In index order the
/// f64 sum is past 2^21 when the small bits arrive, where its step is 2^-31,
/// and both round away (ties to even), so the midpoint rounds down; eight
/// running sums would keep them and round up.
fn past_headroom() -> Vec<f32> {
    let t = 2f32.powi(-9) + 2f32.powi(-32);
    let n = (1 << 21) + 8;
    let mut x = vec![1f32; n];
    x[0] = 0.125 - 2f32.powi(-8);
    x[n - 2] = t;
    x[n - 1] = t;
    x
}

#[test]
fn binned_past_its_headroom_adds_in_index_order() {
    let x = past_headroom();
    assert_eq!(exact(&x), 2f32.powi(21) + 5.25);
    assert_eq!(SumOrder::Binned.sum_slice(&x), 2f32.powi(21) + 5.0);
    // Below the headroom the same kind of sum is exact on the grid.
    let small: Vec<f32> = x[x.len() - 4096..].to_vec();
    assert_eq!(SumOrder::Binned.sum_slice(&small), exact(&small));
}

#[test]
fn compensated_and_wide_sums_are_within_an_ulp_and_binned_within_its_grid() {
    let mut rng = Rng(21);
    let mut worst = [0u32; 6];
    for round in 0..200 {
        let n = 10 + (rng.next() % 3000) as usize;
        let x: Vec<f32> = (0..n)
            .map(|_| if round % 2 == 0 { rng.f() } else { rng.wide() })
            .collect();
        let e = exact(&x);
        for (k, q) in SumOrder::ALL.into_iter().enumerate() {
            worst[k] = worst[k].max(ulps(q.sum_slice(&x), e));
        }
        // Binned rounds each number to 2^-32 of the largest one's binade,
        // so its error is bounded against that number, not against the sum
        // (Ahrens, Demmel and Nguyen's bound, one bin): n half-grid steps,
        // plus the last rounding.
        let m = x.iter().fold(0f32, |m, v| m.max(v.abs()));
        let grid = 2f64.powi(m.log2().floor() as i32 - 32);
        let b = SumOrder::Binned.sum_slice(&x);
        let ulp = f64::from(e.abs().max(f32::MIN_POSITIVE)) * f64::from(f32::EPSILON);
        let err = (f64::from(b) - f64::from(e)).abs();
        assert!(err <= n as f64 * grid / 2.0 + ulp, "{n} {err} {grid}");
    }
    let at = |q: SumOrder| worst[SumOrder::ALL.iter().position(|&o| o == q).unwrap()];
    for q in [SumOrder::Neumaier, SumOrder::Wide] {
        assert!(at(q) <= 1, "{q:?} {worst:?}");
    }
    assert!(at(SumOrder::Sequential) > 1, "{worst:?}");
}

#[test]
fn zeros_infinities_and_nans() {
    for q in SumOrder::ALL {
        let s = |v: &[f32]| q.sum_slice(v);
        assert_eq!(s(&[]).to_bits(), 0, "{q:?}");
        assert_eq!(s(&[-0.0, -0.0]).to_bits(), 0, "{q:?}");
        assert_eq!(s(&[1.0, f32::INFINITY, 2.0]), f32::INFINITY, "{q:?}");
        assert!(s(&[f32::INFINITY, f32::NEG_INFINITY]).is_nan(), "{q:?}");
        assert!(s(&[1.0, f32::NAN, 2.0]).is_nan(), "{q:?}");
        assert!(s(&[f32::NAN]).is_nan(), "{q:?}");
        assert!(s(&[0.0, f32::NAN, 0.0]).is_nan(), "{q:?}");
        assert_eq!(s(&[f32::MAX, f32::MAX]), f32::INFINITY, "{q:?}");
    }
    assert!(absmax(1.0, f32::NAN).is_nan());
    assert!(absmax(f32::NAN, 2.0).is_nan());
    assert_eq!(absmax(1.0, -3.0), 3.0);
}

#[test]
fn row_sums_are_each_columns_sum() {
    let mut rng = Rng(13);
    let d = 13;
    for n in [0, 1, 9, 40, 300] {
        let rows: Vec<Option<Vec<f32>>> = (0..n)
            .map(|j| {
                // Masked positions in the middle and at the end.
                (j % 7 != 3 && j + 2 < n.max(3)).then(|| (0..d + 2).map(|_| rng.wide()).collect())
            })
            .collect();
        let present = rows.iter().rposition(Option::is_some).map_or(0, |j| j + 1);
        for q in SumOrder::ALL {
            let mut out = vec![f32::NAN; d];
            q.sum_rows(n, |j| rows[j].as_deref(), &mut out);
            for (c, o) in out.iter().enumerate() {
                let want = q.sum(present, |j| rows[j].as_ref().map_or(0.0, |r| r[c]));
                assert_eq!(o.to_bits(), want.to_bits(), "{q:?} n={n} c={c}");
            }
        }
    }
    // Not finite: the binned column keeps the plain loop's inf or NaN.
    let rows = [vec![1.0, f32::INFINITY, f32::NAN], vec![2.0, 1.0, 1.0]];
    let mut out = [0f32; 3];
    SumOrder::Binned.sum_rows(2, |j| Some(&rows[j][..]), &mut out);
    assert_eq!(out[0], 3.0);
    assert_eq!(out[1], f32::INFINITY);
    assert!(out[2].is_nan());
}
