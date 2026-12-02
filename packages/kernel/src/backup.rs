//! Backups (E579, opt-in: library and `ikam backup`): copy a store into
//! another store as numbered snapshots of its refs, git-like and
//! incremental.
//!
//! A backup copies stored encodings as they are, by id. What the store
//! keeps as a delta against earlier content (the write-time matcher), a
//! derivation, a group member or a dictionary frame is copied as that, so a
//! run adds only the objects the backup does not hold yet, and an edit costs
//! the backup about what it cost the store. The backup is an ikam store of
//! its own: snapshot `n` is the refs `backup/<n>/<ref>`, so `ikam --store
//! DEST log backup/3/main`, `ls` and `checkout` work on it as they are, and
//! `backup-info/<n>` names a short text saying when it was taken and what it
//! added. The info ref is written after every snapshot ref and is the
//! snapshot's commit point (one ref that commits several, as git's
//! reftable renames one list): a snapshot without it, from a run cut off, is
//! not listed, restored or kept.
//!
//! A run copies, reads the source's refs, copies again (what was written
//! meanwhile), then checks the snapshot in the backup before recording it
//! ([`Verify`]): every object its refs reach must be there and every file
//! must read back to its id. A check that fails copies again, up to
//! `passes` copy passes, because the source may have moved an object (a
//! repack replaces stored bytes with a derivation) while it was copied. A
//! source being written while it is backed up needs no pause.
//!
//! Options: `keep` forgets all but the newest snapshots and collects what
//! only they reached (`Repo::gc` on the backup); `repack` re-plans the
//! backup's storage with `Repo::repack`, so an edit can be stored against
//! content the source itself no longer holds. Both are off by default. A
//! repacked backup still counts content it holds only as a derivation as
//! held, but the pieces of the source's own storage plans that the
//! backup's plan does not need are copied again by the next run (and
//! dropped by its repack).

use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Error, Id, Repo, Store};

/// Snapshot `n` of ref `r` is the backup's ref `backup/<n>/<r>`.
pub const SNAPSHOT_PREFIX: &str = "backup";
/// `backup-info/<n>`: snapshot `n`'s info text, written last.
pub const INFO_PREFIX: &str = "backup-info";

/// What a run reads back before it records a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verify {
    /// What this snapshot reaches that the last one did not.
    #[default]
    New,
    /// Everything the snapshot reaches.
    All,
    /// `All`, then `Repo::fsck_deep` over the whole backup.
    Fsck,
    None,
}

impl Verify {
    pub const WORDS: &'static [&'static str] = &["new", "all", "fsck", "none"];

    pub fn parse(word: &str) -> Option<Verify> {
        match word {
            "new" => Some(Verify::New),
            "all" => Some(Verify::All),
            "fsck" => Some(Verify::Fsck),
            "none" => Some(Verify::None),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub verify: Verify,
    /// Snapshots kept, newest first; 0 keeps all.
    pub keep: usize,
    /// Re-plan the backup's storage after the run.
    pub repack: bool,
    /// Most copy passes in a run (at least 2: before and after the refs
    /// are read).
    pub passes: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            verify: Verify::New,
            keep: 0,
            repack: false,
            passes: 3,
        }
    }
}

/// What a run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub snapshot: u64,
    pub refs: usize,
    /// Objects copied, and their stored bytes.
    pub objects: usize,
    pub bytes: u64,
    pub passes: usize,
    /// Files read back and checked against their ids.
    pub checked: usize,
    /// Snapshots forgotten (`keep`) and objects collected after.
    pub forgotten: usize,
    pub collected: usize,
    /// Content bytes before and after `repack`, when it ran.
    pub repacked: Option<(usize, usize)>,
}

/// A recorded snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub n: u64,
    pub refs: Vec<(String, Id)>,
    /// The info text's `key value` lines (`taken`, unix seconds; `refs`;
    /// `objects` and `bytes` the run added).
    pub info: BTreeMap<String, String>,
}

/// Ids the destination already holds. Once it has been repacked, content
/// may be held as a derivation only, so its ledger is asked too.
struct Have {
    ids: HashSet<Id>,
    repacked: bool,
}

impl Have {
    fn of<D: Store>(dest: &Repo<D>) -> Result<Have, Error> {
        Ok(Have {
            ids: dest.store.ids()?.into_iter().collect(),
            repacked: dest.store.get_ref(crate::repack::REPACKED_REF)?.is_some(),
        })
    }

    fn holds<D: Store>(&self, dest: &Repo<D>, id: &Id) -> Result<bool, Error> {
        Ok(self.ids.contains(id) || (self.repacked && dest.ledger()?.has_output(id)))
    }
}

