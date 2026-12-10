//! Raw storage: encoded objects by id, plus refs (the only mutable state).
//! Stores do no verification; `Repo` checks hashes on every read.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use crate::{Error, Id};

pub trait Store {
    /// Write `encoded` under `id` unless present. Returns true if newly written.
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error>;
    /// Atomically replace the encoding stored under `id` (written or not).
    /// Callers must only swap encodings of the same object or content.
    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error>;
    fn read(&self, id: &Id) -> Result<Vec<u8>, Error>;
    /// The first `n` bytes of the encoding stored under `id`, or all of it
    /// if it is shorter. A store that can read part of an object (a file, a
    /// range GET) fetches only those bytes; the default reads it all and
    /// cuts it (E135).
    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        let mut out = self.read(id)?;
        out.truncate(n);
        Ok(out)
    }
    /// Length of the encoding stored under `id` (E147). A store that keeps
    /// lengths (a file's size, a pack's index) answers without reading the
    /// object; the default reads it.
    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        self.read(id).map(|b| b.len())
    }
    fn has(&self, id: &Id) -> bool;
    fn ids(&self) -> Result<Vec<Id>, Error>;
    /// Every stored object's id and the first `n` bytes of its encoding, in
    /// no set order (E367), for passes over the whole store such as the
    /// ledger's build. `f` must not call the store. The default lists the ids
    /// and reads each head; a store that can read its records in one pass
    /// overrides it.
    fn heads(&self, n: usize, f: &mut dyn FnMut(Id, &[u8])) -> Result<(), Error> {
        for id in self.ids()? {
            match self.read_head(&id, n) {
                Ok(head) => f(id, &head),
                // Deleted by another handle since the listing (E292).
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    /// Stored ids starting with `prefix` (an abbreviated id, as in git).
    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error>;
    fn delete(&mut self, id: &Id) -> Result<(), Error>;

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error>;
    /// Compare-and-swap: move `name` to `new` only if it currently equals `expected`.
    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error>;
    fn refs(&self) -> Result<Vec<(String, Id)>, Error>;
    /// Compare-and-swap delete (E266): remove `name` only if it currently
    /// points at `expected`. Stores that cannot remove a ref refuse.
    fn delete_ref(&mut self, name: &str, expected: Id) -> Result<(), Error> {
        let _ = (name, expected);
        Err(Error::Exec("this store cannot delete refs".into()))
    }
    /// Make every object written so far durable without moving a ref
    /// (E268), and every ref moved with [`Store::set_refs_later`] (E677).
    /// A store that writes at once has nothing to do.
    fn sync(&mut self) -> Result<(), Error> {
        Ok(())
    }
    /// Move several refs, each a compare-and-swap as in `set_ref` (E671).
    /// Each ref moves atomically and every expected value is checked before
    /// any moves; the batch as a whole is not atomic. A store that syncs a
    /// ref move makes the objects and the batch's refs durable with as few
    /// syncs as it can instead of one round each. Names must be distinct.
    /// The default moves them one at a time.
    fn set_refs(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        for (name, expected, _) in refs {
            if self.get_ref(name)? != *expected {
                return Err(Error::RefConflict(name.clone()));
            }
        }
        for (name, expected, new) in refs {
            self.set_ref(name, *expected, *new)?;
        }
        Ok(())
    }
    /// Move refs as [`Store::set_refs`] does, for refs whose loss in a
    /// crash costs only work done again, as the step cache's (E677). A
    /// store that keeps a ref after the objects it reaches, in order,
    /// without a sync (the pack store's ref log: records in one file, read
    /// back up to the first bad one) moves them at once and makes them
    /// durable at its next sync, ref move or close: a crash before then
    /// loses them, never a ref ahead of what it names. The pack store with
    /// ref files keeps them in memory until then and writes them as files
    /// after the objects (E684). Every other store keeps the default, which
    /// is `set_refs`, durable at once.
    fn set_refs_later(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        self.set_refs(refs)
    }
    /// Whether refs moved with [`Store::set_refs_later`] wait for the next
    /// [`Store::sync`] (true) or are durable at once (false, the default).
    /// A caller that wants them durable now moves them later and syncs
    /// (E678): on the pack store a record each and one sync, or with ref
    /// files alone (E684) a file each and one round of syncs.
    fn later_refs_wait(&self) -> bool {
        false
    }
    /// Hold object writes until the next ref move, as
    /// `FsStore::open_deferred` does (E674), so a step batch's objects
    /// share its refs' round of syncs; `false` makes what still waits
    /// durable and writes each object durably again. Returns whether
    /// writes were held already. A store whose writes wait for a ref move
    /// anyway, or that never syncs, keeps the default, which does nothing.
    fn hold_writes(&mut self, hold: bool) -> Result<bool, Error> {
        let _ = hold;
        Ok(false)
    }
}

/// A store several `Repo`s share (E232): each call takes a lock for that
/// one object or ref only, so readers working from fixed roots interleave
/// with a writer object by object instead of waiting for its whole append.
/// Objects are immutable once written and a reader holds the roots it
/// started from, so what it reads does not change under it. Clones share
/// the store.
pub struct SharedStore<S>(std::sync::Arc<std::sync::RwLock<S>>);

impl<S> Clone for SharedStore<S> {
    fn clone(&self) -> Self {
        SharedStore(self.0.clone())
    }
}

impl<S: Store> SharedStore<S> {
    pub fn new(store: S) -> SharedStore<S> {
        SharedStore(std::sync::Arc::new(std::sync::RwLock::new(store)))
    }

    fn r(&self) -> std::sync::RwLockReadGuard<'_, S> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    fn w(&self) -> std::sync::RwLockWriteGuard<'_, S> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }
}

impl<S: Store> Store for SharedStore<S> {
    fn sync(&mut self) -> Result<(), Error> {
        self.w().sync()
    }
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        self.w().write(id, encoded)
    }
    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.w().replace(id, encoded)
    }
    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        self.r().read(id)
    }
    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        self.r().read_head(id, n)
    }
    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        self.r().stored_len(id)
    }
    fn has(&self, id: &Id) -> bool {
        self.r().has(id)
    }
    fn ids(&self) -> Result<Vec<Id>, Error> {
        self.r().ids()
    }
    fn heads(&self, n: usize, f: &mut dyn FnMut(Id, &[u8])) -> Result<(), Error> {
        self.r().heads(n, f)
    }
    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        self.r().ids_with_prefix(prefix)
    }
    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        self.w().delete(id)
    }
    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        self.r().get_ref(name)
    }
    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        self.w().set_ref(name, expected, new)
    }
    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        self.r().refs()
    }
    fn delete_ref(&mut self, name: &str, expected: Id) -> Result<(), Error> {
        self.w().delete_ref(name, expected)
    }
    fn set_refs(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        self.w().set_refs(refs)
    }
    fn set_refs_later(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        self.w().set_refs_later(refs)
    }
    fn later_refs_wait(&self) -> bool {
        self.r().later_refs_wait()
    }
    fn hold_writes(&mut self, hold: bool) -> Result<bool, Error> {
        self.w().hold_writes(hold)
    }
}

