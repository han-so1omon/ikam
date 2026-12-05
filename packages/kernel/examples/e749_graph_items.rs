//! E749: every node and edge stored as its own item, with lookups served by
//! a projection over the items (a probe: no kernel change).
//!
//! `cargo run --release --example e749_graph_items -- [VERSIONS] [UPTO] [GRAPH] [PART]`
//!
//! GRAPH is `links`, `objects` or `all` (the default). PART is `stores`
//! (storage, projection and levels), `index` (index projections) or `all`.
//! Same graphs and versions as E740 (`links` and `objects`, VERSIONS commits
//! spread over the first-parent history of UPTO; defaults 40 and HEAD).
//! Each storage scheme writes every version into a fresh PackStore under the
//! temp folder (TMPDIR moves it), one commit per version, then repacks and
//! compacts it. Every scheme's latest version is read back and checked.
//!
//! Storage (`store=`):
//! - `chunks`: today's prolly graph (`put_graph`), its root in each version.
//! - `layers`: E740's change layers as content, a full layer every 8.
//! - `items/flat`: each node and edge its own content; a version is one
//!   tree naming every item it holds (its membership).
//! - `items/fanout`: that membership split into 256 subtrees by id.
//! - `items/delta`: membership as the items added and removed since the
//!   parent version, the whole list every 8 versions.
//!
//! An item is a node, `N` + its label (`H` + 32 bytes for a 64-hex id), or
//! an edge, `E` + its source's id + its target's id + its label. An item's
//! id is its content id, so a node's id follows from its label alone.
//!
//! Projection (`projection/`): node id -> (edge id, other node id), both
//! ways, built from the items. Full rebuild against incremental update per
//! version, lookups against chunks, and the size of a stored copy.
//!
//! Semantic levels (`level=`): a coarser group level (links: the
//! directory; objects: the version an object first appeared in) and a
//! finer segment level (links: path segments; objects: edge-label name
//! segments split at `.`, `_`, `-` and `/`), each against the plain labels.
//!
//! Index projections (`index=`): the items grouped by one index, each group
//! one zstd frame, as a chunk would be. `whole` is one group; `hash` buckets
//! by item id; `label` cuts the label order into groups of about 256 items
//! (today's chunks); `time` groups by the version an item first appeared
//! in; `directory` by the path the item sits under (links: its directory;
//! objects: the first two parts of its tree path). An edge goes with its
//! source node, except under `hash` and `time`. For each: bytes of the
//! latest version and of every distinct group over all versions, new groups
//! and bytes per version, a bulk read of the latest version into the
//! projection, and a node's out-edges through an exact index and through a
//! Bloom filter per group.

#[path = "graph_corpus/mod.rs"]
mod corpus;
use corpus::*;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ikam_kernel::backends::PackStore;
use ikam_kernel::{Id, Kind, Object, Repo, Store, TreeEntry};

const EXP: &str = "E749";
/// Layers and item deltas store a whole version this often.
const FULL_EVERY: usize = 8;

fn json(graph: &str, layout: &str, fields: &[(&str, f64)]) {
    corpus::json(EXP, graph, layout, fields);
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

// ---------------------------------------------------------------- items

fn is_hex_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn node_item(label: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(label.len() + 1);
    if is_hex_id(label) {
        v.push(b'H');
        v.extend_from_slice(label.parse::<Id>().unwrap().as_bytes());
    } else {
        v.push(b'N');
        v.extend_from_slice(label.as_bytes());
    }
    v
}

fn edge_item(src: &Id, dst: &Id, label: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(65 + label.len());
    v.push(b'E');
    v.extend_from_slice(src.as_bytes());
    v.extend_from_slice(dst.as_bytes());
    v.extend_from_slice(label.as_bytes());
    v
}

/// One version as items: every item's bytes by id, and its edges as
/// (edge id, source id, target id).
struct Items {
    bytes: BTreeMap<Id, Vec<u8>>,
    edges: Vec<(Id, Id, Id)>,
}

fn items(v: &Labeled) -> Items {
    let mut bytes = BTreeMap::new();
    let mut ids: HashMap<&str, Id> = HashMap::new();
    for n in &v.nodes {
        let b = node_item(n);
        let id = Id::of_content(&b);
        ids.insert(n, id);
        bytes.insert(id, b);
    }
    let mut edges = Vec::with_capacity(v.edges.len());
    for (s, l, d) in &v.edges {
        let (s, d) = (ids[s.as_str()], ids[d.as_str()]);
        let b = edge_item(&s, &d, l);
        let id = Id::of_content(&b);
        bytes.insert(id, b);
        edges.push((id, s, d));
    }
    Items { bytes, edges }
}

/// A version from its items, as read back by id.
fn from_items(read: &[(Id, Vec<u8>)]) -> Labeled {
    let mut names: HashMap<Id, String> = HashMap::new();
    let mut v = Labeled::default();
    let mut pending = Vec::new();
    for (id, b) in read {
        match b[0] {
            b'N' => {
                let l = String::from_utf8(b[1..].to_vec()).unwrap();
                names.insert(*id, l.clone());
                v.nodes.insert(l);
            }
            b'H' => {
                let l = Id::from_bytes(b[1..33].try_into().unwrap()).to_hex();
                names.insert(*id, l.clone());
                v.nodes.insert(l);
            }
            b'E' => pending.push(b),
            t => panic!("unknown item tag {t}"),
        }
    }
    for b in pending {
        let s = Id::from_bytes(b[1..33].try_into().unwrap());
        let d = Id::from_bytes(b[33..65].try_into().unwrap());
        let l = String::from_utf8(b[65..].to_vec()).unwrap();
        v.edges.insert((names[&s].clone(), l, names[&d].clone()));
    }
    v
}

// ---------------------------------------------------------------- storage

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Chunks,
    Layers,
    Flat,
    Fanout,
    Delta,
}

impl Scheme {
    fn name(self) -> &'static str {
        match self {
            Scheme::Chunks => "store=chunks",
            Scheme::Layers => "store=layers",
            Scheme::Flat => "store=items/flat",
            Scheme::Fanout => "store=items/fanout",
            Scheme::Delta => "store=items/delta",
        }
    }

    fn items(self) -> bool {
        matches!(self, Scheme::Flat | Scheme::Fanout | Scheme::Delta)
    }
}