/// Back `src` up into `dest` as a new snapshot of all of `src`'s refs.
pub fn backup<S: Store, D: Store + Sync>(
    src: &Repo<S>,
    dest: &mut Repo<D>,
    opts: &Options,
) -> Result<Report, Error> {
    let mut report = Report::default();
    let mut have = Have::of(dest)?;
    copy(src, dest, &mut have, &mut report)?;
    let refs = src.store.refs()?;
    if refs.is_empty() {
        return Err(Error::Exec(
            "the store has no refs: nothing to back up".into(),
        ));
    }
    let prev: Vec<Id> = snapshots(dest)?
        .last()
        .map(|s| s.refs.iter().map(|(_, id)| *id).collect())
        .unwrap_or_default();
    loop {
        copy(src, dest, &mut have, &mut report)?;
        dest.reset_projections();
        let failures = check(src, dest, &refs, &prev, opts.verify, &mut report)?;
        match failures.first() {
            None => break,
            Some(_) if report.passes < opts.passes.max(2) => continue,
            Some((id, e)) => {
                return Err(Error::Exec(format!(
                    "{} objects failed the backup's check (first {id}: {e}); no snapshot recorded",
                    failures.len()
                )));
            }
        }
    }
    report.refs = refs.len();
    report.snapshot = record(dest, &refs, &report)?;
    if opts.keep > 0 {
        (report.forgotten, report.collected) = forget(dest, opts.keep)?;
    }
    if opts.repack {
        let r = dest.repack()?;
        report.repacked = Some((r.before, r.after));
    }
    dest.store.sync()?;
    Ok(report)
}

