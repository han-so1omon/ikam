//! Groups: small contents compressed together (a "compression region",
//! Shilane et al., FAST 2012).
//!
//! Many small contents each compressed alone pay a frame per content and
//! lose the context their neighbours would give. A group is ordinary content,
//! the concatenation of similar small contents, stored in a plain encoding.
//! Each member's stored entry becomes `S group[8] start len`: its bytes are
//! that range of the group. A member's id is still checked on every read,
//! and a group prefix shared by later objects costs a retry, never exactness.
//! Groups are formed by repack's re-plans from contents that resemble each
//! other (shared seeds), and kept only if smaller than the members stored
//! separately; gc keeps a group while a member names it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::dict::framer;
use crate::{Error, Id, Repo, Store, matcher};

/// Bytes of a group's id stored in each member entry.
pub(crate) const GROUP_REF_LEN: usize = 8;
/// Largest group, in uncompressed bytes. Reading a member decompresses its
/// group, so this bounds the read cost of a member.
/// The default largest group (`Repo::group_size`, E151).
pub const GROUP_SIZE: usize = 64 * 1024;

pub(crate) fn put_varint(out: &mut Vec<u8>, mut n: usize) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

pub(crate) fn varint(b: &mut &[u8]) -> Option<usize> {
    let mut n = 0usize;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = b.split_first()?;
        *b = rest;
        n |= ((byte & 0x7f) as usize).checked_shl(shift)?;
        if byte < 0x80 {
            return Some(n);
        }
    }
    None
}

/// A group ready to write: its id and encoding, its members' entries, and
/// the bytes it saves.
struct Planned {
    group: Id,
    encoded: Vec<u8>,
    entries: Vec<(Id, Vec<u8>)>,
    saved: f64,
}

/// Groups of consecutive items in byte order, each up to `limit` bytes.
fn byte_order_groups(items: &[(Vec<u8>, Id, usize)], limit: usize) -> Vec<Vec<usize>> {
    let (mut groups, mut start) = (Vec::new(), 0);
    while start < items.len() {
        let (mut end, mut size) = (start, 0);
        while end < items.len() && (end == start || size + items[end].0.len() <= limit) {
            size += items[end].0.len();
            end += 1;
        }
        groups.push((start..end).collect());
        start = end;
    }
    groups
}

/// Groups packed in an external proposed order (unlisted items follow in
/// byte order), each up to `limit` bytes. Empty without a proposal.
fn proposed_groups(items: &[(Vec<u8>, Id, usize)], order: &[Id], limit: usize) -> Vec<Vec<usize>> {
    if order.is_empty() {
        return Vec::new();
    }
    let rank: HashMap<Id, usize> = order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let mut sequence: Vec<usize> = (0..items.len()).collect();
    sequence.sort_by_key(|&i| (rank.get(&items[i].1).copied().unwrap_or(usize::MAX), i));
    let (mut groups, mut group, mut size) = (Vec::new(), Vec::new(), 0);
    for i in sequence {
        if !group.is_empty() && size + items[i].0.len() > limit {
            groups.push(std::mem::take(&mut group));
            size = 0;
        }
        size += items[i].0.len();
        group.push(i);
    }
    groups.push(group);
    groups
}

