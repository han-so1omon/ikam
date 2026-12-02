//! E531: a view's postings kept as blocks of row numbers, an option.
//!
//! The records layout (E329) keeps each term's postings as one content of
//! `{ key tf dl }` records, and a query reads and decodes each of its
//! lists whole. The blocks layout numbers the view's rows in key order and
//! keeps a term as a header (the content its node names) and its blocks:
//! `block` postings at a time, the row numbers as bitpacked gaps, `tf` and
//! the row's length bitpacked beside them. The header holds a skip entry
//! per block (its last row, the three bit widths, its largest `tf` and
//! smallest length) and E530's frontier, so pruning reads its bounds
//! without the blocks. Blocks are cut into groups of about `group_bytes`,
//! each a content of its own; a list that fits one group is kept inline
//! after its header. A query reads a term's groups only when it needs a
//! posting in them, and a seek finds its block from the skip entries.
//!
//! Row numbers become keys only for the rows a query returns: the keys are
//! kept front-coded, `keys` to a content, with each content's first key in
//! a small head, so `k` rows read at most `k` of them.
//!
//! The order of the rows is the order of their keys, so ranking by row
//! number ranks by key, and the rows, scores and ties are those of the
//! records layout, to the bit.
//!
//! E538: rows may instead be numbered by bisection (`Order`). The row map
//! then stays in key order, read by a row's rank (its place in key order),
//! and two maps beside it give each row's rank and each rank's row,
//! bitpacked `keys` to a content. Ties are ranked by rank, so the rows,
//! scores and ties are still the records layout's.
//!
//! E539: a block's gaps may instead be patched (`Gaps`): packed at a
//! narrower width where that takes fewer bytes, each wider gap's high bits
//! kept after the block with its place (patched frame of reference, PFor;
//! Zukowski et al., ICDE 2006). Its skip entry marks it (the gap width's
//! high bit) and gives the count and width of those high bits; a block
//! that would not be smaller is packed as before.

use std::cell::{Cell, OnceCell};

use super::bisect::Order;
use super::prune::{List, Meta};
use crate::Id;
use crate::group::{put_varint, varint};

/// How a view keeps its postings (E531, an option; records by default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// One content of `{ key tf dl }` records per term (E329, as before).
    #[default]
    Records,
    /// Blocks of row numbers, read group by group.
    Blocks(Blocks),
}

/// The blocks layout's sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blocks {
    /// Postings per block (and per bound, for `block-max`).
    pub block: usize,
    /// About how many bytes of blocks a group content holds.
    pub group_bytes: usize,
    /// Keys per content of the row map.
    pub keys: usize,
    /// How rows are numbered (E538): in key order, or by bisection.
    pub order: Order,
    /// How a block's gaps are packed (E539): at its widest, or patched.
    pub gaps: Gaps,
}

/// How a block's row gaps are packed (E539, an option; packed by default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Gaps {
    /// Every gap at the block's widest (E531, as before).
    #[default]
    Packed,
    /// At a narrower width where that makes the block smaller, each wider
    /// gap's high bits kept after it with its place.
    Patched,
}

impl Gaps {
    /// The option's name, as a search spec writes it.
    pub fn name(self) -> &'static str {
        match self {
            Gaps::Packed => "packed",
            Gaps::Patched => "patched",
        }
    }
}

impl Default for Blocks {
    fn default() -> Self {
        Blocks {
            block: 128,
            group_bytes: 64 * 1024,
            keys: 512,
            order: Order::Keys,
            gaps: Gaps::Packed,
        }
    }
}

impl Layout {
    /// The layout's name, as a search spec writes it.
    pub fn name(self) -> &'static str {
        match self {
            Layout::Records => "records",
            Layout::Blocks(_) => "blocks",
        }
    }
}

/// Bits that hold `max`.
fn width(max: u32) -> u8 {
    (32 - max.leading_zeros()) as u8
}

fn packed_len(n: usize, w: u8) -> usize {
    (n * w as usize).div_ceil(8)
}

/// A patched block's skip entry marks its gap width with this bit.
const PATCHED: u8 = 0x80;

/// Bytes `n` takes as a varint.
fn varint_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}

/// Bytes a block of `n` gaps at width `w` takes, patched with `e` wider
/// gaps whose high bits take `hw` (none when `e` is 0).
fn gaps_len(n: usize, w: u8, e: usize, hw: u8) -> usize {
    let mut len = packed_len(n, w);
    if e > 0 {
        len += packed_len(e, width(n as u32 - 1)) + packed_len(e, hw);
    }
    len
}

