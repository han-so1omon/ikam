//! E460: a resemblance sketch index for finding a delta base on write.
//!
//! The seed index (`matcher::Index`) finds exact repeats of 32 bytes or
//! more and, through `matcher::neighbors`, the stored blobs sharing the
//! most seeds with new content. It keeps at most four blobs per seed, the
//! first ones added, so once a family of similar files has four members a
//! new member can only find the oldest four; and it holds about one
//! 16-byte entry per 64 bytes stored.
//!
//! A sketch is Broder's min-hash estimate of resemblance: `FEATURES`
//! min-hashes, each over the 16-byte windows at about 1 in 16 positions
//! of the content (each window chosen by the content alone, so the same
//! bytes give the same windows wherever they are). Two contents share a
//! given min-hash with probability equal to their resemblance (the share
//! of windows they have in common), so the number of min-hashes they
//! share estimates it. The index maps each min-hash to the newest `SLOTS`
//! bases that have it, so the newest version of a family is found, not
//! the first, and holds at most `FEATURES` entries per content whatever
//! its length.
//!
//! Super-features (min-hashes folded three or two at a time, as
//! delta-compressing backup stores use to find near copies) were measured
//! and dropped: a zstd frame pays against a base of low resemblance too
//! (shared words and layout), which super-features miss, and over 16-byte
//! windows single min-hashes found better bases than 64-byte ones.
//!
//! What the index finds is only a shortlist: `Repo::object_context_frame`
//! builds each candidate frame and keeps the cheapest on the planner's own
//! score, so a wrong match costs bytes, never a read.

use std::collections::HashMap;

use crate::Id;
use crate::matcher::GEAR;

/// Min-hashes per sketch.
const FEATURES: usize = 16;
/// The gear hash shifts this many bits a byte, so it holds the last 16
/// bytes (64 / 4).
const WINDOW_SHIFT: u32 = 4;
/// A position is sampled when the top bits of its hash are zero: about 1
/// in 16 positions.
const SAMPLE_SHIFT: u32 = 60;
/// Newest bases kept per min-hash.
const SLOTS: usize = 4;
/// Fewest sampled positions a sketch is made from: below this a min-hash
/// says little about resemblance.
const MIN_SAMPLES: usize = 8;

/// A content's min-hashes, each keyed by its place.
pub type Sketch = [u64; FEATURES];

fn mix(mut z: u64) -> u64 {
    // splitmix64's finalizer: a fixed bijection, stable across builds.
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The sketch of `bytes`, or `None` when it has too few sampled positions
/// to be told apart from others.
pub fn sketch(bytes: &[u8]) -> Option<Sketch> {
    let mut mins = [u64::MAX; FEATURES];
    let (mut h, mut samples) = (0u64, 0usize);
    for &b in bytes {
        h = (h << WINDOW_SHIFT).wrapping_add(GEAR[b as usize]);
        if h >> SAMPLE_SHIFT != 0 {
            continue;
        }
        samples += 1;
        let base = mix(h);
        for (i, m) in mins.iter_mut().enumerate() {
            // One mix per feature: an independent permutation of the hash.
            let v = mix(base ^ (0x9e37_79b9_7f4a_7c15u64.wrapping_mul(i as u64 + 1)));
            *m = (*m).min(v);
        }
    }
    if samples < MIN_SAMPLES {
        return None;
    }
    // A min-hash's place is part of its key, so equal values in different
    // places never meet.
    let mut out = [0u64; FEATURES];
    for (j, (o, m)) in out.iter_mut().zip(mins).enumerate() {
        *o = mix(mix(j as u64 + 1) ^ m);
    }
    Some(out)
}

/// Min-hash to the newest bases that have it (a projection, rebuilt from
/// the store on a fresh handle).
#[derive(Default)]
pub struct SketchIndex {
    slots: HashMap<u64, Vec<(u64, Id)>>,
    /// Order of insertion, so "newest" is well defined.
    clock: u64,
    entries: usize,
}

impl SketchIndex {
    /// Note that content with sketch `s` is best framed against `base`
    /// (itself, when it is stored plain).
    pub fn add(&mut self, s: &Sketch, base: Id) {
        self.clock += 1;
        for &f in s {
            let slot = self.slots.entry(f).or_default();
            if let Some(at) = slot.iter().position(|e| e.1 == base) {
                slot.remove(at);
            } else {
                self.entries += 1;
            }
            slot.push((self.clock, base));
            if slot.len() > SLOTS {
                slot.remove(0);
                self.entries -= 1;
            }
        }
    }

    /// Up to `k` bases sharing the most min-hashes with `s`, newest first
    /// among equals.
    pub fn bases(&self, s: &Sketch, k: usize) -> Vec<Id> {
        let mut hits: HashMap<Id, (usize, u64)> = HashMap::new();
        for f in s {
            for &(t, id) in self.slots.get(f).into_iter().flatten() {
                let e = hits.entry(id).or_default();
                e.0 += 1;
                e.1 = e.1.max(t);
            }
        }
        let mut ranked: Vec<(Id, (usize, u64))> = hits.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.into_iter().take(k).map(|(id, _)| id).collect()
    }

    /// Entries held: at most `FEATURES` per content noted.
    pub fn entries(&self) -> usize {
        self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (s >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn near_copies_share_a_min_hash_and_strangers_do_not() {
        let base = noise(1, 40_000);
        let mut edited = base.clone();
        for i in 0..20 {
            edited[i * 1_900 + 7] ^= 0x55; // 20 one-byte edits
        }
        edited.splice(10_000..10_000, noise(2, 300));
        let (a, b) = (sketch(&base).unwrap(), sketch(&edited).unwrap());
        assert!(a.iter().zip(&b).any(|(x, y)| x == y));
        for seed in 3..40 {
            let other = sketch(&noise(seed, 40_000)).unwrap();
            assert!(a.iter().zip(&other).all(|(x, y)| x != y));
        }
        assert_eq!(sketch(&base[..64]), None);
    }

    #[test]
    fn the_index_returns_the_newest_of_a_family_first() {
        let mut index = SketchIndex::default();
        let v: Vec<Vec<u8>> = (0..8)
            .map(|i| {
                let mut b = noise(9, 30_000);
                b[i * 100] ^= 1;
                b
            })
            .collect();
        for b in &v {
            index.add(&sketch(b).unwrap(), Id::of_content(b));
        }
        let probe = sketch(&v[0]).unwrap();
        let found = index.bases(&probe, 3);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0], Id::of_content(&v[7]));
        assert!(index.entries() <= FEATURES * v.len());
        assert!(
            index
                .bases(&sketch(&noise(5, 30_000)).unwrap(), 3)
                .is_empty()
        );
    }
}
