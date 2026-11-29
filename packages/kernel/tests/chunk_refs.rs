//! E456: graph and tree chunks stored under their own id, whole or as a
//! frame against a chunk stored whole, with short base and child
//! references (`Repo::direct_chunks`, with `object_contexts`). Off by
//! default; every reader reads both forms.

use std::collections::BTreeMap;

use ikam_kernel::net::{Arc, Kind, Layout, Net, Place, Transition};
use ikam_kernel::worktree::Edit;
use ikam_kernel::{
    ChunkSizes, DirectChunks, Edge, Id, Kind as TreeKind, MemStore, Node, Object, Repo,
    SharedStore, Store, Target, TreeEntry, node_key,
};

fn arc(place: &str, weight: u32) -> Arc {
    Arc {
        place: place.into(),
        weight,
    }
}

/// A synthetic net of `n` transitions, with the shapes a line can take:
/// colored places, initial tokens, weights, capabilities, a source and a
/// sink transition, names with `-`, `_` and `.`.
fn synth(n: usize) -> Net {
    let np = (n / 2).max(6);
    let kinds = [Kind::Pure, Kind::Cmd, Kind::Agent, Kind::Human];
    let name = |i: usize| match i % 3 {
        0 => format!("p{i}"),
        1 => format!("p-{i}."),
        _ => format!("p_{i}-"),
    };
    Net {
        name: "s-1.x".into(),
        version: 1,
        places: (0..np)
            .map(|i| Place {
                name: name(i),
                colored: i % 4 == 3,
                initial: if i % 4 == 3 { 0 } else { (i % 5) as u32 * 10 },
            })
            .collect(),
        transitions: (0..n)
            .map(|i| {
                let (a, b, c) = ((i * 7 + 1) % np, (i * 3 + 2) % np, (i * 5 + 4) % np);
                let kind = kinds[i % 4];
                let (inputs, outputs) = match i % 7 {
                    0 => (vec![], vec![arc(&name(b), 1)]),
                    1 => (vec![arc(&name(a), 3)], vec![]),
                    _ => (
                        vec![arc(&name(a), 1 + (i % 3) as u32), arc(&name(c), 1)],
                        vec![arc(&name(b), 1), arc(&name(c), 12)],
                    ),
                };
                Transition {
                    name: format!("t{i}"),
                    inputs,
                    outputs,
                    kind,
                    capability: (kind == Kind::Cmd).then(|| "run.x-1".to_string()),
                }
            })
            .collect(),
    }
}

/// Version `k`: rename, reweight, insert, remove a place, burst, move a
/// transition, change the net's name or nothing but the version.
fn edit(net: &mut Net, k: usize) {
    net.version = k as u32;
    let pick = |len: usize| (k * 7919) % len.max(1);
    match k % 7 {
        0 => {
            let j = pick(net.transitions.len());
            net.transitions[j].name += &format!("r{k}");
        }
        1 => {
            let j = pick(net.transitions.len());
            let t = &mut net.transitions[j];
            match t.outputs.first_mut() {
                Some(a) => a.weight += 1,
                None => t.inputs[0].weight += 1,
            }
        }
        2 => {
            let place = format!("q{k}");
            net.places.insert(
                pick(net.places.len() + 1),
                Place {
                    name: place.clone(),
                    colored: false,
                    initial: 0,
                },
            );
            let at = pick(net.transitions.len() + 1);
            net.transitions.insert(
                at,
                Transition {
                    name: format!("n{k}"),
                    inputs: vec![],
                    outputs: vec![arc(&place, 2)],
                    kind: Kind::Pure,
                    capability: None,
                },
            );
        }
        3 => {
            let gone = net.places.remove(1 + pick(net.places.len() - 1)).name;
            let keep = net.places[0].name.clone();
            for t in &mut net.transitions {
                for side in [&mut t.inputs, &mut t.outputs] {
                    for a in side.iter_mut().filter(|a| a.place == gone) {
                        a.place = keep.clone();
                    }
                }
            }
        }
        4 => {
            let m = (net.transitions.len() / 2).clamp(1, 20);
            let j = pick(net.transitions.len() - m + 1);
            for t in &mut net.transitions[j..j + m] {
                t.kind = match t.kind {
                    Kind::Human => Kind::Pure,
                    k => k,
                };
            }
            net.transitions[j].capability = None;
            net.transitions[j].kind = Kind::Agent;
        }
        5 => {
            // Move a transition (and the first place) to the end.
            let t = net.transitions.remove(pick(net.transitions.len()));
            net.transitions.push(t);
            let p = net.places.remove(0);
            net.places.push(p);
        }
        _ => {}
    }
    net.check().unwrap();
}