fn du(p: &Path) -> u64 {
    let mut n = 0;
    for e in std::fs::read_dir(p).unwrap() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        n += if m.is_dir() { du(&e.path()) } else { m.len() };
    }
    n
}

fn entry(name: &str, kind: Kind, id: Id) -> TreeEntry {
    TreeEntry {
        name: name.into(),
        kind,
        id,
    }
}

fn put_tree(repo: &mut Repo<PackStore>, entries: Vec<TreeEntry>) -> Id {
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

/// A tree naming `ids`, each by the first 16 hex digits of its id (unique
/// here: a clash would fail the tree's check).
fn item_tree<'a>(repo: &mut Repo<PackStore>, ids: impl Iterator<Item = &'a Id>) -> Id {
    let entries = ids
        .map(|id| entry(&id.to_hex()[..16], Kind::File, *id))
        .collect();
    put_tree(repo, entries)
}

fn entries(repo: &Repo<PackStore>, tree: &Id) -> Vec<TreeEntry> {
    match repo.get(tree).unwrap() {
        Object::Tree(e) => e,
        _ => panic!("not a tree"),
    }
}

fn named(es: &[TreeEntry], name: &str) -> Option<Id> {
    es.iter().find(|e| e.name == name).map(|e| e.id)
}

/// Writes version `i` (`v`, with `it` its items) and returns its tree.
#[allow(clippy::too_many_arguments)]
fn write_version(
    repo: &mut Repo<PackStore>,
    scheme: Scheme,
    i: usize,
    v: &Labeled,
    prev: Option<&Labeled>,
    it: &Items,
    prev_it: Option<&Items>,
    parent: Option<Id>,
) -> Id {
    let full = i.is_multiple_of(FULL_EVERY);
    if scheme.items() {
        for (id, b) in &it.bytes {
            if prev_it.is_none_or(|p| !p.bytes.contains_key(id)) {
                repo.put_content(b).unwrap();
            }
        }
    }
    match scheme {
        Scheme::Chunks => {
            let root = repo.put_graph(prolly_nodes(v)).unwrap();
            put_tree(repo, vec![entry("graph", Kind::Graph, root)])
        }
        Scheme::Layers => {
            let empty = Labeled::default();
            let base = if full { &empty } else { prev.unwrap_or(&empty) };
            let id = repo.put_content(&layer(base, v)).unwrap().id;
            let mut es = vec![entry(if full { "all" } else { "layer" }, Kind::File, id)];
            if !full {
                es.push(entry("parent", Kind::Tree, parent.unwrap()));
            }
            put_tree(repo, es)
        }
        Scheme::Flat => item_tree(repo, it.bytes.keys()),
        Scheme::Fanout => {
            let mut buckets: BTreeMap<u8, Vec<Id>> = BTreeMap::new();
            for id in it.bytes.keys() {
                buckets.entry(id.as_bytes()[0]).or_default().push(*id);
            }
            let es = buckets
                .into_iter()
                .map(|(b, ids)| {
                    let sub = item_tree(repo, ids.iter());
                    entry(&format!("{b:02x}"), Kind::Tree, sub)
                })
                .collect();
            put_tree(repo, es)
        }
        Scheme::Delta => {
            if full || prev_it.is_none() {
                let all = item_tree(repo, it.bytes.keys());
                return put_tree(repo, vec![entry("all", Kind::Tree, all)]);
            }
            let p = prev_it.unwrap();
            let added: Vec<&Id> = it
                .bytes
                .keys()
                .filter(|id| !p.bytes.contains_key(id))
                .collect();
            let removed: Vec<u8> = p
                .bytes
                .keys()
                .filter(|id| !it.bytes.contains_key(id))
                .flat_map(|id| *id.as_bytes())
                .collect();
            let mut es = vec![entry("parent", Kind::Tree, parent.unwrap())];
            if !added.is_empty() {
                let add = item_tree(repo, added.into_iter());
                es.push(entry("add", Kind::Tree, add));
            }
            if !removed.is_empty() {
                let del = repo.put_content(&removed).unwrap().id;
                es.push(entry("del", Kind::File, del));
            }
            put_tree(repo, es)
        }
    }
}

fn read_items(repo: &Repo<PackStore>, ids: impl Iterator<Item = Id>) -> Labeled {
    let read: Vec<(Id, Vec<u8>)> = ids
        .map(|id| (id, repo.read_content(&id).unwrap()))
        .collect();
    from_items(&read)
}

/// The version whose tree is `tree`, read back from the store.
fn read_version(repo: &Repo<PackStore>, scheme: Scheme, tree: &Id) -> Labeled {
    let es = entries(repo, tree);
    match scheme {
        Scheme::Chunks => from_nodes(&repo.graph_nodes(&named(&es, "graph").unwrap()).unwrap()),
        Scheme::Layers => {
            let (mut chain, mut es) = (Vec::new(), es);
            loop {
                if let Some(all) = named(&es, "all") {
                    chain.push(all);
                    break;
                }
                chain.push(named(&es, "layer").unwrap());
                es = entries(repo, &named(&es, "parent").unwrap());
            }
            let mut v = Labeled::default();
            for id in chain.iter().rev() {
                apply(&mut v, &repo.read_content(id).unwrap());
            }
            v
        }
        Scheme::Flat => read_items(repo, es.into_iter().map(|e| e.id)),
        Scheme::Fanout => {
            let ids: Vec<Id> = es
                .iter()
                .flat_map(|sub| entries(repo, &sub.id))
                .map(|e| e.id)
                .collect();
            read_items(repo, ids.into_iter())
        }
        Scheme::Delta => {
            let (mut chain, mut es) = (Vec::new(), es);
            while named(&es, "all").is_none() {
                let parent = named(&es, "parent").unwrap();
                chain.push(es);
                es = entries(repo, &parent);
            }
            let mut ids: BTreeSet<Id> = entries(repo, &named(&es, "all").unwrap())
                .into_iter()
                .map(|e| e.id)
                .collect();
            for es in chain.iter().rev() {
                if let Some(add) = named(es, "add") {
                    ids.extend(entries(repo, &add).into_iter().map(|e| e.id));
                }
                if let Some(del) = named(es, "del") {
                    for c in repo.read_content(&del).unwrap().chunks_exact(32) {
                        ids.remove(&Id::from_bytes(c.try_into().unwrap()));
                    }
                }
            }
            read_items(repo, ids.into_iter())
        }
    }
}