/// Groups of item indices, each up to `limit` bytes. A group starts
/// from the first unplaced item (in byte order) and grows by the unplaced
/// item sharing the most content-defined seeds with the group so far (the
/// matcher's anchors: a MinHash-like resemblance), falling back to byte
/// order. Deterministic: ties go to byte order.
///
/// With `measure` (the dictionary to compress with), the seed scores only
/// shortlist `SHORTLIST` candidates, and the next member is the one whose
/// bytes the group compresses best: the largest saving `C(x) - (C(G x) -
/// C(G))`, measured with the kernel's own zstd and dictionary (a
/// compression-native resemblance, after Cilibrasi and Vitanyi's NCD).
///
/// With `order` (a rank per item), groups start and grow in that order
/// instead of by seed score: the order shortlists candidates and `measure`
/// still picks.
fn similar_groups(
    items: &[(Vec<u8>, Id, usize)],
    measure: Option<&[u8]>,
    order: Option<&[usize]>,
    limit: usize,
) -> Vec<Vec<usize>> {
    let mut zstd = measure.and_then(framer);
    let mut cost = |b: &[u8]| {
        zstd.as_mut()
            .map_or(0, |z| z.compress(b).map_or(b.len(), |c| c.len()))
    };
    let alone: Vec<usize> = items.iter().map(|(b, _, _)| cost(b)).collect();
    let seeds: Vec<HashSet<u64>> = items.iter().map(|(b, _, _)| seed_keys(b)).collect();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, s) in seeds.iter().enumerate() {
        s.iter().for_each(|k| index.entry(*k).or_default().push(i));
    }
    let (mut placed, mut groups) = (vec![false; items.len()], Vec::new());
    let unplaced_first = |placed: &[bool]| match order {
        None => placed.iter().position(|p| !p),
        Some(rank) => (0..items.len())
            .filter(|&j| !placed[j])
            .min_by_key(|&j| rank[j]),
    };
    while let Some(first) = unplaced_first(&placed) {
        let (mut group, mut size, mut seen) = (Vec::new(), 0, HashSet::new());
        let (mut score, mut joined) = (vec![0usize; items.len()], Vec::new());
        let mut next = Some(first);
        while let Some(i) = next {
            placed[i] = true;
            group.push(i);
            size += items[i].0.len();
            if measure.is_some() {
                joined.extend_from_slice(&items[i].0);
            }
            for k in &seeds[i] {
                if seen.insert(*k) {
                    index[k].iter().for_each(|&j| score[j] += 1);
                }
            }
            let fits = |j: usize| !placed[j] && size + items[j].0.len() <= limit;
            let mut ranked: Vec<usize> = (0..items.len()).filter(|&j| fits(j)).collect();
            match order {
                None => ranked.sort_by_key(|&j| (std::cmp::Reverse(score[j]), j)),
                Some(rank) => ranked.sort_by_key(|&j| rank[j]),
            }
            next = match measure {
                None => ranked.first().copied(),
                Some(_) => {
                    let base = cost(&joined);
                    ranked.truncate(SHORTLIST);
                    // Largest saving; ties to the seed ranking.
                    let mut saving = |j: usize| {
                        let with = cost(&[&joined[..], &items[j].0].concat());
                        alone[j] as isize - (with as isize - base as isize)
                    };
                    let scored: Vec<(isize, usize)> =
                        ranked.iter().map(|&j| (saving(j), j)).collect();
                    scored.iter().rev().max_by_key(|s| s.0).map(|s| s.1)
                }
            };
        }
        groups.push(group);
    }
    groups
}

/// Grouping proposals `group_small` compares (see its loop).
const PROPOSALS: usize = 5;

/// Candidates measured per step when growing a group by compressed cost.
const SHORTLIST: usize = 8;

/// The matcher's seed keys of `bytes`.
fn seed_keys(bytes: &[u8]) -> HashSet<u64> {
    matcher::anchors(bytes)
        .map(|p| matcher::seed_key(&bytes[p..p + matcher::SEED]))
        .collect()
}

/// A member entry's group prefix and its range in the group: a member read
/// decodes the group up to the range's end, or (blocked) the blocks it
/// overlaps.
pub(crate) fn member_span(encoded: &[u8]) -> Option<(&[u8], usize, usize)> {
    let (b'S', rest) = encoded.split_first()? else {
        return None;
    };
    let (prefix, mut rest) = rest.split_at_checked(GROUP_REF_LEN)?;
    let start = varint(&mut rest)?;
    Some((prefix, start, start.checked_add(varint(&mut rest)?)?))
}

/// Groups and related bases decoded whole, kept by `Repo::group_cache`
/// (E717), dropped oldest first; a group is also found by the prefix its
/// members name.
#[derive(Default)]
pub(crate) struct Decoded {
    map: HashMap<Id, Arc<Vec<u8>>>,
    order: VecDeque<Id>,
    prefix: HashMap<[u8; GROUP_REF_LEN], Id>,
    bytes: usize,
}