fn chain(n: usize, versions: usize) -> Vec<Net> {
    let mut nets = vec![synth(n)];
    for k in 2..=versions {
        let mut next = nets.last().unwrap().clone();
        edit(&mut next, k);
        nets.push(next);
    }
    nets
}

const P16K: ChunkSizes = ChunkSizes {
    leaf: (4096, 32768),
    parent: (16384, 131072),
};

/// E451's best row: inline nets, frames, P16K, short chunk records and
/// E449's read and write options; with `direct`, E456's form too.
fn repo_with<S: Store>(store: S, direct: DirectChunks) -> Repo<S> {
    let mut repo = Repo::new(store);
    repo.object_contexts = true;
    repo.graph_chunks = P16K;
    repo.short_chunk_records = true;
    repo.graph_cache = 1 << 12;
    repo.net_fast_read = true;
    repo.net_delta_write = true;
    repo.direct_chunks = direct;
    repo
}

fn stored(repo: &Repo<impl Store>) -> usize {
    let s = repo.store();
    (s.ids().unwrap().iter())
        .map(|i| s.read(i).unwrap().len())
        .sum()
}

/// Stored encodings by kind: chunk pointers, chunks stored as frames
/// (with a short base, with short children), chunks stored whole.
#[derive(Debug, Default, PartialEq)]
struct Forms {
    pointers: usize,
    frames: usize,
    short_base: usize,
    short_children: usize,
    whole: usize,
}

fn forms(repo: &Repo<impl Store>) -> Forms {
    let s = repo.store();
    let mut f = Forms::default();
    for id in s.ids().unwrap() {
        match s.read(&id).unwrap().as_slice() {
            [b'g' | b't', 2, ..] => f.pointers += 1,
            [b'g' | b't', m, ..] if m & 0x3f == 4 => {
                f.frames += 1;
                f.short_base += (m & 0x40 != 0) as usize;
                f.short_children += (m & 0x80 != 0) as usize;
            }
            [b'g', 0 | 1 | 3, ..] | [b'G', ..] => f.whole += 1,
            _ => {}
        }
    }
    f
}

/// Commit each version at `nets/s.net`: commits, roots, bytes each adds.
fn commit_all<S: Store>(
    repo: &mut Repo<S>,
    nets: &[Net],
    layout: Layout,
) -> (Vec<Id>, Vec<Id>, Vec<usize>) {
    let (mut tree, mut commits, mut roots, mut adds) = (None, vec![], vec![], vec![]);
    for net in nets {
        let before = stored(repo);
        let (t, root) = repo
            .put_net_fragment_file(tree, "nets/s.net", net, layout)
            .unwrap();
        adds.push(stored(repo) - before);
        tree = Some(t);
        roots.push(root);
        commits.push(repo.commit("main", t, "v").unwrap());
    }
    (commits, roots, adds)
}

fn clean(repo: &Repo<impl Store>) {
    let (a, b) = (repo.fsck().unwrap(), repo.fsck_deep().unwrap());
    assert!(a.is_empty() && b.is_empty(), "{a:?} {b:?}");
}

