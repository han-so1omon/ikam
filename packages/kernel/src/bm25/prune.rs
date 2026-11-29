//! E530: the best `k` rows of a BM25 query without scoring every posting.
//!
//! Each query term gets an upper bound: the most any one posting of it can
//! add. With the bounds sorted, the terms whose bounds together cannot
//! reach the `k`-th best score so far are "non-essential": a row found only
//! in them cannot enter the top `k`, so rows are only taken from the other
//! terms' lists, and a row's non-essential terms are looked up (by seeking,
//! not scanning) only while its score could still reach the cut (MaxScore,
//! Turtle and Flood 1995). `BlockMax` also keeps a bound per block of
//! `BLOCK` postings and skips a run of rows when the blocks that hold it
//! cannot reach the cut (block-max MaxScore, Dimopoulos et al. 2013, and
//! Kosha's DESIGN, which this follows for the bounds).
//!
//! Bounds come from `(tf, dl)`, not from a score: a term's bound is the
//! best score over the Pareto frontier of its postings (the largest `tf`
//! for each smallest `dl`), and a block's from its largest `tf` and
//! smallest `dl`. A BM25 term score only grows with `tf` and shrinks with
//! `dl` (for `k1 > 0` and `b` in `[0, 1]`), so the same stored bounds hold
//! for any `k1` and `b` given at query time (E349, E501).
//!
//! The answer is the same as scoring everything, to the bit: a row that is
//! kept is summed over its terms in the query's own order, as the full
//! sum does, and a row is only dropped when its bound, widened by more
//! than the rounding of a float sum can move it, is below the cut. Ties
//! with the cut are kept, so ties still go by key.

use std::cmp::Ordering;

/// How a BM25 query finds its best rows (E530, an option; off by default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pruning {
    /// Every posting of every query term is scored (as before).
    #[default]
    None,
    /// Rows come only from terms that can still reach the cut, and a row's
    /// other terms are looked up only while it can (MaxScore).
    MaxScore,
    /// MaxScore, and a run of rows is skipped when the blocks holding it
    /// cannot reach the cut (block-max MaxScore).
    BlockMax,
}

impl Pruning {
    /// The setting's name, as a search spec writes it.
    pub fn name(self) -> &'static str {
        match self {
            Pruning::None => "none",
            Pruning::MaxScore => "maxscore",
            Pruning::BlockMax => "block-max",
        }
    }

    /// The setting a name gives.
    pub fn from_name(s: &str) -> Option<Pruning> {
        Some(match s {
            "none" => Pruning::None,
            "maxscore" => Pruning::MaxScore,
            "block-max" => Pruning::BlockMax,
            _ => return None,
        })
    }
}

/// Postings per block for `BlockMax`.
pub const BLOCK: usize = 128;

/// What a query found and skipped (E530's measures).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Postings in the query's lists.
    pub postings: usize,
    /// Postings scored.
    pub scored: usize,
    /// Rows summed in full.
    pub rows: usize,
    /// Runs of rows skipped by their blocks' bounds.
    pub skips: usize,
}

/// A postings list in key order, as pruning reads it.
pub(crate) trait List {
    type Key: Ord + Copy;
    fn len(&self) -> usize;
    fn key(&self, i: usize) -> Self::Key;
    /// `(tf, dl)` of the `i`-th posting.
    fn tf_dl(&self, i: usize) -> (u32, u32);
    /// The first index from `lo` whose key is at least `target` (a list
    /// that keeps skip data may find it without reading what it passes).
    fn seek(&self, lo: usize, target: Self::Key) -> usize {
        gallop(self, lo, target)
    }
}

/// The bounds kept for one list: the Pareto frontier of its `(tf, dl)`
/// and each block's largest `tf` and smallest `dl`, blocks of `block`
/// postings.
#[derive(Clone, Debug)]
pub(crate) struct Meta {
    frontier: Vec<(u32, u32)>,
    blocks: Vec<(u32, u32)>,
    block: usize,
}

impl Default for Meta {
    fn default() -> Self {
        Meta {
            frontier: Vec::new(),
            blocks: Vec::new(),
            block: BLOCK,
        }
    }
}

impl Meta {
    /// Bytes its two lists take.
    pub(crate) fn bytes(&self) -> usize {
        (self.frontier.len() + self.blocks.len()) * 8
    }

    /// Bounds kept with a list (E531): its frontier and its blocks' (largest
    /// `tf`, smallest `dl`), blocks of `block` postings.
    pub(crate) fn from_parts(
        frontier: Vec<(u32, u32)>,
        blocks: Vec<(u32, u32)>,
        block: usize,
    ) -> Meta {
        Meta {
            frontier,
            blocks,
            block: block.max(1),
        }
    }

    /// Its frontier: the largest `tf` for each smallest `dl`.
    pub(crate) fn frontier(&self) -> &[(u32, u32)] {
        &self.frontier
    }

    /// Each block's largest `tf` and smallest `dl`.
    pub(crate) fn block_bounds(&self) -> &[(u32, u32)] {
        &self.blocks
    }