fn dir_for(graph: &str, scheme: Scheme) -> PathBuf {
    let tag = scheme.name().replace(['=', '/'], "-");
    std::env::temp_dir().join(format!("ikam-e749-{graph}-{tag}-{}", std::process::id()))
}

/// Node labels sampled from `v`, with repeats.
fn sample(v: &Labeled, n: usize, seed: u64) -> Vec<String> {
    let all: Vec<&String> = v.nodes.iter().collect();
    let mut s = seed;
    (0..n)
        .map(|_| all[(lcg(&mut s) % all.len() as u64) as usize].clone())
        .collect()
}

/// Writes every version with `scheme`, then repacks and compacts. Returns
/// the reopened repo and the latest version's tree (for lookups).
fn store(
    graph: &str,
    scheme: Scheme,
    versions: &[Labeled],
    its: &[Items],
) -> (Repo<PackStore>, Id, PathBuf) {
    let dir = dir_for(graph, scheme);
    let _ = std::fs::remove_dir_all(&dir);
    let mut repo = Repo::new(PackStore::open(&dir).unwrap());
    let (mut parent, mut first_bytes) = (None, 0);
    let t = Instant::now();
    for (i, v) in versions.iter().enumerate() {
        let prev = i.checked_sub(1);
        let tree = write_version(
            &mut repo,
            scheme,
            i,
            v,
            prev.map(|p| &versions[p]),
            &its[i],
            prev.map(|p| &its[p]),
            parent,
        );
        repo.commit("main", tree, "").unwrap();
        parent = Some(tree);
        if i == 0 {
            first_bytes = du(&dir);
        }
    }
    let write = ms(t);
    let last = parent.unwrap();
    let latest = versions.last().unwrap();
    assert!(
        read_version(&repo, scheme, &last) == *latest,
        "{graph} {} round trip",
        scheme.name()
    );
    let records = repo.store().ids().unwrap().len();
    let written = du(&dir);
    let t = Instant::now();
    let repacked = repo.repack().unwrap();
    let repack = ms(t);
    let mut packs = repo.into_store();
    let compacted = packs.compact().unwrap();
    drop(packs);
    let after = du(&dir);
    let repo = Repo::new(PackStore::open(&dir).unwrap());
    assert!(
        read_version(&repo, scheme, &last) == *latest,
        "{graph} {} round trip after repack",
        scheme.name()
    );
    let read = fastest(|| drop(black_box(read_version(&repo, scheme, &last))));
    let n = versions.len() as f64;
    json(
        graph,
        scheme.name(),
        &[
            ("versions", n),
            ("records", records as f64),
            ("records_kept", compacted.kept as f64),
            ("bytes_written", written as f64),
            ("bytes_first", first_bytes as f64),
            (
                "bytes_per_later_version",
                (written - first_bytes) as f64 / (n - 1.0),
            ),
            ("bytes", after as f64),
            ("repack_applied", f64::from(u8::from(repacked.applied))),
            ("write_ms", write),
            ("repack_ms", repack),
            ("read_last_ms", read),
        ],
    );
    (repo, last, dir)
}

// ---------------------------------------------------------------- projection

/// Node id -> (edge id, other node id), out and in.
#[derive(Default, Clone, PartialEq)]
struct Proj {
    out: HashMap<Id, Vec<(Id, Id)>>,
    inn: HashMap<Id, Vec<(Id, Id)>>,
}

impl Proj {
    fn build(edges: &[(Id, Id, Id)]) -> Proj {
        let mut p = Proj::default();
        for &(e, s, d) in edges {
            p.add(e, s, d);
        }
        p
    }

    fn add(&mut self, e: Id, s: Id, d: Id) {
        self.out.entry(s).or_default().push((e, d));
        self.inn.entry(d).or_default().push((e, s));
    }

    fn remove(&mut self, e: Id, s: Id, d: Id) {
        for (map, k) in [(&mut self.out, s), (&mut self.inn, d)] {
            let list = map.get_mut(&k).unwrap();
            let at = list.iter().position(|x| x.0 == e).unwrap();
            list.swap_remove(at);
            if list.is_empty() {
                map.remove(&k);
            }
        }
    }

    /// Order-free, for comparisons.
    fn canonical(&self) -> BTreeSet<(Id, Id, Id)> {
        let mut out = BTreeSet::new();
        for (s, list) in &self.out {
            for (e, d) in list {
                out.insert((*e, *s, *d));
            }
        }
        for (d, list) in &self.inn {
            for (e, s) in list {
                assert!(out.contains(&(*e, *s, *d)), "in-list without out-list");
            }
        }
        out
    }
}

/// The projection's stored form: node labels and edge labels front-coded,
/// then per node its out-edges (target gap, label index), and optionally
/// its in-edges; zstd level 3. Ids are not stored: they follow from labels.
fn proj_stored(v: &Labeled, with_in: bool) -> Vec<u8> {
    let nodes: Vec<String> = v.nodes.iter().cloned().collect();
    let at: HashMap<&str, u64> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i as u64))
        .collect();
    let labels: Vec<String> = v
        .edges
        .iter()
        .map(|e| e.1.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let lat: HashMap<&str, u64> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| (l.as_str(), i as u64))
        .collect();
    let mut out: Vec<Vec<(u64, u64)>> = vec![Vec::new(); nodes.len()];
    let mut inn: Vec<Vec<(u64, u64)>> = vec![Vec::new(); nodes.len()];
    for (s, l, d) in &v.edges {
        let (s, d, l) = (at[s.as_str()], at[d.as_str()], lat[l.as_str()]);
        out[s as usize].push((d, l));
        inn[d as usize].push((s, l));
    }
    let mut b = enc_dict(&nodes);
    b.extend(enc_dict(&labels));
    let lists = if with_in { vec![out, inn] } else { vec![out] };
    for mut adj in lists {
        for list in &mut adj {
            list.sort_unstable();
            put_varint(&mut b, list.len() as u64);
            let mut prev = 0;
            for &(o, l) in list.iter() {
                put_varint(&mut b, o - prev);
                put_varint(&mut b, l);
                prev = o;
            }
        }
    }
    zstd::bulk::compress(&b, 3).unwrap()
}