/// Ref names are `/`-separated segments of `[A-Za-z0-9._-]`, none starting with `.`.
pub fn check_ref_name(name: &str) -> Result<(), Error> {
    let ok = name.split('/').all(|seg| {
        !seg.is_empty()
            && !seg.starts_with('.')
            && !seg.ends_with(".lock")
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    });
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidName(name.into()))
    }
}

#[derive(Default)]
pub struct MemStore {
    objects: BTreeMap<Id, Vec<u8>>,
    refs: HashMap<String, Id>,
}

impl Store for MemStore {
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        if self.objects.contains_key(&id) {
            return Ok(false);
        }
        self.objects.insert(id, encoded.to_vec());
        Ok(true)
    }

    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.objects.insert(id, encoded.to_vec());
        Ok(())
    }

    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        self.objects.get(id).cloned().ok_or(Error::NotFound(*id))
    }

    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        self.objects
            .get(id)
            .map(Vec::len)
            .ok_or(Error::NotFound(*id))
    }

    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        let bytes = self.objects.get(id).ok_or(Error::NotFound(*id))?;
        Ok(bytes[..n.min(bytes.len())].to_vec())
    }

    fn has(&self, id: &Id) -> bool {
        self.objects.contains_key(id)
    }

    fn ids(&self) -> Result<Vec<Id>, Error> {
        Ok(self.objects.keys().copied().collect())
    }

    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        Ok(self
            .objects
            .range(Id::from_bytes(prefix_start(prefix))..)
            .map(|(id, _)| *id)
            .take_while(|id| id.as_bytes().starts_with(prefix))
            .collect())
    }

    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        self.objects.remove(id);
        Ok(())
    }

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        check_ref_name(name)?;
        Ok(self.refs.get(name).copied())
    }

    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        if self.get_ref(name)? != expected {
            return Err(Error::RefConflict(name.into()));
        }
        self.refs.insert(name.into(), new);
        Ok(())
    }

    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        Ok(self.refs.iter().map(|(k, v)| (k.clone(), *v)).collect())
    }

    fn delete_ref(&mut self, name: &str, expected: Id) -> Result<(), Error> {
        if self.get_ref(name)? != Some(expected) {
            return Err(Error::RefConflict(name.into()));
        }
        self.refs.remove(name);
        Ok(())
    }
}