/// The width `gaps` (widest `w`) take fewest bytes at patched, with the
/// count of gaps wider than it, its skip entry's extra bytes counted; none
/// if no width takes fewer than packing them all at `w`.
fn patch_width(gaps: &[u32], w: u8) -> Option<(u8, usize)> {
    let mut wider = [0usize; 33];
    for &g in gaps {
        wider[width(g) as usize] += 1;
    }
    let (mut best, mut least) = (None, packed_len(gaps.len(), w));
    let mut e = 0;
    // Widest first, so of two widths that take as many bytes the one with
    // fewer exceptions is kept.
    for b in (0..w).rev() {
        e += wider[b as usize + 1];
        let len = gaps_len(gaps.len(), b, e, w - b) + varint_len(e) + 1;
        if len < least {
            (best, least) = (Some((b, e)), len);
        }
    }
    best
}

/// `vals` in `w` bits each, lowest bits first.
fn pack(vals: &[u32], w: u8, out: &mut Vec<u8>) {
    if w == 0 {
        return;
    }
    let (mut acc, mut have) = (0u64, 0u32);
    for &v in vals {
        acc |= (v as u64) << have;
        have += w as u32;
        while have >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            have -= 8;
        }
    }
    if have > 0 {
        out.push(acc as u8);
    }
}

/// `n` values of `w` bits from the front of `b`.
fn unpack(b: &[u8], n: usize, w: u8, out: &mut Vec<u32>) -> Option<()> {
    if w == 0 {
        out.extend(std::iter::repeat_n(0, n));
        return Some(());
    }
    let mut it = b.get(..packed_len(n, w))?.iter();
    let mask = (1u64 << w) - 1;
    let (mut acc, mut have) = (0u64, 0u32);
    for _ in 0..n {
        while have < w as u32 {
            acc |= (*it.next()? as u64) << have;
            have += 8;
        }
        out.push((acc & mask) as u32);
        acc >>= w;
        have -= w as u32;
    }
    Some(())
}

/// Postings `(row, tf, dl)` in row order, as `Meta` reads them.
struct Rows<'a>(&'a [(u32, u32, u32)]);

impl List for Rows<'_> {
    type Key = u32;
    fn len(&self) -> usize {
        self.0.len()
    }
    fn key(&self, i: usize) -> u32 {
        self.0[i].0
    }
    fn tf_dl(&self, i: usize) -> (u32, u32) {
        (self.0[i].1, self.0[i].2)
    }
}

/// A term's postings encoded: the header its node names (with the blocks
/// inline when `groups` is empty) and the groups.
pub(crate) struct Encoded {
    pub header: Vec<u8>,
    pub groups: Vec<Vec<u8>>,
}

