//! E740: graph layouts on ikam's own graphs (a probe: no kernel change).
//!
//! `cargo run --release --example e740_graph_layouts -- [VERSIONS]`
//!
//! Builds two versioned graphs from this repository's git history (a full
//! clone is needed; nothing is committed), at VERSIONS commits spread evenly
//! over main's first-parent history (default 40):
//!
//! - `links`: files linked by `imports` (Python), `links` (markdown) and
//!   `uses` (Rust `mod` and `use crate::`), as the bench's repo-graph builds
//!   it, over `packages` and `docs`. Path labels with long shared prefixes,
//!   a few edges per node, edits from version to version.
//! - `objects`: ikam's own object graph. `packages` at each of those
//!   commits is committed into one `MemStore`; every stored object is
//!   a node labelled by its id (hex) and every link an edge (tree entry
//!   name, commit `tree` and `parent`, derivation arguments). A Merkle DAG:
//!   hash labels with no order of their own, append-only.
//!
//! The last version of each graph is stored in each layout below, decoded
//! back and checked equal, then read: whole, the out-edges of 10,000 random
//! nodes and the in-edges of 1,000. Every version is then stored by each
//! versioning scheme and the last version read back from it, checked equal.
//! Prints one JSON line per (graph, layout) and per (graph, scheme).
//!
//! Layouts (bytes are stored bytes, each part zstd 3 unless named):
//! - `prolly`: ikam today (`put_graph`), unique chunks, as stored canonical
//!   (read-priced, E093) and zstd 3 per chunk (cold);
//! - `edgelist`: sorted `src TAB label TAB dst` lines, zstd 19;
//! - `csr`: node dictionary, degrees and 4-byte target ordinals;
//! - `csr-gap`: targets gap coded as varints (Ligra+ byte codes), under four
//!   node orders: `label`, `bfs`, `indegree`, `random`;
//! - `csr-gap+csc`: the same plus the reverse (in-edges) gap coded;
//! - `k2`: a k2-tree (k = 2) of the adjacency matrix plus a label stream.
//!
//! Versioning schemes: `snapshots` (csr-gap per version), `prolly-shared`
//! (ikam today: chunks shared across versions), `delta-layers` (TerminusDB:
//! a base plus each version's added and removed edges, rolled up every R
//! versions) and `solid` (every version's edge list in one zstd 19 long
//! frame: a lower bound with no random access).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hint::black_box;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use ikam_kernel::{
    Edge, Graph, Id, Kind, MemStore, Node, Object, Repo, Target, TreeEntry, node_key,
};

/// `(source, edge label, target)`.
type Triple = (String, String, String);
/// A k²-tree build step: row and column origin, side, depth, the cells inside.
type Quad = (u64, u64, u64, usize, Vec<(u32, u32)>);

/// One version: every node (some have no edges) and every edge.
#[derive(Clone, Default, PartialEq, Eq)]
struct Labeled {
    nodes: BTreeSet<String>,
    edges: BTreeSet<Triple>,
}

/// A graph by ordinals: `adj[src]` sorted by `(dst, label)`.
#[derive(Clone)]
struct G {
    names: Vec<String>,
    elabels: Vec<String>,
    adj: Vec<Vec<(u32, u32)>>,
}

fn git(root: &str, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap()
}

fn repo_root() -> String {
    let dir = env!("CARGO_MANIFEST_DIR");
    git(dir, &["rev-parse", "--show-toplevel"])
        .trim()
        .to_string()
}

/// `n` commits spread evenly over main's first-parent history, oldest first.
fn sampled(root: &str, n: usize) -> Vec<String> {
    let all: Vec<String> = git(root, &["rev-list", "--first-parent", "--reverse", "HEAD"])
        .lines()
        .map(String::from)
        .collect();
    assert!(
        all.len() > 100,
        "needs a full clone ({} commits)",
        all.len()
    );
    (0..n)
        .map(|i| all[(i + 1) * (all.len() - 1) / n].clone())
        .collect()
}

/// The bench's link pattern (examples/bench.rs, repo-graph).
const PATTERN: &str = r"^\s*(from\s+[A-Za-z_][\w.]*\s+import|import\s+[A-Za-z_][\w.]*)|\]\([^)#[:space:]]+|^\s*(pub\s+)?mod\s+\w+;|use crate::\w+";

/// One `git grep -o` match as `(source, label, target)`, as bench.rs's `edge`.
fn link(line: &str) -> Option<Triple> {
    let (path, m) = line.split_once(':')?;
    let m = m.trim();
    let (label, target) = if let Some(l) = m.strip_prefix("](") {
        if l.contains("://") || l.starts_with("mailto:") {
            return None;
        }
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        for seg in l.split('/') {
            match seg {
                "." | "" => {}
                ".." => drop(parts.pop()),
                s => parts.push(s),
            }
        }
        ("links", parts.join("/"))
    } else if let Some(module) = m.strip_prefix("from ") {
        (
            "imports",
            format!("py:{}", module.split_whitespace().next()?),
        )
    } else if let Some(module) = m.strip_prefix("import ") {
        ("imports", format!("py:{}", module.trim()))
    } else {
        let name = m.trim_end_matches(';').rsplit([' ', ':']).next()?;
        ("uses", format!("rs:{name}"))
    };
    Some((path.to_string(), label.to_string(), target))
}