    pub(crate) fn of(list: &impl List) -> Meta {
        Self::of_blocks(list, BLOCK)
    }

    /// `of` with blocks of `block` postings.
    pub(crate) fn of_blocks(list: &impl List, block: usize) -> Meta {
        let block = block.max(1);
        let n = list.len();
        let mut blocks = Vec::with_capacity(n.div_ceil(block));
        // The smallest dl for each tf (tf below `small` in a table).
        let small = 64usize;
        let mut low = vec![u32::MAX; small];
        let mut high: std::collections::BTreeMap<u32, u32> = Default::default();
        for start in (0..n).step_by(block) {
            let (mut tf_max, mut dl_min) = (0u32, u32::MAX);
            for i in start..(start + block).min(n) {
                let (tf, dl) = list.tf_dl(i);
                tf_max = tf_max.max(tf);
                dl_min = dl_min.min(dl);
                let slot = match low.get_mut(tf as usize) {
                    Some(s) => s,
                    None => high.entry(tf).or_insert(u32::MAX),
                };
                *slot = (*slot).min(dl);
            }
            blocks.push((tf_max, dl_min));
        }
        // From the largest tf down, a point is on the frontier when its dl
        // is below every dl of a larger tf.
        let mut frontier = Vec::new();
        let mut best = u32::MAX;
        let points = high
            .iter()
            .rev()
            .map(|(&tf, &dl)| (tf, dl))
            .chain((0..small).rev().map(|tf| (tf as u32, low[tf])));
        for (tf, dl) in points {
            if dl < best {
                frontier.push((tf, dl));
                best = dl;
            }
        }
        Meta {
            frontier,
            blocks,
            block,
        }
    }
}

/// How a term scores: BM25's `k1` and `b`, and the average row length
/// (already at least 1).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Weights {
    pub k1: f32,
    pub b: f32,
    pub avg: f32,
}

impl Weights {
    /// Whether a term's score only grows with `tf` and shrinks with `dl`,
    /// which the bounds need.
    pub(crate) fn monotone(&self) -> bool {
        self.k1 > 0.0 && (0.0..=1.0).contains(&self.b) && self.avg >= 1.0
    }
}

/// One term's score for one posting: the same expression, in the same
/// order, as the full sum (so the same float).
#[inline]
pub(crate) fn score(idf: f32, tf: u32, dl: u32, w: &Weights) -> f32 {
    let (tf, dl) = (tf as f32, dl as f32);
    let norm = w.k1 * (1.0 - w.b + w.b * dl / w.avg);
    idf * tf * (w.k1 + 1.0) / (tf + norm)
}

pub(crate) struct Term<'a, L> {
    pub list: L,
    pub meta: &'a Meta,
    pub idf: f32,
}

/// The first index from `lo` whose key is at least `target`, by galloping.
pub(crate) fn gallop<L: List + ?Sized>(l: &L, mut lo: usize, target: L::Key) -> usize {
    let n = l.len();
    if lo >= n || l.key(lo) >= target {
        return lo;
    }
    let mut step = 1;
    let mut hi = lo + 1;
    while hi < n && l.key(hi) < target {
        lo = hi;
        step *= 2;
        hi = lo + step;
    }
    let (mut a, mut b) = (lo + 1, hi.min(n));
    while a < b {
        let mid = (a + b) / 2;
        if l.key(mid) < target {
            a = mid + 1;
        } else {
            b = mid;
        }
    }
    a
}

