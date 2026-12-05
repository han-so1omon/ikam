//! Plain storage encodings, including a shared zstd dictionary.
//!
//! Stored bytes are encoded as the smallest of:
//!   "B" bytes | "Z" zstd(bytes) | "Y" dict[4] zstd_with_dict(bytes)
//!   | "W" crc32[4] bytes   (stored as is with its own check, only from repack)
//!   | "S" group[8] start:varint len:varint   (bytes of a group, see `group.rs`)
//!   | "X" .lzma(bytes) | "R" brotli(bytes) | "P" ppmd(bytes)   (only from repack, see `codec.rs`)
//!   | "K" dict[4] block count { frame_len } frames   (a group in blocks, only from repack)
//!   | "Q" ref[32] zstd_with(ref's bytes)   (related content as the frame's
//!     context, only from repack; the ref is never "Q", "M" or "S", so
//!     decoding never chains beyond one step)
//!   | "F" ref[32] width[1] zstd(planes_width(bytes XOR ref's bytes))
//!     (E463, float content as the XOR with an earlier version of itself,
//!     cut into byte planes of `width` bytes; only from repack with
//!     `Repo::float_deltas`; refs as for "Q")
//!   | "M" ref[32] ref[32] zstd_with(both refs' bytes, in order)   (two
//!     complementary contexts, E084: one shaped like the content, one
//!     holding its words in another format; refs as for "Q")
//! Identity is always over the uncompressed bytes, so the choice never
//! changes an id. The dictionary is ordinary content, named by the ref
//! `meta/zstd-dict`. Exact reuse (slices, templates) and this statistical
//! reuse are complementary: many small files otherwise each pay for zstd
//! learning their shared vocabulary from scratch. A dictionary itself is
//! always stored as "B" or "Z", so decoding never chains.
//!
//! A dictionary is named by the first `DICT_REF_LEN` bytes of its id, not
//! all 32: most stored encodings are small, so a full id per encoding is a
//! large share of the store. A prefix can name several stored objects;
//! decoding tries each and accepts only output that hashes to the expected
//! id, so exactness never depends on the prefix being unique. Frames omit
//! zstd's own dictionary id for the same reason.
//!
//! Objects (trees, commits, derivations, claims) are stored the same way,
//! keeping their kind visible in the first byte:
//!   canonical | lower(tag) 0 zstd(rest) | lower(tag) 1 dict[4] zstd_with_dict(rest)
//!   | lower(tag) 3 rest
//! (a tree's rest may have abbreviated ids: mode | 0x80, see `abbrev.rs`)
//! where rest is the canonical encoding after its tag. Their ids stay
//! `BLAKE3(canonical)`. Records repeat the same content ids across objects,
//! which only a shared dictionary can exploit.
//!
//! A tree or graph chunk may also be stored as `t 2 content[32]` (`g 2`):
//! its canonical encoding is that content, stored like any other (sliced
//! against earlier versions, templated, re-planned by repack), so successive
//! versions share bytes. Only these: derivation records must stay readable
//! without the ledger they make up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use zstd::zstd_safe::DDict;

use crate::group::{put_varint, varint};
use crate::{Error, Id, Repo, Store, codec};

pub(crate) const DICT_REF: &str = "meta/zstd-dict";
/// Mode-byte flag: a tree body with abbreviated ids (see `abbrev.rs`).
pub(crate) const ABBREVIATED: u8 = 0x80;
/// Mode: an uncompressed body (only worth it abbreviated).
pub(crate) const RAW: u8 = 3;
/// Bytes of a dictionary's id stored in each encoding that uses it.
pub(crate) const DICT_REF_LEN: usize = 4;

/// How much of a stored encoding says what it is and what it needs: its
/// tag and mode, a dictionary or group reference, or the two context ids of
/// an "M" encoding (`needs`, `object_tag`). A projection that needs only
/// these reads this many bytes of each object (E135); 256 so that most
/// derivation records arrive whole in the same read.
pub(crate) const HEAD_LEN: usize = 256;
const _: () = assert!(
    HEAD_LEN > 2 * 32 && HEAD_LEN >= 2 + DICT_REF_LEN && HEAD_LEN > crate::group::GROUP_REF_LEN
);
type DictRef = [u8; DICT_REF_LEN];

/// True for any plain encoding of content bytes.
pub(crate) fn is_plain(encoded: &[u8]) -> bool {
    matches!(
        encoded.first(),
        Some(b'B' | b'W' | b'Z' | b'Y' | b'X' | b'R' | b'P' | b'K' | b'S' | b'Q' | b'M' | b'V')
    ) || encoded.first() == Some(&b'F')
}

/// `bytes` stored as is with a CRC-32: "W" crc32_le[4] bytes (E074). A read
/// checks the CRC instead of hashing the bytes against their id: it catches
/// damaged storage for about the cost of a copy, where BLAKE3 costs 10-20x
/// more. It does not catch bytes swapped on purpose (fsck still hashes them
/// all); what binds the bytes to their id is that repack verified them
/// before writing the encoding.
pub(crate) fn checked_raw(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 5);
    out.push(b'W');
    out.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// The bytes of a "W" body, if its CRC matches.
fn unchecked_raw(body: &[u8]) -> Option<&[u8]> {
    let (crc, bytes) = body.split_at_checked(4)?;
    (crc32fast::hash(bytes).to_le_bytes() == crc).then_some(bytes)
}

/// True if `decode_plain` already verified the output of `encoded`, so a
/// read need not hash it again (E075: reads of these hashed it twice). "W"
/// checks its CRC (E074); the others check the bytes against the id while
/// decoding (to pick among dictionaries or bases, or a group member's own
/// id). Only "B", "Z" and "V" come back unverified.
pub(crate) fn self_verified(encoded: &[u8]) -> bool {
    matches!(
        encoded.first(),
        Some(b'W' | b'Y' | b'X' | b'R' | b'P' | b'Q' | b'M' | b'K' | b'S' | b'F')
    )
}

/// The id prefixes of the stored contents an encoding cannot be decoded
/// without (its dictionary, group or contexts). gc keeps every object a
/// prefix names.
pub(crate) fn needs(encoded: &[u8]) -> Vec<&[u8]> {
    match encoded {
        [b'S', group @ ..] => group
            .get(..crate::group::GROUP_REF_LEN)
            .into_iter()
            .collect(),
        [b'Q' | b'M' | b'F', ..] => contexts(encoded),
        // E456: a chunk stored as a frame needs its base.
        [b't' | b'g', ..] if crate::chunk_refs::is_direct_frame(encoded) => {
            crate::chunk_refs::direct_base_ref(encoded)
                .into_iter()
                .collect()
        }
        _ => dict_of(encoded)
            .map(|_| {
                let at = if matches!(encoded[0], b'Y' | b'K') {
                    1
                } else {
                    2
                };
                &encoded[at..at + DICT_REF_LEN]
            })
            .into_iter()
            .collect(),
    }
}