/// `post`, in row order, as blocks of `b.block` cut into groups.
pub(crate) fn encode_term(post: &[(u32, u32, u32)], b: &Blocks) -> Encoded {
    let size = b.block.max(1);
    let meta = Meta::of_blocks(&Rows(post), size);
    let mut header = Vec::new();
    put_varint(&mut header, post.len());
    put_varint(&mut header, size);
    put_varint(&mut header, meta.frontier().len());
    for &(tf, dl) in meta.frontier() {
        put_varint(&mut header, tf as usize);
        put_varint(&mut header, dl as usize);
    }
    let nblocks = post.len().div_ceil(size);
    put_varint(&mut header, nblocks);
    let mut datas: Vec<Vec<u8>> = Vec::with_capacity(nblocks);
    let mut base = 0u32;
    let (mut gaps, mut tfs, mut dls) = (Vec::new(), Vec::new(), Vec::new());
    for (bi, chunk) in post.chunks(size).enumerate() {
        gaps.clear();
        tfs.clear();
        dls.clear();
        let mut prev: Option<u32> = None;
        for &(row, tf, dl) in chunk {
            gaps.push(match prev {
                None => row - base,
                Some(p) => row - p - 1,
            });
            prev = Some(row);
            tfs.push(tf - 1);
            dls.push(dl);
        }
        let last = prev.unwrap();
        let mut w = [
            width(*gaps.iter().max().unwrap()),
            width(*tfs.iter().max().unwrap()),
            width(*dls.iter().max().unwrap()),
        ];
        let patch = match b.gaps {
            Gaps::Packed => None,
            Gaps::Patched => patch_width(&gaps, w[0]),
        };
        put_varint(&mut header, (last - base) as usize);
        let mut d = Vec::with_capacity(packed_len(chunk.len(), w[0] + w[1] + w[2]) + 3);
        match patch {
            None => {
                header.extend_from_slice(&w);
                pack(&gaps, w[0], &mut d);
            }
            Some((lo, e)) => {
                let hw = w[0] - lo;
                w[0] = lo;
                header.extend_from_slice(&[lo | PATCHED, w[1], w[2]]);
                put_varint(&mut header, e);
                header.push(hw);
                let mask = (1u32 << lo) - 1;
                let (mut at, mut high) = (Vec::with_capacity(e), Vec::with_capacity(e));
                for (i, g) in gaps.iter_mut().enumerate() {
                    if *g > mask {
                        at.push(i as u32);
                        high.push(*g >> lo);
                        *g &= mask;
                    }
                }
                pack(&gaps, lo, &mut d);
                pack(&at, width(chunk.len() as u32 - 1), &mut d);
                pack(&high, hw, &mut d);
            }
        }
        let (tf_max, dl_min) = meta_block(&meta, bi);
        put_varint(&mut header, tf_max as usize);
        put_varint(&mut header, dl_min as usize);
        pack(&tfs, w[1], &mut d);
        pack(&dls, w[2], &mut d);
        datas.push(d);
        base = last + 1;
    }
    let total: usize = datas.iter().map(Vec::len).sum();
    let mut groups: Vec<Vec<u8>> = Vec::new();
    if total <= b.group_bytes {
        put_varint(&mut header, 0);
        for d in datas {
            header.extend_from_slice(&d);
        }
        return Encoded { header, groups };
    }
    let mut counts: Vec<usize> = Vec::new();
    for d in datas {
        match groups.last_mut() {
            Some(g) if g.len() + d.len() <= b.group_bytes => {
                g.extend_from_slice(&d);
                *counts.last_mut().unwrap() += 1;
            }
            _ => {
                groups.push(d);
                counts.push(1);
            }
        }
    }
    put_varint(&mut header, groups.len());
    for c in counts {
        put_varint(&mut header, c);
    }
    // Each group's id, so a query reads it without finding its node.
    for g in &groups {
        header.extend_from_slice(Id::of_content(g).as_bytes());
    }
    Encoded { header, groups }
}

fn meta_block(meta: &Meta, i: usize) -> (u32, u32) {
    meta.block_bounds()[i]
}

/// A term's header read back.
pub(crate) struct Header {
    pub df: usize,
    pub block: usize,
    pub meta: Meta,
    /// Per block: its last row, the least row it may start at, the bit
    /// widths of its gaps, tf and lengths, its group and its byte offset
    /// in that group.
    last: Vec<u32>,
    base: Vec<u32>,
    widths: Vec<[u8; 3]>,
    /// Per block, when its gaps are patched (E539): how many are wider
    /// than its gap width and the bits their high parts take; else 0s.
    patch: Vec<(u32, u8)>,
    group: Vec<u32>,
    offset: Vec<u32>,
    /// The blocks kept after the header, when it has no groups.
    inline: Option<Vec<u8>>,
    /// Per group: its content's id.
    pub ids: Vec<Id>,
}