/// The projection from its stored form (out-edges only), hashing labels
/// back to ids.
fn proj_load(z: &[u8]) -> Proj {
    let b = zstd::bulk::decompress(z, 1 << 28).unwrap();
    let mut at = 0;
    let nodes = dec_dict(&b, &mut at);
    let labels = dec_dict(&b, &mut at);
    let ids: Vec<Id> = nodes
        .iter()
        .map(|n| Id::of_content(&node_item(n)))
        .collect();
    let mut p = Proj::default();
    for s in 0..nodes.len() {
        let (n, mut o) = (varint(&b, &mut at), 0usize);
        for _ in 0..n {
            o += varint(&b, &mut at) as usize;
            let l = varint(&b, &mut at) as usize;
            let e = Id::of_content(&edge_item(&ids[s], &ids[o], &labels[l]));
            p.add(e, ids[s], ids[o]);
        }
    }
    p
}

fn projection(
    graph: &str,
    versions: &[Labeled],
    its: &[Items],
    kept: &BTreeMap<&str, (Repo<PackStore>, Id, PathBuf)>,
) {
    let (flat, chunks, layers) = (
        &kept[Scheme::Flat.name()],
        &kept[Scheme::Chunks.name()],
        &kept[Scheme::Layers.name()],
    );
    // Rebuild in full against update in place, version by version.
    let (mut rebuild, mut update) = (0.0, 0.0);
    let mut p = Proj::build(&its[0].edges);
    for i in 1..its.len() {
        let t = Instant::now();
        let full = Proj::build(&its[i].edges);
        rebuild += ms(t);
        let prev: BTreeSet<&(Id, Id, Id)> = its[i - 1].edges.iter().collect();
        let cur: BTreeSet<&(Id, Id, Id)> = its[i].edges.iter().collect();
        let (gone, new): (Vec<_>, Vec<_>) = (
            prev.difference(&cur).copied().collect(),
            cur.difference(&prev).copied().collect(),
        );
        let t = Instant::now();
        for &(e, s, d) in gone {
            p.remove(e, s, d);
        }
        for &(e, s, d) in new {
            p.add(e, s, d);
        }
        update += ms(t);
        assert!(
            p.canonical() == full.canonical(),
            "{graph}: update {i} differs from rebuild"
        );
    }
    let later = (its.len() - 1) as f64;
    let latest = versions.last().unwrap();
    let edges = latest.edges.len() as f64;
    let mean_changed = (1..its.len())
        .map(|i| {
            let prev: BTreeSet<&Id> = its[i - 1].edges.iter().map(|e| &e.0).collect();
            let cur: BTreeSet<&Id> = its[i].edges.iter().map(|e| &e.0).collect();
            prev.symmetric_difference(&cur).count()
        })
        .sum::<usize>() as f64
        / later;
    // Stored forms, and loading one back.
    let stored_out = proj_stored(latest, false);
    let stored_both = proj_stored(latest, true);
    let loaded = proj_load(&stored_out);
    assert!(
        loaded.canonical() == p.canonical(),
        "{graph}: stored projection round trip"
    );
    let load = fastest(|| drop(black_box(proj_load(&stored_out))));
    let (frepo, ftree, _) = flat;
    let from_store = fastest(|| {
        let v = read_version(frepo, Scheme::Flat, ftree);
        drop(black_box(Proj::build(&items(&v).edges)));
    });
    // Layers hold the same items grouped by change, ids computed on read.
    let (lrepo, ltree, _) = layers;
    let from_layers = fastest(|| {
        let v = read_version(lrepo, Scheme::Layers, ltree);
        drop(black_box(Proj::build(&items(&v).edges)));
    });
    // Lookups: chunks against the projection.
    let qs = sample(latest, 1_000, 7);
    let (crepo, ctree, _) = chunks;
    let root = named(&entries(crepo, ctree), "graph").unwrap();
    let chunk_out = fastest(|| {
        for q in &qs {
            black_box(
                crepo
                    .graph_node(&root, q)
                    .unwrap()
                    .map_or(0, |n| n.edges.len()),
            );
        }
    }) * 1e3
        / qs.len() as f64;
    let proj_out = fastest(|| {
        for q in &qs {
            let id = Id::of_content(&node_item(q));
            black_box(p.out.get(&id).map_or(0, Vec::len));
        }
    }) * 1e3
        / qs.len() as f64;
    // The projection's ids, then the items themselves from the store.
    let fetch = fastest(|| {
        for q in &qs {
            let id = Id::of_content(&node_item(q));
            for (e, d) in p.out.get(&id).map_or(&[][..], |l| &l[..]) {
                black_box(frepo.read_content(e).unwrap().len());
                black_box(frepo.read_content(d).unwrap().len());
            }
        }
    }) * 1e3
        / qs.len() as f64;
    let ins = &qs[..100];
    let all = crepo.graph_nodes(&root).unwrap();
    let chunk_in = fastest(|| {
        for q in ins {
            let k = ikam_kernel::node_key(q);
            black_box(
                all.iter()
                    .filter(|n| n.edges.iter().any(|e| e.to == k))
                    .count(),
            );
        }
    }) * 1e3
        / ins.len() as f64;
    let proj_in = fastest(|| {
        for q in &qs {
            let id = Id::of_content(&node_item(q));
            black_box(p.inn.get(&id).map_or(0, Vec::len));
        }
    }) * 1e3
        / qs.len() as f64;
    for q in ins {
        let id = Id::of_content(&node_item(q));
        let k = ikam_kernel::node_key(q);
        let by_chunks = all
            .iter()
            .flat_map(|n| n.edges.iter().filter(move |e| e.to == k))
            .count();
        assert_eq!(
            p.inn.get(&id).map_or(0, Vec::len),
            by_chunks,
            "{graph}: in-edges of {q}"
        );
    }
    json(
        graph,
        "projection",
        &[
            ("edges", edges),
            ("mean_edges_changed", mean_changed),
            ("rebuild_ms", rebuild / later),
            ("update_ms", update / later),
            ("rebuild_from_items_ms", from_store),
            ("rebuild_from_layers_ms", from_layers),
            ("stored_bytes_out", stored_out.len() as f64),
            ("stored_bytes_out_in", stored_both.len() as f64),
            ("load_stored_ms", load),
            ("chunks_out_us", chunk_out),
            ("out_us", proj_out),
            ("out_fetch_items_us", fetch),
            ("chunks_in_scan_us", chunk_in),
            ("in_us", proj_in),
        ],
    );
}

// ---------------------------------------------------------------- levels

