//! E456: graph and tree chunks stored under their own id, without a
//! pointer object (opt-in, `Repo::direct_chunks`, with `object_contexts`).
//!
//! By default a tree or graph chunk is stored as `g 2 content[32]` (a
//! pointer) and its canonical encoding as a content of its own, which E448
//! may store as "Q" (a zstd frame against a related content: "Q", a 32-byte
//! base id, the frame). A changed chunk so writes two objects and two
//! 32-byte ids, about 67 B before the frame, and a changed parent chunk
//! holds a new 32-byte id for every child that changed. With this option a
//! chunk version is stored as one object, under the chunk's own id, in one
//! of two forms:
//!
//!   - whole: the object form every object may have (`dict.rs`: canonical,
//!     or `g 0 zstd(rest)`, `g 1 dict zstd(rest)`, `g 3 rest`);
//!   - a frame: `lower(tag) mode base frame`, where `mode & 0x3f` is
//!     `DIRECT_FRAME`, `base` names a stored chunk by its whole id or, with
//!     `SHORT_BASE` in the mode, by its first 8 bytes, and the frame is
//!     zstd's (`zstd_frame`) with the base's canonical encoding as its
//!     context. With `ABBREVIATED` in the mode (parent graph chunks only)
//!     the frame holds `short_children` of the chunk (each child id cut to
//!     8 bytes), and its context is `short_children` of the base, so an
//!     unchanged child costs nothing and a changed one 8 bytes, not 32.
//!
//! Bases decode alone: a base is a tree or graph chunk stored whole and
//! not abbreviated (its decoding needs at most the dictionary), so a read
//! decodes one frame and one base, never a chain. Short references are
//! written only when unique in the store at the time, and resolved on read
//! by trying every stored id with the prefix and keeping only the output
//! that hashes to the chunk's id, so a later collision costs a retry,
//! never exactness. Every reader goes through `decode_object`, so graph
//! reads, the graph cache, the fast net read, diffs, history and fsck read
//! both forms; gc keeps a frame's base (`needs` names its prefix), and
//! repack leaves frames and their bases as they are.
//!
//! The planner: a chunk whose content is already stored keeps the pointer
//! form (34 B, the cheapest); otherwise the frame competes with the whole
//! form on the planner's score (bytes plus `read_weight` times decode
//! work), as E448's frames compete with the plain encoding. Slices and
//! templates are not searched in this form (chunks stored so are not in
//! the content seed index): bases come from an index of the chunks stored
//! whole (`chunk_index`). Without `object_contexts` the option does
//! nothing.

use std::collections::HashSet;

use crate::dict::{ABBREVIATED, RAW, object_tag, unzstd_frame_exact, zstd_frame};
use crate::matcher::{self, Index};
use crate::object::{Graph, SHORT_CHILD, parse_short_children, short_children};
use crate::{Error, Id, Object, Repo, Store};

/// Which parts of E456's chunk form are on (`Repo::direct_chunks`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectChunks {
    /// A chunk version is stored under its own id, whole or as a frame
    /// against a chunk stored whole: no pointer object, no content of its
    /// own. Takes effect only with `object_contexts`.
    pub on: bool,
    /// A frame names its base by an 8-byte id prefix (when unique).
    pub short_base: bool,
    /// A parent chunk's frame holds its children's ids as 8-byte prefixes
    /// (when unique), against its base in the same form.
    pub short_children: bool,
}

impl DirectChunks {
    /// The default: chunks stored as a pointer and a content.
    pub const OFF: DirectChunks = DirectChunks {
        on: false,
        short_base: false,
        short_children: false,
    };
    /// Every part on.
    pub const ALL: DirectChunks = DirectChunks {
        on: true,
        short_base: true,
        short_children: true,
    };
}

/// Mode (low bits) of a chunk stored as a frame.
pub(crate) const DIRECT_FRAME: u8 = 4;
/// Mode flag: the base is named by its first `SHORT_REF` bytes.
pub(crate) const SHORT_BASE: u8 = 0x40;
/// Bytes of a short base reference.
pub(crate) const SHORT_REF: usize = 8;
/// Related chunks tried as a base, most related first (as E448).
const BASES: usize = 3;
/// Chunks shorter than this are never framed (as E448).
const FRAME_MIN: usize = 256;
/// Bound on candidate combinations tried when short ids became ambiguous.
const MAX_TRIES: usize = 1 << 12;

/// True if `encoded` is a chunk stored as a frame (E456).
pub(crate) fn is_direct_frame(encoded: &[u8]) -> bool {
    matches!(encoded, [b't' | b'g', m, ..] if m & !(ABBREVIATED | SHORT_BASE) == DIRECT_FRAME)
}

/// The base reference (whole id or prefix) of a chunk stored as a frame.
pub(crate) fn direct_base_ref(encoded: &[u8]) -> Option<&[u8]> {
    if !is_direct_frame(encoded) {
        return None;
    }
    let n = match encoded[1] & SHORT_BASE {
        0 => 32,
        _ => SHORT_REF,
    };
    encoded.get(2..2 + n)
}