impl Header {
    pub(crate) fn decode(b: &[u8]) -> Option<Header> {
        let mut b = b;
        let b = &mut b;
        let df = varint(b)?;
        let block = varint(b)?.max(1);
        let nf = varint(b)?;
        let mut frontier = Vec::with_capacity(nf);
        for _ in 0..nf {
            let tf = varint(b)? as u32;
            frontier.push((tf, varint(b)? as u32));
        }
        let nb = varint(b)?;
        if nb != df.div_ceil(block) {
            return None;
        }
        let (mut last, mut base, mut widths, mut patch, mut bounds) = (
            Vec::with_capacity(nb),
            Vec::with_capacity(nb),
            Vec::with_capacity(nb),
            Vec::with_capacity(nb),
            Vec::with_capacity(nb),
        );
        let mut start = 0u32;
        for i in 0..nb {
            let l = start.checked_add(varint(b)? as u32)?;
            let s: &[u8] = b;
            let mut w: [u8; 3] = s.get(..3)?.try_into().ok()?;
            *b = &s[3..];
            if w[0] & PATCHED != 0 {
                // Patched gaps: 1 to n wider than the gap width, whose high
                // bits and the width come to at most 32.
                w[0] &= !PATCHED;
                let n = (df - i * block).min(block);
                let e = varint(b)?;
                let (&hw, s) = b.split_first()?;
                *b = s;
                if e == 0 || e > n || hw == 0 || w[0] as u32 + hw as u32 > 32 {
                    return None;
                }
                patch.push((e as u32, hw));
            } else {
                patch.push((0, 0));
            }
            if w.iter().any(|&x| x > 32) {
                return None;
            }
            let tf = varint(b)? as u32;
            bounds.push((tf, varint(b)? as u32));
            base.push(start);
            last.push(l);
            widths.push(w);
            start = l.checked_add(1)?;
        }
        let ng = varint(b)?;
        let mut group = vec![0u32; nb];
        let mut offset = vec![0u32; nb];
        let mut ids = Vec::with_capacity(ng);
        let size = |i: usize| -> usize {
            let n = (df - i * block).min(block);
            let (e, hw) = patch[i];
            gaps_len(n, widths[i][0], e as usize, hw)
                + packed_len(n, widths[i][1])
                + packed_len(n, widths[i][2])
        };
        let inline = if ng == 0 {
            let mut at = 0usize;
            for (i, o) in offset.iter_mut().enumerate() {
                *o = at as u32;
                at += size(i);
            }
            Some(b.get(..at)?.to_vec())
        } else {
            let mut bi = 0usize;
            for g in 0..ng {
                let c = varint(b)?;
                let mut at = 0usize;
                for _ in 0..c {
                    *group.get_mut(bi)? = g as u32;
                    offset[bi] = at as u32;
                    at += size(bi);
                    bi += 1;
                }
            }
            if bi != nb {
                return None;
            }
            for _ in 0..ng {
                let s: &[u8] = b;
                ids.push(Id::from_bytes(s.get(..32)?.try_into().ok()?));
                *b = &s[32..];
            }
            None
        };
        Some(Header {
            df,
            block,
            meta: Meta::from_parts(frontier, bounds, block),
            last,
            base,
            widths,
            patch,
            group,
            offset,
            inline,
            ids,
        })
    }

    #[cfg(test)]
    pub(crate) fn groups(&self) -> usize {
        self.ids.len()
    }
}

/// One block's postings, decoded.
#[derive(Default)]
struct Decoded {
    rows: Vec<u32>,
    tf: Vec<u32>,
    dl: Vec<u32>,
}

/// A term's postings read block by block as a query needs them: a group's
/// bytes are read the first time a posting in it is asked for, and a block
/// is decoded the first time one of its postings is. `load` reads a
/// group's bytes by its id; a block that cannot be read or decoded reads
/// as zeros and sets `failed`, which the caller checks.
pub(crate) struct BlockList<'a> {
    pub h: &'a Header,
    load: &'a dyn Fn(&Id) -> Option<Vec<u8>>,
    bytes: Vec<OnceCell<Option<Vec<u8>>>>,
    blocks: Vec<OnceCell<Decoded>>,
    pub failed: &'a Cell<bool>,
}

impl<'a> BlockList<'a> {
    pub(crate) fn new(
        h: &'a Header,
        load: &'a dyn Fn(&Id) -> Option<Vec<u8>>,
        failed: &'a Cell<bool>,
    ) -> Self {
        BlockList {
            h,
            load,
            bytes: (0..h.ids.len()).map(|_| OnceCell::new()).collect(),
            blocks: (0..h.last.len()).map(|_| OnceCell::new()).collect(),
            failed,
        }
    }

    fn block_end(&self, b: usize) -> usize {
        ((b + 1) * self.h.block).min(self.h.df)
    }

    /// The bytes of the group that holds block `b`.
    fn group_bytes(&self, b: usize) -> Option<&[u8]> {
        match &self.h.inline {
            Some(bytes) => Some(bytes),
            None => {
                let g = self.h.group[b] as usize;
                self.bytes[g]
                    .get_or_init(|| (self.load)(&self.h.ids[g]))
                    .as_deref()
            }
        }
    }

    /// Block `b`'s rows into `rows` (cleared first), and the bytes after
    /// them; none if they cannot be read.
    fn rows_into(&self, b: usize, rows: &mut Vec<u32>) -> Option<&[u8]> {
        rows.clear();
        let h = self.h;
        let m = self.block_end(b) - b * h.block;
        let w = h.widths[b];
        let at = self.group_bytes(b)?.get(h.offset[b] as usize..)?;
        unpack(at, m, w[0], rows)?;
        let (e, hw) = h.patch[b];
        if e > 0 {
            // Each wider gap's high bits, at its place (E539): places and
            // high bits read after the gaps in `rows`, then cut off.
            let (e, pw) = (e as usize, width(m as u32 - 1));
            let s = at.get(packed_len(m, w[0])..)?;
            unpack(s, e, pw, rows)?;
            unpack(s.get(packed_len(e, pw)..)?, e, hw, rows)?;
            for j in 0..e {
                let (p, x) = (rows[m + j] as usize, rows[m + e + j]);
                if p >= m {
                    return None;
                }
                rows[p] |= x << w[0];
            }
            rows.truncate(m);
        }
        let rest = at.get(gaps_len(m, w[0], e as usize, hw)..)?;
        let mut row = h.base[b];
        for (i, g) in rows.iter_mut().enumerate() {
            row = if i == 0 {
                row.checked_add(*g)?
            } else {
                row.checked_add(*g)?.checked_add(1)?
            };
            *g = row;
        }
        (row == h.last[b]).then_some(rest)
    }