/// A store read through to `base` that keeps what it writes in memory
/// (E711): a reader can build a layer of shipped config and lock objects
/// against `base` without writing to it. Refs set here stay here too, and
/// a delete removes only what was written here.
pub struct Overlay<S> {
    pub base: S,
    top: MemStore,
}

impl<S> Overlay<S> {
    pub fn new(base: S) -> Overlay<S> {
        Overlay {
            base,
            top: MemStore::default(),
        }
    }
}

impl<S: Store> Store for Overlay<S> {
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        if self.base.has(&id) {
            return Ok(false);
        }
        self.top.write(id, encoded)
    }

    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.top.replace(id, encoded)
    }

    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        if self.top.has(id) {
            self.top.read(id)
        } else {
            self.base.read(id)
        }
    }

    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        if self.top.has(id) {
            self.top.read_head(id, n)
        } else {
            self.base.read_head(id, n)
        }
    }

    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        if self.top.has(id) {
            self.top.stored_len(id)
        } else {
            self.base.stored_len(id)
        }
    }

    fn has(&self, id: &Id) -> bool {
        self.top.has(id) || self.base.has(id)
    }

    fn ids(&self) -> Result<Vec<Id>, Error> {
        let mut ids: std::collections::BTreeSet<Id> = self.base.ids()?.into_iter().collect();
        ids.extend(self.top.ids()?);
        Ok(ids.into_iter().collect())
    }

    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        let mut ids: std::collections::BTreeSet<Id> =
            self.base.ids_with_prefix(prefix)?.into_iter().collect();
        ids.extend(self.top.ids_with_prefix(prefix)?);
        Ok(ids.into_iter().collect())
    }

    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        self.top.delete(id)
    }

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        match self.top.get_ref(name)? {
            Some(id) => Ok(Some(id)),
            None => self.base.get_ref(name),
        }
    }

    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        if self.get_ref(name)? != expected {
            return Err(Error::RefConflict(name.into()));
        }
        let here = self.top.get_ref(name)?;
        self.top.set_ref(name, here, new)
    }

    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        let mut refs: BTreeMap<String, Id> = self.base.refs()?.into_iter().collect();
        refs.extend(self.top.refs()?);
        Ok(refs.into_iter().collect())
    }
}

/// Git-style layout: `objects/<hex[..2]>/<hex[2..]>` and `refs/<name>`.
pub struct FsStore {
    root: PathBuf,
    /// E227: with `open_deferred`, objects written since the last ref move,
    /// under their temporary names. Made durable and renamed into place
    /// before the next ref move (`sync`).
    pending: Option<BTreeMap<Id, PathBuf>>,
    /// E300: with `open_deferred`, stored objects deleted since the last
    /// ref move. They read as gone at once, but their files are removed
    /// only after the waiting objects are durable (`sync`): a put that
    /// replaces a stored copy with a derivation deletes the copy, and
    /// removing it first lost the content when the process died before
    /// the derivation was durable.
    dropping: std::collections::BTreeSet<Id>,
}

