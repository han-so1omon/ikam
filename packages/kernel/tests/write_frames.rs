//! E460: new file contents stored as a zstd frame against a related stored
//! content at write (`Repo::content_contexts`), with the base found by the
//! seed index or by a resemblance sketch (`Repo::sketch_bases`). Both off
//! by default.

use ikam_kernel::{Id, Kind, MemStore, Object, Repo, SharedStore, Store, TreeEntry};

/// Deterministic text: `n` words from a small vocabulary.
fn words(seed: u64, n: usize) -> Vec<String> {
    const VOCAB: [&str; 24] = [
        "graph", "node", "edge", "store", "frame", "base", "read", "write", "slice", "chunk",
        "index", "sketch", "version", "commit", "tree", "record", "value", "table", "row", "key",
        "delta", "repack", "plan", "cost",
    ];
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let w = VOCAB[(s >> 59) as usize % VOCAB.len()];
            format!("{w}{}", (s >> 40) % 97)
        })
        .collect()
}

/// A family: each version changes every `every`-th word of the one
/// before it (from a different offset), so its repeats are short and
/// scattered: slices of 32 bytes or more find little, a frame much.
fn family(versions: usize, every: usize) -> Vec<Vec<u8>> {
    let mut w = words(7, 4000);
    let mut out = Vec::new();
    for v in 0..versions {
        out.push(w.join(" ").into_bytes());
        for (i, x) in w.iter_mut().enumerate() {
            if i % every == v % every {
                *x = format!("{x}x{v}");
            }
        }
    }
    out
}

fn stored(repo: &Repo<impl Store>) -> usize {
    let s = repo.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.read(i).unwrap().len())
        .sum()
}

/// Each "Q" frame's base, by frame.
fn frames(repo: &Repo<impl Store>) -> Vec<(Id, Id)> {
    let s = repo.store();
    let mut out = Vec::new();
    for id in s.ids().unwrap() {
        let e = s.read(&id).unwrap();
        if e[0] == b'Q' {
            out.push((id, Id::from_bytes(e[1..33].try_into().unwrap())));
        }
    }
    out
}

fn repo_with(content: bool, sketch: bool) -> Repo<MemStore> {
    let mut repo = Repo::new(MemStore::default());
    repo.content_contexts = content;
    repo.sketch_bases = sketch;
    repo
}

/// Commit each document as `doc` on `main`.
fn commit_all<S: Store>(repo: &mut Repo<S>, docs: &[Vec<u8>]) -> Vec<Id> {
    docs.iter()
        .map(|d| {
            let id = repo.put_content(d).unwrap().id;
            let entry = TreeEntry {
                name: "doc".into(),
                kind: Kind::File,
                id,
            };
            let tree = repo.put(&Object::tree(vec![entry]).unwrap()).unwrap();
            repo.commit("main", tree, "v").unwrap()
        })
        .collect()
}

#[test]
fn content_frames_are_off_by_default_and_shrink_a_family_exactly() {
    let docs = family(10, 40);
    let mut plain = repo_with(false, false);
    commit_all(&mut plain, &docs);
    assert!(frames(&plain).is_empty(), "off by default: no frame");
    for sketch in [false, true] {
        let mut repo = repo_with(true, sketch);
        commit_all(&mut repo, &docs);
        assert!(
            frames(&repo).len() >= 5,
            "sketch {sketch}: {:?}",
            frames(&repo).len()
        );
        assert!(
            (stored(&repo) as f64) < 0.8 * stored(&plain) as f64,
            "sketch {sketch}: {} with frames, {} without",
            stored(&repo),
            stored(&plain)
        );
        for d in &docs {
            assert_eq!(repo.read_content(&Id::of_content(d)).unwrap(), *d);
        }
        assert!(repo.fsck().unwrap().is_empty());
        assert!(repo.fsck_deep().unwrap().is_empty());
        // A higher frame level gives smaller frames of the same contents.
        let mut slow = repo_with(true, sketch);
        slow.frame_level = 19;
        commit_all(&mut slow, &docs);
        assert!(
            stored(&slow) < stored(&repo),
            "{} at 19, {} at 3",
            stored(&slow),
            stored(&repo)
        );
    }
}

#[test]
fn a_content_frame_is_one_step_from_a_base_stored_whole() {
    let docs = family(14, 25);
    for sketch in [false, true] {
        let mut repo = repo_with(true, sketch);
        commit_all(&mut repo, &docs);
        assert!(!frames(&repo).is_empty());
        for (_, base) in frames(&repo) {
            let b = repo.store().read(&base).unwrap();
            assert!(!matches!(b[0], b'Q' | b'M' | b'S'), "a chained base");
        }
    }
}