    /// Block `b` decoded into `d` (cleared first); false if it cannot be.
    fn decode_into(&self, b: usize, d: &mut Decoded) -> bool {
        d.tf.clear();
        d.dl.clear();
        let h = self.h;
        let m = self.block_end(b) - b * h.block;
        let w = h.widths[b];
        let ok = (|| {
            let mut at = self.rows_into(b, &mut d.rows)?;
            unpack(at, m, w[1], &mut d.tf)?;
            d.tf.iter_mut().for_each(|t| *t += 1);
            at = at.get(packed_len(m, w[1])..)?;
            unpack(at, m, w[2], &mut d.dl)
        })();
        ok.is_some()
    }

    fn block(&self, i: usize) -> &Decoded {
        let b = i / self.h.block;
        self.blocks[b].get_or_init(|| {
            let mut d = Decoded::default();
            if !self.decode_into(b, &mut d) {
                self.failed.set(true);
                let m = self.block_end(b) - b * self.h.block;
                d.rows = vec![0; m];
                d.tf = vec![1; m];
                d.dl = vec![1; m];
            }
            d
        })
    }

    /// How many of the list's rows are in `sorted` (ascending, each once).
    /// Only the rows of blocks whose span holds one of them are decoded,
    /// and groups that hold none of those blocks are not read.
    pub(crate) fn count_in(&self, sorted: &[u32]) -> usize {
        let mut n = 0;
        let mut rows = Vec::new();
        for b in 0..self.h.last.len() {
            let lo = sorted.partition_point(|&r| r < self.h.base[b]);
            let hi = sorted.partition_point(|&r| r <= self.h.last[b]);
            if lo == hi {
                continue;
            }
            if self.rows_into(b, &mut rows).is_none() {
                self.failed.set(true);
                return n;
            }
            let (mut i, mut j) = (0, lo);
            while i < rows.len() && j < hi {
                match rows[i].cmp(&sorted[j]) {
                    std::cmp::Ordering::Less => i += 1,
                    std::cmp::Ordering::Greater => j += 1,
                    std::cmp::Ordering::Equal => {
                        n += 1;
                        i += 1;
                        j += 1;
                    }
                }
            }
        }
        n
    }

    /// Every posting `(row, tf, dl)`, every block decoded once.
    pub(crate) fn for_each(&self, mut f: impl FnMut(u32, u32, u32)) {
        let mut d = Decoded::default();
        for b in 0..self.h.last.len() {
            if !self.decode_into(b, &mut d) {
                self.failed.set(true);
                return;
            }
            for i in 0..d.rows.len() {
                f(d.rows[i], d.tf[i], d.dl[i]);
            }
        }
    }
}

impl List for BlockList<'_> {
    type Key = u32;
    fn len(&self) -> usize {
        self.h.df
    }
    fn key(&self, i: usize) -> u32 {
        let b = i / self.h.block;
        // A block's last row is in its skip entry.
        if i + 1 == self.block_end(b) {
            return self.h.last[b];
        }
        self.block(i).rows[i % self.h.block]
    }
    fn tf_dl(&self, i: usize) -> (u32, u32) {
        let d = self.block(i);
        let j = i % self.h.block;
        (d.tf[j], d.dl[j])
    }
    fn seek(&self, lo: usize, target: u32) -> usize {
        let n = self.h.df;
        if lo >= n {
            return lo;
        }
        let b0 = lo / self.h.block;
        // The first block from b0 whose last row reaches target.
        let b = if self.h.last[b0] >= target {
            b0
        } else {
            let rest = &self.h.last[b0 + 1..];
            let at = rest.partition_point(|&l| l < target);
            if at == rest.len() {
                return n;
            }
            b0 + 1 + at
        };
        let from = if b == b0 { lo } else { b * self.h.block };
        if target <= self.h.base[b] {
            return from;
        }
        let end = self.block_end(b);
        if end - 1 == from {
            return from;
        }
        let start = b * self.h.block;
        let rows = &self.block(from).rows[from - start..end - start];
        from + rows.partition_point(|&r| r < target)
    }
}