/// The context ids of a "Q" or "F" (one) or "M" (two) encoding.
pub(crate) fn contexts(encoded: &[u8]) -> Vec<&[u8]> {
    let n = match encoded.first() {
        Some(b'Q' | b'F') => 1,
        Some(b'M') => 2,
        _ => 0,
    };
    (0..n)
        .filter_map(|i| encoded.get(1 + 32 * i..1 + 32 * (i + 1)))
        .collect()
}

/// The kind of a stored object ("T", "C", "D" or "L"), however it is
/// encoded; `None` for content.
pub(crate) fn object_tag(encoded: &[u8]) -> Option<u8> {
    let tag = encoded.first()?.to_ascii_uppercase();
    (!is_plain(encoded) && b"TCDLGEH".contains(&tag)).then_some(tag)
}

/// The dictionary reference (an id prefix) a stored encoding needs, if any.
pub(crate) fn dict_of(encoded: &[u8]) -> Option<DictRef> {
    let at = match encoded {
        [b'Y' | b'K', ..] => 1,
        [t, m, ..] if t.is_ascii_lowercase() && m & !ABBREVIATED == 1 => 2,
        _ => return None,
    };
    encoded.get(at..at + DICT_REF_LEN)?.try_into().ok()
}

/// The content holding a tree's or graph chunk's canonical encoding, if it
/// is stored so.
pub(crate) fn tree_content(encoded: &[u8]) -> Option<Id> {
    match encoded {
        [b't' | b'g', 2, id @ ..] => Some(Id::from_bytes(id.try_into().ok()?)),
        _ => None,
    }
}

/// True if `id` is one of the ids an id prefix may name.
/// What stored encodings name as a group, context or dictionary, by
/// prefix (E129): `Repo::is_needed` without reading every stored object.
/// Built from one pass over the store on first use, kept current by every
/// write and replace through `Repo`, dropped with the other projections.
/// A superset at worst: entries of deleted encodings stay until the next
/// reset, so a stale entry keeps bytes and never loses them.
#[derive(Default)]
pub(crate) struct Needed {
    by_len: std::collections::HashMap<usize, std::collections::HashSet<Vec<u8>>>,
}

impl Needed {
    pub(crate) fn add(&mut self, encoded: &[u8]) {
        for p in needs(encoded) {
            self.by_len.entry(p.len()).or_default().insert(p.to_vec());
        }
    }

    pub(crate) fn names(&self, id: &Id) -> bool {
        let id = id.as_bytes();
        self.by_len
            .iter()
            .any(|(n, set)| id.get(..*n).is_some_and(|p| set.contains(p)))
    }
}

pub(crate) fn names(prefix: &[u8], id: &Id) -> bool {
    id.as_bytes().starts_with(prefix)
}

/// zstd at `level` in the kernel's frame format: no magic number, content size,
/// checksum or dictionary id. The encoding around a frame already says what
/// it is, and decoded bytes are always checked against their id, so those
/// fields would only repeat what is known (up to ~10 B per stored object).
/// `dict` empty means no dictionary.
pub(crate) fn zstd_frame(bytes: &[u8], dict: &[u8], level: i32) -> Option<Vec<u8>> {
    if !dict.is_empty() {
        return dict_frame(bytes, dict, level);
    }
    if level != MEASURE_LEVEL {
        return framer_at(dict, level)?.compress(bytes).ok();
    }
    // E336: what ingest writes reuses one compressor per thread; setting
    // one up cost more than compressing a small chunk. Taken out while in
    // use, so a frame inside a frame gets its own.
    let mut c = FRAMER.take().or_else(|| framer_at(&[], level))?;
    let out = c.compress(bytes).ok();
    FRAMER.set(Some(c));
    out
}

thread_local! {
    /// `zstd_frame`'s compressor at `MEASURE_LEVEL` without a dictionary.
    static FRAMER: std::cell::Cell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::Cell::new(None) };
    /// E390: the last dictionary compressor, by dictionary hash and level.
    static DICT_FRAMER: std::cell::Cell<Option<DictFramer>> = const { std::cell::Cell::new(None) };
}

type DictFramer = ([u8; 32], i32, zstd::bulk::Compressor<'static>);

/// `zstd_frame` with a dictionary (E390). Loading a dictionary at level 19
/// indexes all of it, which cost more than compressing a 4 KiB block: the
/// last compressor is kept per thread and reused while the same dictionary
/// comes back (a group's blocks, every content against the store's
/// dictionary). A compressor keeps a loaded dictionary across frames, so
/// the frames are the same as from a fresh one.
fn dict_frame(bytes: &[u8], dict: &[u8], level: i32) -> Option<Vec<u8>> {
    let key = *blake3::hash(dict).as_bytes();
    let mut c = match DICT_FRAMER.take() {
        Some((k, l, c)) if k == key && l == level => c,
        _ => framer_at(dict, level)?,
    };
    let out = c.compress(bytes).ok();
    DICT_FRAMER.set(Some((key, level, c)));
    out
}

/// zstd level for estimates (growing groups, scoring dictionaries, comparing
/// trial plans) and for what ingest writes: fast.
pub(crate) const MEASURE_LEVEL: i32 = 3;
/// zstd level of what repack finally keeps (`Repo::recompress`). Decoding
/// speed barely depends on the level; only encoding is slower.
pub(crate) const STORE_LEVEL: i32 = 19;

/// A compressor for `zstd_frame`'s format at `MEASURE_LEVEL`, reusable
/// across many inputs.
pub(crate) fn framer(dict: &[u8]) -> Option<zstd::bulk::Compressor<'static>> {
    framer_at(dict, MEASURE_LEVEL)
}

fn framer_at(dict: &[u8], level: i32) -> Option<zstd::bulk::Compressor<'static>> {
    use zstd::zstd_safe::{CParameter, FrameFormat};
    let mut c = match dict.is_empty() {
        true => zstd::bulk::Compressor::new(level).ok()?,
        false => zstd::bulk::Compressor::with_dictionary(level, dict).ok()?,
    };
    for p in [
        CParameter::Format(FrameFormat::Magicless),
        CParameter::ContentSizeFlag(false),
        CParameter::ChecksumFlag(false),
        CParameter::DictIdFlag(false),
    ] {
        c.set_parameter(p).ok()?;
    }
    Some(c)
}