impl FsStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<FsStore, Error> {
        let root = root.into();
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("refs"))?;
        Ok(FsStore {
            root,
            pending: None,
            dropping: Default::default(),
        })
    }

    /// The store at `root` as it is, for a reader: unlike [`FsStore::open`]
    /// it creates nothing, so a read of a missing store finds nothing
    /// (E713: the two directories were most of a config read's opening).
    pub fn at(root: impl Into<PathBuf>) -> FsStore {
        FsStore {
            root: root.into(),
            pending: None,
            dropping: Default::default(),
        }
    }

    /// The same layout, but an object is made durable only when a ref next
    /// moves, so a burst of writes costs one round of syncs instead of one
    /// sync each (E227). Until then it waits under a temporary name in its
    /// directory: a crash leaves only temporary files (`.pending-*`, never
    /// read), never a partial object under its id, and no ref can name an
    /// object that is not durable.
    pub fn open_deferred(root: impl Into<PathBuf>) -> Result<FsStore, Error> {
        let mut s = FsStore::open(root)?;
        s.pending = Some(BTreeMap::new());
        Ok(s)
    }

    fn path(&self, id: &Id) -> PathBuf {
        let hex = id.to_hex();
        self.root.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    /// Where `id`'s bytes are now: its waiting file, or its own path.
    fn located(&self, id: &Id) -> PathBuf {
        match self.pending.as_ref().and_then(|p| p.get(id)) {
            Some(tmp) => tmp.clone(),
            None => self.path(id),
        }
    }

    /// Make every waiting object durable and move it to its own path
    /// (E227). Nothing to do for a store opened with `open`. On Apple
    /// systems each file gets a plain fsync and the ref's own sync, a full
    /// flush of the drive, makes them durable together.
    /// Remove the temporary files that writer processes which have died
    /// left in `objects/` (E302): `.tmp-*` from a write cut off before its
    /// rename and, with `open_deferred`, `.pending-*` objects never synced.
    /// Neither is ever read. A file is removed only if the process id in
    /// its name is not this process and no process with that id runs, so
    /// call it only on a store whose writers all run on this machine (and
    /// in this process namespace): one on another machine looks dead. A
    /// reused process id keeps its files, which is safe. Returns the number
    /// removed; on systems other than Linux and Apple ones, removes nothing.
    pub fn clean_temporaries(&self) -> Result<usize, Error> {
        let mut removed = 0;
        for dir in fs::read_dir(self.root.join("objects"))? {
            let dir = dir?;
            if !dir.file_type()?.is_dir() {
                continue;
            }
            for file in fs::read_dir(dir.path())? {
                let file = file?;
                let name = file.file_name().to_string_lossy().into_owned();
                let Some(rest) = name
                    .strip_prefix(".tmp-")
                    .or_else(|| name.strip_prefix(".pending-"))
                else {
                    continue;
                };
                let Ok(pid) = rest.split('-').next().unwrap_or("").parse::<u32>() else {
                    continue;
                };
                if pid == std::process::id() || process_may_run(pid) {
                    continue;
                }
                match fs::remove_file(file.path()) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(removed)
    }

    pub fn sync(&mut self) -> Result<(), Error> {
        self.sync_pending()?;
        // Only now, with what replaces them durable (E300).
        while let Some(id) = self.dropping.pop_first() {
            match fs::remove_file(self.path(&id)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    self.dropping.insert(id);
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }

    fn sync_pending(&mut self) -> Result<(), Error> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(());
        };
        // Linux: one syncfs writes every waiting file and directory entry
        // (renames included) instead of one fsync each.
        #[cfg(target_os = "linux")]
        if !pending.is_empty() {
            let mut moved = Vec::new();
            while let Some((id, tmp)) = pending.pop_first() {
                let hex = id.to_hex();
                let path = self.root.join("objects").join(&hex[..2]).join(&hex[2..]);
                if let Err(e) = fs::rename(&tmp, &path) {
                    pending.insert(id, tmp);
                    return Err(e.into());
                }
                moved.push(path);
            }
            use std::os::fd::AsRawFd;
            let root = fs::File::open(&self.root)?;
            // SAFETY: syncfs on an open descriptor held for the call.
            if unsafe { libc::syncfs(root.as_raw_fd()) } != 0 {
                // Not known durable: remove them (absent before `write`),
                // so no later write skips one that a crash may have cut.
                let e = io::Error::last_os_error();
                for path in moved {
                    let _ = fs::remove_file(path);
                }
                return Err(e.into());
            }
            return Ok(());
        }
        let mut dirs = std::collections::BTreeSet::new();
        while let Some((id, tmp)) = pending.pop_first() {
            let done = push_to_disk(&fs::File::open(&tmp)?).and_then(|()| {
                let hex = id.to_hex();
                let path = self.root.join("objects").join(&hex[..2]).join(&hex[2..]);
                fs::rename(&tmp, &path)?;
                dirs.insert(path.parent().unwrap().to_path_buf());
                Ok(())
            });
            if let Err(e) = done {
                pending.insert(id, tmp); // still waiting; the ref does not move
                return Err(e.into());
            }
        }
        for dir in dirs {
            push_to_disk(&fs::File::open(dir)?)?;
        }
        Ok(())
    }
}

impl Drop for FsStore {
    /// Objects written but never named by a ref are still kept, as with
    /// `open`: a later process may name them (`ikam put`, then a commit).
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

/// False only when no process with id `pid` exists (E302); true when it
/// may, including when this system cannot tell.
fn process_may_run(pid: u32) -> bool {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return true;
        };
        // SAFETY: signal 0 only checks that the process exists.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = pid;
        true
    }
}

/// Write a file's data to the drive: `sync_all`, except on Apple systems,
/// where `sync_all` also flushes the drive's cache (F_FULLFSYNC) and a plain
/// fsync is enough before a later full flush.
fn push_to_disk(file: &fs::File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: fsync on an open descriptor this function borrows.
        if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_vendor = "apple"))]
    file.sync_all()
}