#[test]
fn off_by_default_and_the_default_form_is_unchanged() {
    let repo = Repo::new(MemStore::default());
    assert_eq!(repo.direct_chunks, DirectChunks::OFF);
    assert_eq!(DirectChunks::default(), DirectChunks::OFF);
    // With frames on but the form off, chunks are pointers and contents
    // as in E448: no chunk is stored under its own id.
    let nets = chain(1200, 6);
    let mut e451 = repo_with(MemStore::default(), DirectChunks::OFF);
    commit_all(&mut e451, &nets, Layout::Inline);
    let f = forms(&e451);
    assert_eq!((f.frames, f.whole), (0, 0), "{f:?}");
    assert!(f.pointers > 10);
    // The option alone, without frames, changes nothing either.
    let mut alone = Repo::new(MemStore::default());
    alone.direct_chunks = DirectChunks::ALL;
    let mut plain = Repo::new(MemStore::default());
    let (_, r1, a1) = commit_all(&mut alone, &nets, Layout::Inline);
    let (_, r2, a2) = commit_all(&mut plain, &nets, Layout::Inline);
    assert_eq!((r1, a1), (r2, a2));
    assert_eq!(stored(&alone), stored(&plain));
}

#[test]
fn direct_chunks_give_the_same_roots_in_fewer_bytes_and_read_back() {
    let nets = chain(1500, 14);
    for layout in [Layout::Inline, Layout::Tree, Layout::InlineFlat] {
        let mut e451 = repo_with(MemStore::default(), DirectChunks::OFF);
        let shared = SharedStore::new(MemStore::default());
        let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
        let (_, base_roots, base_adds) = commit_all(&mut e451, &nets, layout);
        let (commits, roots, adds) = commit_all(&mut repo, &nets, layout);
        assert_eq!(
            roots, base_roots,
            "{layout:?}: the same chunks, stored otherwise"
        );
        let f = forms(&repo);
        assert_eq!(f.pointers, 0, "{layout:?} {f:?}");
        assert!(f.frames > nets.len() / 2, "{layout:?} {f:?}");
        assert!(f.short_base > 0, "{layout:?} {f:?}");
        if layout != Layout::InlineFlat {
            assert!(f.short_children > 0, "{layout:?} {f:?}");
        }
        let (with, without): (usize, usize) = (adds[1..].iter().sum(), base_adds[1..].iter().sum());
        assert!(
            (with as f64) < 0.92 * without as f64,
            "{layout:?}: later versions add {with} B direct, {without} B as E451"
        );
        // Every read path, cold and through a handle without the option.
        let other = Repo::new(shared.clone());
        repo.graph_cache_clear();
        for (k, net) in nets.iter().enumerate() {
            assert_eq!(
                &repo.net_fragment_file(&commits[k], "nets/s.net").unwrap(),
                net
            );
            assert_eq!(&repo.net_fragments_full(&roots[k]).unwrap(), net);
            assert_eq!(&repo.net_fragments_par(&roots[k]).unwrap(), net);
            assert_eq!(&repo.net_version(&roots[k]).unwrap(), net);
            assert_eq!(&other.net_fragments(&roots[k]).unwrap(), net);
            assert_eq!(
                repo.graph_nodes(&roots[k]).unwrap(),
                e451.graph_nodes(&roots[k]).unwrap()
            );
        }
        for k in 1..nets.len() {
            let d = repo.net_delta(&roots[k - 1], &roots[k]).unwrap();
            assert_eq!(d.apply(&nets[k - 1]).unwrap(), nets[k], "{layout:?} {k}");
            assert_eq!(
                repo.graph_diff(&roots[k - 1], &roots[k]).unwrap(),
                e451.graph_diff(&roots[k - 1], &roots[k]).unwrap()
            );
        }
        let log: Vec<Id> = repo
            .log(*commits.last().unwrap())
            .unwrap()
            .iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(log.len(), nets.len());
        clean(&repo);
        clean(&other);
    }
}

#[test]
fn each_part_alone_reads_back() {
    let nets = chain(1500, 8);
    let on = DirectChunks {
        on: true,
        ..DirectChunks::OFF
    };
    for d in [
        on,
        DirectChunks {
            short_base: true,
            ..on
        },
        DirectChunks {
            short_children: true,
            ..on
        },
    ] {
        let mut repo = repo_with(MemStore::default(), d);
        let (commits, _, _) = commit_all(&mut repo, &nets, Layout::Inline);
        let f = forms(&repo);
        assert_eq!(f.short_base > 0, d.short_base, "{d:?} {f:?}");
        assert_eq!(f.short_children > 0, d.short_children, "{d:?} {f:?}");
        repo.graph_cache_clear();
        for (k, net) in nets.iter().enumerate() {
            assert_eq!(
                &repo.net_fragment_file(&commits[k], "nets/s.net").unwrap(),
                net
            );
        }
        clean(&repo);
    }
}