fn links_at(root: &str, commit: &str) -> Labeled {
    let args = [
        "grep",
        "-I",
        "-o",
        "-E",
        PATTERN,
        commit,
        "--",
        "packages",
        "docs",
        ":!packages/narraciones",
    ];
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    let mut g = Labeled::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(rest) = line.split_once(':').map(|x| x.1) else {
            continue;
        };
        if let Some(t) = link(rest) {
            g.nodes.insert(t.0.clone());
            g.nodes.insert(t.2.clone());
            g.edges.insert(t);
        }
    }
    g
}

/// Reads blobs through one `git cat-file --batch`.
struct Blobs {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Blobs {
    fn new(root: &str) -> Blobs {
        let mut child = Command::new("git")
            .args(["cat-file", "--batch"])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Blobs { child, out }
    }

    fn get(&mut self, sha: &str) -> Vec<u8> {
        writeln!(self.child.stdin.as_mut().unwrap(), "{sha}").unwrap();
        let mut head = String::new();
        self.out.read_line(&mut head).unwrap();
        let size: usize = head.split_whitespace().nth(2).unwrap().parse().unwrap();
        let mut buf = vec![0; size + 1];
        self.out.read_exact(&mut buf).unwrap();
        buf.truncate(size);
        buf
    }
}

/// A tree object for `files` (paths relative to it), bottom up.
fn tree(repo: &mut Repo<MemStore>, files: &[(&str, Id)]) -> Id {
    let mut dirs: BTreeMap<&str, Vec<(&str, Id)>> = BTreeMap::new();
    let mut entries = Vec::new();
    for &(path, id) in files {
        match path.split_once('/') {
            Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, id)),
            None => entries.push(TreeEntry {
                name: path.into(),
                kind: Kind::File,
                id,
            }),
        }
    }
    for (dir, files) in dirs {
        let id = tree(repo, &files);
        entries.push(TreeEntry {
            name: dir.into(),
            kind: Kind::Tree,
            id,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

/// The object graph of a store holding `packages` committed at
/// each of `commits`, as one version per commit.
fn objects_versions(root: &str, commits: &[String]) -> Vec<Labeled> {
    let mut repo = Repo::new(MemStore::default());
    let mut blobs = Blobs::new(root);
    let mut ids: HashMap<String, Id> = HashMap::new();
    let (mut out, mut g) = (Vec::new(), Labeled::default());
    let mut seen: BTreeSet<Id> = BTreeSet::new();
    for c in commits {
        let listing = git(root, &["ls-tree", "-r", c, "packages"]);
        let mut files = Vec::new();
        for line in listing.lines() {
            let (meta, path) = line.split_once('\t').unwrap();
            let sha = meta.split_whitespace().nth(2).unwrap().to_string();
            let id = match ids.get(&sha) {
                Some(id) => *id,
                None => {
                    let id = repo.put_content(&blobs.get(&sha)).unwrap().id;
                    ids.insert(sha, id);
                    id
                }
            };
            files.push((path.trim_start_matches("packages/").to_string(), id));
        }
        let refs: Vec<(&str, Id)> = files.iter().map(|(p, id)| (p.as_str(), *id)).collect();
        let t = tree(&mut repo, &refs);
        repo.commit("main", t, "").unwrap();
        for id in ikam_kernel::Store::ids(repo.store()).unwrap() {
            if !seen.insert(id) {
                continue;
            }
            g.nodes.insert(id.to_string());
            for (label, to) in repo.get(&id).map(|o| o.links()).unwrap_or_default() {
                g.nodes.insert(to.to_string());
                g.edges.insert((id.to_string(), label, to.to_string()));
            }
        }
        out.push(g.clone());
    }
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for id in &seen {
        let kind = match repo.get(id) {
            Ok(Object::Blob(_)) => "blob",
            Ok(Object::Tree(_)) => "tree",
            Ok(Object::Commit(_)) => "commit",
            Ok(Object::Derivation(_)) => "derivation",
            Ok(Object::Graph(_)) => "graph",
            Ok(_) => "other",
            Err(_) => "content",
        };
        *kinds.entry(kind).or_default() += 1;
    }
    eprintln!("objects: kinds {kinds:?}");
    out
}

fn index(v: &Labeled) -> G {
    let names: Vec<String> = v.nodes.iter().cloned().collect();
    let pos: HashMap<&str, u32> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i as u32))
        .collect();
    let elabels: Vec<String> = v
        .edges
        .iter()
        .map(|e| e.1.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let lpos: HashMap<&str, u32> = elabels
        .iter()
        .enumerate()
        .map(|(i, l)| (l.as_str(), i as u32))
        .collect();
    let mut adj = vec![Vec::new(); names.len()];
    for (s, l, d) in &v.edges {
        adj[pos[s.as_str()] as usize].push((pos[d.as_str()], lpos[l.as_str()]));
    }
    for a in &mut adj {
        a.sort();
    }
    G {
        names,
        elabels,
        adj,
    }
}

fn labeled(g: &G) -> Labeled {
    let mut v = Labeled {
        nodes: g.names.iter().cloned().collect(),
        ..Default::default()
    };
    for (s, a) in g.adj.iter().enumerate() {
        for &(d, l) in a {
            let t = (
                g.names[s].clone(),
                g.elabels[l as usize].clone(),
                g.names[d as usize].clone(),
            );
            v.edges.insert(t);
        }
    }
    v
}

/// `g` renumbered: `perm[old] = new`.
fn reorder(g: &G, perm: &[u32]) -> G {
    let mut names = vec![String::new(); g.names.len()];
    let mut adj = vec![Vec::new(); g.names.len()];
    for (old, a) in g.adj.iter().enumerate() {
        let new = perm[old] as usize;
        names[new] = g.names[old].clone();
        adj[new] = a.iter().map(|&(d, l)| (perm[d as usize], l)).collect();
        adj[new].sort();
    }
    G {
        names,
        elabels: g.elabels.clone(),
        adj,
    }
}

/// Breadth-first over edges in both directions, starting from each unvisited
/// node in label order.
fn bfs_order(g: &G) -> Vec<u32> {
    let n = g.names.len();
    let mut und = vec![Vec::new(); n];
    for (s, a) in g.adj.iter().enumerate() {
        for &(d, _) in a {
            und[s].push(d);
            und[d as usize].push(s as u32);
        }
    }
    let (mut perm, mut next) = (vec![u32::MAX; n], 0u32);
    for start in 0..n {
        if perm[start] != u32::MAX {
            continue;
        }
        let mut q = VecDeque::from([start as u32]);
        perm[start] = next;
        next += 1;
        while let Some(x) = q.pop_front() {
            for &y in &und[x as usize] {
                if perm[y as usize] == u32::MAX {
                    perm[y as usize] = next;
                    next += 1;
                    q.push_back(y);
                }
            }
        }
    }
    perm
}

fn indegree_order(g: &G) -> Vec<u32> {
    let mut deg = vec![0u32; g.names.len()];
    for a in &g.adj {
        for &(d, _) in a {
            deg[d as usize] += 1;
        }
    }
    let mut by: Vec<usize> = (0..g.names.len()).collect();
    by.sort_by_key(|&i| (std::cmp::Reverse(deg[i]), i));
    let mut perm = vec![0; by.len()];
    for (new, old) in by.into_iter().enumerate() {
        perm[old] = new as u32;
    }
    perm
}

fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 33
}

fn random_order(n: usize) -> Vec<u32> {
    let mut perm: Vec<u32> = (0..n as u32).collect();
    let mut s = 7;
    for i in (1..n).rev() {
        perm.swap(i, lcg(&mut s) as usize % (i + 1));
    }
    perm
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn varint(b: &[u8], at: &mut usize) -> u64 {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let x = b[*at];
        *at += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x < 0x80 {
            return v;
        }
        shift += 7;
    }
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

fn z(b: &[u8], level: i32) -> usize {
    zstd::bulk::compress(b, level).unwrap().len()
}

/// Front-coded strings, or 32 raw bytes each when every one is a 64-digit
/// hex id (a typed column).
fn enc_dict(names: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    let hex = names
        .iter()
        .all(|n| n.len() == 64 && n.bytes().all(|c| c.is_ascii_hexdigit()));
    put_varint(&mut out, names.len() as u64);
    out.push(hex as u8);
    let mut prev = "";
    for n in names {
        if hex {
            out.extend((0..32).map(|i| u8::from_str_radix(&n[2 * i..2 * i + 2], 16).unwrap()));
            continue;
        }
        let mut shared = prev
            .bytes()
            .zip(n.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !n.is_char_boundary(shared) {
            shared -= 1;
        }
        put_varint(&mut out, shared as u64);
        put_varint(&mut out, (n.len() - shared) as u64);
        out.extend(&n.as_bytes()[shared..]);
        prev = n;
    }
    out
}

fn dec_dict(b: &[u8], at: &mut usize) -> Vec<String> {
    let n = varint(b, at) as usize;
    let hex = b[*at] == 1;
    *at += 1;
    let mut names: Vec<String> = Vec::with_capacity(n);
    for _ in 0..n {
        if hex {
            let s: String = b[*at..*at + 32]
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect();
            *at += 32;
            names.push(s);
            continue;
        }
        let shared = varint(b, at) as usize;
        let len = varint(b, at) as usize;
        let mut s = names.last().map_or("", |p| &p[..shared]).to_string();
        s.push_str(std::str::from_utf8(&b[*at..*at + len]).unwrap());
        *at += len;
        names.push(s);
    }
    names
}

/// The parts of a CSR: dictionary, edge labels, adjacency, label ids.
struct Csr {
    parts: Vec<(&'static str, Vec<u8>)>,
}

impl Csr {
    fn stored(&self) -> usize {
        self.parts.iter().map(|(_, b)| z(b, 3)).sum()
    }
    fn raw(&self) -> usize {
        self.parts.iter().map(|(_, b)| b.len()).sum()
    }
    fn part(&self, name: &str) -> usize {
        self.parts
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, b)| z(b, 3))
            .sum()
    }
}

/// Adjacency lists, plain (4-byte targets) or gap coded, and label ids.
fn enc_adj(adj: &[Vec<(u32, u32)>], gap: bool) -> (Vec<u8>, Vec<u8>) {
    let (mut a, mut l) = (Vec::new(), Vec::new());
    for (s, list) in adj.iter().enumerate() {
        put_varint(&mut a, list.len() as u64);
        let mut prev = None;
        for &(d, lab) in list {
            match (gap, prev) {
                (false, _) => a.extend(d.to_le_bytes()),
                (true, None) => put_varint(&mut a, zigzag(d as i64 - s as i64)),
                (true, Some(p)) => put_varint(&mut a, (d - p) as u64),
            }
            prev = Some(d);
            put_varint(&mut l, lab as u64);
        }
    }
    (a, l)
}

fn dec_adj(a: &[u8], l: &[u8], n: usize, gap: bool) -> Vec<Vec<(u32, u32)>> {
    let (mut at, mut lt) = (0, 0);
    let mut adj = Vec::with_capacity(n);
    for s in 0..n {
        let deg = varint(a, &mut at) as usize;
        let mut list = Vec::with_capacity(deg);
        let mut prev: Option<u32> = None;
        for _ in 0..deg {
            let d = match (gap, prev) {
                (false, _) => {
                    at += 4;
                    u32::from_le_bytes(a[at - 4..at].try_into().unwrap())
                }
                (true, None) => (s as i64 + unzigzag(varint(a, &mut at))) as u32,
                (true, Some(p)) => p + varint(a, &mut at) as u32,
            };
            prev = Some(d);
            list.push((d, varint(l, &mut lt) as u32));
        }
        adj.push(list);
    }
    adj
}

fn transpose(g: &G) -> Vec<Vec<(u32, u32)>> {
    let mut t = vec![Vec::new(); g.names.len()];
    for (s, a) in g.adj.iter().enumerate() {
        for &(d, l) in a {
            t[d as usize].push((s as u32, l));
        }
    }
    t
}

fn enc_csr(g: &G, gap: bool, reverse: bool) -> Csr {
    let mut elabels = Vec::new();
    for l in &g.elabels {
        put_varint(&mut elabels, l.len() as u64);
        elabels.extend(l.as_bytes());
    }
    let (adj, labs) = enc_adj(&g.adj, gap);
    let mut parts = vec![
        ("dict", enc_dict(&g.names)),
        ("elabels", elabels),
        ("adj", adj),
        ("labs", labs),
    ];
    if reverse {
        let (radj, rlabs) = enc_adj(&transpose(g), gap);
        parts.push(("radj", radj));
        parts.push(("rlabs", rlabs));
    }
    Csr { parts }
}

fn dec_csr(c: &Csr, gap: bool) -> G {
    let mut at = 0;
    let names = dec_dict(&c.parts[0].1, &mut at);
    let (b, mut at) = (&c.parts[1].1, 0);
    let mut elabels = Vec::new();
    while at < b.len() {
        let len = varint(b, &mut at) as usize;
        elabels.push(String::from_utf8(b[at..at + len].to_vec()).unwrap());
        at += len;
    }
    let adj = dec_adj(&c.parts[2].1, &c.parts[3].1, names.len(), gap);
    G {
        names,
        elabels,
        adj,
    }
}

/// A gap-coded adjacency read in place (Ligra+-style): per-node offsets
/// into the compressed bytes, decoded on each query.
struct Compressed {
    adj: Vec<u8>,
    at: Vec<u32>,
}

impl Compressed {
    fn new(adj: Vec<u8>, n: usize) -> Compressed {
        let (mut at, mut p) = (Vec::with_capacity(n), 0);
        for _ in 0..n {
            at.push(p as u32);
            let deg = varint(&adj, &mut p);
            for _ in 0..deg {
                varint(&adj, &mut p);
            }
        }
        Compressed { adj, at }
    }

    fn out(&self, s: usize, sink: &mut u64) {
        let mut p = self.at[s] as usize;
        let deg = varint(&self.adj, &mut p);
        let mut d = 0i64;
        for i in 0..deg {
            let v = varint(&self.adj, &mut p);
            d = if i == 0 {
                s as i64 + unzigzag(v)
            } else {
                d + v as i64
            };
            *sink += d as u64;
        }
    }
}

/// A k2-tree (k = 2) of the adjacency matrix: internal bits `t`, leaf bits
/// `l`, and ranks of `t` per 64-bit word.
struct K2 {
    size: u64,
    t: Vec<u64>,
    tlen: usize,
    l: Vec<u64>,
    rank: Vec<u32>,
    /// Edge labels per set cell, in leaf order: count, then label ids.
    labs: Vec<u8>,
    /// Set cells (distinct source and target pairs).
    cells: usize,
}

fn bit(v: &[u64], i: usize) -> bool {
    v[i / 64] >> (i % 64) & 1 == 1
}

impl K2 {
    fn build(g: &G) -> K2 {
        let n = g.names.len().max(2) as u64;
        let size = n.next_power_of_two();
        let mut cells: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
        for (s, a) in g.adj.iter().enumerate() {
            for &(d, l) in a {
                cells.entry((s as u32, d)).or_default().push(l);
            }
        }
        let pts: Vec<(u32, u32)> = cells.keys().copied().collect();
        let mut levels: Vec<Vec<bool>> = Vec::new();
        let mut leaves: Vec<(u32, u32)> = Vec::new();
        let mut q: VecDeque<Quad> = VecDeque::from([(0, 0, size, 0, pts)]);
        while let Some((r0, c0, sz, depth, ps)) = q.pop_front() {
            let half = sz / 2;
            let mut kids: [Vec<(u32, u32)>; 4] = Default::default();
            for (r, c) in ps {
                let i =
                    (((r as u64 - r0) >= half) as usize) * 2 + ((c as u64 - c0) >= half) as usize;
                kids[i].push((r, c));
            }
            if levels.len() <= depth {
                levels.push(Vec::new());
            }
            for (i, k) in kids.into_iter().enumerate() {
                levels[depth].push(!k.is_empty());
                if k.is_empty() {
                    continue;
                }
                let (r1, c1) = (r0 + (i as u64 / 2) * half, c0 + (i as u64 % 2) * half);
                if half == 1 {
                    leaves.push((r1 as u32, c1 as u32));
                } else {
                    q.push_back((r1, c1, half, depth + 1, k));
                }
            }
        }
        let pack = |bits: &[bool]| -> Vec<u64> {
            let mut v = vec![0u64; bits.len().div_ceil(64)];
            for (i, b) in bits.iter().enumerate() {
                v[i / 64] |= (*b as u64) << (i % 64);
            }
            v
        };
        let last = levels.pop().unwrap_or_default();
        let tbits: Vec<bool> = levels.concat();
        let t = pack(&tbits);
        let mut rank = vec![0u32; t.len() + 1];
        for (i, w) in t.iter().enumerate() {
            rank[i + 1] = rank[i] + w.count_ones();
        }
        let mut labs = Vec::new();
        for cell in &leaves {
            let ls = &cells[cell];
            put_varint(&mut labs, ls.len() as u64);
            for &l in ls {
                put_varint(&mut labs, l as u64);
            }
        }
        K2 {
            size,
            t,
            tlen: tbits.len(),
            l: pack(&last),
            rank,
            labs,
            cells: leaves.len(),
        }
    }

    /// Ones in `t[0..=i]`.
    fn rank1(&self, i: usize) -> usize {
        let w = i / 64;
        let mask = if i % 64 == 63 {
            u64::MAX
        } else {
            (1u64 << (i % 64 + 1)) - 1
        };
        self.rank[w] as usize + (self.t[w] & mask).count_ones() as usize
    }

    /// Row `p` (out-neighbours) or column `p` (in-neighbours) of the matrix.
    fn line(&self, n: u64, p: u64, base: u64, z: Option<usize>, col: bool, out: &mut Vec<u32>) {
        if let Some(z) = z.filter(|&z| z >= self.tlen) {
            if bit(&self.l, z - self.tlen) {
                out.push(base as u32);
            }
            return;
        }
        if let Some(z) = z
            && !bit(&self.t, z)
        {
            return;
        }
        let y = z.map_or(0, |z| self.rank1(z) * 4);
        let half = n / 2;
        let sel = (p / half) as usize;
        for j in 0..2usize {
            let child = if col {
                y + j * 2 + sel
            } else {
                y + sel * 2 + j
            };
            self.line(
                half,
                p % half,
                base + half * j as u64,
                Some(child),
                col,
                out,
            );
        }
    }

    fn bytes(&self) -> (usize, usize) {
        let raw = self.tlen.div_ceil(8) + self.l.len() * 8;
        (raw, z(&self.labs, 3))
    }
}

/// Fastest of at least 3 runs and 200 ms, in ms.
fn fastest(mut f: impl FnMut()) -> f64 {
    let (mut best, began, mut runs) = (f64::MAX, Instant::now(), 0);
    while runs < 3 || began.elapsed().as_millis() < 200 {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
        runs += 1;
    }
    best
}

fn queries(g: &G, n: usize, seed: u64) -> Vec<String> {
    let mut s = seed;
    (0..n)
        .map(|_| g.names[lcg(&mut s) as usize % g.names.len()].clone())
        .collect()
}

fn edgelist(v: &Labeled) -> Vec<u8> {
    let mut out = String::new();
    let linked: BTreeSet<&str> = v
        .edges
        .iter()
        .flat_map(|e| [e.0.as_str(), e.2.as_str()])
        .collect();
    for n in v.nodes.iter().filter(|n| !linked.contains(n.as_str())) {
        out.push_str(&format!("{n}\n"));
    }
    for (s, l, d) in &v.edges {
        out.push_str(&format!("{s}\t{l}\t{d}\n"));
    }
    out.into_bytes()
}

fn parse_edgelist(b: &[u8]) -> Labeled {
    let mut v = Labeled::default();
    for line in std::str::from_utf8(b).unwrap().lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() == 1 {
            v.nodes.insert(f[0].into());
            continue;
        }
        v.nodes.insert(f[0].into());
        v.nodes.insert(f[2].into());
        v.edges.insert((f[0].into(), f[1].into(), f[2].into()));
    }
    v
}

fn prolly_nodes(v: &Labeled) -> Vec<Node> {
    let mut by: BTreeMap<&str, Vec<Edge>> =
        v.nodes.iter().map(|n| (n.as_str(), Vec::new())).collect();
    for (s, l, d) in &v.edges {
        by.get_mut(s.as_str()).unwrap().push(Edge {
            to: node_key(d),
            label: l.clone(),
        });
    }
    by.into_iter()
        .map(|(label, mut edges)| {
            edges.sort();
            Node {
                label: label.to_string(),
                target: Target::None,
                edges,
            }
        })
        .collect()
}

/// Every chunk reachable from `roots`, with its canonical encoding.
fn chunks(repo: &Repo<MemStore>, roots: &[Id]) -> BTreeMap<Id, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<Id> = roots.to_vec();
    while let Some(id) = stack.pop() {
        if out.contains_key(&id) {
            continue;
        }
        let obj = repo.get(&id).unwrap();
        if let Object::Graph(Graph::Children(_, kids)) = &obj {
            stack.extend(kids.iter().map(|k| k.1));
        }
        out.insert(id, obj.encode());
    }
    out
}