/// The coarser level: each node's group.
fn group_of(graph: &str, label: &str, first: &HashMap<&str, usize>) -> String {
    if graph == "links" {
        label.rsplit_once('/').map_or(".", |x| x.0).to_string()
    } else {
        format!("v{:03}", first[label])
    }
}

fn group_level(graph: &str, versions: &[Labeled]) {
    let latest = versions.last().unwrap();
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (i, v) in versions.iter().enumerate() {
        for n in &v.nodes {
            first.entry(n.as_str()).or_insert(i);
        }
    }
    let nodes: Vec<&String> = latest.nodes.iter().collect();
    let at: HashMap<&str, u32> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i as u32))
        .collect();
    let names: Vec<String> = nodes.iter().map(|n| group_of(graph, n, &first)).collect();
    let groups: Vec<String> = names
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let gat: HashMap<&str, u32> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g.as_str(), i as u32))
        .collect();
    let group: Vec<u32> = names.iter().map(|g| gat[g.as_str()]).collect();
    let mut members: Vec<Vec<u32>> = vec![Vec::new(); groups.len()];
    for (n, g) in group.iter().enumerate() {
        members[*g as usize].push(n as u32);
    }
    let mut out: Vec<Vec<u32>> = vec![Vec::new(); nodes.len()];
    let mut inn: Vec<Vec<u32>> = vec![Vec::new(); nodes.len()];
    let mut summary: BTreeMap<(u32, u32), u64> = BTreeMap::new();
    for (s, _, d) in &latest.edges {
        let (s, d) = (at[s.as_str()], at[d.as_str()]);
        out[s as usize].push(d);
        inn[d as usize].push(s);
        *summary
            .entry((group[s as usize], group[d as usize]))
            .or_default() += 1;
    }
    // Summary, stored: group names, members (gaps), group edges with counts.
    let mut b = enc_dict(&groups);
    for m in &members {
        put_varint(&mut b, m.len() as u64);
        let mut prev = 0;
        for &n in m {
            put_varint(&mut b, u64::from(n - prev));
            prev = n;
        }
    }
    let mut prev = (u32::MAX, 0);
    put_varint(&mut b, summary.len() as u64);
    for (&(gs, gd), &c) in &summary {
        if gs != prev.0 {
            prev = (gs, 0);
            put_varint(&mut b, u64::from(gs) + 1);
        }
        put_varint(&mut b, u64::from(gd - prev.1));
        put_varint(&mut b, c);
        prev.1 = gd;
    }
    let summary_bytes = zstd::bulk::compress(&b, 3).unwrap().len();
    // The reverse index it competes with: in-lists alone, gap-coded.
    let mut r = Vec::new();
    for list in &inn {
        let mut l = list.clone();
        l.sort_unstable();
        put_varint(&mut r, l.len() as u64);
        let mut prev = 0;
        for n in l {
            put_varint(&mut r, u64::from(n - prev));
            prev = n;
        }
    }
    let reverse_bytes = zstd::bulk::compress(&r, 3).unwrap().len();
    let mut into: Vec<Vec<u32>> = vec![Vec::new(); groups.len()];
    for &(gs, gd) in summary.keys() {
        into[gd as usize].push(gs);
    }
    // Which groups depend on group g: summary against all edges.
    let mut seed = 11;
    let gq: Vec<usize> = (0..100)
        .map(|_| (lcg(&mut seed) % groups.len() as u64) as usize)
        .collect();
    let dep_summary = fastest(|| {
        for &g in &gq {
            black_box(into[g].len());
        }
    }) * 1e3
        / gq.len() as f64;
    let dep_scan = fastest(|| {
        for &g in &gq {
            let mut seen = vec![false; groups.len()];
            for (s, list) in out.iter().enumerate() {
                if list.iter().any(|&d| group[d as usize] as usize == g) {
                    seen[group[s] as usize] = true;
                }
            }
            black_box(seen.iter().filter(|x| **x).count());
        }
    }) * 1e3
        / gq.len() as f64;
    for &g in &gq[..10] {
        let mut seen = BTreeSet::new();
        for (s, list) in out.iter().enumerate() {
            if list.iter().any(|&d| group[d as usize] as usize == g) {
                seen.insert(group[s]);
            }
        }
        assert!(
            seen.into_iter().collect::<Vec<_>>() == into[g],
            "{graph}: group dependents"
        );
    }
    // In-edges of a node: full scan, scan pruned by the summary, reverse index.
    let qs: Vec<u32> = sample(latest, 200, 13)
        .iter()
        .map(|q| at[q.as_str()])
        .collect();
    let pruned_in = |x: u32| -> (usize, usize) {
        let (mut hits, mut scanned) = (0, 0);
        for &gs in &into[group[x as usize] as usize] {
            for &s in &members[gs as usize] {
                scanned += out[s as usize].len();
                hits += out[s as usize].iter().filter(|&&d| d == x).count();
            }
        }
        (hits, scanned)
    };
    let mut scanned = 0;
    for &x in &qs {
        let (hits, s) = pruned_in(x);
        assert_eq!(hits, inn[x as usize].len(), "{graph}: pruned in-edges");
        scanned += s;
    }
    let e = latest.edges.len() as f64;
    let scan_full = fastest(|| {
        for &x in &qs {
            black_box(
                out.iter()
                    .map(|l| l.iter().filter(|&&d| d == x).count())
                    .sum::<usize>(),
            );
        }
    }) * 1e3
        / qs.len() as f64;
    let scan_pruned = fastest(|| {
        for &x in &qs {
            black_box(pruned_in(x));
        }
    }) * 1e3
        / qs.len() as f64;
    let reverse = fastest(|| {
        for &x in &qs {
            black_box(inn[x as usize].len());
        }
    }) * 1e3
        / qs.len() as f64;
    json(
        graph,
        "level=group",
        &[
            ("nodes", nodes.len() as f64),
            ("edges", e),
            ("groups", groups.len() as f64),
            ("group_edges", summary.len() as f64),
            ("summary_bytes", summary_bytes as f64),
            ("reverse_bytes", reverse_bytes as f64),
            ("dependents_summary_us", dep_summary),
            ("dependents_scan_us", dep_scan),
            ("in_scan_us", scan_full),
            ("in_pruned_us", scan_pruned),
            (
                "in_pruned_scanned_share",
                scanned as f64 / qs.len() as f64 / e,
            ),
            ("in_reverse_us", reverse),
        ],
    );
}

