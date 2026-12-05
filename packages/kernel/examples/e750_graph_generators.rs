//! E750: abstract fragments that generate concrete ones, on ikam's own
//! graphs (a probe: no kernel change).
//!
//! `cargo run --release --example e750_graph_generators -- [VERSIONS] [UPTO]`
//!
//! Same graphs and versions as E740 and E749. A graph's adjacency (each
//! node's out-edges, an edge being its label and its target) is coded four
//! ways, each a projection whose forgotten part is recovered from a stored
//! residual:
//!
//! - `plain`: every node's edges as (target gap, label) varints. The
//!   baseline, zstd 3 (and zstd 19).
//! - `grammar`: Re-Pair (approximate: up to 1,000 pairs replaced per
//!   round, rules used once inlined after). Each rule is an abstract
//!   fragment that expands to a run of edges; the residual is each node's
//!   rule sequence. Out-edges of one node are read by expanding its
//!   sequence.
//! - `template`: each node's edge-label sequence as a shared template (the
//!   model), its targets as the residual.
//! - `delta/path` and `delta/minhash`: a node as a small edit of an earlier
//!   node, found by its path (objects: the same tree path in an earlier
//!   commit) or by a MinHash sketch of its edges (both graphs). The
//!   transform is the edit; the base is another fragment.
//!
//! Across versions: every version's adjacency in one grammar, so rules are
//! shared between versions, against the same bytes coded one version at a
//! time and in one zstd 19 long-window frame.
//!
//! Every coding is decoded back and checked. Node labels are coded the same
//! way under every scheme and reported once (`labels_bytes`).

#[path = "graph_corpus/mod.rs"]
mod corpus;
use corpus::*;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hint::black_box;
use std::time::Instant;

const EXP: &str = "E750";

fn json(graph: &str, layout: &str, fields: &[(&str, f64)]) {
    corpus::json(EXP, graph, layout, fields);
}

/// An edge as coded here: (target ordinal, label id).
type Sym = (u32, u32);

/// One version's adjacency over a node and label numbering.
struct Adj {
    lists: Vec<Vec<Sym>>,
}

struct Numbering {
    nodes: Vec<String>,
    labels: Vec<String>,
    at: HashMap<String, u32>,
    lat: HashMap<String, u32>,
}

fn numbering<'a>(vs: impl Iterator<Item = &'a Labeled>) -> Numbering {
    let (mut nodes, mut labels) = (BTreeSet::new(), BTreeSet::new());
    for v in vs {
        nodes.extend(v.nodes.iter().cloned());
        labels.extend(v.edges.iter().map(|e| e.1.clone()));
    }
    let nodes: Vec<String> = nodes.into_iter().collect();
    let labels: Vec<String> = labels.into_iter().collect();
    let at = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u32))
        .collect();
    let lat = labels
        .iter()
        .enumerate()
        .map(|(i, l)| (l.clone(), i as u32))
        .collect();
    Numbering {
        nodes,
        labels,
        at,
        lat,
    }
}

/// Out-lists for every numbered node (empty for nodes not in `v`), each
/// sorted by (label, target): edges with the same label sit together.
fn adj(v: &Labeled, num: &Numbering) -> Adj {
    let mut lists = vec![Vec::new(); num.nodes.len()];
    for (s, l, d) in &v.edges {
        lists[num.at[s] as usize].push((num.at[d], num.lat[l]));
    }
    for l in &mut lists {
        l.sort_unstable_by_key(|&(t, l)| (l, t));
    }
    Adj { lists }
}

