//! Graphs from this repository's history, shared by the graph probes
//! (E740, E749): the bench's repo-graph (`links`) and ikam's own object graph
//! (`objects`) at commits spread over main, plus small helpers.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use ikam_kernel::{Edge, Id, Kind, MemStore, Node, Object, Repo, Target, TreeEntry, node_key};

/// `(source, edge label, target)`.
pub type Triple = (String, String, String);

/// One version: every node (some have no edges) and every edge.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Labeled {
    pub nodes: BTreeSet<String>,
    pub edges: BTreeSet<Triple>,
}

pub fn git(root: &str, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap()
}

pub fn repo_root() -> String {
    let dir = env!("CARGO_MANIFEST_DIR");
    git(dir, &["rev-parse", "--show-toplevel"])
        .trim()
        .to_string()
}

/// `n` commits spread evenly over the first-parent history of `upto`,
/// oldest first.
pub fn sampled(root: &str, n: usize, upto: &str) -> Vec<String> {
    let all: Vec<String> = git(root, &["rev-list", "--first-parent", "--reverse", upto])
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
pub const PATTERN: &str = r"^\s*(from\s+[A-Za-z_][\w.]*\s+import|import\s+[A-Za-z_][\w.]*)|\]\([^)#[:space:]]+|^\s*(pub\s+)?mod\s+\w+;|use crate::\w+";

/// One `git grep -o` match as `(source, label, target)`, as bench.rs's `edge`.
pub fn link(line: &str) -> Option<Triple> {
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

pub fn links_at(root: &str, commit: &str) -> Labeled {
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
pub struct Blobs {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Blobs {
    pub fn new(root: &str) -> Blobs {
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

    pub fn get(&mut self, sha: &str) -> Vec<u8> {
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
pub fn tree(repo: &mut Repo<MemStore>, files: &[(&str, Id)]) -> Id {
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
pub fn objects_versions(root: &str, commits: &[String]) -> Vec<Labeled> {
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

pub fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 33
}

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn varint(b: &[u8], at: &mut usize) -> u64 {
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

pub fn z(b: &[u8], level: i32) -> usize {
    zstd::bulk::compress(b, level).unwrap().len()
}

/// Front-coded strings, or 32 raw bytes each when every one is a 64-digit
/// hex id (a typed column).
pub fn enc_dict(names: &[String]) -> Vec<u8> {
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

pub fn dec_dict(b: &[u8], at: &mut usize) -> Vec<String> {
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

/// Fastest of at least 3 runs and 200 ms, in ms.
pub fn fastest(mut f: impl FnMut()) -> f64 {
    let (mut best, began, mut runs) = (f64::MAX, Instant::now(), 0);
    while runs < 3 || began.elapsed().as_millis() < 200 {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
        runs += 1;
    }
    best
}

/// One JSON line for experiment `exp`.
pub fn json(exp: &str, graph: &str, layout: &str, fields: &[(&str, f64)]) {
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
        "{{\"exp\":\"{exp}\",\"graph\":\"{graph}\",\"layout\":\"{layout}\",{}}}",
        body.join(",")
    )
}

pub fn prolly_nodes(v: &Labeled) -> Vec<Node> {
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

pub fn from_nodes(nodes: &[Node]) -> Labeled {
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

/// One layer: the edges and edgeless nodes added and removed since `prev`.
pub fn layer(prev: &Labeled, next: &Labeled) -> Vec<u8> {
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

pub fn apply(v: &mut Labeled, layer: &[u8]) {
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