impl Decoded {
    fn put(&mut self, id: Id, bytes: Arc<Vec<u8>>, limit: usize) {
        if bytes.len() > limit || self.map.contains_key(&id) {
            return;
        }
        while self.bytes + bytes.len() > limit {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(b) = self.map.remove(&old) {
                self.bytes -= b.len();
            }
            let p = prefix_of(&old);
            if self.prefix.get(&p) == Some(&old) {
                self.prefix.remove(&p);
            }
        }
        self.bytes += bytes.len();
        self.order.push_back(id);
        self.map.insert(id, bytes);
    }
}

fn prefix_of(id: &Id) -> [u8; GROUP_REF_LEN] {
    id.as_bytes()[..GROUP_REF_LEN].try_into().unwrap()
}

/// A member's stored entry.
fn member_entry(group: &Id, start: usize, len: usize) -> Vec<u8> {
    let mut out = [&b"S"[..], &group.as_bytes()[..GROUP_REF_LEN]].concat();
    put_varint(&mut out, start);
    put_varint(&mut out, len);
    out
}

impl<S: Store> Repo<S> {
    /// The bytes of member `id` from its entry `S group start len`: the first
    /// stored group the prefix names whose range hashes to `id`.
    pub(crate) fn read_member(&self, id: &Id, encoded: &[u8]) -> Result<Vec<u8>, Error> {
        let bad = || Error::Corrupt(*id);
        let prefix = encoded.get(1..1 + GROUP_REF_LEN).ok_or_else(bad)?;
        let mut rest = &encoded[1 + GROUP_REF_LEN..];
        let (start, len) = (
            varint(&mut rest).ok_or_else(bad)?,
            varint(&mut rest).ok_or_else(bad)?,
        );
        if !rest.is_empty() {
            return Err(bad());
        }
        let end = start.saturating_add(len);
        let member = |at: usize, b: &[u8]| {
            b.get(start - at..end - at)
                .is_some_and(|r| Id::of_content(r) == *id)
        };
        // E717: the group decoded whole by an earlier read, while it is stored.
        if self.group_cache > 0
            && let Some(bytes) = self.kept_group(prefix)
            && member(0, &bytes[..])
        {
            return Ok(bytes[start..end].to_vec());
        }
        for group in self.store.ids_with_prefix(prefix)? {
            let stored = self.store.read(&group)?;
            // A group is never itself a member, so decoding never chains.
            if stored.first() == Some(&b'S') {
                continue;
            }
            // E717: the whole group, kept for its other members. Damage past
            // this member fails the whole decode; the member is then read as
            // below, as it was before.
            if self.group_cache > 0 {
                let whole = match stored.first() {
                    Some(b'K') => self.decode_blocks(&group, &stored, 0, usize::MAX, &member),
                    _ => self
                        .decode_prefix(&group, &stored, usize::MAX, &|b| member(0, b))
                        .map(|b| (0, b)),
                };
                if let Ok((0, bytes)) = whole {
                    let out = bytes[start..end].to_vec();
                    self.keep_decoded(group, bytes, true);
                    return Ok(out);
                }
            }
            // Decode only what the member needs (the group up to its end, or
            // the blocks it overlaps); the member is verified by its own id
            // (the group's id is not checked).
            let span = match stored.first() {
                Some(b'K') => self.decode_blocks(&group, &stored, start, end, &member),
                _ => self
                    .decode_prefix(&group, &stored, end, &|b| member(0, b))
                    .map(|b| (0, b)),
            };
            if let Ok((at, bytes)) = span {
                return Ok(bytes[start - at..end - at].to_vec());
            }
        }
        Err(bad())
    }

    /// The group kept under `prefix` (E717), while its stored copy exists.
    fn kept_group(&self, prefix: &[u8]) -> Option<Arc<Vec<u8>>> {
        let p: [u8; GROUP_REF_LEN] = prefix.try_into().ok()?;
        let id = *self.groups.lock().unwrap().prefix.get(&p)?;
        self.kept_decoded(&id)
    }