/// Decode a frame written by `zstd_frame` with the same `dict`.
pub(crate) fn unzstd_frame(frame: &[u8], dict: &[u8]) -> Option<Vec<u8>> {
    unzstd_prefix(frame, dict, usize::MAX)
}

thread_local! {
    static DECOMPRESSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Decode cost of reads on this thread so far, in zstd-equivalent bytes:
/// bytes decompressed from stored frames, each weighted by its codec's
/// decode time relative to zstd (`codec::*_READ`), and since E069 bytes
/// read as stored at 1/8 (copying and verifying them: BLAKE3 measured at
/// 0.25 ns/B against zstd's 2.2). The part of a read the evaluator's work
/// (function output) leaves out. A measurement for benchmarks; the
/// difference between two calls is what one read cost.
pub fn decode_cost() -> usize {
    DECOMPRESSED.with(|d| d.get())
}

/// Counting units per zstd-equivalent byte, so cheaper-than-zstd reads
/// count in whole units.
pub(crate) const DECODE_UNITS: usize = 64;
/// Units per byte stored as is: copied and hashed ("B", 1/8 of zstd) or
/// copied and CRC-checked ("W", 1/64; see `codec::read_weight`).
pub(crate) const RAW_UNITS: usize = DECODE_UNITS / 8;
pub(crate) const CHECKED_UNITS: usize = 1;

/// Count `n` bytes read at `units` (`DECODE_UNITS` per zstd-equivalent
/// byte), rounded per call, so a read counts the same whatever came before.
pub(crate) fn count_decode(n: usize, units: usize) {
    let cost = (n * units + DECODE_UNITS / 2) / DECODE_UNITS;
    DECOMPRESSED.with(|d| d.set(d.get() + cost));
}

/// A dictionary to decode with: raw bytes (loaded per frame), or prepared
/// once per process (E068: loading rebuilds zstd's tables, which costs more
/// than decoding a small frame).
#[derive(Clone, Copy)]
pub(crate) enum Dict<'a> {
    Raw(&'a [u8]),
    Prepared(&'a DDict<'static>),
}

/// `dict` (content `id`) prepared for decoding, built once per process.
pub(crate) fn prepared(id: &Id, dict: &[u8]) -> Arc<DDict<'static>> {
    type Cache = Mutex<HashMap<Id, Arc<DDict<'static>>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Cache::default).lock().unwrap();
    cache
        .entry(*id)
        .or_insert_with(|| Arc::new(DDict::create(dict)))
        .clone()
}

/// Decode at most the first `limit` bytes of a frame: zstd decodes
/// sequentially, so a prefix costs only its own length.
pub(crate) fn unzstd_prefix(frame: &[u8], dict: &[u8], limit: usize) -> Option<Vec<u8>> {
    unzstd_prefix_with(frame, Dict::Raw(dict), limit)
}

thread_local! {
    /// A decompression context kept between reads on this thread (E335):
    /// creating one per read cost more than decoding a small chunk.
    static DCTX: std::cell::Cell<Option<zstd::zstd_safe::DCtx<'static>>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn unzstd_prefix_with(frame: &[u8], dict: Dict, limit: usize) -> Option<Vec<u8>> {
    unzstd_with(frame, dict, limit, false)
}

/// `unzstd_frame`, refusing a frame followed by any other byte (E456's
/// strict chunk frames).
pub(crate) fn unzstd_frame_exact(frame: &[u8], dict: &[u8]) -> Option<Vec<u8>> {
    unzstd_with(frame, Dict::Raw(dict), usize::MAX, true)
}

fn unzstd_with(frame: &[u8], dict: Dict, limit: usize, exact: bool) -> Option<Vec<u8>> {
    use zstd::zstd_safe::{DCtx, DParameter, FrameFormat, ResetDirective};
    let magicless = DParameter::Format(FrameFormat::Magicless);
    match dict {
        Dict::Prepared(ddict) => {
            let mut ctx = DCtx::create();
            ctx.set_parameter(magicless).ok()?;
            ctx.ref_ddict(ddict).ok()?;
            unzstd_stream(&mut ctx, frame, limit, exact)
        }
        Dict::Raw(raw) => {
            // Taken out while in use, so a read inside a read gets its own.
            let mut ctx = DCTX.take().unwrap_or_else(DCtx::create);
            // Clears the last read's state and dictionary.
            ctx.reset(ResetDirective::SessionAndParameters).ok()?;
            ctx.set_parameter(magicless).ok()?;
            if !raw.is_empty() {
                ctx.load_dictionary(raw).ok()?;
            }
            let out = unzstd_stream(&mut ctx, frame, limit, exact);
            DCTX.set(Some(ctx));
            out
        }
    }
}

fn unzstd_stream(
    ctx: &mut zstd::zstd_safe::DCtx<'_>,
    frame: &[u8],
    limit: usize,
    exact: bool,
) -> Option<Vec<u8>> {
    use zstd::zstd_safe::{InBuffer, OutBuffer};
    // Stream until the frame ends or `limit` bytes are out, straight into
    // `out`'s spare room (E335: zeroing a 64 KB step buffer on every read
    // cost more than decompressing a small chunk).
    let mut input = InBuffer::around(frame);
    let mut out: Vec<u8> = Vec::with_capacity((frame.len() * 4).clamp(256, 1 << 16));
    while out.len() < limit {
        if out.capacity() - out.len() < 256 {
            out.reserve(out.capacity().min(1 << 20));
        }
        let pos = out.len();
        let mut buf = OutBuffer::around_pos(&mut out, pos);
        let left = ctx.decompress_stream(&mut buf, &mut input).ok()?;
        let n = buf.pos() - pos;
        if left == 0 {
            // The frame is complete; `exact`: and nothing follows it.
            if exact && input.pos() != frame.len() {
                return None;
            }
            break;
        }
        if n == 0 && input.pos() == frame.len() {
            return None; // truncated
        }
    }
    out.truncate(limit);
    count_decode(out.len(), DECODE_UNITS);
    Some(out)
}

/// A blocked group encoding's body: `block count { frame_len } frames`,
/// each block of `block` bytes (the last may be shorter) its own zstd frame
/// with `dict`, so a member read decodes only the blocks it overlaps (as in
/// zstd's seekable format). Stored as "K" dict[4] body.
pub(crate) fn block_frames(bytes: &[u8], dict: &[u8], block: usize) -> Option<Vec<u8>> {
    block_frames_at(bytes, dict, block, STORE_LEVEL)
}