fn from_nodes(nodes: &[Node]) -> Labeled {
    let keys: HashMap<[u8; 8], &str> = nodes
        .iter()
        .map(|n| (node_key(&n.label), n.label.as_str()))
        .collect();
    let mut v = Labeled::default();
    for n in nodes {
        v.nodes.insert(n.label.clone());
        for e in &n.edges {
            v.edges
                .insert((n.label.clone(), e.label.clone(), keys[&e.to].to_string()));
        }
    }
    v
}

fn json(graph: &str, layout: &str, fields: &[(&str, f64)]) {
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| {
            if v.fract() == 0.0 {
                format!("\"{k}\":{v}")
            } else {
                format!("\"{k}\":{v:.3}")
            }
        })
        .collect();
    println!(
        "{{\"exp\":\"E740\",\"graph\":\"{graph}\",\"layout\":\"{layout}\",{}}}",
        body.join(",")
    );
}

fn run_prolly(name: &str, v: &Labeled, g: &G) {
    let mut repo = Repo::new(MemStore::default());
    let nodes = prolly_nodes(v);
    let t = Instant::now();
    let root = repo.put_graph(nodes).unwrap();
    let build = t.elapsed().as_secs_f64() * 1e3;
    let ch = chunks(&repo, &[root]);
    let canonical: usize = ch.values().map(Vec::len).sum();
    let cold: usize = ch.values().map(|b| z(b, 3)).sum();
    assert!(
        from_nodes(&repo.graph_nodes(&root).unwrap()) == *v,
        "prolly round trip"
    );
    let decode = fastest(|| drop(black_box(repo.graph_nodes(&root).unwrap())));
    let qs = queries(g, 10_000, 1);
    let out = fastest(|| {
        qs.iter()
            .for_each(|q| drop(black_box(repo.graph_node(&root, q).unwrap())))
    });
    repo.graph_cache = 1 << 20;
    let cached = fastest(|| {
        qs.iter()
            .for_each(|q| drop(black_box(repo.graph_node_cached(&root, q).unwrap())))
    });
    let ins = queries(g, 1_000, 2);
    let keys: Vec<[u8; 8]> = ins.iter().map(|q| node_key(q)).collect();
    let all = repo.graph_nodes_cached(&root).unwrap();
    let scan = fastest(|| {
        for k in &keys[..100] {
            black_box(
                all.iter()
                    .filter(|n| n.edges.iter().any(|e| e.to == *k))
                    .count(),
            );
        }
    }) / 100.0;
    let e = v.edges.len() as f64;
    json(
        name,
        "prolly",
        &[
            ("nodes", v.nodes.len() as f64),
            ("edges", e),
            ("chunks", ch.len() as f64),
            ("bytes", canonical as f64),
            ("bytes_cold", cold as f64),
            ("bits_per_edge", cold as f64 * 8.0 / e),
            ("build_ms", build),
            ("decode_ms", decode),
            ("out_us", out * 1e3 / 1e4),
            ("out_cached_us", cached * 1e3 / 1e4),
            ("in_scan_us", scan * 1e3),
        ],
    );
}