#[test]
fn a_frames_base_is_stored_whole_and_never_a_frame() {
    let nets = chain(1500, 12);
    let mut repo = repo_with(MemStore::default(), DirectChunks::ALL);
    commit_all(&mut repo, &nets, Layout::Inline);
    let s = repo.store();
    let mut checked = 0;
    for id in s.ids().unwrap() {
        let e = s.read(&id).unwrap();
        if matches!(e[0], b'g' | b't') && e[1] & 0x3f == 4 {
            let n = if e[1] & 0x40 != 0 { 8 } else { 32 };
            let bases = s.ids_with_prefix(&e[2..2 + n]).unwrap();
            assert_eq!(bases.len(), 1);
            let b = s.read(&bases[0]).unwrap();
            assert!(
                matches!(
                    b.as_slice(),
                    [b'g' | b't', 0 | 1 | 3, ..] | [b'G' | b'T', ..]
                ),
                "a base not stored whole: {:?}",
                &b[..2]
            );
            checked += 1;
        }
    }
    assert!(checked > 10);
}

#[test]
fn gc_keeps_a_frames_base_when_only_the_frame_is_live() {
    let nets = chain(1500, 3);
    let shared = SharedStore::new(MemStore::default());
    let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
    let (t1, _) = repo
        .put_net_fragment_file(None, "nets/s.net", &nets[0], Layout::Inline)
        .unwrap();
    let old = repo.commit("old", t1, "v1").unwrap();
    let (t3, root3) = repo
        .put_net_fragment_file(None, "nets/s.net", &nets[2], Layout::Inline)
        .unwrap();
    repo.commit("new", t3, "v3").unwrap();
    assert!(forms(&repo).frames > 0);
    let mut handle = shared.clone();
    handle.delete_ref("old", old).unwrap();
    assert!(repo.gc().unwrap() > 0, "version 1's own chunks go");
    let fresh = Repo::new(shared.clone());
    assert_eq!(fresh.net_fragments(&root3).unwrap(), nets[2]);
    clean(&fresh);
}

#[test]
fn repack_keeps_frames_and_bases_and_reads_back() {
    let nets = chain(1200, 8);
    let mut repo = repo_with(MemStore::default(), DirectChunks::ALL);
    let (commits, _, _) = commit_all(&mut repo, &nets, Layout::Inline);
    let (before, f) = (stored(&repo), forms(&repo));
    repo.repack().unwrap();
    assert!(
        stored(&repo) <= before,
        "{} after, {before} before",
        stored(&repo)
    );
    assert_eq!(forms(&repo).frames, f.frames);
    repo.graph_cache_clear();
    for (k, c) in commits.iter().enumerate() {
        assert_eq!(repo.net_fragment_file(c, "nets/s.net").unwrap(), nets[k]);
    }
    clean(&repo);
}

/// A near-identical file tree is stored as a frame against the one before
/// (stored whole and unabbreviated, so it decodes alone), in a tenth of its
/// bytes, and reads back after gc drops what only the base named.
#[test]
fn a_near_identical_tree_is_framed_against_one_that_decodes_alone() {
    let shared = SharedStore::new(MemStore::default());
    let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
    let tree = |n: usize, extra: &str, repo: &mut Repo<SharedStore<MemStore>>| {
        let mut entries: Vec<TreeEntry> = (0..n)
            .map(|i| TreeEntry {
                name: format!("src__module_{i:04}.rs"),
                kind: TreeKind::File,
                id: repo.put_content(&i.to_be_bytes()).unwrap().id,
            })
            .collect();
        entries.push(TreeEntry {
            name: extra.into(),
            kind: TreeKind::File,
            id: repo.put_content(extra.as_bytes()).unwrap().id,
        });
        Object::tree(entries).unwrap()
    };
    let first = tree(200, "a", &mut repo);
    let a = repo.put(&first).unwrap();
    let old = repo.commit("old", a, "a").unwrap();
    assert!(matches!(
        repo.store().read(&a).unwrap().as_slice(),
        [b't', 0 | 1 | 3, ..] | [b'T', ..]
    ));
    let second = tree(200, "b", &mut repo);
    let before = repo.bytes_written;
    let b = repo.put(&second).unwrap();
    let e = repo.store().read(&b).unwrap();
    assert_eq!((e[0], e[1] & 0x3f), (b't', 4), "a frame");
    assert!(repo.bytes_written - before < first.encode().len() / 10);
    repo.commit("main", b, "b").unwrap();
    // Only the frame is live: gc keeps its base, which still decodes
    // though the file only it named is gone.
    let mut handle = shared.clone();
    handle.delete_ref("old", old).unwrap();
    repo.gc().unwrap();
    assert!(!repo.store().has(&Id::of_content(b"a")));
    assert!(repo.store().has(&a));
    assert_eq!(repo.get(&b).unwrap(), second);
    clean(&repo);
}