fn labels_bytes(num: &Numbering) -> usize {
    let mut b = enc_dict(&num.nodes);
    b.extend(enc_dict(&num.labels));
    z(&b, 3)
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// Targets coded against the previous target in the list.
fn put_syms(b: &mut Vec<u8>, list: &[Sym]) {
    put_varint(b, list.len() as u64);
    let mut prev = 0i64;
    for &(t, l) in list {
        put_varint(b, zigzag(i64::from(t) - prev));
        put_varint(b, u64::from(l));
        prev = i64::from(t);
    }
}

fn get_syms(b: &[u8], at: &mut usize) -> Vec<Sym> {
    let n = varint(b, at);
    let mut prev = 0i64;
    (0..n)
        .map(|_| {
            prev += unzigzag(varint(b, at));
            (prev as u32, varint(b, at) as u32)
        })
        .collect()
}

fn plain(a: &Adj) -> Vec<u8> {
    let mut b = Vec::new();
    for list in &a.lists {
        put_syms(&mut b, list);
    }
    b
}

// ---------------------------------------------------------------- grammar

const SEP: u32 = u32::MAX;

/// A straight-line grammar over terminal ids: rule bodies and the start
/// sequence (one run per node, split by SEP).
struct Grammar {
    terminals: Vec<Sym>,
    rules: Vec<Vec<u32>>,
    seq: Vec<u32>,
}

impl Grammar {
    fn t(&self) -> u32 {
        self.terminals.len() as u32
    }

    fn expand(&self, sym: u32, out: &mut Vec<Sym>) {
        if sym < self.t() {
            out.push(self.terminals[sym as usize]);
        } else {
            for &s in &self.rules[(sym - self.t()) as usize] {
                self.expand(s, out);
            }
        }
    }

    /// Every node's out-list, back from the grammar.
    fn lists(&self) -> Vec<Vec<Sym>> {
        let mut out = vec![Vec::new()];
        for &s in &self.seq {
            if s == SEP {
                out.push(Vec::new());
            } else {
                self.expand(s, out.last_mut().unwrap());
            }
        }
        out
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        let mut prev = 0i64;
        put_varint(&mut b, self.terminals.len() as u64);
        for &(t, l) in &self.terminals {
            put_varint(&mut b, zigzag(i64::from(t) - prev));
            put_varint(&mut b, u64::from(l));
            prev = i64::from(t);
        }
        put_varint(&mut b, self.rules.len() as u64);
        for r in &self.rules {
            put_varint(&mut b, r.len() as u64);
            for &s in r {
                put_varint(&mut b, u64::from(s));
            }
        }
        for run in self.seq.split(|&s| s == SEP) {
            put_varint(&mut b, run.len() as u64);
            for &s in run {
                put_varint(&mut b, u64::from(s));
            }
        }
        b
    }
}

/// Approximate Re-Pair over `lists` (one run per list): each round counts
/// adjacent pairs inside runs and replaces up to `batch` of the most
/// frequent (seen at least twice), left to right. Rules then used once are
/// inlined into their one user, and unused ones dropped.
fn repair(lists: &[Vec<Sym>], batch: usize) -> Grammar {
    let terminals: Vec<Sym> = lists
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let tid: HashMap<Sym, u32> = terminals
        .iter()
        .enumerate()
        .map(|(i, s)| (*s, i as u32))
        .collect();
    let t = terminals.len() as u32;
    let mut seq: Vec<u32> = Vec::new();
    for (i, l) in lists.iter().enumerate() {
        if i > 0 {
            seq.push(SEP);
        }
        seq.extend(l.iter().map(|s| tid[s]));
    }
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    loop {
        let mut counts: HashMap<(u32, u32), u32> = HashMap::new();
        let mut j = 0;
        while j + 1 < seq.len() {
            let (a, b) = (seq[j], seq[j + 1]);
            if a != SEP && b != SEP {
                *counts.entry((a, b)).or_default() += 1;
                if a == b && seq.get(j + 2) == Some(&a) {
                    j += 2;
                    continue;
                }
            }
            j += 1;
        }
        let mut top: Vec<((u32, u32), u32)> = counts.into_iter().filter(|x| x.1 >= 2).collect();
        if top.is_empty() {
            break;
        }
        top.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        top.truncate(batch);
        let base = t + pairs.len() as u32;
        let pick: HashMap<(u32, u32), u32> = top
            .iter()
            .enumerate()
            .map(|(i, (p, _))| (*p, base + i as u32))
            .collect();
        pairs.extend(top.iter().map(|x| x.0));
        let mut out = Vec::with_capacity(seq.len());
        let mut j = 0;
        while j < seq.len() {
            if j + 1 < seq.len()
                && let Some(&r) = pick.get(&(seq[j], seq[j + 1]))
            {
                out.push(r);
                j += 2;
                continue;
            }
            out.push(seq[j]);
            j += 1;
        }
        seq = out;
    }
    // References from the start sequence and every rule body.
    let mut refs = vec![0u32; pairs.len()];
    for &s in seq.iter().chain(
        pairs
            .iter()
            .flat_map(|p| [p.0, p.1].into_iter())
            .collect::<Vec<_>>()
            .iter(),
    ) {
        if s != SEP && s >= t {
            refs[(s - t) as usize] += 1;
        }
    }
    // Kept rules are renumbered; rules used once are inlined.
    let mut new_id = vec![u32::MAX; pairs.len()];
    let mut kept = 0;
    for (r, &n) in refs.iter().enumerate() {
        if n >= 2 {
            new_id[r] = t + kept;
            kept += 1;
        }
    }
    fn body(r: usize, t: u32, pairs: &[(u32, u32)], new_id: &[u32], out: &mut Vec<u32>) {
        for s in [pairs[r].0, pairs[r].1] {
            sym(s, t, pairs, new_id, out);
        }
    }
    fn sym(s: u32, t: u32, pairs: &[(u32, u32)], new_id: &[u32], out: &mut Vec<u32>) {
        if s < t {
            out.push(s);
        } else if new_id[(s - t) as usize] != u32::MAX {
            out.push(new_id[(s - t) as usize]);
        } else {
            body((s - t) as usize, t, pairs, new_id, out);
        }
    }
    let mut rules = Vec::with_capacity(kept as usize);
    for r in 0..pairs.len() {
        if new_id[r] != u32::MAX {
            let mut b = Vec::new();
            body(r, t, &pairs, &new_id, &mut b);
            rules.push(b);
        }
    }
    let mut start = Vec::with_capacity(seq.len());
    for &s in &seq {
        if s == SEP {
            start.push(SEP);
        } else {
            sym(s, t, &pairs, &new_id, &mut start);
        }
    }
    Grammar {
        terminals,
        rules,
        seq: start,
    }
}

// ---------------------------------------------------------------- template

/// Each node's label sequence as a shared template; targets as residual.
fn template(a: &Adj) -> (Vec<u8>, usize, usize) {
    let mut tid: BTreeMap<Vec<u32>, u32> = BTreeMap::new();
    let mut uses: HashMap<u32, usize> = HashMap::new();
    let mut per_node = Vec::with_capacity(a.lists.len());
    for list in &a.lists {
        let labels: Vec<u32> = list.iter().map(|s| s.1).collect();
        let n = tid.len() as u32;
        let id = *tid.entry(labels).or_insert(n);
        *uses.entry(id).or_default() += 1;
        per_node.push(id);
    }
    let mut order: Vec<(&Vec<u32>, &u32)> = tid.iter().collect();
    order.sort_by_key(|x| *x.1);
    let mut b = Vec::new();
    put_varint(&mut b, order.len() as u64);
    for (labels, _) in &order {
        put_varint(&mut b, labels.len() as u64);
        for &l in labels.iter() {
            put_varint(&mut b, u64::from(l));
        }
    }
    for (list, &id) in a.lists.iter().zip(&per_node) {
        put_varint(&mut b, u64::from(id));
        let mut prev = 0i64;
        for &(t, _) in list {
            put_varint(&mut b, zigzag(i64::from(t) - prev));
            prev = i64::from(t);
        }
    }
    // Round trip.
    let mut at = 0;
    let n = varint(&b, &mut at);
    let temps: Vec<Vec<u32>> = (0..n)
        .map(|_| {
            let k = varint(&b, &mut at);
            (0..k).map(|_| varint(&b, &mut at) as u32).collect()
        })
        .collect();
    for list in &a.lists {
        let labels = &temps[varint(&b, &mut at) as usize];
        let mut prev = 0i64;
        let back: Vec<Sym> = labels
            .iter()
            .map(|&l| {
                prev += unzigzag(varint(&b, &mut at));
                (prev as u32, l)
            })
            .collect();
        assert!(back == *list, "template round trip");
    }
    let shared = uses.values().filter(|&&u| u >= 2).copied().sum::<usize>();
    (b, order.len(), shared)
}

// ---------------------------------------------------------------- delta

/// A list as an edit of `base`: positions dropped from it, then edges added.
fn put_edit(b: &mut Vec<u8>, base: &[Sym], list: &[Sym]) {
    let keep: BTreeSet<&Sym> = list.iter().collect();
    let have: BTreeSet<&Sym> = base.iter().collect();
    let dropped: Vec<usize> = base
        .iter()
        .enumerate()
        .filter(|(_, s)| !keep.contains(s))
        .map(|(i, _)| i)
        .collect();
    let added: Vec<Sym> = list.iter().filter(|s| !have.contains(s)).copied().collect();
    put_varint(b, dropped.len() as u64);
    let mut prev = 0;
    for i in dropped {
        put_varint(b, (i - prev) as u64);
        prev = i;
    }
    put_syms(b, &added);
}

fn apply_edit(b: &[u8], at: &mut usize, base: &[Sym]) -> Vec<Sym> {
    let n = varint(b, at);
    let mut drop = BTreeSet::new();
    let mut prev = 0;
    for _ in 0..n {
        prev += varint(b, at) as usize;
        drop.insert(prev);
    }
    let mut out: Vec<Sym> = base
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop.contains(i))
        .map(|(_, s)| *s)
        .collect();
    out.extend(get_syms(b, at));
    out.sort_unstable_by_key(|&(t, l)| (l, t));
    out
}

