//! E579: backups as incremental snapshots of a store's refs.

use ikam_kernel::backup::{self, Options, Verify};
use ikam_kernel::{Edit, FsStore, Id, MemStore, Object, Repo, SharedStore, Store};

/// Deterministic text: `words` words from a small vocabulary.
fn text(seed: u64, words: usize) -> Vec<u8> {
    const VOCAB: [&str; 12] = [
        "invoice", "total", "the", "of", "graph", "node", "edge", "fragment", "store", "ref",
        "delta", "snapshot",
    ];
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut out = String::new();
    for i in 0..words {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push_str(VOCAB[(x >> 33) as usize % VOCAB.len()]);
        out.push(if i % 13 == 12 { '\n' } else { ' ' });
    }
    out.into_bytes()
}

/// Put `files` into the tree at `name` and commit.
fn commit<S: Store>(repo: &mut Repo<S>, name: &str, files: &[(&str, Vec<u8>)], msg: &str) -> Id {
    let root = repo
        .store()
        .get_ref(name)
        .unwrap()
        .map(|c| ikam_kernel::snapshot::tree_of(repo, &c).unwrap());
    let edits: Vec<Edit> = files
        .iter()
        .map(|(path, bytes)| Edit::Put {
            path: path.to_string(),
            id: repo.put_content(bytes).unwrap().id,
        })
        .collect();
    let tree = repo.edit_tree(root, &edits).unwrap();
    repo.commit(name, tree, msg).unwrap()
}

/// The bytes of `path` in the tree `rev` names.
fn file<S: Store>(repo: &Repo<S>, rev: &str, path: &str) -> Vec<u8> {
    let commit = repo.resolve(rev).unwrap();
    let tree = ikam_kernel::snapshot::tree_of(repo, &commit).unwrap();
    let Object::Tree(entries) = repo.get(&tree).unwrap() else {
        panic!("{tree}: not a tree");
    };
    let entry = entries.iter().find(|e| e.name == path).unwrap();
    repo.read_content(&entry.id).unwrap()
}

fn restored<S: Store>(backup: &Repo<S>, n: Option<u64>, prune: bool) -> Repo<MemStore> {
    let mut out = Repo::new(MemStore::default());
    backup::restore(backup, n, &mut out, prune).unwrap();
    assert!(out.fsck_deep().unwrap().is_empty());
    out
}