fn run_csr(name: &str, layout: &str, g: &G, gap: bool, reverse: bool) {
    let t = Instant::now();
    let c = enc_csr(g, gap, reverse);
    let build = t.elapsed().as_secs_f64() * 1e3;
    let stored: Vec<Vec<u8>> = c
        .parts
        .iter()
        .map(|(_, b)| zstd::bulk::compress(b, 3).unwrap())
        .collect();
    let back = dec_csr(&c, gap);
    assert!(labeled(&back) == labeled(g), "{layout} round trip");
    let decode = fastest(|| {
        let parts: Vec<(&str, Vec<u8>)> = stored
            .iter()
            .zip(&c.parts)
            .map(|(s, (n, b))| (*n, zstd::bulk::decompress(s, b.len()).unwrap()))
            .collect();
        black_box(dec_csr(&Csr { parts }, gap));
    });
    let pos: HashMap<&str, u32> = g
        .names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i as u32))
        .collect();
    let qs = queries(g, 10_000, 1);
    let mut sink = 0u64;
    let out = fastest(|| {
        for q in &qs {
            sink += g.adj[pos[q.as_str()] as usize]
                .iter()
                .map(|x| x.0 as u64)
                .sum::<u64>();
        }
    });
    let out_comp = if gap {
        let comp = Compressed::new(c.parts[2].1.clone(), g.names.len());
        fastest(|| {
            qs.iter()
                .for_each(|q| comp.out(pos[q.as_str()] as usize, &mut sink))
        })
    } else {
        0.0
    };
    let ins = queries(g, 1_000, 2);
    let rev = transpose(g);
    let in_us = if reverse {
        fastest(|| {
            ins.iter()
                .for_each(|q| sink += rev[pos[q.as_str()] as usize].len() as u64)
        }) * 1e3
            / 1e3
    } else {
        fastest(|| {
            for q in &ins[..100] {
                let t = pos[q.as_str()];
                sink += g.adj.iter().flatten().filter(|x| x.0 == t).count() as u64;
            }
        }) * 1e3
            / 100.0
    };
    black_box(sink);
    let e = g.adj.iter().map(Vec::len).sum::<usize>() as f64;
    json(
        name,
        layout,
        &[
            ("bytes", c.stored() as f64),
            ("bytes_raw", c.raw() as f64),
            ("bits_per_edge", c.stored() as f64 * 8.0 / e),
            ("dict", c.part("dict") as f64),
            ("elabels", c.part("elabels") as f64),
            ("adj", c.part("adj") as f64),
            ("labs", c.part("labs") as f64),
            ("reverse", (c.part("radj") + c.part("rlabs")) as f64),
            ("build_ms", build),
            ("decode_ms", decode),
            ("out_us", out * 1e3 / 1e4),
            ("out_compressed_us", out_comp * 1e3 / 1e4),
            ("in_us", in_us),
        ],
    );
}