/// Nodes coded in `order`, each plain (0) or as an edit of an earlier node
/// (1 + how far back in `order`), whichever is smaller; `base` proposes
/// candidates. Returns the coding and the share of nodes coded as edits.
fn delta(a: &Adj, order: &[u32], base: impl Fn(usize) -> Vec<usize>) -> (Vec<u8>, f64) {
    let mut b = Vec::new();
    let mut edits = 0;
    for (k, &n) in order.iter().enumerate() {
        let list = &a.lists[n as usize];
        let mut best = Vec::new();
        put_varint(&mut best, 0);
        put_syms(&mut best, list);
        if !list.is_empty() {
            for c in base(k) {
                let mut e = Vec::new();
                put_varint(&mut e, (k - c) as u64);
                put_edit(&mut e, &a.lists[order[c] as usize], list);
                if e.len() < best.len() {
                    best = e;
                }
            }
        }
        if best[0] != 0 {
            edits += 1;
        }
        b.extend(best);
    }
    // Round trip.
    let mut at = 0;
    let mut back: Vec<Vec<Sym>> = Vec::with_capacity(order.len());
    for &n in order {
        let back_by = varint(&b, &mut at) as usize;
        let list = if back_by == 0 {
            get_syms(&b, &mut at)
        } else {
            let base = back[back.len() - back_by].clone();
            apply_edit(&b, &mut at, &base)
        };
        assert!(list == a.lists[n as usize], "delta round trip");
        back.push(list);
    }
    (b, edits as f64 / order.len() as f64)
}