/// Splits `s` before each delimiter, so the parts join back to `s`.
fn segments<'a>(s: &'a str, delims: &[char]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if i > start && delims.contains(&c) {
            out.push(&s[start..i]);
            start = i;
        }
    }
    out.push(&s[start..]);
    out
}

fn segment_level(graph: &str, latest: &Labeled) {
    // The labels with the most structure: links' node paths, objects' edge
    // names (its nodes are ids).
    let (what, delims, strings): (&str, &[char], Vec<String>) = if graph == "links" {
        (
            "node labels",
            &['/'],
            latest.nodes.iter().cloned().collect(),
        )
    } else {
        (
            "edge labels",
            &['/', '.', '_', '-'],
            latest
                .edges
                .iter()
                .map(|e| e.1.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        )
    };
    let plain = zstd::bulk::compress(&enc_dict(&strings), 3).unwrap().len();
    let split: Vec<Vec<&str>> = strings.iter().map(|s| segments(s, delims)).collect();
    let segs: Vec<String> = split
        .iter()
        .flatten()
        .map(|s| s.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let sat: HashMap<&str, u64> = segs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i as u64))
        .collect();
    let mut b = enc_dict(&segs);
    for parts in &split {
        put_varint(&mut b, parts.len() as u64);
        for p in parts {
            put_varint(&mut b, sat[p]);
        }
    }
    let coded = zstd::bulk::compress(&b, 3).unwrap();
    // Round trip.
    let raw = zstd::bulk::decompress(&coded, 1 << 28).unwrap();
    let mut at = 0;
    let dict = dec_dict(&raw, &mut at);
    let back: Vec<String> = (0..strings.len())
        .map(|_| {
            let n = varint(&raw, &mut at);
            (0..n)
                .map(|_| dict[varint(&raw, &mut at) as usize].as_str())
                .collect()
        })
        .collect();
    assert!(back == strings, "{graph}: segment round trip");
    // Inverted index: segment -> strings holding it.
    let mut post: Vec<Vec<u32>> = vec![Vec::new(); segs.len()];
    for (i, parts) in split.iter().enumerate() {
        for p in parts.iter().collect::<BTreeSet<_>>() {
            post[sat[p] as usize].push(i as u32);
        }
    }
    let mut ib = Vec::new();
    for list in &post {
        put_varint(&mut ib, list.len() as u64);
        let mut prev = 0;
        for &i in list {
            put_varint(&mut ib, u64::from(i - prev));
            prev = i;
        }
    }
    let inverted = zstd::bulk::compress(&ib, 3).unwrap().len();
    let mut seed = 17;
    let qs: Vec<usize> = (0..200)
        .map(|_| (lcg(&mut seed) % segs.len() as u64) as usize)
        .collect();
    for &q in &qs[..20] {
        let scan: Vec<u32> = split
            .iter()
            .enumerate()
            .filter(|(_, p)| p.contains(&segs[q].as_str()))
            .map(|(i, _)| i as u32)
            .collect();
        assert!(scan == post[q], "{graph}: segment query");
    }
    let by_index = fastest(|| {
        for &q in &qs {
            black_box(post[q].len());
        }
    }) * 1e3
        / qs.len() as f64;
    let by_scan = fastest(|| {
        for &q in &qs {
            let seg = segs[q].as_str();
            black_box(
                strings
                    .iter()
                    .filter(|s| segments(s, delims).contains(&seg))
                    .count(),
            );
        }
    }) * 1e3
        / qs.len() as f64;
    eprintln!("{graph}: segments over {what}");
    json(
        graph,
        "level=segments",
        &[
            ("strings", strings.len() as f64),
            ("segments", segs.len() as f64),
            (
                "segments_per_string",
                split.iter().map(Vec::len).sum::<usize>() as f64 / strings.len() as f64,
            ),
            ("labels_bytes", plain as f64),
            ("segment_coded_bytes", coded.len() as f64),
            ("inverted_bytes", inverted as f64),
            ("query_index_us", by_index),
            ("query_scan_us", by_scan),
        ],
    );
}

// ---------------------------------------------------------------- index projections

/// What a projection groups fragments by: its index.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Index {
    /// One group a version: a snapshot.
    Whole,
    /// The fragment's id: no locality at all.
    Hash,
    /// Source node label order, cut where a label's hash says (today's
    /// chunks, without the tree above them).
    Label,
    /// The version a fragment first appeared in (change layers' order).
    Time,
    /// The source node's directory: a coarser semantic level.
    Directory,
}

impl Index {
    fn name(self) -> &'static str {
        match self {
            Index::Whole => "index=whole",
            Index::Hash => "index=hash",
            Index::Label => "index=label",
            Index::Time => "index=time",
            Index::Directory => "index=directory",
        }
    }
}

/// Mean fragments a group aims at (about a prolly chunk's on these graphs).
const GROUP_TARGET: usize = 256;

fn node_line(n: &str) -> String {
    format!("N\t{n}")
}

fn edge_line(e: &Triple) -> String {
    format!("E\t{}\t{}\t{}", e.0, e.1, e.2)
}

/// Each node's directory, stable once given. Links: the path's directory.
/// Objects: the path from a commit through tree entries, cut to two parts
/// (`kernel/src`), `commit` for commits and `-` where no path reaches.
fn directories(graph: &str, versions: &[Labeled]) -> HashMap<String, String> {
    let mut dir: HashMap<String, String> = HashMap::new();
    for v in versions {
        if graph == "links" {
            for n in &v.nodes {
                dir.entry(n.clone())
                    .or_insert_with(|| n.rsplit_once('/').map_or(".", |x| x.0).to_string());
            }
            continue;
        }
        let mut out: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for (s, l, d) in &v.edges {
            out.entry(s).or_default().push((l, d));
        }
        let mut path: HashMap<&str, String> = HashMap::new();
        let mut queue = std::collections::VecDeque::new();
        for (s, l, _) in &v.edges {
            if l == "tree" && !path.contains_key(s.as_str()) {
                path.insert(s, String::new());
                dir.entry(s.clone()).or_insert_with(|| "commit".into());
                queue.push_back(s.as_str());
            }
        }
        while let Some(n) = queue.pop_front() {
            for &(l, d) in out.get(n).map_or(&[][..], |x| &x[..]) {
                if l == "parent" || path.contains_key(d) {
                    continue;
                }
                let p = if l == "tree" {
                    path[n].clone()
                } else if path[n].is_empty() {
                    l.to_string()
                } else {
                    format!("{}/{l}", path[n])
                };
                let cut: Vec<&str> = p.split('/').take(2).collect();
                dir.entry(d.to_string()).or_insert_with(|| {
                    if p.is_empty() {
                        "root".into()
                    } else {
                        cut.join("/")
                    }
                });
                path.insert(d, p);
                queue.push_back(d);
            }
        }
        for n in &v.nodes {
            dir.entry(n.clone()).or_insert_with(|| "-".into());
        }
    }
    dir
}