fn run_k2(name: &str, g: &G) {
    let t = Instant::now();
    let k = K2::build(g);
    let build = t.elapsed().as_secs_f64() * 1e3;
    let (raw, labs) = k.bytes();
    let tl = zstd::bulk::compress(
        &k.t.iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<u8>>(),
        3,
    )
    .unwrap()
    .len()
        + zstd::bulk::compress(
            &k.l.iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<u8>>(),
            3,
        )
        .unwrap()
        .len();
    let mut elabels = Vec::new();
    for l in &g.elabels {
        put_varint(&mut elabels, l.len() as u64);
        elabels.extend(l.as_bytes());
    }
    let dict = z(&enc_dict(&g.names), 3) + z(&elabels, 3);
    for (s, a) in g.adj.iter().enumerate().step_by(97) {
        let mut row = Vec::new();
        k.line(k.size, s as u64, 0, None, false, &mut row);
        let want: BTreeSet<u32> = a.iter().map(|x| x.0).collect();
        assert_eq!(row.into_iter().collect::<BTreeSet<_>>(), want, "k2 row {s}");
    }
    let pos: HashMap<&str, u32> = g
        .names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i as u32))
        .collect();
    let qs = queries(g, 10_000, 1);
    let mut buf = Vec::new();
    let out = fastest(|| {
        for q in &qs {
            buf.clear();
            k.line(k.size, pos[q.as_str()] as u64, 0, None, false, &mut buf);
            black_box(buf.len());
        }
    });
    let ins = queries(g, 1_000, 2);
    let in_ms = fastest(|| {
        for q in &ins {
            buf.clear();
            k.line(k.size, pos[q.as_str()] as u64, 0, None, true, &mut buf);
            black_box(buf.len());
        }
    });
    let e = g.adj.iter().map(Vec::len).sum::<usize>() as f64;
    let bytes = tl.min(raw) + labs + dict;
    json(
        name,
        "k2",
        &[
            ("bytes", bytes as f64),
            ("bits_per_edge", bytes as f64 * 8.0 / e),
            ("matrix", raw as f64),
            (
                "matrix_bits_per_cell",
                raw as f64 * 8.0 / k.cells.max(1) as f64,
            ),
            ("labs", labs as f64),
            ("dict", dict as f64),
            ("build_ms", build),
            ("out_us", out * 1e3 / 1e4),
            ("in_us", in_ms * 1e3 / 1e3),
        ],
    );
}