/// Make the data of several files just written durable with as few syncs
/// as the system allows (E671): one syncfs of `root`'s filesystem on Linux;
/// on Apple systems a plain fsync each and one full flush of the drive's
/// cache; elsewhere a full sync each.
pub(crate) fn sync_files(root: &std::path::Path, files: &[&fs::File]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if files.is_empty() {
            return Ok(());
        }
        let dir = fs::File::open(root)?;
        // SAFETY: syncfs on an open descriptor held for the call.
        if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_vendor = "apple")]
    {
        let _ = root;
        let Some((last, rest)) = files.split_last() else {
            return Ok(());
        };
        for f in rest {
            push_to_disk(f)?;
        }
        last.sync_all() // F_FULLFSYNC: the drive's cache, the rest included
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = root;
        files.iter().try_for_each(|f| f.sync_all())
    }
}

/// The smallest id starting with `prefix`.
fn prefix_start(prefix: &[u8]) -> [u8; 32] {
    let mut start = [0u8; 32];
    let n = prefix.len().min(32);
    start[..n].copy_from_slice(&prefix[..n]);
    start
}

/// Write-then-rename so a crash never leaves a partial file in place.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), Error> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    // Unique per process and write (E299): two handles on one directory
    // in one process (two threads) once shared one name, so one renamed the
    // other's half-written file into place under its own id.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{n}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn not_found_as<T>(r: io::Result<T>, missing: impl FnOnce() -> Error) -> Result<T, Error> {
    r.map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            Error::Io(e)
        }
    })
}

impl FsStore {
    /// Run `f` holding the lock of ref `name` (its file, the lock file and
    /// the ref's path). The lock file serializes writers through an OS lock
    /// on it, not its existence: a writer killed mid-update leaves the file
    /// behind, and an existence lock would refuse every later update of the
    /// ref (E122). The OS drops the lock with the process. On an error the
    /// lock file is removed.
    fn with_ref_lock(
        &mut self,
        name: &str,
        f: impl FnOnce(&Self, &mut fs::File, &std::path::Path, &std::path::Path) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (mut file, lock, path) = self.take_ref_lock(name)?;
        let result = f(self, &mut file, &lock, &path);
        if result.is_err() {
            let _ = fs::remove_file(&lock);
        }
        result
    }