#[test]
fn the_heavy_read_weight_writes_no_content_frame() {
    // E092: at the bench's heavy weight no derived plan or frame can win.
    let docs = family(6, 40);
    let mut repo = repo_with(true, true);
    repo.read_weight = 48.8;
    commit_all(&mut repo, &docs);
    assert!(frames(&repo).is_empty());
}

#[test]
fn a_fresh_handle_finds_a_frames_base_through_the_frame() {
    let docs = family(6, 6);
    let v0 = Id::of_content(&docs[0]);
    let shared = SharedStore::new(MemStore::default());
    let mut repo = Repo::new(shared.clone());
    (repo.content_contexts, repo.sketch_bases) = (true, true);
    commit_all(&mut repo, &docs[..5]);
    let first = frames(&repo);
    assert_eq!(first.len(), 4, "{first:?}");
    assert!(first.iter().all(|f| f.1 == v0));
    // A new handle builds the sketch index from the store. Each frame
    // stands for its base, so the next version is framed against version
    // 0; were the frames their own bases, the newest three would fill the
    // shortlist and none of them can be a base.
    let mut fresh = Repo::new(shared.clone());
    (fresh.content_contexts, fresh.sketch_bases) = (true, true);
    commit_all(&mut fresh, &docs[5..]);
    assert!(fresh.sketch_index_entries() > 0);
    let all = frames(&fresh);
    assert!(all.contains(&(Id::of_content(&docs[5]), v0)), "{all:?}");
}

#[test]
fn gc_keeps_a_content_frames_base_when_only_the_frame_is_live() {
    let docs = family(2, 6);
    let shared = SharedStore::new(MemStore::default());
    let mut repo = Repo::new(shared.clone());
    (repo.content_contexts, repo.sketch_bases) = (true, true);
    let tree = |repo: &mut Repo<SharedStore<MemStore>>, d: &[u8]| {
        let id = repo.put_content(d).unwrap().id;
        let entry = TreeEntry {
            name: "doc".into(),
            kind: Kind::File,
            id,
        };
        repo.put(&Object::tree(vec![entry]).unwrap()).unwrap()
    };
    let t0 = tree(&mut repo, &docs[0]);
    let old = repo.commit("old", t0, "v0").unwrap();
    let t1 = tree(&mut repo, &docs[1]);
    repo.commit("new", t1, "v1").unwrap();
    assert_eq!(frames(&repo).len(), 1);
    let mut handle = shared.clone();
    handle.delete_ref("old", old).unwrap();
    assert!(repo.gc().unwrap() > 0, "version 0's tree and commit go");
    let fresh = Repo::new(shared.clone());
    assert_eq!(
        fresh.read_content(&Id::of_content(&docs[1])).unwrap(),
        docs[1]
    );
    assert!(fresh.fsck().unwrap().is_empty());
}

#[test]
fn repack_after_content_frames_reads_back_exactly() {
    let docs = family(8, 40);
    let mut repo = repo_with(true, true);
    repo.frame_level = 9;
    commit_all(&mut repo, &docs);
    let mut plain = repo_with(false, false);
    commit_all(&mut plain, &docs);
    repo.repack().unwrap();
    plain.repack().unwrap();
    // Repack re-plans every content, so frames written on the way in do
    // not change what it stores.
    assert_eq!(stored(&repo), stored(&plain));
    for d in &docs {
        assert_eq!(repo.read_content(&Id::of_content(d)).unwrap(), *d);
    }
    assert!(repo.fsck().unwrap().is_empty());
    assert!(repo.fsck_deep().unwrap().is_empty());
}

#[test]
fn both_finders_frame_a_drifted_version_against_a_late_base() {
    // Twelve versions stored whole (at the heavy weight, which slices
    // nothing), each drifting further from the first. A new version is
    // closest to the last ones. The sketch keeps the newest bases of each
    // min-hash; the seed index the first four blobs of each seed, but an
    // edit's own seeds name only the versions after it, so it finds them
    // too.
    let docs = family(13, 12);
    let base_of = |sketch: bool| {
        let shared = SharedStore::new(MemStore::default());
        let mut whole = Repo::new(shared.clone());
        whole.read_weight = 48.8;
        commit_all(&mut whole, &docs[..12]);
        let mut repo = Repo::new(shared.clone());
        (repo.content_contexts, repo.sketch_bases) = (true, sketch);
        commit_all(&mut repo, &docs[12..]);
        let (q, base) = frames(&repo)[0];
        assert_eq!(q, Id::of_content(&docs[12]));
        let len = repo.store().read(&q).unwrap().len();
        let at = docs.iter().position(|d| Id::of_content(d) == base);
        (at.expect("framed against a version"), len)
    };
    for sketch in [true, false] {
        let (at, _) = base_of(sketch);
        assert!(at >= 8, "sketch {sketch}: framed against version {at}");
    }
}