fn run_edgelist(name: &str, v: &Labeled) {
    let b = edgelist(v);
    let c = zstd::bulk::compress(&b, 19).unwrap();
    assert!(
        parse_edgelist(&zstd::bulk::decompress(&c, b.len()).unwrap()) == *v,
        "edgelist round trip"
    );
    let decode = fastest(|| {
        drop(black_box(parse_edgelist(
            &zstd::bulk::decompress(&c, b.len()).unwrap(),
        )))
    });
    let e = v.edges.len() as f64;
    json(
        name,
        "edgelist",
        &[
            ("bytes", c.len() as f64),
            ("bytes_raw", b.len() as f64),
            ("bits_per_edge", c.len() as f64 * 8.0 / e),
            ("bytes_z3", z(&b, 3) as f64),
            ("decode_ms", decode),
        ],
    );
}

fn static_layouts(name: &str, v: &Labeled) {
    let g = index(v);
    let sample: Vec<&String> = g.elabels.iter().take(6).collect();
    eprintln!(
        "{name}: {} nodes, {} edges, {} edge labels, e.g. {sample:?}",
        g.names.len(),
        v.edges.len(),
        g.elabels.len()
    );
    run_edgelist(name, v);
    run_prolly(name, v, &g);
    run_csr(name, "csr", &g, false, false);
    run_csr(name, "csr-gap/label", &g, true, false);
    run_csr(
        name,
        "csr-gap/bfs",
        &reorder(&g, &bfs_order(&g)),
        true,
        false,
    );
    run_csr(
        name,
        "csr-gap/indegree",
        &reorder(&g, &indegree_order(&g)),
        true,
        false,
    );
    run_csr(
        name,
        "csr-gap/random",
        &reorder(&g, &random_order(g.names.len())),
        true,
        false,
    );
    run_csr(name, "csr-gap+csc/label", &g, true, true);
    run_csr(
        name,
        "csr-gap+csc/bfs",
        &reorder(&g, &bfs_order(&g)),
        true,
        true,
    );
    run_k2(name, &g);
    run_k2(&format!("{name}/bfs"), &reorder(&g, &bfs_order(&g)));
}