/// A repack that is applied (many similar notes, so a dictionary pays)
/// moves objects to the new dictionary but leaves frames as frames.
#[test]
fn an_applied_repack_leaves_frames_as_frames() {
    let nets = chain(1200, 6);
    let mut repo = repo_with(MemStore::default(), DirectChunks::ALL);
    let (commits, _, _) = commit_all(&mut repo, &nets, Layout::Inline);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut edits = vec![];
    for i in 0..600 {
        let token: String = (0..120)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                char::from(b'a' + (seed >> 59) as u8 % 26)
            })
            .collect();
        let id = repo
            .put_content(format!("{i:03} {token} item\n").as_bytes())
            .unwrap()
            .id;
        edits.push(Edit::Put {
            path: format!("notes/{i:03}.txt"),
            id,
        });
    }
    let last = match repo.get(commits.last().unwrap()).unwrap() {
        Object::Commit(c) => c.tree,
        _ => unreachable!(),
    };
    let t = repo.edit_tree(Some(last), &edits).unwrap();
    repo.commit("main", t, "notes").unwrap();
    let f = forms(&repo);
    assert!(repo.repack().unwrap().applied);
    assert_eq!(forms(&repo).frames, f.frames, "{:?} {f:?}", forms(&repo));
    repo.graph_cache_clear();
    for (k, c) in commits.iter().enumerate() {
        assert_eq!(repo.net_fragment_file(c, "nets/s.net").unwrap(), nets[k]);
    }
    clean(&repo);
}

#[test]
fn a_fresh_handle_frames_against_what_the_store_holds() {
    let nets = chain(1500, 6);
    let shared = SharedStore::new(MemStore::default());
    let mut a = repo_with(shared.clone(), DirectChunks::ALL);
    let (commits, _, _) = commit_all(&mut a, &nets[..3], Layout::Inline);
    let frames = forms(&a).frames;
    // A new handle builds its base index from the store and keeps framing.
    let mut b = repo_with(shared.clone(), DirectChunks::ALL);
    b.net_delta_write = false;
    let mut tree = match b.get(&commits[2]).unwrap() {
        Object::Commit(c) => Some(c.tree),
        _ => unreachable!(),
    };
    for net in &nets[3..] {
        let (t, _) = b
            .put_net_fragment_file(tree, "nets/s.net", net, Layout::Inline)
            .unwrap();
        tree = Some(t);
    }
    assert!(forms(&b).frames > frames + 2, "{:?}", forms(&b));
    assert_eq!(forms(&b).pointers, 0);
    clean(&b);
}

#[test]
fn an_old_store_reads_as_before_and_takes_direct_chunks() {
    let nets = chain(1500, 8);
    let shared = SharedStore::new(MemStore::default());
    let mut old = repo_with(shared.clone(), DirectChunks::OFF);
    let (commits, roots, _) = commit_all(&mut old, &nets[..4], Layout::Inline);
    let pointers = forms(&old).pointers;
    let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
    repo.net_delta_write = false;
    let mut tree = match repo.get(&commits[3]).unwrap() {
        Object::Commit(c) => Some(c.tree),
        _ => unreachable!(),
    };
    for net in &nets[4..] {
        let (t, _) = repo
            .put_net_fragment_file(tree, "nets/s.net", net, Layout::Inline)
            .unwrap();
        tree = Some(t);
    }
    // The old chunks stay pointers; the new ones are direct.
    let f = forms(&repo);
    assert_eq!(f.pointers, pointers, "{f:?}");
    assert!(f.whole + f.frames > 0);
    for (k, r) in roots.iter().enumerate() {
        assert_eq!(repo.net_fragments(r).unwrap(), nets[k]);
    }
    clean(&repo);
}