/// One pass: every object `src` lists that `dest` does not hold, copied as
/// stored. An object deleted since the listing is skipped; the check finds
/// whether anything still needed it.
fn copy<S: Store, D: Store>(
    src: &Repo<S>,
    dest: &mut Repo<D>,
    have: &mut Have,
    report: &mut Report,
) -> Result<(), Error> {
    report.passes += 1;
    for id in src.store.ids()? {
        if have.holds(dest, &id)? {
            continue;
        }
        let encoded = match src.store.read(&id) {
            Ok(encoded) => encoded,
            Err(Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        dest.store.write(id, &encoded)?;
        have.ids.insert(id);
        report.objects += 1;
        report.bytes += encoded.len() as u64;
    }
    Ok(())
}

/// Read `refs` back from `dest`: every object they reach (that `src` also
/// has: a ref may name an id that is no object) must be held, and every
/// file must read back to its id. `Verify::New` skips what `prev` reached.
fn check<S: Store, D: Store>(
    src: &Repo<S>,
    dest: &Repo<D>,
    refs: &[(String, Id)],
    prev: &[Id],
    verify: Verify,
    report: &mut Report,
) -> Result<Vec<(Id, Error)>, Error> {
    if verify == Verify::None {
        return Ok(Vec::new());
    }
    let skip = match verify {
        Verify::New => dest.reachable_from(prev.to_vec(), &HashSet::new())?.0,
        _ => HashSet::new(),
    };
    let roots = refs.iter().map(|(_, id)| *id).collect();
    let (objects, files) = dest.reachable_from(roots, &skip)?;
    let mut failures = Vec::new();
    for id in objects {
        if !dest.has_content(&id)? && src.store.has(&id) {
            failures.push((id, Error::NotFound(id)));
        }
    }
    let mut seen = HashSet::new();
    for id in files.into_iter().filter(|id| seen.insert(*id)) {
        report.checked += 1;
        match dest.read_content(&id) {
            Ok(bytes) if Id::of_content(&bytes) == id => {}
            Ok(_) => failures.push((id, Error::Corrupt(id))),
            Err(e) => failures.push((id, e)),
        }
    }
    if verify == Verify::Fsck {
        failures.extend(dest.fsck_deep()?);
    }
    Ok(failures)
}

/// Write the snapshot's refs, then its info ref (the commit point).
fn record<D: Store>(
    dest: &mut Repo<D>,
    refs: &[(String, Id)],
    report: &Report,
) -> Result<u64, Error> {
    let n = dest
        .store
        .refs()?
        .iter()
        .filter_map(|(name, _)| snapshot_number(name))
        .max()
        .map_or(1, |n| n + 1);
    for (name, id) in refs {
        dest.store
            .set_ref(&format!("{SNAPSHOT_PREFIX}/{n}/{name}"), None, *id)?;
    }
    let taken = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let text = format!(
        "taken {taken}\nrefs {}\nobjects {}\nbytes {}\n",
        refs.len(),
        report.objects,
        report.bytes
    );
    let info = dest.put_content(text.as_bytes())?.id;
    dest.store
        .set_ref(&format!("{INFO_PREFIX}/{n}"), None, info)?;
    Ok(n)
}

/// The snapshot a backup ref belongs to.
fn snapshot_number(name: &str) -> Option<u64> {
    let n = match name.strip_prefix(SNAPSHOT_PREFIX)?.strip_prefix('/') {
        Some(rest) => rest.split_once('/')?.0,
        None => name.strip_prefix(INFO_PREFIX)?.strip_prefix('/')?,
    };
    n.parse().ok()
}

/// The recorded snapshots, oldest first.
pub fn snapshots<B: Store>(backup: &Repo<B>) -> Result<Vec<Snapshot>, Error> {
    let mut refs: BTreeMap<u64, Vec<(String, Id)>> = BTreeMap::new();
    let mut infos = BTreeMap::new();
    for (name, id) in backup.store.refs()? {
        let Some(n) = snapshot_number(&name) else {
            continue;
        };
        match name
            .strip_prefix(SNAPSHOT_PREFIX)
            .and_then(|r| r.strip_prefix('/'))
        {
            Some(rest) => {
                let (_, r) = rest.split_once('/').expect("a snapshot number");
                refs.entry(n).or_default().push((r.to_string(), id));
            }
            None => {
                infos.insert(n, id);
            }
        }
    }
    infos
        .into_iter()
        .map(|(n, info)| {
            let text = String::from_utf8_lossy(&backup.read_content(&info)?).into_owned();
            let info = text
                .lines()
                .filter_map(|l| l.split_once(' '))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Ok(Snapshot {
                n,
                refs: refs.remove(&n).unwrap_or_default(),
                info,
            })
        })
        .collect()
}

/// Forget all but the newest `keep` snapshots (and any a cut-off run left),
/// then collect what only they reached. Info refs go first, so a forget cut
/// off leaves snapshots that are not listed, never listed ones with refs
/// missing. Returns the snapshots forgotten and the objects collected.
pub fn forget<D: Store>(dest: &mut Repo<D>, keep: usize) -> Result<(usize, usize), Error> {
    let complete: Vec<u64> = snapshots(dest)?.iter().map(|s| s.n).collect();
    let kept: HashSet<u64> = complete.iter().rev().take(keep).copied().collect();
    let mut forgotten = HashSet::new();
    let mut refs = dest.store.refs()?;
    // `backup-info/` sorts after `backup/`: take the info refs first.
    refs.sort_by_key(|(name, _)| !name.starts_with(INFO_PREFIX));
    for (name, id) in refs {
        match snapshot_number(&name) {
            Some(n) if !kept.contains(&n) => {
                dest.store.delete_ref(&name, id)?;
                forgotten.insert(n);
            }
            _ => {}
        }
    }
    if forgotten.is_empty() {
        return Ok((0, 0));
    }
    dest.reset_projections();
    let collected = dest.gc()?;
    dest.store.sync()?;
    Ok((forgotten.len(), collected))
}

/// Restore snapshot `n` (the newest when `None`) of `backup` into `dest`,
/// a store with no refs: copy the objects, check everything the snapshot
/// reaches, then set its refs under their own names. `prune` collects what
/// the snapshot does not reach (other snapshots' objects).
pub fn restore<B: Store, T: Store>(
    backup: &Repo<B>,
    n: Option<u64>,
    dest: &mut Repo<T>,
    prune: bool,
) -> Result<Report, Error> {
    if !dest.store.refs()?.is_empty() {
        return Err(Error::Exec(
            "restore writes into a store with no refs".into(),
        ));
    }
    let snaps = snapshots(backup)?;
    let snap = match n {
        Some(n) => snaps.iter().find(|s| s.n == n),
        None => snaps.last(),
    }
    .ok_or_else(|| {
        Error::Exec(format!(
            "no snapshot {}",
            n.map_or("at all".into(), |n| n.to_string())
        ))
    })?;
    let mut report = Report {
        snapshot: snap.n,
        refs: snap.refs.len(),
        ..Report::default()
    };
    let mut have = Have::of(dest)?;
    copy(backup, dest, &mut have, &mut report)?;
    dest.reset_projections();
    let failures = check(backup, dest, &snap.refs, &[], Verify::All, &mut report)?;
    if let Some((id, e)) = failures.first() {
        return Err(Error::Exec(format!(
            "{} objects failed the restore's check (first {id}: {e}); no refs set",
            failures.len()
        )));
    }
    for (name, id) in &snap.refs {
        dest.store.set_ref(name, None, *id)?;
    }
    if prune {
        dest.reset_projections();
        report.collected = dest.gc()?;
    }
    dest.store.sync()?;
    Ok(report)
}