/// A tiny Bloom filter: 10 bits a key, 7 probes.
struct Bloom {
    bits: Vec<u64>,
}

impl Bloom {
    fn new(keys: usize) -> Bloom {
        Bloom {
            bits: vec![0; (keys * 10).div_ceil(64).max(1)],
        }
    }

    fn probes(&self, key: &str) -> impl Iterator<Item = usize> + use<> {
        let h = Id::of_content(key.as_bytes());
        let b = h.as_bytes();
        let h1 = u64::from_le_bytes(b[..8].try_into().unwrap());
        let h2 = u64::from_le_bytes(b[8..16].try_into().unwrap());
        let m = self.bits.len() as u64 * 64;
        (0..7u64).map(move |i| (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize)
    }

    fn insert(&mut self, key: &str) {
        for p in self.probes(key).collect::<Vec<_>>() {
            self.bits[p / 64] |= 1 << (p % 64);
        }
    }

    fn may_hold(&self, key: &str) -> bool {
        self.probes(key)
            .all(|p| self.bits[p / 64] & (1 << (p % 64)) != 0)
    }
}

/// One version's groups under `index`: key -> sorted fragment lines.
fn group(
    index: Index,
    v: &Labeled,
    it: &Items,
    first: &HashMap<Id, usize>,
    dir: &HashMap<String, String>,
    cuts: &BTreeSet<String>,
    buckets: u64,
) -> BTreeMap<String, Vec<String>> {
    let node_id = |n: &str| Id::of_content(&node_item(n));
    let key_of_node = |n: &str| -> String {
        match index {
            Index::Whole => String::new(),
            Index::Hash => bucket(&node_id(n), buckets),
            Index::Label => cuts
                .range(..=n.to_string())
                .next_back()
                .cloned()
                .unwrap_or_default(),
            Index::Time => format!("{:03}", first[&node_id(n)]),
            Index::Directory => dir[n].clone(),
        }
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &v.nodes {
        groups.entry(key_of_node(n)).or_default().push(node_line(n));
    }
    for (e, (id, _, _)) in v.edges.iter().zip(&it.edges) {
        let key = match index {
            Index::Hash => bucket(id, buckets),
            Index::Time => format!("{:03}", first[id]),
            _ => key_of_node(&e.0),
        };
        groups.entry(key).or_default().push(edge_line(e));
    }
    for lines in groups.values_mut() {
        lines.sort_unstable();
    }
    groups
}

fn bucket(id: &Id, buckets: u64) -> String {
    let h = u64::from_le_bytes(id.as_bytes()[..8].try_into().unwrap());
    format!("{:05}", h % buckets)
}

/// The jobs a chunk does today, done by groups that an index projects
/// from the fragments: compression, sharing across versions, transfer,
/// bulk reads, point lookups (through an exact index or a Bloom filter per
/// group), and how well the groups cut the graph for computation.
fn index_projections(graph: &str, versions: &[Labeled], its: &[Items]) {
    let latest = versions.last().unwrap();
    let mut first: HashMap<Id, usize> = HashMap::new();
    for (i, it) in its.iter().enumerate() {
        for id in it.bytes.keys() {
            first.entry(*id).or_insert(i);
        }
    }
    let dir = directories(graph, versions);
    let frags = latest.nodes.len() + latest.edges.len();
    let per_node = frags as f64 / latest.nodes.len() as f64;
    let every = ((GROUP_TARGET as f64 / per_node).round() as u64).max(1);
    let cuts: BTreeSet<String> = versions
        .iter()
        .flat_map(|v| v.nodes.iter())
        .filter(|n| {
            let h = Id::of_content(n.as_bytes());
            u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap()) % every == 0
        })
        .cloned()
        .collect();
    let buckets = (frags / GROUP_TARGET).max(1) as u64;
    for index in [
        Index::Whole,
        Index::Hash,
        Index::Label,
        Index::Time,
        Index::Directory,
    ] {
        let t = Instant::now();
        let mut seen: HashMap<Id, usize> = HashMap::new();
        let (mut new_groups, mut transfer) = (0usize, 0usize);
        let mut prev: BTreeSet<Id> = BTreeSet::new();
        let mut last = BTreeMap::new();
        let mut last_z: Vec<(String, Vec<u8>, usize)> = Vec::new();
        for (i, v) in versions.iter().enumerate() {
            let groups = group(index, v, &its[i], &first, &dir, &cuts, buckets);
            let mut cur = BTreeSet::new();
            let mut zs = Vec::new();
            for (k, lines) in &groups {
                let raw = lines.join("\n").into_bytes();
                let id = Id::of_content(&raw);
                let z = zstd::bulk::compress(&raw, 3).unwrap();
                if i > 0 && !seen.contains_key(&id) {
                    new_groups += 1;
                }
                if i > 0 && !prev.contains(&id) {
                    transfer += z.len();
                }
                seen.entry(id).or_insert(z.len());
                cur.insert(id);
                zs.push((k.clone(), z, raw.len()));
            }
            prev = cur;
            if i + 1 == versions.len() {
                last = groups;
                last_z = zs;
            }
        }
        let build = ms(t);
        let later = (versions.len() - 1) as f64;
        let total: usize = seen.values().sum();
        let latest_bytes: usize = last_z.iter().map(|g| g.1.len()).sum();
        let sizes: Vec<usize> = last.values().map(Vec::len).collect();
        // Bulk read: every group of the latest version back to fragments.
        let read_all = || {
            let mut v = Labeled::default();
            for (_, z, len) in &last_z {
                let raw = zstd::bulk::decompress(z, *len).unwrap();
                for line in std::str::from_utf8(&raw).unwrap().split('\n') {
                    let f: Vec<&str> = line.split('\t').collect();
                    if f[0] == "N" {
                        v.nodes.insert(f[1].into());
                    } else {
                        v.edges.insert((f[1].into(), f[2].into(), f[3].into()));
                    }
                }
            }
            v
        };
        assert!(
            read_all() == *latest,
            "{graph} {}: groups round trip",
            index.name()
        );
        let bulk = fastest(|| drop(black_box(Proj::build(&items(&read_all()).edges))));
        // Point lookups: which groups hold a node's out-edges.
        let mut holds: HashMap<&str, BTreeSet<usize>> = HashMap::new();
        let mut blooms = Vec::new();
        for (gi, (_, lines)) in last.iter().enumerate() {
            let mut b = Bloom::new(lines.len());
            for l in lines {
                if let Some(rest) = l.strip_prefix("E\t") {
                    let src = rest.split('\t').next().unwrap();
                    holds.entry(src).or_default().insert(gi);
                    b.insert(src);
                }
            }
            blooms.push(b);
        }
        let bloom_bytes: usize = blooms.iter().map(|b| b.bits.len() * 8).sum();
        let qs = sample(latest, 300, 19);
        let touched = qs
            .iter()
            .map(|q| holds.get(q.as_str()).map_or(0, BTreeSet::len))
            .sum::<usize>() as f64
            / qs.len() as f64;
        let bloom_touched = qs
            .iter()
            .map(|q| blooms.iter().filter(|b| b.may_hold(q)).count())
            .sum::<usize>() as f64
            / qs.len() as f64;
        let lookup = |q: &str, gs: &mut dyn Iterator<Item = usize>| -> usize {
            let prefix = format!("E\t{q}\t");
            gs.map(|g| {
                let (_, z, len) = &last_z[g];
                let raw = zstd::bulk::decompress(z, *len).unwrap();
                std::str::from_utf8(&raw)
                    .unwrap()
                    .split('\n')
                    .filter(|l| l.starts_with(&prefix))
                    .count()
            })
            .sum()
        };
        for q in &qs[..50] {
            let want = latest.edges.iter().filter(|e| e.0 == *q).count();
            let mut gs = holds.get(q.as_str()).into_iter().flatten().copied();
            assert_eq!(lookup(q, &mut gs), want, "{graph} {}: lookup", index.name());
        }
        let lookup_us = fastest(|| {
            for q in &qs {
                let mut gs = holds.get(q.as_str()).into_iter().flatten().copied();
                black_box(lookup(q, &mut gs));
            }
        }) * 1e3
            / qs.len() as f64;
        let bloom_us = fastest(|| {
            for q in &qs {
                let mut gs = (0..blooms.len()).filter(|&g| blooms[g].may_hold(q));
                black_box(lookup(q, &mut gs));
            }
        }) * 1e3
            / qs.len() as f64;
        // Computation: edges whose ends sit in different groups.
        let mut node_group: HashMap<&str, &str> = HashMap::new();
        for (k, lines) in &last {
            for l in lines {
                if let Some(n) = l.strip_prefix("N\t") {
                    node_group.insert(n, k);
                }
            }
        }
        let cut = latest
            .edges
            .iter()
            .filter(|e| node_group[e.0.as_str()] != node_group[e.2.as_str()])
            .count() as f64
            / latest.edges.len() as f64;
        json(
            graph,
            index.name(),
            &[
                ("versions", versions.len() as f64),
                ("groups", last.len() as f64),
                ("fragments_per_group", frags as f64 / last.len() as f64),
                ("largest_group", *sizes.iter().max().unwrap() as f64),
                ("bytes_latest", latest_bytes as f64),
                ("bytes_all_versions", total as f64),
                ("new_groups_per_version", new_groups as f64 / later),
                ("transfer_bytes_per_version", transfer as f64 / later),
                ("bulk_read_ms", bulk),
                ("lookup_groups", touched),
                ("lookup_us", lookup_us),
                ("bloom_bytes", bloom_bytes as f64),
                ("bloom_lookup_groups", bloom_touched),
                ("bloom_lookup_us", bloom_us),
                ("cut_edge_share", cut),
                ("build_ms", build),
            ],
        );
    }
}

fn main() {
    let n: usize = std::env::args().nth(1).map_or(40, |a| a.parse().unwrap());
    let upto = std::env::args().nth(2).unwrap_or_else(|| "HEAD".into());
    let only = std::env::args().nth(3).filter(|o| o != "all");
    // all (default), stores (stores, projection, levels) or index.
    let part = std::env::args().nth(4).unwrap_or_else(|| "all".into());
    let root = repo_root();
    let commits = sampled(&root, n, &upto);
    let t = Instant::now();
    let links: Vec<Labeled> = commits.iter().map(|c| links_at(&root, c)).collect();
    eprintln!(
        "links: {} versions in {:.1} s",
        links.len(),
        t.elapsed().as_secs_f64()
    );
    let t = Instant::now();
    let objects = objects_versions(&root, &commits);
    eprintln!(
        "objects: {} versions in {:.1} s",
        objects.len(),
        t.elapsed().as_secs_f64()
    );
    for (name, versions) in [("links", &links), ("objects", &objects)] {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        let its: Vec<Items> = versions.iter().map(items).collect();
        let latest = versions.last().unwrap();
        eprintln!(
            "{name}: {} nodes, {} edges, {} items in the latest version",
            latest.nodes.len(),
            latest.edges.len(),
            its.last().unwrap().bytes.len()
        );
        if part != "stores" {
            index_projections(name, versions, &its);
        }
        if part == "index" {
            continue;
        }
        let mut kept = BTreeMap::new();
        for scheme in [
            Scheme::Chunks,
            Scheme::Layers,
            Scheme::Flat,
            Scheme::Fanout,
            Scheme::Delta,
        ] {
            let t = Instant::now();
            let s = store(name, scheme, versions, &its);
            eprintln!(
                "{name}: {} in {:.1} s",
                scheme.name(),
                t.elapsed().as_secs_f64()
            );
            if matches!(scheme, Scheme::Chunks | Scheme::Layers | Scheme::Flat) {
                kept.insert(scheme.name(), s);
            } else {
                let _ = std::fs::remove_dir_all(&s.2);
            }
        }
        projection(name, versions, &its, &kept);
        group_level(name, versions);
        segment_level(name, latest);
        for (_, (repo, _, dir)) in kept {
            drop(repo);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