/// One layer: the edges and edgeless nodes added and removed since `prev`.
fn layer(prev: &Labeled, next: &Labeled) -> Vec<u8> {
    let mut out = String::new();
    for e in next.edges.difference(&prev.edges) {
        out.push_str(&format!("+{}\t{}\t{}\n", e.0, e.1, e.2));
    }
    for e in prev.edges.difference(&next.edges) {
        out.push_str(&format!("-{}\t{}\t{}\n", e.0, e.1, e.2));
    }
    for n in next.nodes.difference(&prev.nodes) {
        out.push_str(&format!("+{n}\n"));
    }
    for n in prev.nodes.difference(&next.nodes) {
        out.push_str(&format!("-{n}\n"));
    }
    out.into_bytes()
}

fn apply(v: &mut Labeled, layer: &[u8]) {
    for line in std::str::from_utf8(layer).unwrap().lines() {
        let (add, rest) = (line.starts_with('+'), &line[1..]);
        let f: Vec<&str> = rest.split('\t').collect();
        match (f.len(), add) {
            (1, true) => drop(v.nodes.insert(f[0].into())),
            (1, false) => drop(v.nodes.remove(f[0])),
            (_, true) => drop(v.edges.insert((f[0].into(), f[1].into(), f[2].into()))),
            (_, false) => drop(v.edges.remove(&(f[0].into(), f[1].into(), f[2].into()))),
        }
    }
}