    /// The bytes kept for `id` (E717), while its stored copy exists.
    pub(crate) fn kept_decoded(&self, id: &Id) -> Option<Arc<Vec<u8>>> {
        let bytes = self.groups.lock().unwrap().map.get(id).cloned()?;
        self.store.has(id).then_some(bytes)
    }

    /// Keep `bytes`, decoded from the stored copy of `id`, if `group_cache`
    /// is on (E717); a `group` is also found by its prefix.
    pub(crate) fn keep_decoded(&self, id: Id, bytes: Vec<u8>, group: bool) {
        if self.group_cache == 0 {
            return;
        }
        let mut d = self.groups.lock().unwrap();
        d.put(id, Arc::new(bytes), self.group_cache);
        if group && d.map.contains_key(&id) {
            d.prefix.insert(prefix_of(&id), id);
        }
    }

    /// Group the small contents stored on their own: sorted by bytes, so
    /// similar ones are neighbours, then packed up to `group_size`. A group is
    /// written only if it and its member entries are smaller than the
    /// members' current encodings.
    pub(crate) fn group_small(&mut self) -> Result<(), Error> {
        self.group_small_only(None)
    }

    /// `group_small` over the contents in `only` when given (E268).
    pub(crate) fn group_small_only(&mut self, only: Option<&HashSet<Id>>) -> Result<(), Error> {
        let dict = self.dictionary().map(|(id, _)| *id);
        let mut items: Vec<(Vec<u8>, Id, usize)> = Vec::new();
        for id in self.store.ids()? {
            if only.is_some_and(|o| !o.contains(&id)) {
                continue;
            }
            let stored = self.store.read(&id)?;
            if matches!(stored.first(), Some(b'B' | b'W' | b'Z' | b'Y')) && Some(id) != dict {
                let bytes = self.decode_plain(&id, &stored)?;
                if !bytes.is_empty() && bytes.len() < self.group_size {
                    items.push((bytes, id, stored.len()));
                }
            }
        }
        items.sort();
        // Proposers suggest groupings; the one that saves most is written.
        let mut best: (f64, Vec<Planned>) = (0.0, Vec::new());
        let dict = self
            .dictionary()
            .map(|(_, d)| d.clone())
            .unwrap_or_default();
        let limit = self.group_size;
        // A learned planner (E425, off by default) may leave out proposals
        // it predicts lose; each proposal is exact, so that costs bytes at
        // most.
        let features = (self.planner.is_some() || self.plan_log.is_some()).then(|| {
            let proposed: HashSet<Id> = self.proposed_order.iter().copied().collect();
            let sizes: Vec<(usize, usize)> = items.iter().map(|i| (i.0.len(), i.2)).collect();
            crate::planner::group_features(
                &sizes,
                !dict.is_empty(),
                self.read_weight,
                items.iter().filter(|i| proposed.contains(&i.1)).count(),
                limit,
            )
        });
        let (mut outcome, mut ms, mut chosen) = ([None; PROPOSALS], [0.0; PROPOSALS], None);
        for (i, (outcome, ms)) in outcome.iter_mut().zip(&mut ms).enumerate() {
            if let (Some(planner), Some(f)) = (&self.planner, &features)
                && !planner.build("group", i, f)
            {
                continue;
            }
            let began = std::time::Instant::now();
            let proposal = match i {
                0 => byte_order_groups(&items, limit),
                1 => similar_groups(&items, None, None, limit),
                2 => similar_groups(&items, Some(&dict), None, limit),
                // Byte order shortlists, measured cost picks.
                3 => similar_groups(
                    &items,
                    Some(&dict),
                    Some(&(0..items.len()).collect::<Vec<_>>()),
                    limit,
                ),
                _ => proposed_groups(&items, &self.proposed_order, limit),
            };
            let plans: Vec<Planned> = proposal
                .iter()
                .filter_map(|g| self.plan_group(&g.iter().map(|&i| &items[i]).collect::<Vec<_>>()))
                .collect();
            let saved = plans.iter().map(|p| p.saved).sum();
            (*outcome, *ms) = (Some(saved), began.elapsed().as_secs_f64() * 1e3);
            if saved > best.0 {
                (best, chosen) = ((saved, plans), Some(i));
            }
        }
        if let (Some(log), Some(f)) = (&self.plan_log, &features)
            && items.len() >= 2
        {
            log.record("group", f, &outcome, &ms, chosen);
        }
        for p in &best.1 {
            self.store.write(p.group, &p.encoded)?;
            self.note_needs(&p.encoded);
        }
        // A member entry is durable once replaced: its group must be durable
        // first, or a crash on a store with deferred writes loses the
        // member (E268).
        if !best.1.is_empty() {
            self.store.sync()?;
        }
        for p in best.1 {
            for (id, entry) in p.entries {
                self.store.replace(id, &entry)?;
                self.note_needs(&entry);
            }
        }
        self.reset_projections();
        Ok(())
    }