/// `block_frames` at a zstd `level` (E390 estimates at `MEASURE_LEVEL`).
pub(crate) fn block_frames_at(bytes: &[u8], dict: &[u8], block: usize, level: i32) -> Option<Vec<u8>> {
    let frames: Vec<Vec<u8>> = bytes
        .chunks(block)
        .map(|c| zstd_frame(c, dict, level))
        .collect::<Option<_>>()?;
    let mut out = Vec::new();
    put_varint(&mut out, block);
    put_varint(&mut out, frames.len());
    frames.iter().for_each(|f| put_varint(&mut out, f.len()));
    frames.iter().for_each(|f| out.extend_from_slice(f));
    Some(out)
}

/// The blocks of a `block_frames` body overlapping `start..end`, decoded:
/// their first byte's offset in the content, and their bytes.
fn unblock(mut body: &[u8], dict: Dict, start: usize, end: usize) -> Option<(usize, Vec<u8>)> {
    let (block, count) = (varint(&mut body).filter(|&b| b > 0)?, varint(&mut body)?);
    let lens: Vec<usize> = (0..count)
        .map(|_| varint(&mut body))
        .collect::<Option<_>>()?;
    let (first, last) = ((start / block).min(count), end.div_ceil(block).min(count));
    let mut at = lens[..first].iter().sum::<usize>();
    let mut out = Vec::new();
    for &n in lens.get(first..last)? {
        out.extend(unzstd_prefix_with(body.get(at..at + n)?, dict, usize::MAX)?);
        at += n;
    }
    Some((first * block, out))
}

fn decode_basic(id: &Id, encoded: &[u8]) -> Result<Vec<u8>, Error> {
    match encoded.split_first() {
        Some((b'B', bytes)) => {
            count_decode(bytes.len(), RAW_UNITS);
            Ok(bytes.to_vec())
        }
        Some((b'W', body)) => {
            let bytes = unchecked_raw(body).ok_or(Error::Corrupt(*id))?;
            count_decode(bytes.len(), CHECKED_UNITS);
            Ok(bytes.to_vec())
        }
        Some((b'Z', z)) => unzstd_frame(z, &[]).ok_or(Error::Corrupt(*id)),
        Some((b'V', z)) => unzstd_frame(z, &[])
            .map(|p| crate::planes::join(&p))
            .ok_or(Error::Corrupt(*id)),
        _ => Err(Error::WrongKind(*id)),
    }
}

impl<S: Store> Repo<S> {
    /// The current dictionary, if the ref names one that can be read.
    pub(crate) fn dictionary(&self) -> Option<&(Id, Vec<u8>)> {
        self.dict
            .get_or_init(|| {
                let id = self.store.get_ref(DICT_REF).ok()??;
                let bytes = decode_basic(&id, &self.store.read(&id).ok()?).ok()?;
                (Id::of_content(&bytes) == id).then_some((id, bytes))
            })
            .as_ref()
    }

    /// Store `dict` as content and make it the current dictionary.
    pub(crate) fn set_dictionary(&mut self, dict: Vec<u8>) -> Result<Id, Error> {
        let id = Id::of_content(&dict);
        let z = zstd_frame(&dict, &[], self.level).filter(|z| z.len() < dict.len());
        let encoded = z.map_or_else(|| [&b"B"[..], &dict].concat(), |z| [&b"Z"[..], &z].concat());
        self.write(id, &encoded)?;
        let current = self.store.get_ref(DICT_REF)?;
        self.store.set_ref(DICT_REF, current, id)?;
        self.dict = Some((id, dict)).into();
        Ok(id)
    }

    /// The smaller of zstd alone and zstd with the current dictionary
    /// (counting the dictionary id it must name), if either is smaller than
    /// `bytes`.
    fn compress(&self, bytes: &[u8]) -> Option<(Option<Id>, Vec<u8>)> {
        let mut best: Option<(Option<Id>, Vec<u8>)> = None;
        if let Some(z) = zstd_frame(bytes, &[], self.level)
            && z.len() < bytes.len()
        {
            best = Some((None, z));
        }
        if let Some((id, dict)) = self.dictionary()
            && let Some(z) = zstd_frame(bytes, dict, self.level)
            && z.len() + DICT_REF_LEN < best.as_ref().map_or(bytes.len(), |b| b.1.len())
        {
            best = Some((Some(*id), z));
        }
        best
    }

    /// The cheapest plain encoding of `bytes` among raw, zstd (at the repo's
    /// level) and the active `codec::CODECS`, for what repack keeps: stored bytes +
    /// `read_weight` x the codec's decode time x `reads` (bytes decoded to
    /// read everything once, see `Repo::recompress`).
    pub(crate) fn encode_cheapest(&self, bytes: &[u8], reads: usize) -> Vec<u8> {
        // Stored as is: more bytes, nothing to decode (E069); with a CRC,
        // 4 bytes more and a cheaper check on read (E074).
        let mut best = [&b"B"[..], bytes].concat();
        let checked = checked_raw(bytes);
        if self.cost(&checked, reads) < self.cost(&best, reads) {
            best = checked;
        }
        let slow = bytes.len() <= self.slow_codec_max;
        // A learned planner (E425, off by default) may skip a codec it
        // predicts loses: every encoding is exact, so that costs bytes at
        // most. Candidates: 0 raw, 1 zstd, then 2 + each of `CODECS`.
        let features = (self.planner.is_some() || self.plan_log.is_some()).then(|| {
            crate::planner::codec_features(
                bytes,
                reads,
                self.read_weight,
                self.dictionary().is_some(),
                slow,
            )
        });
        let skip = |cand: usize| match (&self.planner, &features) {
            (Some(planner), Some(f)) => !planner.build("codec", cand, f),
            _ => false,
        };
        let mut outcome = [None; 2 + codec::CODECS.len()];
        let mut ms = [0.0; 2 + codec::CODECS.len()];
        let mut chosen = 0;
        outcome[0] = Some(self.cost(&best, reads));
        // A codec whose decode cost alone is above the best so far is never
        // run (E088): under heavy reads, compressing hot content at the
        // store level was most of a recompress, only to keep it raw.
        let floor = |tag: u8| self.read_weight * codec::read_weight(tag) * reads as f64;
        if floor(b'Z') < self.cost(&best, reads) && !skip(1) {
            let began = std::time::Instant::now();
            let plain = self.encode_plain(bytes);
            (outcome[1], ms[1]) = (
                Some(self.cost(&plain, reads)),
                began.elapsed().as_secs_f64() * 1e3,
            );
            if self.cost(&plain, reads) < self.cost(&best, reads) {
                (best, chosen) = (plain, 1);
            }
            // E410: float content as byte planes, where the predictor
            // picks it.
            if self.float_planes
                && crate::planes::predict(bytes)
                && let Some(z) = zstd_frame(&crate::planes::split(bytes), &[], self.level)
            {
                let v = [&b"V"[..], &z].concat();
                if self.cost(&v, reads) < self.cost(&best, reads) {
                    best = v;
                }
            }
        }
        for (j, (tag, encode, on)) in codec::CODECS.iter().enumerate() {
            if !(*on && slow) || floor(*tag) >= self.cost(&best, reads) || skip(2 + j) {
                continue;
            }
            let began = std::time::Instant::now();
            if let Some(c) = encode(bytes) {
                let c = [&[*tag][..], &c].concat();
                outcome[2 + j] = Some(self.cost(&c, reads));
                if self.cost(&c, reads) < self.cost(&best, reads) {
                    (best, chosen) = (c, 2 + j);
                }
            }
            ms[2 + j] = began.elapsed().as_secs_f64() * 1e3;
        }
        if let (Some(log), Some(f)) = (&self.plan_log, &features) {
            log.record("codec", f, &outcome, &ms, Some(chosen));
        }
        best
    }