/// The view's keys in row order, `per` to a content (front-coded), with
/// a head (rows and `per`) and each content's first key: a query reads the
/// head and only the contents its rows are in; an update finds a key's
/// row from the first keys.
pub(crate) struct RowMap {
    pub head: Vec<u8>,
    pub firsts: Vec<u8>,
    pub groups: Vec<Vec<u8>>,
}

pub(crate) fn encode_rows(keys: &[&str], per: usize) -> RowMap {
    let per = per.max(1);
    let mut head = Vec::new();
    put_varint(&mut head, keys.len());
    put_varint(&mut head, per);
    let mut firsts = Vec::new();
    let mut groups = Vec::new();
    for chunk in keys.chunks(per) {
        put_varint(&mut firsts, chunk[0].len());
        firsts.extend_from_slice(chunk[0].as_bytes());
        let mut g = Vec::new();
        let mut prev: &[u8] = b"";
        for k in chunk {
            let k = k.as_bytes();
            let shared = prev.iter().zip(k).take_while(|(a, b)| a == b).count();
            put_varint(&mut g, shared);
            put_varint(&mut g, k.len() - shared);
            g.extend_from_slice(&k[shared..]);
            prev = k;
        }
        groups.push(g);
    }
    RowMap {
        head,
        firsts,
        groups,
    }
}

/// The row map's head: rows, and keys to a content.
pub(crate) fn decode_head(mut b: &[u8]) -> Option<(usize, usize)> {
    let rows = varint(&mut b)?;
    Some((rows, varint(&mut b)?.max(1)))
}

/// Each row map content's first key.
pub(crate) fn decode_firsts(mut b: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let len = varint(&mut b)?;
        out.push(String::from_utf8(b.get(..len)?.to_vec()).ok()?);
        b = &b[len..];
    }
    Some(out)
}

/// The content of the row map that would hold `key`, if any.
pub(crate) fn group_of(firsts: &[String], key: &str) -> Option<usize> {
    firsts.partition_point(|f| f.as_str() <= key).checked_sub(1)
}

/// The keys at `at` (sorted, distinct) in a row map content, in order:
/// keys are front-coded, so this reads up to the last of them, keeping
/// one key's bytes at a time.
pub(crate) fn keys_at(mut b: &[u8], at: &[usize]) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(at.len());
    let mut cur: Vec<u8> = Vec::new();
    let mut want = at.iter().peekable();
    let mut i = 0usize;
    while let Some(&&w) = want.peek() {
        let shared = varint(&mut b)?;
        let n = varint(&mut b)?;
        if shared > cur.len() {
            return None;
        }
        cur.truncate(shared);
        cur.extend_from_slice(b.get(..n)?);
        b = &b[n..];
        if i == w {
            out.push(String::from_utf8(cur.clone()).ok()?);
            want.next();
        }
        i += 1;
    }
    Some(out)
}

/// Where `key` is in a row map content, if it is there.
pub(crate) fn index_of(mut b: &[u8], key: &str) -> Option<usize> {
    let key = key.as_bytes();
    let mut cur: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while !b.is_empty() {
        let shared = varint(&mut b)?;
        let n = varint(&mut b)?;
        if shared > cur.len() {
            return None;
        }
        cur.truncate(shared);
        cur.extend_from_slice(b.get(..n)?);
        b = &b[n..];
        match cur.as_slice().cmp(key) {
            std::cmp::Ordering::Equal => return Some(i),
            std::cmp::Ordering::Greater => return None,
            std::cmp::Ordering::Less => i += 1,
        }
    }
    None
}

/// Values to a content of a row-numbering map, for a row map of `keys`
/// keys a content (E538): a value takes a few bytes where a key takes
/// tens, so a map content holds 16 row-map contents' rows, and the k rows
/// of a query read a few of them, not one each.
pub(crate) fn map_per(keys: usize) -> usize {
    keys.max(1).saturating_mul(16)
}

/// Bits each value of a row-numbering map takes, for `rows` rows.
pub(crate) fn map_width(rows: usize) -> u8 {
    width(rows.saturating_sub(1) as u32)
}

/// `vals` (each below `rows`) bitpacked, `per` to a content (E538).
pub(crate) fn encode_map(vals: &[u32], per: usize, rows: usize) -> Vec<Vec<u8>> {
    let w = map_width(rows);
    vals.chunks(per.max(1))
        .map(|c| {
            let mut out = Vec::with_capacity(packed_len(c.len(), w));
            pack(c, w, &mut out);
            out
        })
        .collect()
}