    /// The group of `members` and their entries, if it saves bytes.
    fn plan_group(&self, members: &[&(Vec<u8>, Id, usize)]) -> Option<Planned> {
        if members.len() < 2 {
            return None;
        }
        let joined: Vec<u8> = members.iter().flat_map(|m| m.0.iter().copied()).collect();
        let group = Id::of_content(&joined);
        let encoded = self.encode_plain(&joined);
        let (mut entries, mut at) = (Vec::new(), 0);
        for (bytes, id, _) in members {
            entries.push((*id, member_entry(&group, at, bytes.len())));
            at += bytes.len();
        }
        // Cost = bytes + read weight x bytes decoded to read each member
        // once: a member of the group decodes the group up to its end, a
        // member alone decodes itself.
        let w = self.read_weight;
        let entry_bytes: usize = entries.iter().map(|e| e.1.len()).sum::<usize>();
        let reads: usize = (1..=members.len())
            .map(|k| members[..k].iter().map(|m| m.0.len()).sum::<usize>())
            .sum();
        let grouped = (encoded.len() + entry_bytes) as f64 + w * reads as f64;
        let alone: f64 = members
            .iter()
            .map(|m| m.2 as f64 + w * m.0.len() as f64)
            .sum();
        (grouped < alone && !self.store.has(&group)).then_some(Planned {
            group,
            encoded,
            entries,
            saved: alone - grouped,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::{DICT_REF_LEN, block_frames};
    use crate::{Kind, MemStore, Object, TreeEntry};

    /// A blocked group ("K"): members read back exactly while decoding only
    /// their blocks, the whole group decodes, and gc and fsck accept it.
    #[test]
    fn blocked_group_members_read_back() {
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..100)
            .map(|i| format!("record {i}: {}\n", "shared text ".repeat(20 + i % 7)).into_bytes())
            .collect();
        let dict = zstd::dict::from_continuous(
            &docs.concat(),
            &docs.iter().map(Vec::len).collect::<Vec<_>>(),
            4096,
        )
        .unwrap();
        let dict_id = repo.set_dictionary(dict.clone()).unwrap();
        let ids: Vec<Id> = docs
            .iter()
            .map(|d| repo.put_content(d).unwrap().id)
            .collect();
        let entries = ids.iter().enumerate().map(|(i, id)| TreeEntry {
            name: format!("r{i:03}"),
            kind: Kind::File,
            id: *id,
        });
        let tree = repo.put(&Object::tree(entries.collect()).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        let joined = docs.concat();
        let group = Id::of_content(&joined);
        let body = block_frames(&joined, &dict, 4096).unwrap();
        let encoded = [&b"K"[..], &dict_id.as_bytes()[..DICT_REF_LEN], &body].concat();
        repo.store.write(group, &encoded).unwrap();
        let mut at = 0;
        for (id, d) in ids.iter().zip(&docs) {
            repo.store
                .replace(*id, &member_entry(&group, at, d.len()))
                .unwrap();
            at += d.len();
        }
        repo.reset_projections();
        repo.gc().unwrap();
        for (id, d) in ids.iter().zip(&docs) {
            let before = crate::decode_cost();
            assert_eq!(&repo.read_content(id).unwrap(), d);
            assert!(
                crate::decode_cost() - before <= 2 * 4096,
                "decoded more than two blocks"
            );
        }
        assert_eq!(repo.read_content(&group).unwrap(), joined);
        assert!(repo.fsck().unwrap().is_empty());
    }

    #[test]
    fn varints_round_trip() {
        for n in [0, 1, 127, 128, 300, 1 << 20, usize::MAX >> 1] {
            let mut b = Vec::new();
            put_varint(&mut b, n);
            assert_eq!(varint(&mut b.as_slice()), Some(n));
        }
    }

    /// Small similar contents are grouped, read back exactly through their
    /// entries (also past a decoy under the group's prefix), and the group
    /// survives gc while its members are live.
    #[test]
    fn grouped_members_read_back_and_survive_gc() {
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    "# Note {i}\n\nShared boilerplate for every note, item {}.\n",
                    i * 7
                )
                .into_bytes()
            })
            .collect();
        let entries: Vec<TreeEntry> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| TreeEntry {
                name: format!("n{i:02}.md"),
                kind: Kind::File,
                id: repo.put_content(d).unwrap().id,
            })
            .collect();
        let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        let before: usize = docs
            .iter()
            .map(|d| repo.store().read(&Id::of_content(d)).unwrap().len())
            .sum();
        repo.group_small().unwrap();
        let entry = repo.store().read(&Id::of_content(&docs[0])).unwrap();
        assert_eq!(entry[0], b'S', "small similar contents are grouped");
        let group = repo
            .store()
            .ids_with_prefix(&entry[1..1 + GROUP_REF_LEN])
            .unwrap()[0];
        let mut decoy = *group.as_bytes();
        decoy[31] ^= 1;
        repo.store
            .write(Id::from_bytes(decoy), b"Bnot the group")
            .unwrap();
        repo.gc().unwrap();
        for d in &docs {
            assert_eq!(&repo.read_content(&Id::of_content(d)).unwrap(), d);
        }
        assert!(repo.store().has(&group), "gc keeps the group");
        // fsck flags exactly the forged decoy (its bytes do not match its id).
        let bad: Vec<Id> = repo.fsck().unwrap().into_iter().map(|(id, _)| id).collect();
        assert_eq!(bad, [Id::from_bytes(decoy)]);
        let after: usize = docs
            .iter()
            .map(|d| repo.store().read(&Id::of_content(d)).unwrap().len())
            .sum::<usize>()
            + repo.store().read(&group).unwrap().len();
        assert!(after < before, "{after} >= {before}");
    }

    /// E717: with `group_cache` on, every member reads back the same, its
    /// group is decoded once rather than once per member, and nothing is
    /// served from a group no longer stored.
    #[test]
    fn kept_groups_decode_once() {
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    "# Note {i}\n\nShared boilerplate for every note, item {}.\n",
                    i * 7
                )
                .into_bytes()
            })
            .collect();
        let entries: Vec<TreeEntry> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| TreeEntry {
                name: format!("n{i:02}.md"),
                kind: Kind::File,
                id: repo.put_content(d).unwrap().id,
            })
            .collect();
        let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        repo.group_small().unwrap();
        let entry = repo.store().read(&Id::of_content(&docs[0])).unwrap();
        assert_eq!(entry[0], b'S');
        let group = repo
            .store()
            .ids_with_prefix(&entry[1..1 + GROUP_REF_LEN])
            .unwrap()[0];
        let read_all = |repo: &Repo<MemStore>| {
            let before = crate::decode_cost();
            for d in &docs {
                assert_eq!(&repo.read_content(&Id::of_content(d)).unwrap(), d);
            }
            crate::decode_cost() - before
        };
        let off = read_all(&repo);
        repo.group_cache = 1 << 20;
        let on = read_all(&repo);
        assert!(on * 4 < off, "decoded {on} with the cache, {off} without");
        assert_eq!(read_all(&repo), 0, "a second pass decodes nothing");
        repo.store.delete(&group).unwrap();
        assert!(repo.read_content(&Id::of_content(&docs[0])).is_err());
    }

    /// E719: with `recorded_sizes` on, a member's length comes from its
    /// entry and a `concat`'s from its arguments, decoding nothing, and
    /// each equals the length read; a member whose group is gone still has
    /// one, where reading it fails (fsck finds it).
    #[test]
    fn recorded_sizes_decode_nothing() {
        use crate::{Arg, func};
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("# Note {i}\n\nShared boilerplate, item {}.\n", i * 7).into_bytes())
            .collect();
        let entries: Vec<TreeEntry> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| TreeEntry {
                name: format!("n{i:02}.md"),
                kind: Kind::File,
                id: repo.put_content(d).unwrap().id,
            })
            .collect();
        let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        repo.group_small().unwrap();
        let mut ids: Vec<Id> = docs.iter().map(|d| Id::of_content(d)).collect();
        let joined = [docs[1].as_slice(), &docs[2][..6]].concat();
        let args = vec![
            Arg::Whole(ids[1]),
            Arg::Range {
                id: ids[2],
                start: 0,
                len: 6,
            },
        ];
        ids.push(
            repo.put_derivation(&joined, func::concat(), args)
                .unwrap()
                .unwrap()
                .id,
        );
        let read: Vec<u64> = ids
            .iter()
            .map(|id| repo.read_content(id).unwrap().len() as u64)
            .collect();
        let sizes = |repo: &Repo<MemStore>| -> (Vec<u64>, usize) {
            let before = crate::decode_cost();
            let s = ids
                .iter()
                .map(|id| repo.content_size(id).unwrap())
                .collect();
            (s, crate::decode_cost() - before)
        };
        let (off, off_cost) = sizes(&repo);
        repo.recorded_sizes = true;
        let (on, on_cost) = sizes(&repo);
        assert_eq!((&off, &on), (&read, &read));
        assert!(off_cost > 0);
        assert_eq!(on_cost, 0);
        let entry = repo.store().read(&ids[0]).unwrap();
        let group = repo
            .store()
            .ids_with_prefix(&entry[1..1 + GROUP_REF_LEN])
            .unwrap()[0];
        repo.store.delete(&group).unwrap();
        assert_eq!(repo.content_size(&ids[0]).unwrap(), read[0]);
        assert!(repo.read_content(&ids[0]).is_err());
    }

    /// A group stored against a context only it needs: gc keeps the context
    /// too, so the members stay readable (E268: a full repack of a store the
    /// grouped cold pass left lost such contexts in its final gc).
    #[test]
    fn gc_keeps_what_a_group_needs() {
        use crate::dict::{STORE_LEVEL, zstd_frame};
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    "# Note {i}\n\nShared boilerplate for every note, item {}.\n",
                    i * 7
                )
                .into_bytes()
            })
            .collect();
        let entries: Vec<TreeEntry> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| TreeEntry {
                name: format!("n{i:02}.md"),
                kind: Kind::File,
                id: repo.put_content(d).unwrap().id,
            })
            .collect();
        let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        repo.group_small().unwrap();
        let entry = repo.store().read(&Id::of_content(&docs[0])).unwrap();
        assert_eq!(entry[0], b'S');
        let group = repo
            .store()
            .ids_with_prefix(&entry[1..1 + GROUP_REF_LEN])
            .unwrap()[0];
        let bytes = repo
            .decode_plain(&group, &repo.store().read(&group).unwrap())
            .unwrap();
        // A context no ref reaches: an earlier version of the group's bytes.
        let context = [&bytes[..bytes.len() / 2], b"an older tail"].concat();
        let c = Id::of_content(&context);
        repo.store
            .write(c, &[&b"B"[..], &context].concat())
            .unwrap();
        let z = zstd_frame(&bytes, &context, STORE_LEVEL).unwrap();
        repo.store
            .replace(group, &[&b"Q"[..], c.as_bytes(), &z].concat())
            .unwrap();
        for d in &docs {
            assert_eq!(&repo.read_content(&Id::of_content(d)).unwrap(), d);
        }
        repo.gc().unwrap();
        assert!(repo.store().has(&c), "gc keeps the group's context");
        for d in &docs {
            assert_eq!(&repo.read_content(&Id::of_content(d)).unwrap(), d);
        }
    }
}