/// The `k` best keys of `terms` (summed in their order), best first, ties
/// by `cmp`, leaving out keys `skip` names (rows removed since the lists
/// were kept, E531); `None` if the weights do not allow bounds.
pub(crate) fn top_k<L: List>(
    terms: &[Term<L>],
    w: &Weights,
    k: usize,
    mode: Pruning,
    cmp: impl Fn(L::Key, L::Key) -> Ordering,
    skip: impl Fn(L::Key) -> bool,
    counts: &mut Counts,
) -> Option<Vec<(L::Key, f32)>> {
    if mode == Pruning::None || !w.monotone() {
        return None;
    }
    let m = terms.len();
    counts.postings += terms.iter().map(|t| t.list.len()).sum::<usize>();
    if m == 0 || k == 0 {
        return Some(Vec::new());
    }
    let corner = |t: &Term<L>, (tf, dl): (u32, u32)| score(t.idf, tf, dl, w) as f64;
    let bound: Vec<f64> = terms
        .iter()
        .map(|t| {
            t.meta
                .frontier
                .iter()
                .map(|&p| corner(t, p))
                .fold(0.0, f64::max)
        })
        .collect();
    let mut ord: Vec<usize> = (0..m).collect();
    ord.sort_by(|&a, &b| bound[a].total_cmp(&bound[b]).then(a.cmp(&b)));
    // prefix[i]: the bounds of ord[..i] together.
    let mut prefix = vec![0.0f64; m + 1];
    for i in 0..m {
        prefix[i + 1] = prefix[i] + bound[ord[i]];
    }
    // A float sum of `m` terms, each within a few ulps of its bound's
    // formula, moves by less than this (relative); a row is dropped only
    // when its bound, widened by it, is below the cut.
    let wide = 1.0 + (m as f64 + 4.0) * 2f64.powi(-21);
    let below = |b: f64, cut: f64| b * wide < cut;
    let block = mode == Pruning::BlockMax;
    let mut pos = vec![0usize; m];
    // Per term: the block its cursor is in, and that block's bound.
    let mut blk = vec![(usize::MAX, 0.0f64); m];
    let block_bound = |j: usize, pos: usize, blk: &mut [(usize, f64)]| -> f64 {
        let bi = pos / terms[j].meta.block;
        if blk[j].0 != bi {
            blk[j] = (bi, corner(&terms[j], terms[j].meta.blocks[bi]));
        }
        blk[j].1
    };
    let mut part: Vec<Option<f32>> = vec![None; m];
    let mut top: Vec<(f32, L::Key)> = Vec::with_capacity(k + 1);
    let better = |a: &(f32, L::Key), b: &(f32, L::Key)| {
        a.0.total_cmp(&b.0).reverse().then_with(|| cmp(a.1, b.1))
    };
    let mut cut = f64::NEG_INFINITY;
    // ord[ess..] are the essential terms.
    let mut ess = 0;
    while let Some(d) = ord[ess..]
        .iter()
        .filter(|&&j| pos[j] < terms[j].list.len())
        .map(|&j| terms[j].list.key(pos[j]))
        .min()
    {
        if block {
            // The rows from d to the first block end of the essential terms.
            let mut end: Option<L::Key> = None;
            let mut sum = prefix[ess];
            for &j in &ord[ess..] {
                let l = &terms[j].list;
                if pos[j] < l.len() {
                    sum += block_bound(j, pos[j], &mut blk);
                    let size = terms[j].meta.block;
                    let last = l.key(((pos[j] / size + 1) * size).min(l.len()) - 1);
                    end = Some(end.map_or(last, |e| e.min(last)));
                }
            }
            if below(sum, cut) {
                let end = end.unwrap();
                for &j in &ord[ess..] {
                    let l = &terms[j].list;
                    let at = l.seek(pos[j], end);
                    pos[j] = if at < l.len() && l.key(at) == end {
                        at + 1
                    } else {
                        at
                    };
                }
                counts.skips += 1;
                continue;
            }
        }
        // A removed row: past it in every essential list, unscored.
        if skip(d) {
            for &j in &ord[ess..] {
                if pos[j] < terms[j].list.len() && terms[j].list.key(pos[j]) == d {
                    pos[j] += 1;
                }
            }
            continue;
        }
        // Can d reach the cut from the terms that hold it?
        let mut sum = prefix[ess];
        for &j in &ord[ess..] {
            if pos[j] < terms[j].list.len() && terms[j].list.key(pos[j]) == d {
                sum += if block {
                    block_bound(j, pos[j], &mut blk)
                } else {
                    bound[j]
                };
            }
        }
        if below(sum, cut) {
            for &j in &ord[ess..] {
                if pos[j] < terms[j].list.len() && terms[j].list.key(pos[j]) == d {
                    pos[j] += 1;
                }
            }
            continue;
        }
        part.fill(None);
        let mut sum = 0.0f64;
        for &j in &ord[ess..] {
            let t = &terms[j];
            if pos[j] < t.list.len() && t.list.key(pos[j]) == d {
                let (tf, dl) = t.list.tf_dl(pos[j]);
                let s = score(t.idf, tf, dl, w);
                part[j] = Some(s);
                sum += s as f64;
                pos[j] += 1;
                counts.scored += 1;
            }
        }
        // The other terms, largest bound first, while d can still reach.
        let mut dropped = false;
        for i in (0..ess).rev() {
            if below(sum + prefix[i + 1], cut) {
                dropped = true;
                break;
            }
            let j = ord[i];
            let t = &terms[j];
            pos[j] = t.list.seek(pos[j], d);
            if pos[j] < t.list.len() && t.list.key(pos[j]) == d {
                let (tf, dl) = t.list.tf_dl(pos[j]);
                let s = score(t.idf, tf, dl, w);
                part[j] = Some(s);
                sum += s as f64;
                pos[j] += 1;
                counts.scored += 1;
            }
        }
        if dropped {
            continue;
        }
        // The full sum's own order: the query's terms as given.
        let mut s = 0.0f32;
        for x in part.iter().flatten() {
            s += x;
        }
        counts.rows += 1;
        let row = (s, d);
        if top.len() == k && better(&row, &top[k - 1]) != Ordering::Less {
            continue;
        }
        let at = top.partition_point(|x| better(x, &row) == Ordering::Less);
        top.insert(at, row);
        top.truncate(k);
        if top.len() == k {
            cut = top[k - 1].0 as f64;
            while ess < m && below(prefix[ess + 1], cut) {
                ess += 1;
            }
        }
    }
    Some(top.into_iter().map(|(s, d)| (d, s)).collect())
}