#[test]
fn a_run_copies_only_what_is_new_and_each_snapshot_restores_exactly() {
    let mut src = Repo::new(MemStore::default());
    let a = text(1, 6000);
    let b = text(2, 6000);
    commit(
        &mut src,
        "main",
        &[("a.txt", a.clone()), ("b.txt", b.clone())],
        "one",
    );
    let mut dest = Repo::new(MemStore::default());
    let first = backup::backup(&src, &mut dest, &Options::default()).unwrap();
    assert_eq!(first.snapshot, 1);
    assert!(first.objects > 0 && first.checked >= 2);

    let mut a2 = a.clone();
    a2.splice(1000..1000, b"one edit in the middle ".iter().copied());
    commit(&mut src, "main", &[("a.txt", a2.clone())], "two");
    let second = backup::backup(&src, &mut dest, &Options::default()).unwrap();
    assert_eq!(second.snapshot, 2);
    // An edit costs the backup what it cost the store, not a copy of a.txt.
    assert!(second.bytes < first.bytes / 4, "{second:?} vs {first:?}");

    let third = backup::backup(&src, &mut dest, &Options::default()).unwrap();
    assert_eq!((third.snapshot, third.objects, third.bytes), (3, 0, 0));

    let snaps = backup::snapshots(&dest).unwrap();
    assert_eq!(snaps.iter().map(|s| s.n).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(snaps[1].info["objects"], second.objects.to_string());
    let one = restored(&dest, Some(1), true);
    assert_eq!(file(&one, "main", "a.txt"), a);
    assert_eq!(file(&one, "main", "b.txt"), b);
    let newest = restored(&dest, None, false);
    assert_eq!(file(&newest, "main", "a.txt"), a2);
    assert_eq!(newest.store().refs().unwrap(), src.store().refs().unwrap());
    // The backup is an ikam store: its snapshot refs read as they are.
    assert_eq!(file(&dest, "backup/2/main", "a.txt"), a2);
}

#[test]
fn keep_forgets_old_snapshots_and_collects_what_only_they_reached() {
    let shared = SharedStore::new(MemStore::default());
    let mut src = Repo::new(shared.clone());
    commit(&mut src, "main", &[("a.txt", text(3, 2000))], "one");
    let scratch = commit(&mut src, "scratch", &[("s.txt", text(4, 4000))], "tmp");
    let mut dest = Repo::new(MemStore::default());
    backup::backup(&src, &mut dest, &Options::default()).unwrap();
    shared.clone().delete_ref("scratch", scratch).unwrap();
    src.gc().unwrap();
    commit(&mut src, "main", &[("b.txt", text(5, 500))], "two");
    let keep = Options {
        keep: 1,
        ..Options::default()
    };
    let run = backup::backup(&src, &mut dest, &keep).unwrap();
    assert_eq!(run.forgotten, 1);
    assert!(run.collected > 0, "{run:?}");
    let snaps = backup::snapshots(&dest).unwrap();
    assert_eq!(snaps.iter().map(|s| s.n).collect::<Vec<_>>(), [2]);
    assert!(dest.store().get_ref("backup/1/main").unwrap().is_none());
    assert!(!dest.has_content(&src_id(&text(4, 4000))).unwrap());
    assert!(backup::restore(&dest, Some(1), &mut Repo::new(MemStore::default()), false).is_err());
    let back = restored(&dest, Some(2), false);
    assert_eq!(file(&back, "main", "b.txt"), text(5, 500));
}

fn src_id(bytes: &[u8]) -> Id {
    Id::of_content(bytes)
}

#[test]
fn a_store_with_no_refs_is_refused_and_a_cut_off_snapshot_is_not_listed() {
    let mut empty = Repo::new(MemStore::default());
    empty.put_content(b"not committed").unwrap();
    let shared = SharedStore::new(MemStore::default());
    let mut dest = Repo::new(shared.clone());
    assert!(backup::backup(&empty, &mut dest, &Options::default()).is_err());

    let mut src = Repo::new(MemStore::default());
    let head = commit(&mut src, "main", &[("a.txt", text(6, 300))], "one");
    backup::backup(&src, &mut dest, &Options::default()).unwrap();
    // A run cut off after its refs, before its info ref.
    shared.clone().set_ref("backup/2/main", None, head).unwrap();
    assert_eq!(backup::snapshots(&dest).unwrap().len(), 1);
    let run = backup::backup(&src, &mut dest, &Options::default()).unwrap();
    assert_eq!(run.snapshot, 3);
    let (forgotten, _) = backup::forget(&mut dest, 5).unwrap();
    assert_eq!(forgotten, 1);
    assert!(dest.store().get_ref("backup/2/main").unwrap().is_none());
}

#[test]
fn a_repacked_backup_copies_back_only_what_its_repack_dropped() {
    let mut src = Repo::new(MemStore::default());
    let base = text(7, 5000);
    for i in 0..4u8 {
        let mut v = base.clone();
        v.extend(text(100 + i as u64, 200));
        commit(&mut src, "main", &[(&format!("v{i}.txt"), v)], "v");
    }
    let mut dest = Repo::new(MemStore::default());
    let opts = Options {
        repack: true,
        verify: Verify::Fsck,
        ..Options::default()
    };
    let first = backup::backup(&src, &mut dest, &opts).unwrap();
    assert!(first.repacked.is_some());
    let again = backup::backup(&src, &mut dest, &opts).unwrap();
    // Content held as a derivation is not copied again; the source plan's
    // own pieces the backup's plan dropped are (a few hundred bytes here).
    assert!(again.bytes * 10 < first.bytes, "{again:?} vs {first:?}");
    let third = backup::backup(&src, &mut dest, &opts).unwrap();
    assert_eq!((third.objects, third.bytes), (again.objects, again.bytes));
    let back = restored(&dest, None, true);
    assert_eq!(file(&back, "main", "v3.txt")[..base.len()], base[..]);
}

#[test]
fn a_store_written_while_it_is_backed_up_restores_every_snapshot() {
    let shared = SharedStore::new(MemStore::default());
    let mut writer = Repo::new(shared.clone());
    let mut writer_store = shared.clone();
    commit(&mut writer, "main", &[("log.txt", text(8, 3000))], "start");
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let handle = std::thread::spawn(move || {
        let mut log = text(8, 3000);
        for i in 0..60u64 {
            log.extend(text(200 + i, 40));
            commit(&mut writer, "main", &[("log.txt", log.clone())], "append");
            let tmp = commit(&mut writer, "tmp", &[("t.txt", text(500 + i, 300))], "tmp");
            writer_store.delete_ref("tmp", tmp).unwrap();
            if i % 10 == 9 {
                writer.gc().unwrap();
                writer.repack().unwrap();
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        writer
    });
    let mut dest = Repo::new(MemStore::default());
    let mut runs = 0;
    while !done.load(std::sync::atomic::Ordering::SeqCst) || runs == 0 {
        let src = Repo::new(shared.clone());
        backup::backup(&src, &mut dest, &Options::default()).unwrap();
        runs += 1;
    }
    let writer = handle.join().unwrap();
    for snap in backup::snapshots(&dest).unwrap() {
        let back = restored(&dest, Some(snap.n), true);
        let head = snap.refs.iter().find(|(r, _)| r == "main").unwrap().1;
        assert_eq!(
            file(&back, "main", "log.txt"),
            file(&writer, &head.to_hex(), "log.txt")
        );
    }
    assert!(runs >= 1);
}

#[test]
fn a_backup_on_disk_survives_reopening() {
    let (s, d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut src = Repo::new(FsStore::open(s.path()).unwrap());
    commit(&mut src, "main", &[("a.txt", text(9, 1000))], "one");
    let mut dest = Repo::new(FsStore::open_deferred(d.path()).unwrap());
    backup::backup(&src, &mut dest, &Options::default()).unwrap();
    commit(&mut src, "main", &[("a.txt", text(10, 1000))], "two");
    backup::backup(&src, &mut dest, &Options::default()).unwrap();
    drop(dest);
    let dest = Repo::new(FsStore::open(d.path()).unwrap());
    assert!(dest.fsck_deep().unwrap().is_empty());
    assert_eq!(backup::snapshots(&dest).unwrap().len(), 2);
    assert_eq!(
        file(&restored(&dest, Some(1), true), "main", "a.txt"),
        text(9, 1000)
    );
}

/// A store whose first listings leave out one object, as a listing taken
/// while that object was being moved would.
struct Hiding {
    inner: MemStore,
    hidden: Id,
    listings: std::cell::Cell<usize>,
}

impl Store for Hiding {
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, ikam_kernel::Error> {
        self.inner.write(id, encoded)
    }
    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), ikam_kernel::Error> {
        self.inner.replace(id, encoded)
    }
    fn read(&self, id: &Id) -> Result<Vec<u8>, ikam_kernel::Error> {
        self.inner.read(id)
    }
    fn has(&self, id: &Id) -> bool {
        self.inner.has(id)
    }
    fn ids(&self) -> Result<Vec<Id>, ikam_kernel::Error> {
        self.listings.set(self.listings.get() + 1);
        let all = self.inner.ids()?;
        Ok(match self.listings.get() {
            1 | 2 => all.into_iter().filter(|id| *id != self.hidden).collect(),
            _ => all,
        })
    }
    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, ikam_kernel::Error> {
        self.inner.ids_with_prefix(prefix)
    }
    fn delete(&mut self, id: &Id) -> Result<(), ikam_kernel::Error> {
        self.inner.delete(id)
    }
    fn get_ref(&self, name: &str) -> Result<Option<Id>, ikam_kernel::Error> {
        self.inner.get_ref(name)
    }
    fn set_ref(
        &mut self,
        name: &str,
        expected: Option<Id>,
        new: Id,
    ) -> Result<(), ikam_kernel::Error> {
        self.inner.set_ref(name, expected, new)
    }
    fn refs(&self) -> Result<Vec<(String, Id)>, ikam_kernel::Error> {
        self.inner.refs()
    }
}

#[test]
fn a_check_that_finds_an_object_missing_copies_again() {
    let mut repo = Repo::new(MemStore::default());
    let a = text(11, 800);
    commit(&mut repo, "main", &[("a.txt", a.clone())], "one");
    let src = Repo::new(Hiding {
        inner: repo.into_store(),
        hidden: Id::of_content(&a),
        listings: Default::default(),
    });
    let mut dest = Repo::new(MemStore::default());
    let run = backup::backup(&src, &mut dest, &Options::default()).unwrap();
    assert_eq!(run.passes, 3);
    assert_eq!(file(&restored(&dest, None, true), "main", "a.txt"), a);
    // With one pass fewer allowed, the run fails and records nothing.
    src.store().listings.set(0);
    let mut dest = Repo::new(MemStore::default());
    let two = Options {
        passes: 2,
        ..Options::default()
    };
    assert!(backup::backup(&src, &mut dest, &two).is_err());
    assert!(backup::snapshots(&dest).unwrap().is_empty());
}