    /// Stored bytes + `read_weight` x decode time of a plain encoding that
    /// is decoded for `reads` bytes.
    pub(crate) fn cost(&self, encoded: &[u8], reads: usize) -> f64 {
        let weight = encoded.first().map_or(1.0, |t| codec::read_weight(*t));
        encoded.len() as f64 + self.read_weight * weight * reads as f64
    }

    /// The smallest plain encoding of `bytes`.
    pub(crate) fn encode_plain(&self, bytes: &[u8]) -> Vec<u8> {
        match self.compress(bytes) {
            Some((None, z)) => [&b"Z"[..], &z].concat(),
            Some((Some(id), z)) => [&b"Y"[..], &id.as_bytes()[..DICT_REF_LEN], &z].concat(),
            None => [&b"B"[..], bytes].concat(),
        }
    }

    /// The smallest stored encoding of a canonical object encoding. A tree
    /// may abbreviate its entry ids (see `abbrev.rs`), flagged by
    /// `ABBREVIATED` in the mode byte.
    pub(crate) fn encode_object(&self, canonical: &[u8]) -> Vec<u8> {
        self.encode_object_at(canonical, self.read_weight)
    }

    /// `encode_object` with decoding priced at `read_weight`.
    pub(crate) fn encode_object_at(&self, canonical: &[u8], read_weight: f64) -> Vec<u8> {
        self.encode_object_with(canonical, read_weight, true)
    }