/// Tree paths in the objects graph, per node, from the version that first
/// reached it: the commit's tree is "", its entries their names.
fn object_paths(versions: &[Labeled]) -> HashMap<String, (usize, String)> {
    let mut path: HashMap<String, (usize, String)> = HashMap::new();
    for (i, v) in versions.iter().enumerate() {
        let mut out: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for (s, l, d) in &v.edges {
            out.entry(s).or_default().push((l, d));
        }
        let mut here: HashMap<&str, String> = HashMap::new();
        let mut queue = std::collections::VecDeque::new();
        for (_, l, d) in &v.edges {
            if l == "tree" && !here.contains_key(d.as_str()) {
                here.insert(d, String::new());
                queue.push_back(d.as_str());
            }
        }
        while let Some(n) = queue.pop_front() {
            path.entry(n.to_string())
                .or_insert_with(|| (i, here[n].clone()));
            for &(l, d) in out.get(n).map_or(&[][..], |x| &x[..]) {
                if here.contains_key(d) {
                    continue;
                }
                let p = if here[n].is_empty() {
                    l.to_string()
                } else {
                    format!("{}/{l}", here[n])
                };
                here.insert(d, p);
                queue.push_back(d);
            }
        }
    }
    path
}

fn minhash(list: &[Sym], k: usize) -> Vec<u64> {
    (0..k as u64)
        .map(|i| {
            list.iter()
                .map(|&(t, l)| {
                    let mut x =
                        (u64::from(t) << 32 | u64::from(l)) ^ i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    x ^= x >> 33;
                    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
                    x ^= x >> 33;
                    x
                })
                .min()
                .unwrap_or(u64::MAX)
        })
        .collect()
}

