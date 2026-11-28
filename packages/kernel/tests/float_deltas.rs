//! E463: float content stored as its XOR with an earlier version of itself
//! ("F") with `Repo::float_deltas`.

use ikam_kernel::{Edit, MemStore, Repo, Store, planes};

struct Lcg(u64);
impl Lcg {
    fn unit(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        (0..12).map(|_| self.unit()).sum::<f64>() - 6.0
    }
}

/// `versions` checkpoints of two float32 tensors and one float64 state,
/// each a small step from the last.
fn series(versions: usize) -> Vec<Vec<Vec<u8>>> {
    let mut r = Lcg(463);
    let mut a: Vec<f32> = (0..20_000).map(|_| (r.normal() * 0.02) as f32).collect();
    let mut b: Vec<f32> = (0..6_001).map(|_| (r.normal() * 0.02) as f32).collect();
    let mut c: Vec<f64> = (0..3_000).map(|i| i as f64 + r.normal() * 0.1).collect();
    let mut out = vec![Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..versions {
        a.iter_mut().for_each(|x| *x += (r.normal() * 1e-4) as f32);
        b.iter_mut().for_each(|x| *x += (r.normal() * 1e-4) as f32);
        c.iter_mut().for_each(|x| *x += r.normal() * 1e-3);
        out[0].push(a.iter().flat_map(|x| x.to_le_bytes()).collect());
        let mut odd: Vec<u8> = b.iter().flat_map(|x| x.to_le_bytes()).collect();
        odd.push(7); // a length that is not a multiple of 4
        out[1].push(odd);
        out[2].push(c.iter().flat_map(|x| x.to_le_bytes()).collect());
    }
    out
}

fn tags(repo: &Repo<MemStore>) -> Vec<u8> {
    let s = repo.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|id| s.read(id).unwrap()[0])
        .collect()
}

fn load(repo: &mut Repo<MemStore>, versions: &[Vec<Vec<u8>>]) -> Vec<(ikam_kernel::Id, Vec<u8>)> {
    let mut all = Vec::new();
    for v in 0..versions[0].len() {
        let mut edits = Vec::new();
        for (t, vs) in versions.iter().enumerate() {
            let id = repo.put_content(&vs[v]).unwrap().id;
            all.push((id, vs[v].clone()));
            edits.push(Edit::Put {
                path: format!("t{t}"),
                id,
            });
        }
        let tree = repo.edit_tree(None, &edits).unwrap();
        repo.commit("main", tree, &format!("v{v}")).unwrap();
    }
    all
}

#[test]
fn float_versions_are_stored_as_deltas_and_read_back() {
    let versions = series(6);
    let mut sizes = Vec::new();
    for (on, planes) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut repo = Repo::new(MemStore::default());
        repo.float_deltas = on;
        repo.float_planes = planes;
        let all = load(&mut repo, &versions);
        repo.repack().unwrap();
        let t = tags(&repo);
        let deltas = t.iter().filter(|&&x| x == b'F').count();
        assert_eq!(deltas > 0, on, "deltas stored: {deltas}");
        for (id, c) in &all {
            assert_eq!(repo.read_content(id).unwrap(), *c);
            let (start, len) = (c.len() as u64 / 3, 1001u64);
            assert_eq!(
                repo.read_range(id, start, len).unwrap().0,
                c[start as usize..(start + len) as usize]
            );
        }
        assert!(repo.fsck_deep().unwrap().is_empty());
        // A second repack keeps every content readable.
        repo.repack().unwrap();
        for (id, c) in &all {
            assert_eq!(repo.read_content(id).unwrap(), *c);
        }
        sizes.push(
            repo.store()
                .ids()
                .unwrap()
                .iter()
                .map(|id| repo.store().read(id).unwrap().len())
                .sum::<usize>(),
        );
    }
    // Deltas store less than either plain option.
    assert!(sizes[2] < sizes[0] * 9 / 10, "{sizes:?}");
    assert!(sizes[3] < sizes[1] * 9 / 10, "{sizes:?}");
}