/// Payload graphs (`put_graph`, `graph_edit`) and trees of many files take
/// the form like nets.
#[test]
fn graphs_and_trees_take_the_form() {
    let node = |i: usize, v: usize| Node {
        label: format!("n{i:05}"),
        target: Target::Inline(format!("payload {i} {v} {}", "x".repeat(i % 40)).into_bytes()),
        edges: vec![Edge {
            to: node_key(&format!("n{:05}", (i * 31) % 6000)),
            label: "link".into(),
        }],
    };
    let mut plain = repo_with(MemStore::default(), DirectChunks::OFF);
    let mut repo = repo_with(MemStore::default(), DirectChunks::ALL);
    let mut nodes: Vec<Node> = (0..6000).map(|i| node(i, 0)).collect();
    let mut root = repo.put_graph(nodes.clone()).unwrap();
    assert_eq!(plain.put_graph(nodes.clone()).unwrap(), root);
    for v in 1..8 {
        let mut edits = BTreeMap::new();
        for i in [v * 7, 1000 + v * 13, 5999 - v] {
            edits.insert(format!("n{i:05}"), Some(node(i, v)));
            nodes[i] = node(i, v);
        }
        let next = repo.graph_edit(&root, edits.clone()).unwrap();
        assert_eq!(plain.graph_edit(&root, edits).unwrap(), next);
        assert_eq!(repo.graph_diff(&root, &next).unwrap().len(), 3);
        root = next;
        assert_eq!(repo.graph_nodes(&root).unwrap(), nodes);
    }
    assert!(forms(&repo).frames > 5, "{:?}", forms(&repo));
    // A tree of 200 files, edited: trees are chunks too.
    let mut tree = None;
    let mut ids = vec![];
    for v in 0..4 {
        let mut edits = vec![];
        if v == 0 {
            edits.push(Edit::PutGraph {
                path: "graph".into(),
                id: root,
            });
        }
        for i in 0..200 {
            if v == 0 || i % 50 == v {
                let id = repo
                    .put_content(format!("file {i} v{v}").as_bytes())
                    .unwrap()
                    .id;
                edits.push(Edit::Put {
                    path: format!("docs/page-{i:03}.md"),
                    id,
                });
            }
        }
        let t = repo.edit_tree(tree, &edits).unwrap();
        ids.push(t);
        tree = Some(t);
        repo.commit("files", t, "v").unwrap();
    }
    for t in &ids {
        assert!(matches!(repo.get(t).unwrap(), Object::Tree(_)));
    }
    repo.gc().unwrap();
    assert_eq!(repo.graph_nodes(&root).unwrap(), nodes);
    clean(&repo);
}

/// Rewrites stored chunk `id`'s encoding through `handle`.
fn rewrite(handle: &mut SharedStore<MemStore>, id: &Id, f: &[u8]) {
    handle.replace(*id, f).unwrap();
}