// ---------------------------------------------------------------- runs

fn one_version(graph: &str, versions: &[Labeled]) {
    let latest = versions.last().unwrap();
    let num = numbering(std::iter::once(latest));
    let a = adj(latest, &num);
    let p = plain(&a);
    let edges = latest.edges.len() as f64;
    json(
        graph,
        "plain",
        &[
            ("nodes", num.nodes.len() as f64),
            ("edges", edges),
            ("labels_bytes", labels_bytes(&num) as f64),
            ("bytes", z(&p, 3) as f64),
            ("bytes_z19", z(&p, 19) as f64),
        ],
    );
    // Grammar.
    let t = Instant::now();
    let g = repair(&a.lists, 1000);
    let build = t.elapsed().as_secs_f64() * 1e3;
    let back = g.lists();
    assert!(back == a.lists, "{graph}: grammar round trip");
    let enc = g.encode();
    let mut starts = vec![0usize];
    for (i, &s) in g.seq.iter().enumerate() {
        if s == SEP {
            starts.push(i + 1);
        }
    }
    let mut seed = 23;
    let qs: Vec<usize> = (0..1000)
        .map(|_| (lcg(&mut seed) % a.lists.len() as u64) as usize)
        .collect();
    let lookup = fastest(|| {
        for &q in &qs {
            let mut out = Vec::new();
            for &s in g.seq[starts[q]..].iter().take_while(|&&s| s != SEP) {
                g.expand(s, &mut out);
            }
            black_box(out.len());
        }
    }) * 1e3
        / qs.len() as f64;
    let expands: usize = g
        .rules
        .iter()
        .map(|r| {
            let mut out = Vec::new();
            for &s in r {
                g.expand(s, &mut out);
            }
            out.len()
        })
        .sum();
    json(
        graph,
        "grammar",
        &[
            ("terminals", g.terminals.len() as f64),
            ("rules", g.rules.len() as f64),
            (
                "edges_per_rule",
                expands as f64 / g.rules.len().max(1) as f64,
            ),
            ("start_symbols", (g.seq.len() + 1 - starts.len()) as f64),
            ("bytes", z(&enc, 3) as f64),
            ("build_ms", build),
            ("out_us", lookup),
        ],
    );
    // Template.
    let (tb, temps, shared) = template(&a);
    json(
        graph,
        "template",
        &[
            ("templates", temps as f64),
            (
                "nodes_sharing_a_template",
                shared as f64 / num.nodes.len() as f64,
            ),
            ("bytes", z(&tb, 3) as f64),
        ],
    );
    // Delta: the base found by path (objects), or by a MinHash sketch.
    let n = a.lists.len();
    if graph == "objects" {
        let paths = object_paths(versions);
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_by_key(|&i| {
            paths
                .get(&num.nodes[i as usize])
                .map_or((usize::MAX, String::new()), |p| p.clone())
        });
        let path_of: Vec<Option<&String>> = order
            .iter()
            .map(|&i| paths.get(&num.nodes[i as usize]).map(|p| &p.1))
            .collect();
        let mut last_at: HashMap<&String, usize> = HashMap::new();
        let mut base_at = vec![None; n];
        for (k, p) in path_of.iter().enumerate() {
            if let Some(p) = p {
                if let Some(&b) = last_at.get(p) {
                    base_at[k] = Some(b);
                }
                last_at.insert(p, k);
            }
        }
        let (db, share) = delta(&a, &order, |k| base_at[k].into_iter().collect());
        json(
            graph,
            "delta/path",
            &[("bytes", z(&db, 3) as f64), ("nodes_as_edits", share)],
        );
    }
    let order: Vec<u32> = (0..n as u32).collect();
    let sketches: Vec<Vec<u64>> = a.lists.iter().map(|l| minhash(l, 16)).collect();
    let mut bands: HashMap<(usize, Vec<u64>), Vec<usize>> = HashMap::new();
    let mut cands = vec![Vec::new(); n];
    for k in 0..n {
        if a.lists[k].is_empty() {
            continue;
        }
        let mut seen = BTreeSet::new();
        for band in 0..4 {
            let key = (band, sketches[k][band * 4..band * 4 + 4].to_vec());
            let slot = bands.entry(key).or_default();
            for &c in slot.iter().rev().take(8) {
                seen.insert(c);
            }
            slot.push(k);
        }
        cands[k] = seen.into_iter().collect();
    }
    let t = Instant::now();
    let (mb, share) = delta(&a, &order, |k| cands[k].clone());
    json(
        graph,
        "delta/minhash",
        &[
            ("bytes", z(&mb, 3) as f64),
            ("nodes_as_edits", share),
            ("ms", t.elapsed().as_secs_f64() * 1e3),
        ],
    );
}