    /// `encode_object_at`, with a tree's ids abbreviated only if
    /// `abbreviate` (E456: a chunk stored whole must decode alone to serve
    /// as a base, and an abbreviated tree needs the objects its prefixes
    /// name).
    pub(crate) fn encode_object_with(
        &self,
        canonical: &[u8],
        read_weight: f64,
        abbreviate: bool,
    ) -> Vec<u8> {
        let Some((&tag, rest)) = canonical.split_first() else {
            return canonical.to_vec();
        };
        let short = match tag {
            b'T' if abbreviate && self.short_trees => self.abbreviate(rest).ok().flatten(),
            b'D' if self.short_records || (self.short_chunk_records && self.writing_object) => {
                crate::abbrev::abbreviate_derivation(rest, &|p| self.ids_with_prefix(p))
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        // A graph chunk is decoded by every read of its graph (once per read
        // pass): its encodings are priced by that decoding too, as content
        // is (E093). Other objects are not read by the workload: by size.
        let reads = if tag == b'G' { canonical.len() } else { 0 };
        let cost = |encoded: &[u8]| {
            let decode = match encoded[0].is_ascii_uppercase() {
                true => 0.0, // canonical: read as stored
                false if encoded[1] & !ABBREVIATED == RAW => 1.0 / DECODE_UNITS as f64,
                false => 1.0,
            };
            encoded.len() as f64 + read_weight * decode * reads as f64
        };
        let tag = tag.to_ascii_lowercase();
        let mut best = canonical.to_vec();
        let bodies = [(0, Some(rest)), (ABBREVIATED, short.as_deref())];
        for (flag, body) in bodies.into_iter().filter_map(|(f, b)| Some((f, b?))) {
            let encoded = match self.compress(body) {
                Some((None, z)) => [&[tag, flag][..], &z].concat(),
                Some((Some(id), z)) => {
                    [&[tag, flag | 1][..], &id.as_bytes()[..DICT_REF_LEN], &z].concat()
                }
                // Too small to compress: abbreviation alone may still pay.
                None => [&[tag, flag | RAW][..], body].concat(),
            };
            if cost(&encoded) < cost(&best) {
                best = encoded;
            }
        }
        best
    }

    /// The canonical encoding of a stored object, or any other stored bytes
    /// unchanged. Unverified (callers check the result against its id),
    /// except that a dictionary is accepted only if its output does.
    pub(crate) fn decode_object(&self, id: &Id, encoded: Vec<u8>) -> Result<Vec<u8>, Error> {
        self.decode_object_with(id, encoded, &|p| self.ids_with_prefix(p))
    }

    /// `decode_object`, resolving a derivation record's short ids with
    /// `resolve` (the ledger is built with the outputs read so far).
    pub(crate) fn decode_object_with(
        &self,
        id: &Id,
        encoded: Vec<u8>,
        resolve: crate::abbrev::Resolve,
    ) -> Result<Vec<u8>, Error> {
        let (Some(tag), [t, mode, z @ ..]) = (object_tag(&encoded), encoded.as_slice()) else {
            return Ok(encoded);
        };
        // Canonical encoding from a decompressed body.
        let finish = |rest: Vec<u8>| -> Result<Vec<u8>, Error> {
            let rest = match (mode & ABBREVIATED, tag) {
                (0, _) => rest,
                (_, b'D') => crate::abbrev::expand_derivation(id, &rest, resolve)?,
                _ => self.expand(id, &rest)?,
            };
            Ok([&[tag][..], &rest].concat())
        };
        match mode & !ABBREVIATED {
            0 if t.is_ascii_lowercase() => finish(unzstd_frame(z, &[]).ok_or(Error::Corrupt(*id))?),
            1 if t.is_ascii_lowercase() => {
                let rest = self.unzstd_with_dict(id, &encoded, 2, usize::MAX, &|rest| {
                    finish(rest.to_vec()).is_ok_and(|c| Id::of(&c) == *id)
                })?;
                finish(rest)
            }
            RAW if t.is_ascii_lowercase() => finish(z.to_vec()),
            _ if crate::chunk_refs::is_direct_frame(&encoded) => {
                self.read_direct_frame(id, &encoded)
            }
            _ => match tree_content(&encoded) {
                Some(content) => {
                    self.hint(&content);
                    self.read_content(&content)
                }
                None => Ok(encoded),
            },
        }
    }

    /// The output a stored derivation record names, without resolving its
    /// short ids: it comes first in both forms (`abbrev.rs`).
    pub(crate) fn derivation_output(&self, id: &Id, encoded: &[u8]) -> Option<Id> {
        let body = match encoded {
            [b'D', rest @ ..] => rest.to_vec(),
            [b'd', mode, z @ ..] => match mode & !ABBREVIATED {
                0 => unzstd_frame(z, &[])?,
                1 => self
                    .unzstd_with_dict(id, encoded, 2, usize::MAX, &|rest| rest.len() >= 32)
                    .ok()?,
                RAW => z.to_vec(),
                _ => return None,
            },
            _ => return None,
        };
        Some(Id::from_bytes(body.get(..32)?.try_into().ok()?))
    }

    /// Read a stored object's canonical encoding (see `decode_object`).
    pub(crate) fn read_object(&self, id: &Id) -> Result<Vec<u8>, Error> {
        self.decode_object(id, self.store.read(id)?)
    }

    /// Decode any plain encoding. Verified against `id` for the encodings
    /// `self_verified` names; callers check the others ("B", "Z").
    pub(crate) fn decode_plain(&self, id: &Id, encoded: &[u8]) -> Result<Vec<u8>, Error> {
        match encoded.first() {
            Some(b'Y' | b'X' | b'R' | b'P' | b'Q' | b'M' | b'F') => {
                self.decode_prefix(id, encoded, usize::MAX, &|b| Id::of_content(b) == *id)
            }
            Some(b'K') => {
                let whole = |_: usize, b: &[u8]| Id::of_content(b) == *id;
                Ok(self.decode_blocks(id, encoded, 0, usize::MAX, &whole)?.1)
            }
            Some(b'S') => self.read_member(id, encoded),
            _ => decode_basic(id, encoded),
        }
    }

    /// The first `limit` bytes of a plain encoding ("B", "W", "Z", "Y", "X", "R", "P" or "Q"), if
    /// they pass `check`. Nothing here verifies the whole content's id, so
    /// `check` must verify what the caller uses (a group member's own id).
    pub(crate) fn decode_prefix(
        &self,
        id: &Id,
        encoded: &[u8],
        limit: usize,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>, Error> {
        let out = match encoded.split_first() {
            Some((b'B', bytes)) => {
                let out = bytes[..limit.min(bytes.len())].to_vec();
                count_decode(out.len(), RAW_UNITS);
                Some(out)
            }
            // The CRC covers the whole body, so the whole body is checked.
            Some((b'W', body)) => unchecked_raw(body).map(|bytes| {
                count_decode(bytes.len(), CHECKED_UNITS);
                bytes[..limit.min(bytes.len())].to_vec()
            }),
            Some((b'Z', z)) => unzstd_prefix(z, &[], limit),
            // The planes hold every value's first byte before any second
            // byte, so a prefix needs the whole frame.
            Some((b'V', z)) => unzstd_frame(z, &[]).map(|p| {
                let mut b = crate::planes::join(&p);
                b.truncate(limit);
                b
            }),
            Some((b'X', x)) => codec::unxz_prefix(x, limit),
            Some((b'R', r)) => codec::unbrotli_prefix(r, limit),
            Some((b'P', p)) => codec::unppmd_prefix(p, limit),
            Some((b'Y', _)) => return self.unzstd_with_dict(id, encoded, 1, limit, check),
            Some((b'Q' | b'M', _)) => {
                let refs = contexts(encoded);
                let frame = encoded
                    .get(1 + 32 * refs.len()..)
                    .ok_or(Error::Corrupt(*id))?;
                let mut context = Vec::new();
                for r in &refs {
                    let r = Id::from_bytes((*r).try_into().map_err(|_| Error::Corrupt(*id))?);
                    context.extend(self.related_base(&r)?);
                }
                unzstd_prefix(frame, &context, limit)
            }
            // E463: the XOR planes need the whole frame, as "V".
            Some((b'F', rest)) => {
                let (base, rest) = rest.split_at_checked(32).ok_or(Error::Corrupt(*id))?;
                let (&w, frame) = rest.split_first().ok_or(Error::Corrupt(*id))?;
                if !crate::planes::DELTA_WIDTHS.contains(&w) {
                    return Err(Error::Corrupt(*id));
                }
                let base = self.related_base(&Id::from_bytes(
                    base.try_into().map_err(|_| Error::Corrupt(*id))?,
                ))?;
                unzstd_frame(frame, &[]).map(|p| {
                    let mut b = crate::planes::xor(&crate::planes::join_w(&p, w as usize), &base);
                    b.truncate(limit);
                    b
                })
            }
            _ => return Err(Error::WrongKind(*id)),
        };
        out.filter(|b| check(b)).ok_or(Error::Corrupt(*id))
    }

    /// The bytes of `base`, a context of a "Q", "M" or "F" encoding: stored
    /// in any plain encoding but "Q", "M", "F" or "S" (one step, no chains), and
    /// verified.
    pub(crate) fn related_base(&self, base: &Id) -> Result<Vec<u8>, Error> {
        // E717: a base decoded by an earlier read, while it is stored.
        if self.group_cache > 0
            && let Some(bytes) = self.kept_decoded(base)
        {
            return Ok(bytes.to_vec());
        }
        let stored = self.store.read(base)?;
        if matches!(stored.first(), Some(b'Q' | b'M' | b'S' | b'F')) {
            return Err(Error::Corrupt(*base));
        }
        let bytes = self.decode_plain(base, &stored)?;
        if Id::of_content(&bytes) != *base {
            return Err(Error::Corrupt(*base));
        }
        if self.group_cache > 0 {
            self.keep_decoded(*base, bytes.clone(), false);
        }
        Ok(bytes)
    }

    /// True if some stored "Q" or "M" encoding uses `id` as a context.
    #[cfg(test)]
    pub(crate) fn is_related_base(&self, id: &Id) -> Result<bool, Error> {
        for other in self.store.ids()? {
            let stored = self.store.read(&other)?;
            if contexts(&stored).contains(&&id.as_bytes()[..]) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// True if another stored encoding cannot be decoded without `id`'s
    /// stored bytes: `needs` names it (a dictionary, a group, or the context
    /// of a "Q" or "M" encoding), as gc counts it. These encodings read the
    /// stored bytes themselves, never a derivation of them (E123: a group
    /// dropped for a `fill` that rebuilds it lost every member).
    pub(crate) fn is_needed(&self, id: &Id) -> Result<bool, Error> {
        // Another handle on the store may delete an object between the
        // listing and its read (E292); a deleted object needs nothing.
        let read = |other: &Id| match self.store.read(other) {
            Ok(stored) => Ok(Some(stored)),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        };
        if self.needed_index {
            let mut slot = self.needed.lock().unwrap();
            if slot.is_none() {
                let mut set = Needed::default();
                for other in self.store.ids()? {
                    if let Some(stored) = read(&other)? {
                        set.add(&stored);
                    }
                }
                *slot = Some(set);
            }
            return Ok(slot.as_ref().unwrap().names(id));
        }
        for other in self.store.ids()? {
            if other != *id
                && let Some(stored) = read(&other)?
                && needs(&stored).iter().any(|p| names(p, id))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The blocks of a "K" encoding overlapping `start..end`, if they pass
    /// `check(offset, bytes)`: their first byte's offset and their bytes.
    /// As with `decode_prefix`, `check` must verify what the caller uses.
    pub(crate) fn decode_blocks(
        &self,
        id: &Id,
        encoded: &[u8],
        start: usize,
        end: usize,
        check: &dyn Fn(usize, &[u8]) -> bool,
    ) -> Result<(usize, Vec<u8>), Error> {
        let body = encoded.get(1 + DICT_REF_LEN..).ok_or(Error::Corrupt(*id))?;
        let decode = |d: Dict| unblock(body, d, start, end).filter(|(o, b)| check(*o, b));
        self.with_dict(id, encoded, &decode)
    }

    /// Decompress the frame after the dictionary reference at `at`, with
    /// the first dictionary it names whose output passes `check`.
    fn unzstd_with_dict(
        &self,
        id: &Id,
        encoded: &[u8],
        at: usize,
        limit: usize,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>, Error> {
        let frame = &encoded[at + DICT_REF_LEN..];
        self.with_dict(id, encoded, &|d| {
            unzstd_prefix_with(frame, d, limit).filter(|out| check(out))
        })
    }

    /// Decode with the first dictionary the encoding names whose output
    /// `attempt` accepts: the current dictionary first, then any stored
    /// content the prefix names.
    fn with_dict<T>(
        &self,
        id: &Id,
        encoded: &[u8],
        attempt: &dyn Fn(Dict) -> Option<T>,
    ) -> Result<T, Error> {
        let dict = dict_of(encoded).ok_or(Error::Corrupt(*id))?;
        if let Some((current, bytes)) = self.dictionary()
            && names(&dict, current)
            && let Some(out) = attempt(Dict::Prepared(&prepared(current, bytes)))
        {
            return Ok(out);
        }
        for candidate in &self.store.ids_with_prefix(&dict)? {
            if let Ok(bytes) = decode_basic(candidate, &self.store.read(candidate)?)
                && Id::of_content(&bytes) == *candidate
                && let Some(out) = attempt(Dict::Prepared(&prepared(candidate, &bytes)))
            {
                return Ok(out);
            }
        }
        Err(Error::Corrupt(*id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_dictionary_compressor_writes_the_same_frames() {
        let dict: Vec<u8> = (0..40_000u32).flat_map(|i| (i * 2654435761 % 977).to_le_bytes()).collect();
        let text: Vec<u8> = (0..70_000u32).flat_map(|i| (i % 613 + i / 5000).to_le_bytes()).collect();
        for level in [MEASURE_LEVEL, STORE_LEVEL] {
            for chunk in text.chunks(4096) {
                let fresh = framer_at(&dict, level).unwrap().compress(chunk).unwrap();
                assert_eq!(zstd_frame(chunk, &dict, level).unwrap(), fresh);
                assert_eq!(unzstd_frame(&fresh, &dict).unwrap(), chunk);
            }
            let other = &dict[..20_000];
            let fresh = framer_at(other, level).unwrap().compress(&text).unwrap();
            assert_eq!(zstd_frame(&text, other, level).unwrap(), fresh);
        }
    }

    /// E336: frames from the kept compressor are byte for byte the frames
    /// of a new one, in any order of sizes, and decode back.
    #[test]
    fn kept_framer_writes_what_a_new_one_writes() {
        let mut seed = 11u64;
        for round in 0..200usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = [0, 1, 300, 4096, 70_000, 1 << 20][round % 6] + (seed >> 50) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|i| (((i as u64).wrapping_mul(seed | 1)) >> 7) as u8 % 37)
                .collect();
            let fresh = framer_at(&[], MEASURE_LEVEL)
                .unwrap()
                .compress(&bytes)
                .unwrap();
            let kept = zstd_frame(&bytes, &[], MEASURE_LEVEL).unwrap();
            assert_eq!(kept, fresh, "round {round}, {len} bytes");
            assert_eq!(unzstd_frame(&kept, &[]).unwrap(), bytes);
        }
    }

    /// Above `slow_codec_max`, brotli is not tried (E109).
    #[test]
    fn slow_codecs_skip_contents_above_the_limit() {
        let mut repo = Repo::new(crate::MemStore::default());
        let page: Vec<u8> = (0..40)
            .flat_map(|i| {
                format!(
                    "<p class=\"note\">The {i}th paragraph of the page, with ordinary words.</p>\n"
                )
                .into_bytes()
            })
            .collect();
        assert_eq!(repo.encode_cheapest(&page, page.len())[0], b'R');
        repo.slow_codec_max = page.len() - 1;
        assert_ne!(repo.encode_cheapest(&page, page.len())[0], b'R');
    }

    /// Every codec in `codec::CODECS`, active or archived, still decodes
    /// through `decode_plain`: archiving stops trying a codec, never
    /// reading it.
    #[test]
    fn every_codec_in_the_table_still_decodes() {
        let repo = Repo::new(crate::MemStore::default());
        let text: Vec<u8> = (0..2000)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        for (tag, encode, _) in codec::CODECS {
            let encoded = [&[tag][..], &encode(&text).unwrap()].concat();
            assert_eq!(
                repo.decode_plain(&Id::of_content(&text), &encoded).unwrap(),
                text
            );
        }
    }

    /// Codecs are chosen by stored bytes + read weight x decode time: a
    /// frame read very often keeps zstd, a frame never read takes the
    /// smallest codec.
    #[test]
    fn codec_choice_prices_reads() {
        let repo = Repo::new(crate::MemStore::default());
        let text: Vec<u8> = (0..3000)
            .flat_map(|i| format!("row {i}: some words {}\n", i % 17).into_bytes())
            .collect();
        let hot = repo.encode_cheapest(&text, 1 << 40);
        assert!(
            matches!(hot[0], b'Z' | b'B' | b'W'),
            "a hot frame keeps zstd"
        );
        let cold = repo.encode_cheapest(&text, 0);
        assert!(cold.len() <= hot.len());
        assert_eq!(
            repo.decode_plain(&Id::of_content(&text), &cold).unwrap(),
            text
        );
    }
    use crate::MemStore;

    /// An "M" frame decodes with both contexts, in order; gc and ingest
    /// keep both (E084).
    #[test]
    fn two_contexts_decode_and_are_kept() {
        let mut repo = Repo::new(MemStore::default());
        let shape: Vec<u8> = (0..300)
            .flat_map(|i| format!("<p class=\"x\">{i}</p>\n").into_bytes())
            .collect();
        let words: Vec<u8> = (0..300)
            .flat_map(|i| format!("word{} ", i * 13).into_bytes())
            .collect();
        let (a, b) = (
            repo.put_content(&shape).unwrap().id,
            repo.put_content(&words).unwrap().id,
        );
        let text: Vec<u8> = (0..300)
            .flat_map(|i| format!("<p class=\"x\">word{}</p>\n", i * 13).into_bytes())
            .collect();
        let t = repo.put_content(&text).unwrap().id;
        let z = zstd_frame(&text, &[&shape[..], &words[..]].concat(), STORE_LEVEL).unwrap();
        repo.store
            .replace(t, &[&b"M"[..], a.as_bytes(), b.as_bytes(), &z].concat())
            .unwrap();
        assert_eq!(repo.read_content(&t).unwrap(), text);
        let stored = repo.store.read(&t).unwrap();
        assert_eq!(needs(&stored), vec![&a.as_bytes()[..], &b.as_bytes()[..]]);
        assert!(repo.is_related_base(&a).unwrap() && repo.is_related_base(&b).unwrap());
        assert!(repo.fsck().unwrap().is_empty());
    }

    /// Encodings that `self_verified` names are read without a second hash
    /// (E075), so their decoding must reject well-formed bytes of another
    /// content.
    #[test]
    fn self_verified_encodings_reject_other_content() {
        let mut repo = Repo::new(MemStore::default());
        let text: Vec<u8> = (0..500)
            .flat_map(|i| format!("a {i}\n").into_bytes())
            .collect();
        let other: Vec<u8> = (0..500)
            .flat_map(|i| format!("b {i}\n").into_bytes())
            .collect();
        let id = repo.put_content(&text).unwrap().id;
        for (tag, encode, _) in codec::CODECS {
            let wrong = [&[tag][..], &encode(&other).unwrap()].concat();
            assert!(self_verified(&wrong));
            repo.store.replace(id, &wrong).unwrap();
            assert!(matches!(repo.read_content(&id), Err(Error::Corrupt(_))));
        }
    }

    /// A "W" read checks its CRC, not the id (E074): damage is an error,
    /// and only fsck, which hashes every content, sees bytes swapped with a
    /// matching CRC.
    #[test]
    fn checked_raw_reads_check_their_crc() {
        let mut repo = Repo::new(MemStore::default());
        let text = b"some stored text".to_vec();
        let id = repo.put_content(&text).unwrap().id;
        repo.store.replace(id, &checked_raw(&text)).unwrap();
        assert_eq!(repo.read_content(&id).unwrap(), text);
        let mut damaged = checked_raw(&text);
        damaged[7] ^= 1;
        repo.store.replace(id, &damaged).unwrap();
        assert!(matches!(repo.read_content(&id), Err(Error::Corrupt(_))));
        repo.store
            .replace(id, &checked_raw(b"other bytes"))
            .unwrap();
        assert!(!repo.fsck().unwrap().is_empty());
    }

    fn sample(n: usize) -> Vec<u8> {
        (0..n)
            .flat_map(|i| format!("<row id=\"{i}\">shared vocabulary {}</row>", i % 7).into_bytes())
            .collect()
    }

    /// Encodings name their dictionary by an id prefix. They stay readable
    /// after the current dictionary changes, and a decoy stored under an id
    /// with the same prefix is never used.
    #[test]
    fn short_dictionary_references_decode_exactly() {
        let mut repo = Repo::new(MemStore::default());
        let old = repo.set_dictionary(sample(200)).unwrap();
        let bytes = sample(40);
        let encoded = repo.encode_plain(&bytes);
        assert_eq!(encoded[0], b'Y');
        assert_eq!(dict_of(&encoded).unwrap(), old.as_bytes()[..DICT_REF_LEN]);

        let mut decoy = *old.as_bytes();
        decoy[31] ^= 1;
        let decoy = Id::from_bytes(decoy);
        repo.store
            .write(decoy, &[&b"B"[..], &sample(90)].concat())
            .unwrap();
        repo.set_dictionary(b"another dictionary entirely".repeat(50))
            .unwrap();

        let id = Id::of_content(&bytes);
        assert_eq!(repo.decode_plain(&id, &encoded).unwrap(), bytes);
        repo.store.delete(&old).unwrap();
        assert!(
            repo.decode_plain(&id, &encoded).is_err(),
            "only the decoy is left"
        );
    }
    /// A "Q" encoding decodes against its stored context, gc keeps that
    /// context, and a context that is itself "Q" is refused (no chains).
    #[test]
    fn related_context_decodes_one_step_only() {
        let mut repo = Repo::new(MemStore::default());
        let base: Vec<u8> = (0..4000u32)
            .flat_map(|i| format!("row {} {}\n", i % 97, i * 7 % 13).into_bytes())
            .collect();
        let other = [&base[..], b"tail"].concat();
        let b = repo.put_content(&base).unwrap().id;
        let o = Id::of_content(&other);
        let z = zstd_frame(&other, &base, STORE_LEVEL).unwrap();
        repo.store
            .write(o, &[&b"Q"[..], b.as_bytes(), &z].concat())
            .unwrap();
        assert_eq!(repo.read_content(&o).unwrap(), other);
        assert_eq!(
            needs(&repo.store.read(&o).unwrap()),
            vec![&b.as_bytes()[..]]
        );
        assert!(repo.is_related_base(&b).unwrap());
        let third = [&other[..], b"more"].concat();
        let t = Id::of_content(&third);
        let z = zstd_frame(&third, &other, STORE_LEVEL).unwrap();
        repo.store
            .write(t, &[&b"Q"[..], o.as_bytes(), &z].concat())
            .unwrap();
        assert!(repo.read_content(&t).is_err());
    }
}