#[test]
fn forged_or_truncated_frames_are_refused() {
    let nets = chain(1500, 6);
    let shared = SharedStore::new(MemStore::default());
    let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
    commit_all(&mut repo, &nets, Layout::Inline);
    let s = repo.store().clone();
    let all = s.ids().unwrap();
    let frames: Vec<(Id, Vec<u8>)> = (all.iter())
        .map(|id| (*id, s.read(id).unwrap()))
        .filter(|(_, e)| matches!(e[0], b'g' | b't') && e[1] & 0x3f == 4)
        .collect();
    let short = frames
        .iter()
        .find(|(_, e)| e[1] & 0x80 != 0)
        .cloned()
        .unwrap();
    let leaf = frames
        .iter()
        .find(|(_, e)| e[1] & 0x80 == 0)
        .cloned()
        .unwrap();
    let wholes: Vec<Id> = (all.iter())
        .filter(|id| matches!(s.read(id).unwrap().as_slice(), [b'g', 0 | 1 | 3, ..]))
        .copied()
        .collect();
    let mut handle = shared.clone();
    for (id, good) in [&short, &leaf] {
        let check = |repo: &Repo<SharedStore<MemStore>>, f: &[u8]| {
            repo.graph_cache_clear();
            assert!(
                repo.get(id).is_err(),
                "a forged frame of {id:?} was read: {} of {} B, {:?}",
                f.len(),
                good.len(),
                &f[..f.len().min(12)]
            );
        };
        let mut forged: Vec<Vec<u8>> = (0..good.len()).map(|n| good[..n].to_vec()).collect();
        let mut flip = |at: usize, x: u8| {
            let mut f = good.clone();
            f[at] ^= x;
            forged.push(f);
        };
        flip(1, 0x80); // short children on or off
        flip(1, 0x40); // the base's reference length
        flip(1, 0x01); // another mode
        flip(0, 0x20); // an upper-case tag
        flip(2, 0x01); // another base
        flip(good.len() - 1, 0x01); // the frame's last byte
        flip(good.len() / 2 + 5, 0x10);
        forged.push([good.as_slice(), b"x"].concat()); // trailing bytes
        // The frame against another base stored whole.
        let mut other = good[..2].to_vec();
        other[1] &= !0x40;
        let reference = &good[2..2 + if good[1] & 0x40 != 0 { 8 } else { 32 }];
        let whole = (wholes.iter())
            .find(|w| !w.as_bytes().starts_with(reference))
            .unwrap();
        other.extend_from_slice(whole.as_bytes());
        other.extend_from_slice(&good[2 + if good[1] & 0x40 != 0 { 8 } else { 32 }..]);
        forged.push(other);
        // A t frame for a g chunk.
        let mut t = good.clone();
        t[0] = b't';
        forged.push(t);
        for f in forged {
            rewrite(&mut handle, id, &f);
            check(&repo, &f);
            assert!(!repo.fsck().unwrap().is_empty());
        }
        rewrite(&mut handle, id, good);
        assert!(repo.get(id).is_ok());
    }
    clean(&repo);
}

/// A short reference that a later object comes to share costs a retry,
/// never exactness: a decoy stored under an id with a frame's base prefix
/// and with a child's prefix leaves every chunk reading the same.
#[test]
fn short_references_survive_a_shared_prefix() {
    let nets = chain(1500, 6);
    let shared = SharedStore::new(MemStore::default());
    let mut repo = repo_with(shared.clone(), DirectChunks::ALL);
    let (_, roots, _) = commit_all(&mut repo, &nets, Layout::Inline);
    let s = repo.store().clone();
    let all = s.ids().unwrap();
    let short = (all.iter())
        .find(|id| {
            let e = s.read(id).unwrap();
            e[0] == b'g' && e[1] == 4 | 0x40 | 0x80
        })
        .copied()
        .unwrap();
    let e = s.read(&short).unwrap();
    let Object::Graph(ikam_kernel::Graph::Children(_, children)) = repo.get(&short).unwrap() else {
        panic!("a parent chunk")
    };
    let mut handle = shared.clone();
    // A decoy for the base (a whole chunk's bytes under another id) and
    // one for a child.
    let base = s.ids_with_prefix(&e[2..10]).unwrap()[0];
    let child = children[0].1;
    for (n, target) in [(1u8, base), (2, child)] {
        let mut fake = *target.as_bytes();
        fake[31] ^= n;
        fake[20] ^= 0x55;
        let bytes = s.read(&target).unwrap();
        handle.write(Id::from_bytes(fake), &bytes).unwrap();
        assert_eq!(s.ids_with_prefix(&target.as_bytes()[..8]).unwrap().len(), 2);
    }
    let fresh = Repo::new(shared.clone());
    assert!(fresh.get(&short).is_ok());
    for (k, r) in roots.iter().enumerate() {
        assert_eq!(fresh.net_fragments(r).unwrap(), nets[k]);
    }
    // The decoys are what fsck reports, and nothing else.
    assert_eq!(fresh.fsck().unwrap().len(), 2);
}