/// Content `g` of a map of `rows` values, `per` to a content, unpacked.
pub(crate) fn decode_map(b: &[u8], g: usize, per: usize, rows: usize) -> Option<Vec<u32>> {
    let per = per.max(1);
    let n = rows.checked_sub(g * per)?.min(per);
    let w = map_width(rows);
    if b.len() != packed_len(n, w) {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    unpack(b, n, w, &mut out)?;
    out.iter().all(|&v| (v as usize) < rows).then_some(out)
}

/// Sorted row numbers as gaps.
pub(crate) fn encode_marked(rows: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = 0u32;
    for (i, &r) in rows.iter().enumerate() {
        put_varint(&mut out, (if i == 0 { r } else { r - prev - 1 }) as usize);
        prev = r;
    }
    out
}

pub(crate) fn decode_marked(mut b: &[u8]) -> Option<Vec<u32>> {
    let mut out: Vec<u32> = Vec::new();
    while !b.is_empty() {
        let g = varint(&mut b)? as u32;
        out.push(match out.last() {
            None => g,
            Some(&p) => p.checked_add(g)?.checked_add(1)?,
        });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bm25::prune::gallop;

    #[test]
    fn bits_round_trip() {
        for w in 0..=32u8 {
            let max = if w == 32 { u32::MAX } else { (1u32 << w) - 1 };
            let vals: Vec<u32> = (0..77u32)
                .map(|i| max.wrapping_sub(i * 7919) & max)
                .collect();
            let mut b = Vec::new();
            pack(&vals, w, &mut b);
            assert_eq!(b.len(), packed_len(vals.len(), w));
            let mut out = Vec::new();
            unpack(&b, vals.len(), w, &mut out).unwrap();
            assert_eq!(out, vals, "{w}");
        }
    }

    #[test]
    fn a_list_reads_back_and_seeks_as_records() {
        let mut post = Vec::new();
        let mut row = 3u32;
        for i in 0..1000u32 {
            row += 1 + (i * 37 % 11) + if i % 300 == 0 { 5000 } else { 0 };
            post.push((row, 1 + i % 5, 10 + i % 300));
        }
        for (group_bytes, gaps) in [1 << 20, 64, 200]
            .into_iter()
            .flat_map(|g| [(g, Gaps::Packed), (g, Gaps::Patched)])
        {
            let b = Blocks {
                block: 16,
                group_bytes,
                keys: 4,
                order: Order::Keys,
                gaps,
            };
            let e = encode_term(&post, &b);
            let h = Header::decode(&e.header).unwrap();
            assert_eq!(h.groups(), e.groups.len());
            let groups = e.groups.clone();
            for (g, id) in groups.iter().zip(&h.ids) {
                assert_eq!(Id::of_content(g), *id);
            }
            let load = move |id: &Id| groups.iter().find(|g| Id::of_content(g) == *id).cloned();
            let failed = Cell::new(false);
            let l = BlockList::new(&h, &load, &failed);
            for target in [0, 4, 5, 6, 100, 5004, 5005, 30000, row, row + 1] {
                for lo in [0, 15, 16, 17, 500, 999] {
                    let want = gallop(&Rows(&post), lo, target);
                    assert_eq!(l.seek(lo, target), want, "{lo} {target}");
                }
            }
            for (i, p) in post.iter().enumerate() {
                assert_eq!((l.key(i), l.tf_dl(i)), (p.0, (p.1, p.2)));
            }
            assert!(!failed.get());
        }
    }

    /// Patched gaps (E539): a block with a few wide gaps is packed
    /// narrower and reads back the same; one without is packed as before.
    #[test]
    fn patched_gaps_read_back_smaller() {
        let mut post = Vec::new();
        let mut row = 0u32;
        for i in 0..1000u32 {
            // Small gaps, and every 40th a jump of up to 2^20.
            row += 1
                + i % 3
                + if i % 40 == 7 {
                    (i * 7919) % (1 << 20)
                } else {
                    0
                };
            post.push((row, 1 + i % 4, 50 + i % 9));
        }
        let packed = Blocks {
            block: 128,
            ..Blocks::default()
        };
        let patched = Blocks {
            gaps: Gaps::Patched,
            ..packed
        };
        let (a, b) = (encode_term(&post, &packed), encode_term(&post, &patched));
        assert!(a.groups.is_empty() && b.groups.is_empty());
        assert!(
            b.header.len() * 10 < a.header.len() * 7,
            "{} {}",
            b.header.len(),
            a.header.len()
        );
        let h = Header::decode(&b.header).unwrap();
        assert!(h.patch.iter().all(|&(e, _)| (1..=4).contains(&e)));
        let load = |_: &Id| None;
        let failed = Cell::new(false);
        let l = BlockList::new(&h, &load, &failed);
        let mut back = Vec::new();
        l.for_each(|r, tf, dl| back.push((r, tf, dl)));
        assert_eq!(back, post);
        assert_eq!(l.count_in(&[post[7].0, post[300].0, post[999].0]), 3);
        assert!(!failed.get());
        // Even gaps: no block is smaller patched, so the bytes are packed's.
        let even: Vec<_> = (0..500u32).map(|i| (i * 3, 1, 9)).collect();
        assert_eq!(
            encode_term(&even, &patched).header,
            encode_term(&even, &packed).header
        );
    }

    /// A patched skip entry whose count or widths cannot be is refused.
    #[test]
    fn bad_patches_are_refused() {
        let post: Vec<_> = (0..20u32)
            .map(|i| (i * 2 + if i >= 9 { 100_000 } else { 0 }, 1, 9))
            .collect();
        let b = Blocks {
            block: 20,
            gaps: Gaps::Patched,
            ..Blocks::default()
        };
        let e = encode_term(&post, &b);
        let h = Header::decode(&e.header).unwrap();
        assert_eq!(h.patch, [(1, 16)]);
        // Gap width 1 patched, tf 0 bits (every tf 1), lengths 4 bits.
        let at = e
            .header
            .windows(3)
            .position(|w| w == [1 | PATCHED, 0, 4])
            .unwrap();
        // The entry reads: gap width | PATCHED, tf, length widths, the
        // count (a varint), the high bits' width.
        assert_eq!(&e.header[at + 3..at + 5], &[1, 16]);
        for (off, v) in [(3, 0), (3, 21), (4, 0), (4, 33 - (e.header[at] & !PATCHED))] {
            let mut bad = e.header.clone();
            bad[at + off] = v;
            assert!(Header::decode(&bad).is_none(), "{off} {v}");
        }
    }

    #[test]
    fn row_map_and_marks_round_trip() {
        let keys: Vec<String> = (0..1001).map(|i| format!("doc/{i:05}")).collect();
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let m = encode_rows(&refs, 64);
        assert_eq!(decode_head(&m.head), Some((1001, 64)));
        let firsts = decode_firsts(&m.firsts).unwrap();
        assert_eq!(m.groups.len(), 1001usize.div_ceil(64));
        for (i, k) in keys.iter().enumerate() {
            let g = group_of(&firsts, k).unwrap();
            assert_eq!(g, i / 64);
            assert_eq!(
                keys_at(&m.groups[g], &[i % 64]).unwrap(),
                std::slice::from_ref(k)
            );
            assert_eq!(index_of(&m.groups[g], k), Some(i % 64));
        }
        assert_eq!(index_of(&m.groups[0], "doc/00000x"), None);
        assert_eq!(
            keys_at(&m.groups[1], &[0, 5, 63]).unwrap(),
            [&keys[64], &keys[69], &keys[127]].map(String::clone)
        );
        assert_eq!(group_of(&firsts, "a"), None);
        let marks = vec![0, 1, 5, 6, 1000, u32::MAX];
        assert_eq!(decode_marked(&encode_marked(&marks)).unwrap(), marks);
    }

    #[test]
    fn maps_round_trip() {
        for rows in [1usize, 2, 7, 1000, 1025] {
            let vals: Vec<u32> = (0..rows as u32).rev().collect();
            for per in [1usize, 3, 64, 5000] {
                let m = encode_map(&vals, per, rows);
                assert_eq!(m.len(), rows.div_ceil(per));
                let back: Vec<u32> = m
                    .iter()
                    .enumerate()
                    .flat_map(|(g, b)| decode_map(b, g, per, rows).unwrap())
                    .collect();
                assert_eq!(back, vals, "{rows} {per}");
            }
        }
        // A value past the rows, or bytes of the wrong length, is refused.
        // (6 rows and 5 both pack 3 bits a value, so only the 5 tells.)
        let m = encode_map(&[0, 1, 2, 5], 4, 6);
        assert!(decode_map(&m[0], 0, 4, 6).is_some());
        assert_eq!(decode_map(&m[0], 0, 4, 5), None);
        assert_eq!(decode_map(&m[0], 1, 4, 6), None);
    }
}