/// Every version's adjacency in one grammar: rules shared across versions.
fn all_versions(graph: &str, versions: &[Labeled]) {
    let num = numbering(versions.iter());
    let mut lists = Vec::new();
    let mut per_version = 0;
    let mut all = Vec::new();
    for v in versions {
        let a = adj(v, &num);
        let p = plain(&a);
        per_version += z(&p, 3);
        all.extend(p);
        lists.extend(a.lists);
    }
    let mut enc = zstd::bulk::Compressor::new(19).unwrap();
    enc.set_parameter(zstd::zstd_safe::CParameter::EnableLongDistanceMatching(
        true,
    ))
    .unwrap();
    enc.set_parameter(zstd::zstd_safe::CParameter::WindowLog(27))
        .unwrap();
    let solid = enc.compress(&all).unwrap().len();
    let t = Instant::now();
    let g = repair(&lists, 1000);
    let build = t.elapsed().as_secs_f64() * 1e3;
    assert!(
        g.lists() == lists,
        "{graph}: grammar across versions round trip"
    );
    json(
        graph,
        "versions/plain",
        &[
            ("versions", versions.len() as f64),
            ("labels_bytes", labels_bytes(&num) as f64),
            ("bytes", per_version as f64),
            ("bytes_one_frame_z19", solid as f64),
        ],
    );
    json(
        graph,
        "versions/grammar",
        &[
            ("versions", versions.len() as f64),
            ("rules", g.rules.len() as f64),
            ("bytes", z(&g.encode(), 3) as f64),
            ("build_ms", build),
        ],
    );
}

fn main() {
    let n: usize = std::env::args().nth(1).map_or(40, |a| a.parse().unwrap());
    let upto = std::env::args().nth(2).unwrap_or_else(|| "HEAD".into());
    let root = repo_root();
    let commits = sampled(&root, n, &upto);
    let links: Vec<Labeled> = commits.iter().map(|c| links_at(&root, c)).collect();
    let objects = objects_versions(&root, &commits);
    for (name, versions) in [("links", &links), ("objects", &objects)] {
        let t = Instant::now();
        one_version(name, versions);
        all_versions(name, versions);
        eprintln!("{name}: {:.1} s", t.elapsed().as_secs_f64());
    }
}