/// True if `encoded` is a tree or graph chunk stored whole and not
/// abbreviated: what a frame may be framed against (it decodes alone).
pub(crate) fn is_base_form(encoded: &[u8]) -> bool {
    match encoded {
        [b'T' | b'G', ..] => object_tag(encoded).is_some(),
        [b't' | b'g', m, ..] => matches!(*m, 0 | 1 | RAW),
        _ => false,
    }
}

impl<S: Store> Repo<S> {
    /// The stored form of a new tree or graph chunk `canonical` under this
    /// option, and whether it may serve as a base; `None` for the pointer
    /// form (the option off, or the content already stored).
    pub(crate) fn direct_chunk(
        &mut self,
        canonical: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>, Error> {
        if !(self.direct_chunks.on && self.object_contexts) {
            return Ok(None);
        }
        if self.has_content(&Id::of_content(canonical))? {
            return Ok(None);
        }
        // The smallest whole form, as the default form stores a chunk's
        // content (`encode_plain`: by bytes alone). A chunk that may be
        // framed against must decode alone, so its ids are not abbreviated;
        // one too short to be framed keeps E006's abbreviated tree form.
        let base_sized = canonical.len() >= FRAME_MIN;
        let whole = self.encode_object_with(canonical, 0.0, !base_sized);
        let plain = whole.len() as f64;
        if !self.plain_hot_writes
            && canonical.len() >= FRAME_MIN
            && self.read_weight * (canonical.len() as f64) < plain
            && let Some((frame, score)) = self.direct_frame(canonical)?
            && score < plain
        {
            return Ok(Some((frame, false)));
        }
        let base = is_base_form(&whole);
        Ok(Some((whole, base)))
    }

    /// The best frame of `canonical` against a chunk stored whole, with
    /// its planner score.
    fn direct_frame(&mut self, canonical: &[u8]) -> Result<Option<(Vec<u8>, f64)>, Error> {
        self.ensure_chunk_index()?;
        let (near, _) = matcher::neighbors(canonical, self.chunk_index.as_ref().unwrap(), BASES);
        let tag = canonical[0];
        // The short form only when every child's prefix names it alone.
        let short = match self.direct_chunks.short_children && tag == b'G' {
            true => match short_children(canonical) {
                Some(s) if self.children_unique(canonical)? => Some(s),
                _ => None,
            },
            false => None,
        };
        let mut best: Option<(Vec<u8>, f64)> = None;
        for (base, _) in near {
            let Ok(context) = self.direct_base(&base) else {
                continue;
            };
            let work = (canonical.len() + context.len()) as f64;
            if self.read_weight * work >= best.as_ref().map_or(f64::MAX, |b| b.1) {
                continue;
            }
            let (body, context, flag) = match (&short, short_children(&context)) {
                (Some(s), Some(c)) => (s.as_slice(), c, ABBREVIATED),
                _ => (canonical, context, 0),
            };
            let Some(z) = zstd_frame(body, &context, self.level) else {
                continue;
            };
            let prefix = &base.as_bytes()[..SHORT_REF];
            let (flag, reference) = match self.direct_chunks.short_base
                && self.store.ids_with_prefix(prefix)? == [base]
            {
                true => (flag | SHORT_BASE, prefix),
                false => (flag, &base.as_bytes()[..]),
            };
            let q = [
                &[tag.to_ascii_lowercase(), DIRECT_FRAME | flag][..],
                reference,
                &z,
            ]
            .concat();
            let score = q.len() as f64 + self.read_weight * work;
            if best.as_ref().is_none_or(|b| score < b.1) {
                best = Some((q, score));
            }
        }
        Ok(best)
    }

    /// True if each child id of parent chunk `canonical` is the only
    /// stored id with its `SHORT_CHILD`-byte prefix.
    fn children_unique(&self, canonical: &[u8]) -> Result<bool, Error> {
        let Ok(Object::Graph(Graph::Children(_, children))) = Object::decode(canonical) else {
            return Ok(false);
        };
        for (_, id) in &children {
            if self.store.ids_with_prefix(&id.as_bytes()[..SHORT_CHILD])? != [*id] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The canonical encoding of `base`, a chunk stored whole and not
    /// abbreviated, verified against its id.
    pub(crate) fn direct_base(&self, base: &Id) -> Result<Vec<u8>, Error> {
        let stored = self.store.read(base)?;
        if !is_base_form(&stored) {
            return Err(Error::Corrupt(*base));
        }
        let canonical = self.decode_object(base, stored)?;
        match Id::of(&canonical) == *base {
            true => Ok(canonical),
            false => Err(Error::Corrupt(*base)),
        }
    }

    /// The canonical encoding of chunk `id` stored as a frame (`encoded`).
    /// Strict: anything but a frame of the form written here, decoding to
    /// a chunk of the stored tag, is refused. When only one reading is
    /// possible (a unique base and unique children), the caller's check of
    /// the result against `id` is the only one, as for every object;
    /// otherwise the reading that hashes to `id` is kept.
    pub(crate) fn read_direct_frame(&self, id: &Id, encoded: &[u8]) -> Result<Vec<u8>, Error> {
        let bad = || Error::Corrupt(*id);
        let reference = direct_base_ref(encoded).ok_or_else(bad)?;
        let frame = &encoded[2 + reference.len()..];
        if frame.is_empty() {
            return Err(bad());
        }
        let (tag, mode) = (encoded[0].to_ascii_uppercase(), encoded[1]);
        let short = mode & ABBREVIATED != 0;
        if short && tag != b'G' {
            return Err(bad());
        }
        let bases = match reference.len() {
            32 => vec![Id::from_bytes(reference.try_into().map_err(|_| bad())?)],
            _ => self.store.ids_with_prefix(reference)?,
        };
        let only = bases.len() == 1;
        for base in bases {
            let Ok(context) = self.direct_base(&base) else {
                continue;
            };
            let context = match short {
                true => match short_children(&context) {
                    Some(c) => c,
                    None => continue,
                },
                false => context,
            };
            let Some(out) = unzstd_frame_exact(frame, &context) else {
                continue;
            };
            let canonical = match short {
                true => match self.expand_children(id, &out, only) {
                    Ok(c) => c,
                    Err(_) => continue,
                },
                false => out,
            };
            if canonical.first() != Some(&tag) {
                continue;
            }
            if only || Id::of(&canonical) == *id {
                return Ok(canonical);
            }
        }
        Err(bad())
    }

    /// The canonical parent chunk `id` from its `short_children` form.
    /// With `trust_one` and every prefix naming one stored id, the result
    /// is left to the caller's check; otherwise each combination is tried
    /// against `id`.
    fn expand_children(&self, id: &Id, short: &[u8], trust_one: bool) -> Result<Vec<u8>, Error> {
        let bad = || Error::Corrupt(*id);
        let (level, children) = parse_short_children(short).ok_or_else(bad)?;
        let mut candidates = Vec::with_capacity(children.len());
        for (_, key) in &children {
            let ids = self.store.ids_with_prefix(key)?;
            if ids.is_empty() {
                return Err(bad());
            }
            candidates.push(ids);
        }
        let tries: usize = candidates
            .iter()
            .map(Vec::len)
            .try_fold(1usize, |a, n| a.checked_mul(n))
            .unwrap_or(usize::MAX);
        let mut pick = vec![0; candidates.len()];
        for _ in 0..tries.min(MAX_TRIES) {
            let chosen = (children.iter().zip(candidates.iter().zip(&pick)))
                .map(|((label, _), (c, &p))| (label.clone(), c[p]))
                .collect();
            let canonical = Object::Graph(Graph::Children(level, chosen)).encode();
            if (trust_one && tries == 1) || Id::of(&canonical) == *id {
                return Ok(canonical);
            }
            for (p, c) in pick.iter_mut().zip(&candidates) {
                *p += 1;
                if *p < c.len() {
                    break;
                }
                *p = 0;
            }
        }
        Err(bad())
    }

    /// Build the index of chunks stored whole, the bases frames are
    /// planned against, if not built: every such chunk in the store, or
    /// with a `seed_scope`, those its roots reach.
    pub(crate) fn ensure_chunk_index(&mut self) -> Result<(), Error> {
        if self.chunk_index.is_some() {
            return Ok(());
        }
        let mut ids: Vec<Id> = match &self.seed_scope {
            None => self.store.ids()?,
            Some(roots) => self
                .reachable_from(roots.clone(), &HashSet::new())?
                .0
                .into_iter()
                .collect(),
        };
        ids.sort();
        let mut index = Index::default();
        for id in ids {
            let Ok(head) = self.store.read_head(&id, 2) else {
                continue;
            };
            if !is_base_form(&head) || !matches!(object_tag(&head), Some(b'T' | b'G')) {
                continue;
            }
            if let Ok(canonical) = self.direct_base(&id) {
                index.add(id, &canonical);
            }
        }
        self.chunk_index = Some(index);
        Ok(())
    }

    /// Note chunk `id`, just stored whole, as a base for later frames.
    pub(crate) fn chunk_index_add(&mut self, id: Id, canonical: &[u8]) {
        if let Some(index) = &mut self.chunk_index {
            index.add(id, canonical);
        }
    }

    /// Chunks stored as frames, and every stored chunk one of them may be
    /// framed against: what repack must leave as it is (E456).
    pub(crate) fn direct_pinned(&self) -> Result<HashSet<Id>, Error> {
        let mut out = HashSet::new();
        let mut prefixes: Vec<Vec<u8>> = Vec::new();
        for id in self.store.ids()? {
            let head = self.store.read_head(&id, 2 + 32)?;
            if let Some(r) = direct_base_ref(&head) {
                out.insert(id);
                prefixes.push(r.to_vec());
            }
        }
        for p in prefixes {
            out.extend(self.store.ids_with_prefix(&p)?);
        }
        Ok(out)
    }
}