    /// The lock file for ref `name`, locked and empty, with its path and the
    /// ref's own path.
    fn take_ref_lock(&self, name: &str) -> Result<(fs::File, PathBuf, PathBuf), Error> {
        let path = self.root.join("refs").join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let lock = path.with_file_name(format!(
            "{}.lock",
            path.file_name().unwrap().to_string_lossy()
        ));
        let conflict = || Error::RefConflict(name.into());
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .map_err(|_| conflict())?;
        file.try_lock().map_err(|_| conflict())?;
        // The file locked must still be the one at the lock path: a writer
        // that opened it just before another renamed it into place holds
        // the ref file itself.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = file.metadata()?.ino();
            if fs::metadata(&lock).map(|m| m.ino()).ok() != Some(held) {
                return Err(conflict());
            }
        }
        file.set_len(0)?;
        Ok((file, lock, path))
    }
}

impl Store for FsStore {
    fn sync(&mut self) -> Result<(), Error> {
        FsStore::sync(self)
    }
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        // Deleted since the last ref move: its file is still in place.
        if self.dropping.remove(&id) {
            return Ok(true);
        }
        if self.has(&id) {
            return Ok(false);
        }
        let path = self.path(&id);
        match self.pending.as_mut() {
            None => write_atomic(&path, encoded)?,
            Some(pending) => {
                let dir = path.parent().unwrap();
                fs::create_dir_all(dir)?;
                let name = path.file_name().unwrap().to_string_lossy();
                // Unique per handle and write, so two handles never share one.
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let tmp = dir.join(format!(".pending-{}-{n}-{name}", std::process::id()));
                fs::write(&tmp, encoded)?;
                pending.insert(id, tmp);
            }
        }
        Ok(true)
    }

    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        // A replacement is durable at once, as with `open` (rename is atomic
        // over an old file); a waiting copy of the same object is let go.
        if let Some(tmp) = self.pending.as_mut().and_then(|p| p.remove(&id)) {
            let _ = fs::remove_file(tmp);
        }
        self.dropping.remove(&id);
        write_atomic(&self.path(&id), encoded)
    }

    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        if self.dropping.contains(id) {
            return Err(Error::NotFound(*id));
        }
        not_found_as(fs::read(self.located(id)), || Error::NotFound(*id))
    }

    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        if self.dropping.contains(id) {
            return Err(Error::NotFound(*id));
        }
        not_found_as(fs::metadata(self.located(id)), || Error::NotFound(*id))
            .map(|m| m.len() as usize)
    }

    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        use std::io::Read;
        if self.dropping.contains(id) {
            return Err(Error::NotFound(*id));
        }
        let file = not_found_as(fs::File::open(self.located(id)), || Error::NotFound(*id))?;
        let mut out = Vec::with_capacity(n);
        file.take(n as u64).read_to_end(&mut out)?;
        Ok(out)
    }

    fn has(&self, id: &Id) -> bool {
        if self.dropping.contains(id) {
            return false;
        }
        self.pending.as_ref().is_some_and(|p| p.contains_key(id)) || self.path(id).exists()
    }

    fn ids(&self) -> Result<Vec<Id>, Error> {
        let mut out = Vec::new();
        for dir in fs::read_dir(self.root.join("objects"))? {
            let dir = dir?;
            let prefix = dir.file_name().to_string_lossy().into_owned();
            for file in fs::read_dir(dir.path())? {
                let name = file?.file_name().to_string_lossy().into_owned();
                if let Ok(id) = format!("{prefix}{name}").parse() {
                    out.push(id);
                }
            }
        }
        if let Some(pending) = &self.pending {
            out.extend(pending.keys());
        }
        out.retain(|id| !self.dropping.contains(id));
        // Directory order depends on the filesystem (ext4 hashes names with a
        // per-filesystem seed, APFS sorts them). Callers that pick among
        // equal choices in id order then store the same encodings everywhere,
        // as from a `MemStore` (E136).
        out.sort_unstable();
        Ok(out)
    }

    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        let Some(first) = prefix.first() else {
            return self.ids();
        };
        let dir = self.root.join("objects").join(format!("{first:02x}"));
        let entries = match fs::read_dir(dir) {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for file in entries.into_iter().flatten() {
            let name = file?.file_name().to_string_lossy().into_owned();
            if let Ok(id) = format!("{first:02x}{name}").parse::<Id>()
                && id.as_bytes().starts_with(prefix)
            {
                out.push(id);
            }
        }
        if let Some(pending) = &self.pending {
            out.extend(
                pending
                    .keys()
                    .filter(|id| id.as_bytes().starts_with(prefix)),
            );
        }
        out.retain(|id| !self.dropping.contains(id));
        out.sort_unstable(); // as `ids` (E136)
        Ok(out)
    }

    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        if let Some(tmp) = self.pending.as_mut().and_then(|p| p.remove(id)) {
            fs::remove_file(tmp)?;
            return Ok(());
        }
        if self.pending.is_some() {
            // Deferred (E300): gone now, removed at the next sync.
            if self.dropping.contains(id) || !self.path(id).exists() {
                return Err(Error::NotFound(*id));
            }
            self.dropping.insert(*id);
            return Ok(());
        }
        not_found_as(fs::remove_file(self.path(id)), || Error::NotFound(*id))
    }

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        check_ref_name(name)?;
        match fs::read_to_string(self.root.join("refs").join(name)) {
            Ok(s) => Ok(Some(s.trim().parse()?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        check_ref_name(name)?;
        self.sync()?; // E227: what the ref names is durable before it moves
        self.with_ref_lock(name, |this, file, lock, path| {
            if this.get_ref(name)? != expected {
                return Err(Error::RefConflict(name.into()));
            }
            file.write_all(format!("{new}\n").as_bytes())?;
            file.sync_all()?;
            fs::rename(lock, path)?;
            Ok(())
        })
    }

    fn delete_ref(&mut self, name: &str, expected: Id) -> Result<(), Error> {
        check_ref_name(name)?;
        self.with_ref_lock(name, |this, _, lock, path| {
            if this.get_ref(name)? != Some(expected) {
                return Err(Error::RefConflict(name.into()));
            }
            fs::remove_file(path)?;
            fs::remove_file(lock)?;
            Ok(())
        })
    }

    /// E671: one sync for the objects, every ref's lock taken, checked and
    /// written, one round of syncs for all of them (`sync_files`), then
    /// each renamed into place.
    fn set_refs(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        for (name, _, _) in refs {
            check_ref_name(name)?;
        }
        if refs.len() < 2 {
            return (refs.iter()).try_for_each(|(n, e, new)| self.set_ref(n, *e, *new));
        }
        self.sync()?; // E227: what the refs name is durable before they move
        let mut held: Vec<(fs::File, PathBuf, PathBuf)> = Vec::with_capacity(refs.len());
        let mut moved = 0;
        let result = (|| {
            for (name, expected, new) in refs {
                held.push(self.take_ref_lock(name)?);
                if self.get_ref(name)? != *expected {
                    return Err(Error::RefConflict(name.clone()));
                }
                let file = &mut held.last_mut().unwrap().0;
                file.write_all(format!("{new}\n").as_bytes())?;
            }
            let files: Vec<&fs::File> = held.iter().map(|(f, _, _)| f).collect();
            sync_files(&self.root, &files)?;
            for (_, lock, path) in &held {
                fs::rename(lock, path)?;
                moved += 1;
            }
            Ok(())
        })();
        if result.is_err() {
            for (_, lock, _) in &held[moved..] {
                let _ = fs::remove_file(lock);
            }
        }
        result
    }

    /// E674: as `open_deferred` while held; released, what waits is made
    /// durable first.
    fn hold_writes(&mut self, hold: bool) -> Result<bool, Error> {
        let held = self.pending.is_some();
        if hold && !held {
            self.pending = Some(BTreeMap::new());
        } else if !hold && held {
            self.sync()?;
            self.pending = None;
        }
        Ok(held)
    }

    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        let mut out = Vec::new();
        let mut stack = vec![self.root.join("refs")];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(rel) = path.strip_prefix(self.root.join("refs")) {
                    let name = rel.to_string_lossy().into_owned();
                    if let Ok(Some(id)) = self.get_ref(&name) {
                        out.push((name, id));
                    }
                }
            }
        }
        Ok(out)
    }
}