#[test]
fn a_delta_keeps_its_base_through_gc_and_never_chains() {
    let versions = series(4);
    let mut repo = Repo::new(MemStore::default());
    repo.float_deltas = true;
    let all = load(&mut repo, &versions);
    repo.repack().unwrap();
    // Only the last version stays reachable: gc must keep the bases its
    // deltas need, even of versions no ref reaches.
    let last: Vec<_> = all[all.len() - 3..].to_vec();
    let edits: Vec<_> = last
        .iter()
        .enumerate()
        .map(|(t, (id, _))| Edit::Put {
            path: format!("t{t}"),
            id: *id,
        })
        .collect();
    let tree = repo.edit_tree(None, &edits).unwrap();
    repo.commit("only-last", tree, "last").unwrap();
    let mut store = repo.into_store();
    let (name, head) = store
        .refs()
        .unwrap()
        .into_iter()
        .find(|(n, _)| n.ends_with("main"))
        .unwrap();
    store.delete_ref(&name, head).unwrap();
    let mut repo = Repo::new(store);
    assert!(repo.gc().unwrap() > 0);
    for (id, c) in &last {
        assert_eq!(repo.read_content(id).unwrap(), *c);
    }
    assert!(repo.fsck_deep().unwrap().is_empty());
    // A delta's base is never itself a delta: one step to decode.
    let s = repo.store();
    for id in s.ids().unwrap() {
        let e = s.read(&id).unwrap();
        if e[0] == b'F' {
            let base = ikam_kernel::Id::from_bytes(e[1..33].try_into().unwrap());
            assert_ne!(s.read(&base).unwrap()[0], b'F');
        }
    }
}

#[test]
fn a_forged_delta_chain_or_width_is_refused() {
    let versions = series(3);
    let mut repo = Repo::new(MemStore::default());
    repo.float_deltas = true;
    let all = load(&mut repo, &versions);
    repo.repack().unwrap();
    let s = repo.store();
    let (delta, enc) = s
        .ids()
        .unwrap()
        .into_iter()
        .map(|id| (id, s.read(&id).unwrap()))
        .find(|(_, e)| e[0] == b'F')
        .expect("a delta");
    let base = ikam_kernel::Id::from_bytes(enc[1..33].try_into().unwrap());
    let bytes_of = |id: &ikam_kernel::Id| all.iter().find(|p| p.0 == *id).unwrap().1.clone();
    let (delta_bytes, base_bytes) = (bytes_of(&delta), bytes_of(&base));
    let (other, other_bytes) = all
        .iter()
        .find(|(i, b)| *i != delta && *i != base && b.len() == delta_bytes.len())
        .cloned()
        .unwrap();
    // An "F" frame of `bytes` against `against`, cut at width `w`, as
    // repack would write it.
    let frame = |against: &ikam_kernel::Id, a: &[u8], bytes: &[u8], w: u8| {
        let planes = planes::split_w(&planes::xor(bytes, a), w as usize);
        let mut e = vec![b'F'];
        e.extend_from_slice(against.as_bytes());
        e.push(w);
        // The store's frames leave out zstd's 4-byte magic number.
        e.extend_from_slice(&zstd::bulk::compress(&planes, 3).unwrap()[4..]);
        e
    };
    // Another content stored against the delta, correctly: a chain, which
    // the one-step rule refuses although it would decode.
    let mut store = repo.into_store();
    store
        .replace(other, &frame(&delta, &delta_bytes, &other_bytes, 4))
        .unwrap();
    let forged = Repo::new(store);
    assert!(forged.read_content(&other).is_err());
    assert_eq!(forged.read_content(&delta).unwrap(), delta_bytes);
    // A width outside 2, 4 and 8, though its planes would decode.
    let mut store = forged.into_store();
    store
        .replace(delta, &frame(&base, &base_bytes, &delta_bytes, 3))
        .unwrap();
    let forged = Repo::new(store);
    assert!(forged.read_content(&delta).is_err());
    // The base itself still reads.
    assert_eq!(forged.read_content(&base).unwrap(), base_bytes);
}