/// Edges' endpoints must be nodes: removing a node removes it only once no
/// edge names it (layers list node changes after edge changes).
fn delta_layers(name: &str, versions: &[Labeled], every: usize) {
    let (mut bytes, mut stored) = (0usize, Vec::new());
    let empty = Labeled::default();
    for (i, v) in versions.iter().enumerate() {
        let full = every > 0 && i % every == 0;
        let b = if full {
            layer(&empty, v)
        } else {
            layer(if i == 0 { &empty } else { &versions[i - 1] }, v)
        };
        let c = zstd::bulk::compress(&b, 3).unwrap();
        bytes += c.len();
        stored.push((full || i == 0, c, b.len()));
    }
    let read_last = || {
        let start = stored.iter().rposition(|s| s.0).unwrap();
        let mut v = Labeled::default();
        for (_, c, len) in &stored[start..] {
            apply(&mut v, &zstd::bulk::decompress(c, *len).unwrap());
        }
        v
    };
    assert!(
        read_last() == *versions.last().unwrap(),
        "delta layers round trip"
    );
    let read = fastest(|| drop(black_box(read_last())));
    let chain = stored.len() - stored.iter().rposition(|s| s.0).unwrap();
    let label = if every == 0 {
        "delta-layers/no-rollup".to_string()
    } else {
        format!("delta-layers/rollup-{every}")
    };
    json(
        name,
        &label,
        &[
            ("versions", versions.len() as f64),
            ("bytes", bytes as f64),
            ("read_last_ms", read),
            ("chain", chain as f64),
        ],
    );
}

fn versioned(name: &str, versions: &[Labeled]) {
    let n = versions.len() as f64;
    let snaps: usize = versions
        .iter()
        .map(|v| enc_csr(&index(v), true, false).stored())
        .sum();
    json(
        name,
        "snapshots/csr-gap",
        &[("versions", n), ("bytes", snaps as f64)],
    );
    let mut repo = Repo::new(MemStore::default());
    let mut roots = Vec::new();
    let mut per_version = Vec::new();
    let mut prev_chunks = 0;
    let t = Instant::now();
    for v in versions {
        roots.push(repo.put_graph(prolly_nodes(v)).unwrap());
        let c = chunks(&repo, &roots).len();
        per_version.push((c - prev_chunks) as f64);
        prev_chunks = c;
    }
    let build = t.elapsed().as_secs_f64() * 1e3;
    let ch = chunks(&repo, &roots);
    let canonical: usize = ch.values().map(Vec::len).sum();
    let cold: usize = ch.values().map(|b| z(b, 3)).sum();
    let last = *roots.last().unwrap();
    assert!(from_nodes(&repo.graph_nodes(&last).unwrap()) == *versions.last().unwrap());
    let read = fastest(|| drop(black_box(repo.graph_nodes(&last).unwrap())));
    let mean_new = per_version[1..].iter().sum::<f64>() / (n - 1.0);
    json(
        name,
        "prolly-shared",
        &[
            ("versions", n),
            ("bytes", canonical as f64),
            ("bytes_cold", cold as f64),
            ("chunks", ch.len() as f64),
            ("new_chunks_per_version", mean_new),
            ("build_ms", build),
            ("read_last_ms", read),
        ],
    );
    delta_layers(name, versions, 0);
    delta_layers(name, versions, 8);
    let all: Vec<u8> = versions.iter().flat_map(edgelist).collect();
    let mut enc = zstd::bulk::Compressor::new(19).unwrap();
    enc.set_parameter(zstd::zstd_safe::CParameter::EnableLongDistanceMatching(
        true,
    ))
    .unwrap();
    enc.set_parameter(zstd::zstd_safe::CParameter::WindowLog(27))
        .unwrap();
    let solid = enc.compress(&all).unwrap().len();
    json(
        name,
        "solid",
        &[
            ("versions", n),
            ("bytes", solid as f64),
            ("bytes_raw", all.len() as f64),
        ],
    );
}

fn main() {
    let n: usize = std::env::args().nth(1).map_or(40, |a| a.parse().unwrap());
    let root = repo_root();
    let commits = sampled(&root, n);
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
        static_layouts(name, versions.last().unwrap());
        versioned(name, versions);
    }
}
