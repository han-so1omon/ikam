//! Reproducible storage benchmark: one line per corpus, or JSON lines.
//!
//!   cargo run --release --example bench            # table
//!   cargo run --release --example bench -- --json  # one JSON object per corpus
//!   cargo run --release --example bench -- pdf md  # only corpora named so
//!
//!   cargo run --release --example bench -- north  # only the north corpora
//!
//! This is the fixed experiment command (docs/experiments/README.md): vary
//! code, never flags. It prints two scores, both lower-is-better geometric
//! means against zstd with a trained dictionary: the `_summary` line's cost
//! score (monthly cost under a heavy read workload, since E064) and the
//! `_north` line's north score (bytes of mixed-type corpora stored as one
//! graph under a cold workload, since E099). Inexact or fsck-failing results
//! abort the run.
//!
//! Every corpus is built deterministically from this repository. Each run
//! ingests the corpus snapshot by snapshot (one commit each), repacks, then
//! verifies every file of every snapshot byte-for-byte and runs fsck. The
//! baselines are file-level dedup + zstd per file, and file-level dedup +
//! zstd with a dictionary trained on the corpus (dictionary size included).

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use ikam_kernel::{
    Arg, Edge, Id, Kind, MemStore, Node, Object, Repo, Store, Target, TreeEntry, node_key,
};

type Snapshot = Vec<(String, Vec<u8>)>;
/// (name, snapshots, whether each snapshot is one graph's edge list).
type Corpus = (&'static str, fn() -> Vec<Snapshot>, bool);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn walk(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Snapshot {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if keep(&path) {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn fixtures(exts: &[&str]) -> Vec<Snapshot> {
    let root = repo_root().join("tests/fixtures/cases");
    vec![walk(&root, &|p| {
        !p.to_string_lossy().contains("_image_tools")
            && p.extension().is_some_and(|e| exts.iter().any(|x| e == *x))
    })]
}

/// The same text in four formats, stored as one graph (since E081): the
/// fixture cases' idea.md, each also rendered to html and docx (pandoc) and
/// pdf (LibreOffice); see `fixtures/multiformat`. The north star's case:
/// information shared across file types should be stored once.
fn multiformat() -> Vec<Snapshot> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/multiformat");
    vec![walk(&root, &|p| p.extension().is_some_and(|e| e != "txt"))]
}

/// 21 revisions of a spec: one appended phrase per revision, a new section
/// every fifth.
fn synthetic_history() -> Vec<Snapshot> {
    let base =
        std::fs::read_to_string(repo_root().join("docs/ikam/ikam-sheet-specification.md")).unwrap();
    let mut versions = vec![base];
    for i in 1..=20usize {
        let mut lines: Vec<String> = versions.last().unwrap().lines().map(String::from).collect();
        let k = (i * 37) % lines.len();
        lines[k].push_str(&format!(" (edit {i})"));
        let mut v = lines.join("\n") + "\n";
        if i % 5 == 0 {
            v.push_str(&format!(
                "\n## Added section {i}\nNew text for revision {i}.\n"
            ));
        }
        versions.push(v);
    }
    versions
        .into_iter()
        .map(|v| vec![("doc.md".to_string(), v.into_bytes())])
        .collect()
}

/// The commits the history corpora are built from, each with the number of
/// commits from it back to the first. A shallow clone has none of them, or
/// only the newest part of their history, and the corpora would come out
/// empty or short.
const PINNED: [(&str, usize); 2] = [("5850f9a", 9), ("e4137ab", 38)];

/// The corpora read from this repository's git history, and the commit each
/// is pinned to.
const FROM_HISTORY: [(&str, &str); 4] = [
    ("repo-history", "5850f9a"),
    ("repo-graph", "e4137ab"),
    ("structured", "e4137ab"),
    ("transcripts", "e4137ab"),
];

/// Why the selected corpora can't be built from this clone, if they can't:
/// each pinned commit's whole history must be present.
fn missing_history(selected: &dyn Fn(&str) -> bool) -> Option<String> {
    let root = repo_root();
    let mut missing = Vec::new();
    for (pin, want) in PINNED {
        let names: Vec<&str> = FROM_HISTORY
            .iter()
            .filter(|(name, p)| *p == pin && selected(name))
            .map(|(name, _)| *name)
            .collect();
        if names.is_empty() {
            continue;
        }
        let got = Command::new("git")
            .args(["rev-list", "--count", pin])
            .current_dir(&root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8(o.stdout)
                    .ok()?
                    .trim()
                    .parse::<usize>()
                    .ok()
            });
        if got != Some(want) {
            let have = got.map_or("is missing".to_string(), |n| {
                format!("has {n} of {want} commits of history")
            });
            missing.push(format!("{} (commit {pin} {have})", names.join(", ")));
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "this clone lacks the git history some corpora are built from: {}.\n\
             A shallow clone has only its newest commits. Fetch the rest with\n\
             \n    git fetch --unshallow\n\n\
             and run again, or name only the other corpora.",
            missing.join("; ")
        )
    })
}

/// This repository's history before the kernel existed (fixed commits).
fn repo_history() -> Vec<Snapshot> {
    let root = repo_root();
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap()
    };
    let commits = String::from_utf8(git(&["rev-list", "--reverse", "5850f9a"]).stdout).unwrap();
    commits
        .lines()
        .map(|c| {
            let dir = tempfile::tempdir().unwrap();
            let cmd = format!(
                "git archive {c} -- docs packages/ikam packages/modelado packages/interacciones | tar -x -C {}",
                dir.path().display()
            );
            assert!(Command::new("sh").args(["-c", &cmd]).current_dir(&root).status().unwrap().success());
            walk(dir.path(), &|_| true)
        })
        .collect()
}

/// This repository's dependency graph at each commit up to the graph layer
/// (a fixed range): one node per file or module referenced, with edges
/// "imports" (Python), "links" (markdown, resolved to a path) and "uses"
/// (Rust `mod` and `use crate::`). Imports may form cycles. Each version is
/// one file, the sorted edge list `source\tlabel\ttarget\n`: the baseline
/// compresses it; the kernel stores it as a graph (`graph_of`).
fn repo_graph() -> Vec<Snapshot> {
    let root = repo_root();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let pattern = r"^\s*(from\s+[A-Za-z_][\w.]*\s+import|import\s+[A-Za-z_][\w.]*)|\]\([^)#[:space:]]+|^\s*(pub\s+)?mod\s+\w+;|use crate::\w+";
    let mut out = Vec::new();
    for c in git(&["rev-list", "--reverse", "e4137ab"]).lines() {
        let found = git(&[
            "grep",
            "-I",
            "-o",
            "-E",
            pattern,
            c,
            "--",
            "packages",
            "docs",
            ":!packages/narraciones",
        ]);
        let edges: BTreeSet<String> = found
            .lines()
            .filter_map(|l| edge(l.split_once(':')?.1))
            .collect();
        out.push(vec![(
            "graph.tsv".to_string(),
            edges.into_iter().collect::<String>().into_bytes(),
        )]);
    }
    out
}

/// Structured data (E040): exports of this repository's history up to the
/// same pinned commit as `repo_graph`, at every fourth commit and the last.
/// Each snapshot has a full-table export (`inventory.csv`: every file's
/// path, mode, size and blob id), an append-only log (`changes.ndjson`: one
/// JSON object per file change so far, with commit, date, author name,
/// lines added and deleted) and a summary (`summary.json`: files and bytes
/// per top-level directory). Real metadata, not the output of a short
/// A coding agent's session log as it grows (since E055): the kernel's own
/// sources pinned at e4137ab, plus a JSONL transcript of an agent reading
/// them. Reads quote files as Read results do (line-numbered, JSON-escaped),
/// whole or as 40-line ranges; searches quote matching lines. Every event
/// carries a random id and its parent's, as real transcripts do. Snapshots
/// every 75 steps; deterministic.
fn transcripts() -> Vec<Snapshot> {
    let root = repo_root();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let paths: Vec<String> = git(&[
        "ls-tree",
        "-r",
        "--name-only",
        "e4137ab",
        "packages/kernel/src",
    ])
    .lines()
    .map(String::from)
    .collect();
    let sources: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.clone(), git(&["show", &format!("e4137ab:{p}")])))
        .collect();
    let mut s = 0x0123_4567_89ab_cdefu64;
    let mut lcg = move || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (s >> 33) as usize
    };
    let numbered = |text: &str, from: usize, n: usize| -> String {
        text.lines()
            .enumerate()
            .skip(from)
            .take(n)
            .map(|(i, l)| format!("{:>6}\t{l}\n", i + 1))
            .collect()
    };
    let (mut log, mut parent, mut out) = (String::new(), String::from("null"), Vec::new());
    for step in 1..=300 {
        let (path, text) = &sources[lcg() % sources.len()];
        let lines = text.lines().count().max(1);
        let (input, result) = match lcg() % 10 {
            0..=2 => (
                format!("{{\"file_path\":{}}}", json_str(path)),
                numbered(text, 0, lines),
            ),
            3..=7 => {
                let from = lcg() % lines;
                let input = format!(
                    "{{\"file_path\":{},\"offset\":{},\"limit\":40}}",
                    json_str(path),
                    from + 1
                );
                (input, numbered(text, from, 40))
            }
            _ => {
                let line = text.lines().nth(lcg() % lines).unwrap_or("");
                let word = line
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .find(|w| w.len() > 3)
                    .unwrap_or("fn");
                let hits: String = sources
                    .iter()
                    .flat_map(|(p, t)| {
                        t.lines()
                            .enumerate()
                            .filter(|(_, l)| l.contains(word))
                            .map(move |(i, l)| format!("{p}:{}:{l}\n", i + 1))
                    })
                    .take(30)
                    .collect();
                (format!("{{\"pattern\":{}}}", json_str(word)), hits)
            }
        };
        let tool = if input.contains("pattern") {
            "Grep"
        } else {
            "Read"
        };
        for (kind, body) in [
            ("tool_use", format!("\"name\":\"{tool}\",\"input\":{input}")),
            ("tool_result", format!("\"content\":{}", json_str(&result))),
        ] {
            let uuid = format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:08x}{:04x}",
                lcg(),
                lcg() & 0xffff,
                lcg() & 0xffff,
                lcg() & 0xffff,
                lcg(),
                lcg() & 0xffff
            );
            log += &format!(
                "{{\"uuid\":\"{uuid}\",\"parentUuid\":{parent},\"type\":\"{kind}\",{body}}}\n"
            );
            parent = format!("\"{uuid}\"");
        }
        if step % 75 == 0 {
            let mut snap: Vec<(String, Vec<u8>)> = sources
                .iter()
                .map(|(p, t)| (p.clone(), t.clone().into_bytes()))
                .collect();
            snap.push(("session.jsonl".to_string(), log.clone().into_bytes()));
            out.push(snap);
        }
    }
    out
}

/// procedure; author emails are left out.
fn structured() -> Vec<Snapshot> {
    let root = repo_root();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let commits: Vec<String> = git(&["rev-list", "--reverse", "e4137ab"])
        .lines()
        .map(String::from)
        .collect();
    let (mut log, mut out) = (String::new(), Vec::new());
    for (i, c) in commits.iter().enumerate() {
        let meta = git(&["show", "-s", "--format=%aI%x09%an", c]);
        let (date, author) = meta.trim_end().split_once('\t').unwrap();
        for row in git(&["show", "--numstat", "--format=", c]).lines() {
            let mut f = row.splitn(3, '\t');
            let (added, deleted, path) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap());
            let num = |n: &str| {
                if n == "-" {
                    "null".to_string()
                } else {
                    n.to_string()
                }
            };
            log += &format!(
                "{{\"commit\":\"{c}\",\"date\":\"{date}\",\"author\":{},\"path\":{},\"added\":{},\"deleted\":{}}}\n",
                json_str(author),
                json_str(path),
                num(added),
                num(deleted)
            );
        }
        if (i + 1) % 4 != 0 && i + 1 != commits.len() {
            continue;
        }
        let mut inventory = String::from("path,mode,size,blob\n");
        let mut dirs: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for row in git(&["ls-tree", "-r", "-l", c]).lines() {
            let (meta, path) = row.split_once('\t').unwrap();
            let f: Vec<&str> = meta.split_whitespace().collect();
            let size: usize = f[3].parse().unwrap_or(0);
            inventory += &format!("{},{},{},{}\n", csv_str(path), f[0], f[3], f[2]);
            let d = dirs
                .entry(path.split('/').next().unwrap().to_string())
                .or_default();
            (d.0, d.1) = (d.0 + 1, d.1 + size);
        }
        let summary: Vec<String> = dirs
            .iter()
            .map(|(d, (n, b))| format!("  {}: {{\"files\": {n}, \"bytes\": {b}}}", json_str(d)))
            .collect();
        out.push(vec![
            ("inventory.csv".to_string(), inventory.into_bytes()),
            ("changes.ndjson".to_string(), log.clone().into_bytes()),
            (
                "summary.json".to_string(),
                format!("{{\n{}\n}}\n", summary.join(",\n")).into_bytes(),
            ),
        ]);
    }
    out
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out + "\""
}

fn csv_str(s: &str) -> String {
    match s.contains([',', '"', '\n']) {
        true => format!("\"{}\"", s.replace('"', "\"\"")),
        false => s.to_string(),
    }
}

/// One edge line from a `path:match` grep result.
fn edge(line: &str) -> Option<String> {
    let (path, m) = line.split_once(':')?;
    let m = m.trim();
    let (label, target) = if let Some(link) = m.strip_prefix("](") {
        if link.contains("://") || link.starts_with("mailto:") {
            return None;
        }
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        for seg in link.split('/') {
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
    Some(format!("{path}\t{label}\t{target}\n"))
}

/// The graph an edge list describes: every source and target is a node.
fn graph_of(text: &[u8]) -> Vec<Node> {
    let mut nodes: BTreeMap<String, BTreeSet<Edge>> = BTreeMap::new();
    for line in std::str::from_utf8(text).unwrap().lines() {
        let mut f = line.split('\t');
        let (src, label, dst) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap());
        nodes.entry(dst.to_string()).or_default();
        nodes.entry(src.to_string()).or_default().insert(Edge {
            to: node_key(dst),
            label: label.into(),
        });
    }
    nodes
        .into_iter()
        .map(|(label, edges)| Node {
            label,
            target: Target::None,
            edges: edges.into_iter().collect(),
        })
        .collect()
}

/// A priced proposal: (function file, argument file or "-", output id,
/// output bytes, decode work).
type Candidate<'a> = (&'a str, &'a str, Id, f64, f64);

/// Offer the kernel the reconstruction functions priced in
/// `functions/proposals.txt` (written by `examples/programs.rs`) whose output
/// is a file of this corpus. A file may have several forms (a program for
/// the shared interpreter, or the same program compiled to its own module).
/// The proposer prices a set of choices jointly, as repack stores them:
/// zstd of the distinct function and argument contents chosen (one group) +
/// read weight x decode work + zstd of each file left stored. Coordinate
/// descent picks, per file, the form (or none) that lowers that total.
/// Quoted-line runs (E056): text that quotes other files of its snapshot
/// line by line, numbered and JSON-escaped, as agent transcripts do, is
/// offered as `quote(ops, names, sources)` (`functions/quote/`). The kernel
/// verifies each derivation; repack keeps it only if it pays.
fn propose_quotes(repo: &mut Repo<MemStore>, snapshots: &[Snapshot]) {
    let module =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("functions/quote.wasm")).unwrap();
    let Some(last) = snapshots.last() else { return };
    let esc = |b: &[u8]| json_str(std::str::from_utf8(b).unwrap()).into_bytes();
    for (t, (_, target)) in last.iter().enumerate() {
        if target.len() < 64 * 1024 {
            continue;
        }
        let sources: Vec<(&str, Vec<Vec<u8>>)> = last
            .iter()
            .enumerate()
            .filter(|(i, (_, b))| *i != t && std::str::from_utf8(b).is_ok())
            .map(|(_, (name, b))| {
                let text = std::str::from_utf8(b).unwrap();
                let lines = text
                    .lines()
                    .map(|l| {
                        let e = esc(l.as_bytes());
                        e[1..e.len() - 1].to_vec()
                    })
                    .collect();
                (name.as_str(), lines)
            })
            .collect();
        let (ops, quoted) = encode_quotes(target, &sources, |b| {
            let e = esc(b);
            e[1..e.len() - 1].to_vec()
        });
        if quoted < target.len() / 2 {
            continue;
        }
        let names: String = sources.iter().map(|(n, _)| format!("{n}\n")).collect();
        let func = repo.put_content(&module).unwrap().id;
        let mut args = vec![
            Arg::Whole(repo.put_content(&ops).unwrap().id),
            Arg::Whole(repo.put_content(names.as_bytes()).unwrap().id),
        ];
        args.extend(
            last.iter()
                .enumerate()
                .filter(|(i, (_, b))| *i != t && std::str::from_utf8(b).is_ok())
                .map(|(_, (_, b))| Arg::Whole(Id::of_content(b))),
        );
        repo.put_derivation(target, func, args).unwrap();
    }
}

/// The op stream of `functions/quote` for `target`, and how many of its
/// bytes it quotes. Greedy: at each position the longest run of quoted lines.
fn encode_quotes(
    target: &[u8],
    sources: &[(&str, Vec<Vec<u8>>)],
    esc: impl Fn(&[u8]) -> Vec<u8>,
) -> (Vec<u8>, usize) {
    let put = |out: &mut Vec<u8>, mut n: usize| {
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    };
    // A run of `lines` from line `a` in either style, matched at `p`: its end.
    let run = |p: usize, style: u8, s: usize, a: usize| -> (usize, usize) {
        let (mut at, mut n) = (p, 0);
        while let Some(line) = sources[s].1.get(a + n) {
            let head = match style {
                1 => format!("{:>6}\\t", a + n + 1).into_bytes(),
                _ => [
                    esc(sources[s].0.as_bytes()),
                    format!(":{}:", a + n + 1).into_bytes(),
                ]
                .concat(),
            };
            let piece = [head, line.clone(), b"\\n".to_vec()].concat();
            if !target[at..].starts_with(&piece) {
                break;
            }
            (at, n) = (at + piece.len(), n + 1);
        }
        (at, n)
    };
    let number = |b: &[u8]| {
        std::str::from_utf8(b)
            .ok()?
            .trim_start()
            .parse::<usize>()
            .ok()
    };
    let (mut ops, mut literal, mut quoted, mut p) = (Vec::new(), Vec::new(), 0, 0);
    while p < target.len() {
        let mut best: Option<(usize, u8, usize, usize, usize)> = None; // end, style, s, a, n
        // Style 1: `{n:>6}\t` then the line.
        if p + 8 <= target.len()
            && &target[p + 6..p + 8] == b"\\t"
            && let Some(n) = number(&target[p..p + 6]).filter(|&n| n > 0)
        {
            for s in 0..sources.len() {
                let (end, k) = run(p, 1, s, n - 1);
                if k > 0 && best.is_none_or(|b| end > b.0) {
                    best = Some((end, 1, s, n - 1, k));
                }
            }
        }
        // Style 2: `{name}:{n}:` then the line.
        for (s, (name, _)) in sources.iter().enumerate() {
            let name = esc(name.as_bytes());
            if target[p..].starts_with(&name) && target.get(p + name.len()) == Some(&b':') {
                let digits = target[p + name.len() + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if let Some(n) = number(&target[p + name.len() + 1..p + name.len() + 1 + digits])
                    .filter(|&n| n > 0)
                {
                    let (end, k) = run(p, 2, s, n - 1);
                    if k > 0 && best.is_none_or(|b| end > b.0) {
                        best = Some((end, 2, s, n - 1, k));
                    }
                }
            }
        }
        match best {
            Some((end, style, s, a, n)) => {
                if !literal.is_empty() {
                    ops.push(0);
                    put(&mut ops, literal.len());
                    ops.append(&mut literal);
                }
                ops.push(style);
                for v in [s, a, n] {
                    put(&mut ops, v);
                }
                quoted += end - p;
                p = end;
            }
            None => {
                literal.push(target[p]);
                p += 1;
            }
        }
    }
    if !literal.is_empty() {
        ops.push(0);
        put(&mut ops, literal.len());
        ops.append(&mut literal);
    }
    (ops, quoted)
}

/// The kernel verifies what is offered; repack keeps it only if it pays.
fn propose_programs(repo: &mut Repo<MemStore>, snapshots: &[Snapshot]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("functions");
    let files: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let proposals = std::fs::read_to_string(dir.join("proposals.txt")).unwrap_or_default();
    let found: Vec<Candidate> = proposals
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .map(|f| {
            (
                f[0],
                f[1],
                f[2].parse().unwrap(),
                f[3].parse().unwrap(),
                f[4].parse().unwrap(),
            )
        })
        .filter(|p: &Candidate| files.contains_key(&p.2))
        .collect();
    let zstd = |b: &[u8]| zstd::bulk::compress(b, 3).unwrap().len() as f64;
    let read = |path: &str| std::fs::read(dir.join(path)).unwrap();
    let outputs: BTreeSet<Id> = found.iter().map(|p| p.2).collect();
    let stored: BTreeMap<Id, f64> = outputs.iter().map(|o| (*o, zstd(files[o]))).collect();
    let total = |chosen: &BTreeMap<Id, &Candidate>| {
        let parts: BTreeSet<&str> = chosen
            .values()
            .flat_map(|p| [p.0, p.1])
            .filter(|f| *f != "-")
            .collect();
        let group: Vec<u8> = parts.iter().flat_map(|f| read(f)).collect();
        let work: f64 = chosen.values().map(|p| p.4).sum();
        let left: f64 = stored
            .iter()
            .filter(|(o, _)| !chosen.contains_key(o))
            .map(|(_, s)| s)
            .sum();
        zstd(&group) + ikam_kernel::DEFAULT_READ_WEIGHT * work + left
    };
    let mut best: BTreeMap<Id, &Candidate> = BTreeMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for out in &outputs {
            let mut options: Vec<Option<&Candidate>> = vec![None];
            options.extend(found.iter().filter(|p| p.2 == *out).map(Some));
            let price = |o: &Option<&Candidate>| {
                let mut c = best.clone();
                match o {
                    Some(p) => c.insert(*out, p),
                    None => c.remove(out),
                };
                total(&c)
            };
            let now = price(&best.get(out).copied());
            let pick = options
                .iter()
                .min_by(|a, b| price(a).total_cmp(&price(b)))
                .unwrap();
            if price(pick) < now {
                match pick {
                    Some(p) => best.insert(*out, p),
                    None => best.remove(out),
                };
                changed = true;
            }
        }
    }
    for (out, p) in best {
        let func = repo
            .put_content(&std::fs::read(dir.join(p.0)).unwrap())
            .unwrap()
            .id;
        let mut args = Vec::new();
        if p.1 != "-" {
            args.push(Arg::Whole(
                repo.put_content(&std::fs::read(dir.join(p.1)).unwrap())
                    .unwrap()
                    .id,
            ));
        }
        assert!(
            repo.put_derivation(files[&out], func, args)
                .unwrap()
                .is_some()
        );
    }
}

/// Read cost per corpus (reported, not scored): over every distinct file,
/// the decode cost of a whole read and of a 4 KiB range read from its
/// middle, each counted as bytes decompressed + bytes produced by
/// functions. Also whether every range read equals the slice it names.
fn read_costs(repo: &Repo<MemStore>, snapshots: &[Snapshot]) -> (usize, usize, bool) {
    let files: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let (mut whole, mut window, mut exact) = (0, 0, true);
    for (id, b) in files {
        let n = b.len() as u64;
        let (start, len) = (n / 2, (n - n / 2).min(4096));
        for (cost, start, len) in [(&mut whole, 0, n), (&mut window, start, len)] {
            let before = ikam_kernel::decode_cost();
            let (bytes, work) = repo.read_range(&id, start, len).unwrap();
            *cost += ikam_kernel::decode_cost() - before + work;
            exact &= bytes == b[start as usize..(start + len) as usize];
        }
    }
    (whole, window, exact)
}

/// Searches per full read pass of a file corpus in the score (E062): the
/// rate of E050's agent trace, about 100 grep scans per pass over the files
/// it read. A workload assumption, not a measurement of this corpus.
const SEARCH_RATE: f64 = 100.0;

/// Query seeds: the scored queries, and the different sample the kernel is
/// given to decide whether a search index pays (E065), so the decision is
/// not tuned on the queries it is scored on.
const SCORED_QUERIES: u64 = 0x1234_5678;
const SAMPLE_QUERIES: u64 = 0x9e37_79b9;

/// The kernel's decode cost per search (E062): 100 deterministic grep-like
/// queries (an identifier from a random line of a random file, as the agent
/// trace of E050 searched) over every distinct file, through `Repo::search`
/// with whatever index the store holds. Without an index every query decodes
/// every file, so one query measures them all. Also whether every result
/// equals a scan of the original bytes.
fn search_cost(repo: &Repo<MemStore>, snapshots: &[Snapshot]) -> (usize, bool) {
    let files: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let ids: Vec<Id> = files.keys().copied().collect();
    let mut queries = grep_queries(&files, 100, SCORED_QUERIES);
    let before = ikam_kernel::decode_cost();
    let index = repo.search_index().unwrap();
    if index.is_none() {
        queries.truncate(1);
    }
    let (mut work, mut exact) = (0, true);
    for q in &queries {
        let (hits, w) = repo.search(q, &ids, index.as_ref()).unwrap();
        let expected: Vec<Id> = (ids.iter())
            .filter(|id| files[id].windows(q.len()).any(|w| w == q.as_slice()))
            .copied()
            .collect();
        (work, exact) = (work + w, exact && hits == expected);
    }
    (
        (ikam_kernel::decode_cost() - before + work) / queries.len(),
        exact,
    )
}

/// Deterministic grep-like queries (E058/E062): an identifier from a random
/// line of a random distinct file, as the agent trace of E050 searched.
fn grep_queries(files: &BTreeMap<Id, &Vec<u8>>, n: usize, seed: u64) -> Vec<Vec<u8>> {
    let ids: Vec<&Id> = files.keys().collect();
    assert!(!ids.is_empty(), "grep_queries: the corpus has no files");
    let mut s = seed;
    let mut lcg = move || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (s >> 33) as usize
    };
    let mut queries = Vec::new();
    while queries.len() < n {
        let text = String::from_utf8_lossy(files[ids[lcg() % ids.len()]]);
        let lines: Vec<&str> = text.lines().collect();
        let line = lines.get(lcg() % lines.len().max(1)).copied().unwrap_or("");
        let word = line
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|w| w.len() > 3);
        queries.push(word.unwrap_or("data").as_bytes().to_vec());
    }
    queries
}

/// Heap in use and its peak, counted by the bench's allocator (E063), so
/// each operation's peak memory is measured, not estimated.
struct Counting;

/// `--short-records`: measure with the E104 option on (see `Repo::short_records`).
static SHORT_RECORDS: AtomicBool = AtomicBool::new(false);
/// `--markup-layers` (E112): `Repo::markup_layers` on every store.
static MARKUP_LAYERS: AtomicBool = AtomicBool::new(false);
/// `--write-frames` (E460, an option, off): every store frames new
/// contents on write (`content_contexts`), finds the base by sketch
/// (`sketch_bases`) and writes frames at zstd level 9 (`frame_level`).
static WRITE_FRAMES: AtomicBool = AtomicBool::new(false);
/// `--planner FILE` (E425, an option, off): a learned planner's model.
static PLANNER: std::sync::OnceLock<Option<std::sync::Arc<ikam_kernel::planner::Planner>>> =
    std::sync::OnceLock::new();
/// `--plan-log FILE` (E425, not a scoring option): the planner's records,
/// from the first of each corpus's fresh stores, appended to FILE tagged
/// with the corpus.
static PLAN_LOG: std::sync::OnceLock<
    Option<(PathBuf, std::sync::Arc<ikam_kernel::planner::PlanLog>)>,
> = std::sync::OnceLock::new();

/// Set the learned planner's options on a new store (E425).
fn planner_options(repo: &mut Repo<MemStore>, log: bool) {
    repo.planner = PLANNER.get().cloned().flatten();
    if WRITE_FRAMES.load(Relaxed) {
        (repo.content_contexts, repo.sketch_bases, repo.frame_level) = (true, true, 9);
    }
    if log {
        repo.plan_log = PLAN_LOG.get().and_then(|l| l.as_ref()).map(|l| l.1.clone());
    }
}

/// Append the planner's records so far to the plan log, tagged `corpus`.
fn write_plan_log(corpus: &str) {
    use std::io::Write;
    let Some(Some((path, log))) = PLAN_LOG.get() else {
        return;
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for line in log.drain() {
        writeln!(file, "{{\"corpus\":\"{corpus}\",{}", &line[1..]).unwrap();
    }
}
static HEAP: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = HEAP.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        HEAP.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, size) };
        if !q.is_null() {
            let now = HEAP.fetch_add(size, Relaxed) + size - layout.size();
            HEAP.fetch_sub(layout.size(), Relaxed);
            PEAK.fetch_max(now, Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One operation's real cost: wall and CPU time (median of at least
/// `runs`; repeated operations run for at least 300 ms) and peak heap above
/// what was in use when it started.
#[derive(Clone, Copy)]
struct Cost {
    ms: f64,
    /// Process CPU time, all threads (what compute is billed by).
    cpu_ms: f64,
    peak: usize,
}

/// Process CPU time so far, all threads, in ms.
fn cpu_ms() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6
}

fn measure<T>(runs: usize, mut op: impl FnMut() -> T) -> (T, Cost) {
    let start = HEAP.load(Relaxed);
    PEAK.store(start, Relaxed);
    let (mut out, mut times, mut cpus) = (None, Vec::new(), Vec::new());
    // Fast operations repeat until they have run 300 ms (at most 1,000
    // times). Since E098 the fastest run is taken, not the median: on a
    // shared machine noise only ever adds time, and medians of identical
    // work still differed by up to 30% between bench runs.
    let mut i = 0;
    while i < runs.max(1) || (runs > 1 && i < 1000 && times.iter().sum::<f64>() < 300.0) {
        i += 1;
        let (t, c) = (Instant::now(), cpu_ms());
        let r = op();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        cpus.push(cpu_ms() - c);
        out.get_or_insert(r);
    }
    times.sort_by(f64::total_cmp);
    cpus.sort_by(f64::total_cmp);
    let peak = PEAK.load(Relaxed).saturating_sub(start);
    let (ms, cpu_ms) = (times[0], cpus[0]);
    (out.unwrap(), Cost { ms, cpu_ms, peak })
}

fn cost_json(c: Cost) -> String {
    format!(
        "{{\"ms\":{:.3},\"cpu_ms\":{:.3},\"peak\":{}}}",
        c.ms, c.cpu_ms, c.peak
    )
}

fn ops_json(ops: &[(&str, Cost)]) -> String {
    let fields: Vec<String> = ops
        .iter()
        .map(|(k, c)| format!("\"{k}\":{}", cost_json(*c)))
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// Real time and peak memory of every read-side operation (E063, reported,
/// not scored): the kernel's whole reads of every distinct file, a 4 KiB
/// range read of each, one search (median of 3 queries), fsck, and for a
/// graph corpus every distinct graph read; and the baseline's (zstd + its
/// trained dictionary, as in `baselines`): decompress every file, a range
/// read (decompress then slice), a search (decompress all, scan) and
/// verification (decompress all, hash).
type Ops = Vec<(&'static str, Cost)>;

fn operation_profile(repo: &Repo<MemStore>, snapshots: &[Snapshot], graph: bool) -> (Ops, Ops) {
    let files: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let ids: Vec<Id> = files.keys().copied().collect();
    let queries = grep_queries(&files, 3, SCORED_QUERIES);
    let mut kernel = Vec::new();
    if graph {
        let mut graphs = BTreeSet::new();
        for (_, c) in repo.log(repo.resolve("main").unwrap()).unwrap() {
            if let Object::Tree(entries) = repo.get(&c.tree).unwrap() {
                graphs.insert(entries[0].id);
            }
        }
        let (_, c) = measure(5, || {
            graphs
                .iter()
                .for_each(|g| drop(repo.graph_nodes(g).unwrap()))
        });
        kernel.push(("read", c));
    } else {
        let (_, c) = measure(5, || {
            ids.iter()
                .for_each(|id| drop(repo.read_content(id).unwrap()))
        });
        kernel.push(("read", c));
        let (_, c) = measure(5, || {
            for (id, b) in &files {
                let n = b.len() as u64;
                drop(repo.read_range(id, n / 2, (n - n / 2).min(4096)).unwrap());
            }
        });
        kernel.push(("range", c));
        let index = repo.search_index().unwrap();
        let mut runs = queries.iter().cycle();
        let (_, c) = measure(5, || {
            repo.search(runs.next().unwrap(), &ids, index.as_ref())
                .unwrap()
        });
        kernel.push(("search", c));
    }
    let (_, c) = measure(1, || repo.fsck().unwrap());
    kernel.push(("fsck", c));
    // Baseline: the corpus as `baselines` stores it.
    let plain: Vec<&Vec<u8>> = files.values().copied().collect();
    let total: usize = plain.iter().map(|b| b.len()).sum();
    let dict =
        zstd::dict::from_samples(&plain, (total / 10).clamp(4096, 112_640)).unwrap_or_default();
    let mut c = zstd::bulk::Compressor::with_dictionary(3, &dict).unwrap();
    let frames: Vec<(Vec<u8>, usize)> = plain
        .iter()
        .map(|b| (c.compress(b).unwrap(), b.len()))
        .collect();
    let mut d = zstd::bulk::Decompressor::with_dictionary(&dict).unwrap();
    let mut decode_all = || -> Vec<Vec<u8>> {
        frames
            .iter()
            .map(|(f, n)| d.decompress(f, *n).unwrap())
            .collect()
    };
    let mut baseline = Vec::new();
    // A graph read parses each edge list into the nodes the kernel's graph
    // read returns (E073: before, the baseline only decompressed).
    let (_, c) = measure(5, || match graph {
        true => drop(decode_all().iter().map(|b| graph_of(b)).collect::<Vec<_>>()),
        false => drop(decode_all()),
    });
    baseline.push(("read", c));
    if !graph {
        let (_, c) = measure(5, || {
            decode_all()
                .iter()
                .map(|b| b[b.len() / 2..(b.len() / 2 + 4096).min(b.len())].to_vec())
                .collect::<Vec<_>>()
        });
        baseline.push(("range", c));
        let mut runs = queries.iter().cycle();
        let (_, c) = measure(5, || {
            // The same substring search as the kernel's (E072).
            let finder = memchr::memmem::Finder::new(runs.next().unwrap());
            decode_all()
                .iter()
                .filter(|b| finder.find(b).is_some())
                .count()
        });
        baseline.push(("search", c));
    }
    let (_, c) = measure(1, || {
        decode_all()
            .iter()
            .map(|b| *blake3::hash(b).as_bytes())
            .collect::<Vec<_>>()
    });
    baseline.push(("fsck", c));
    (kernel, baseline)
}

/// List prices the score uses (E064; approximate cloud on-demand prices,
/// late 2026): object storage, one vCPU, and memory.
const STORAGE_USD_PER_GB_MONTH: f64 = 0.023;

/// Fresh stores ingested and repacked per corpus, the fastest kept (E098).
const PIPELINE_RUNS: usize = 3;
const CPU_USD_PER_HOUR: f64 = 0.04;
const RAM_USD_PER_GB_HOUR: f64 = 0.005;

/// CPU time per decoded byte, for the planner's exchange rate (E069): about
/// 1 ns, from E063's baseline reads (zstd with a dictionary: 0.6 to 2.3 ns per
/// byte across corpora). A fixed constant, so plans stay deterministic.
const DECODE_SECONDS_PER_BYTE: f64 = 1e-9;

/// The planner's `read_weight` implied by the score (E069): stored bytes
/// worth one decoded byte, when a content is decoded once per read pass and
/// once per search (the upper bound, without an index) under `MONTHLY`, at
/// the list prices. About 49.
const READ_WEIGHT: f64 =
    (1_000.0 + 1_000.0 * SEARCH_RATE) * DECODE_SECONDS_PER_BYTE * (CPU_USD_PER_HOUR / 3600.0)
        / (STORAGE_USD_PER_GB_MONTH / 1e9);

/// The heavy workload the score assumes (E064), per corpus per month: its
/// history written once, a repack and a verification daily (since E067 the
/// first repack, then 29 of a store left as the last repack left it), 1,000 read
/// passes over every file (and 1,000 range reads of each), and
/// `SEARCH_RATE` searches per read pass (E050). A graph corpus's read is
/// reading every version's graph. A workload assumption, not a measurement.
const MONTHLY: [(&str, f64); 7] = [
    ("ingest", 1.0),
    ("repack", 1.0),
    ("repack_again", 29.0),
    ("read", 1_000.0),
    ("range", 1_000.0),
    ("search", 1_000.0 * SEARCH_RATE),
    ("fsck", 30.0),
];

/// Monthly cost in USD of storing `bytes` and running `ops` at the
/// `MONTHLY` rates: CPU time plus peak memory held for the operation's wall
/// time, each at its list price. Per part, then the total.
fn monthly_cost(bytes: usize, ops: &[(&str, Cost)]) -> (Vec<(String, f64)>, f64) {
    let mut parts = vec![(
        "storage".to_string(),
        bytes as f64 / 1e9 * STORAGE_USD_PER_GB_MONTH,
    )];
    for (op, c) in ops {
        let times = MONTHLY
            .iter()
            .find(|(o, _)| o == op)
            .map_or(0.0, |(_, n)| *n);
        let hours = |ms: f64| ms / 3_600_000.0;
        let usd = hours(c.cpu_ms) * CPU_USD_PER_HOUR
            + c.peak as f64 / 1e9 * hours(c.ms) * RAM_USD_PER_GB_HOUR;
        parts.push((op.to_string(), times * usd));
    }
    let total = parts.iter().map(|(_, v)| v).sum();
    (parts, total)
}

fn parts_json(parts: &[(String, f64)]) -> String {
    let f: Vec<String> = parts
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v:.9}"))
        .collect();
    format!("{{{}}}", f.join(","))
}

/// Read cost of a graph corpus (since E039): reading every distinct
/// version's graph back once, as bytes decompressed (weighted per codec).
/// Graph reads go through `graph_nodes`, which reports no function work.
fn graph_read_cost(repo: &Repo<MemStore>) -> usize {
    // Each distinct graph once, as file corpora read each distinct file
    // once (E042: E039 read every commit's graph, duplicates included).
    let mut graphs = BTreeSet::new();
    for (_, c) in repo.log(repo.resolve("main").unwrap()).unwrap() {
        let Object::Tree(entries) = repo.get(&c.tree).unwrap() else {
            panic!("a graph commit's tree");
        };
        graphs.insert(entries[0].id);
    }
    // Only the graph reads count, as only content reads do for files.
    let before = ikam_kernel::decode_cost();
    graphs
        .iter()
        .for_each(|g| drop(repo.graph_nodes(g).unwrap()));
    ikam_kernel::decode_cost() - before
}

/// The committed embedding proposal (`semantic/order.txt`, written by
/// `semantic/embed.py`): content ids in a semantic order. Repack uses it as
/// one grouping proposal among several, so no model runs here.
fn proposed_order() -> Vec<Id> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("semantic/order.txt");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.parse().unwrap())
        .collect()
}

/// Data that is the output of a small procedure: where a reconstruction
/// function (a program) can be far smaller than any compression of its
/// output. Deterministic, integer-only.
fn generated() -> Vec<Snapshot> {
    let mut s = 0x2545_f491_4f6c_dd1du64;
    let mut lcg = move || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (s >> 33) as usize
    };
    let mut metrics = String::from("minute,requests,errors,p50_ms,total\n");
    let mut total = 0usize;
    for i in 0..4000usize {
        let (req, err, p50) = (1000 + (i * 37) % 251, (i * i) % 7, 20 + (i % 60));
        total += req;
        metrics.push_str(&format!(
            "{},{req},{err},{p50},{total}\n",
            1_700_000_000 + 60 * i
        ));
    }
    let table: String = (1..=99usize)
        .map(|a| {
            (1..=99usize)
                .map(|b| format!("{:>5}", a * b))
                .collect::<String>()
                + "\n"
        })
        .collect();
    let paths = [
        "/api/users",
        "/api/orders",
        "/health",
        "/static/app.js",
        "/api/search",
    ];
    let log: String = (0..6000usize)
        .map(|i| {
            let status = [200, 200, 200, 304, 404, 500][lcg() % 6];
            format!(
                "2026-10-06T12:{:02}:{:02}Z req={:06} {} {status} {}ms\n",
                (i / 60) % 60,
                i % 60,
                100_000 + i,
                paths[lcg() % paths.len()],
                5 + lcg() % 200
            )
        })
        .collect();
    let (w, h) = (320usize, 240usize);
    let mut pgm = format!("P5\n{w} {h}\n255\n").into_bytes();
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            // Fixed point, 12 fractional bits: c = (-2.2 + 3.2 x/w, -1.2 + 2.4 y/h).
            let (cr, ci) = (-9011 + x * 13107 / w as i64, -4915 + y * 9830 / h as i64);
            let (mut zr, mut zi, mut n) = (0i64, 0i64, 0u8);
            while n < 255 && zr * zr + zi * zi <= 4 << 24 {
                (zr, zi) = (((zr * zr - zi * zi) >> 12) + cr, ((2 * zr * zi) >> 12) + ci);
                n += 1;
            }
            pgm.push(n);
        }
    }
    let mut primes = Vec::new();
    let mut n = 2usize;
    while primes.len() < 20_000 {
        if primes
            .iter()
            .take_while(|&&p| p * p <= n)
            .all(|p| !n.is_multiple_of(*p))
        {
            primes.push(n);
        }
        n += 1;
    }
    let primes: String = primes.iter().map(|p| format!("{p}\n")).collect();
    vec![vec![
        ("metrics.csv".to_string(), metrics.into_bytes()),
        ("multiplication.txt".to_string(), table.into_bytes()),
        ("server.log".to_string(), log.into_bytes()),
        ("mandelbrot.pgm".to_string(), pgm),
        ("primes.txt".to_string(), primes.into_bytes()),
    ]]
}

/// Invoices from one generator: long shared boilerplate, short fields.
fn invoices() -> Vec<Snapshot> {
    let one = |n: u32| {
        (0..20u32)
            .map(|k| {
                let v = (n.wrapping_mul(2654435761) ^ k.wrapping_mul(40503)) % 100_000;
                format!("<section id=\"{k}\"><label>Line item {k}: standard terms and conditions apply; see master agreement clause {k}.</label><value>{v:x}</value></section>\n")
            })
            .collect::<String>()
            .into_bytes()
    };
    vec![
        (0..30)
            .map(|n| (format!("inv{n:03}.xml"), one(n)))
            .collect(),
    ]
}

fn stored(repo: &Repo<MemStore>) -> usize {
    repo.store()
        .ids()
        .unwrap()
        .iter()
        .map(|id| repo.store().read(id).unwrap().len())
        .sum()
}

/// Stored objects by encoding tag ("B"/"Z"/"Y" content, "T" tree, "C"
/// commit, "D" derivation, "L" claim): `{"T":[count,bytes],...}`.
fn by_kind(repo: &Repo<MemStore>) -> String {
    let mut kinds: BTreeMap<char, (usize, usize)> = BTreeMap::new();
    for id in repo.store().ids().unwrap() {
        let encoded = repo.store().read(&id).unwrap();
        let k = kinds
            .entry(*encoded.first().unwrap_or(&b'?') as char)
            .or_default();
        (k.0, k.1) = (k.0 + 1, k.1 + encoded.len());
    }
    let parts: Vec<String> = kinds
        .iter()
        .map(|(k, (n, b))| format!("\"{k}\":[{n},{b}]"))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// Nested trees, one per directory, as a real checkout would be stored:
/// unchanged directories are shared across snapshots by id.
fn tree(repo: &mut Repo<MemStore>, files: &[(&str, &[u8])]) -> Id {
    let mut dirs: BTreeMap<&str, Vec<(&str, &[u8])>> = BTreeMap::new();
    let mut entries = Vec::new();
    for &(path, bytes) in files {
        match path.split_once('/') {
            Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, bytes)),
            None => entries.push(TreeEntry {
                name: path.into(),
                kind: Kind::File,
                id: repo.put_content(bytes).unwrap().id,
            }),
        }
    }
    for (dir, files) in dirs {
        entries.push(TreeEntry {
            name: dir.into(),
            kind: Kind::Tree,
            id: tree(repo, &files),
        });
    }
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

fn commit(repo: &mut Repo<MemStore>, snapshot: &Snapshot, graph: bool) {
    if graph {
        let root = repo.put_graph(graph_of(&snapshot[0].1)).unwrap();
        let entry = TreeEntry {
            name: "graph".into(),
            kind: Kind::Graph,
            id: root,
        };
        let tree = repo.put(&Object::tree(vec![entry]).unwrap()).unwrap();
        repo.commit("main", tree, "").unwrap();
        return;
    }
    let files: Vec<(&str, &[u8])> = snapshot
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let tree = tree(repo, &files);
    repo.commit("main", tree, "").unwrap();
}

/// (file-level dedup + zstd per file, file-level dedup + trained dictionary).
/// Bytes of the distinct files of a corpus: what the baseline decodes to
/// read each file once.
fn distinct_bytes(snapshots: &[Snapshot]) -> usize {
    let files: BTreeMap<Id, usize> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b.len()))
        .collect();
    files.values().sum()
}

fn baselines(snapshots: &[Snapshot]) -> (usize, usize) {
    let unique: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let files: Vec<&Vec<u8>> = unique.into_values().collect();
    let per_file = files
        .iter()
        .map(|b| zstd::bulk::compress(b, 3).unwrap().len())
        .sum();
    (per_file, with_dict(&files))
}

/// zstd 3 with a dictionary trained on `files` (distinct contents),
/// dictionary included: the baseline both scores compare against.
fn with_dict(files: &[&Vec<u8>]) -> usize {
    let total: usize = files.iter().map(|b| b.len()).sum();
    let dict =
        zstd::dict::from_samples(files, (total / 10).clamp(4096, 112_640)).unwrap_or_default();
    let mut c = zstd::bulk::Compressor::with_dictionary(3, &dict).unwrap();
    dict.len()
        + files
            .iter()
            .map(|b| c.compress(b).unwrap().len())
            .sum::<usize>()
}

/// Read passes a month under the archive workload the north score assumes
/// (E099): ingested once, repacked weekly, verified monthly, read twice, no
/// search. A workload assumption, not a measurement.
const ARCHIVE_READS: f64 = 2.0;

/// The planner's `read_weight` for the north corpora (E099): `READ_WEIGHT`'s
/// formula (E069) with `ARCHIVE_READS` decodes a month in place of the heavy
/// workload's. About 0.00097 stored bytes per decoded byte.
const ARCHIVE_READ_WEIGHT: f64 =
    ARCHIVE_READS * DECODE_SECONDS_PER_BYTE * (CPU_USD_PER_HOUR / 3600.0)
        / (STORAGE_USD_PER_GB_MONTH / 1e9);

/// How much the north score may worsen before a change counts as worse
/// (E099). It is deterministic, so this is a fixed margin, not a spread.
const NORTH_TOLERANCE: f64 = 0.005;

/// The north corpora (since E099, from `examples/cross.rs`, E077): mixed
/// file types whose shared facts one graph should store once.
type NorthCorpus = (&'static str, fn() -> Snapshot);

/// The fixture cases' documents (md, pdf, office, data, code, html, logs;
/// images left out).
fn north_cases() -> Snapshot {
    let keep = [
        "md", "pdf", "docx", "xlsx", "pptx", "json", "jsonl", "log", "py", "html",
    ];
    walk(&repo_root().join("tests/fixtures/cases"), &|p| {
        !p.to_string_lossy().contains("_image_tools")
            && p.extension().is_some_and(|e| keep.iter().any(|k| e == *k))
    })
}

/// The same 24 texts as md, html, docx and pdf (`fixtures/multiformat`).
fn north_multiformat() -> Snapshot {
    multiformat().concat()
}

/// The same records in six formats (since E100, `fixtures/tables`): each
/// fixture case's first workbook as xlsx, csv, json, a markdown table, and
/// docx and pdf rendered from it. The north star's spreadsheet case: the
/// same facts as a table and as a document.
fn north_tables() -> Snapshot {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/tables");
    walk(&root, &|p| {
        p.extension().is_some_and(|e| e != "txt" && e != "py")
    })
}

/// The file type a per-type store holds: office formats share one.
fn family(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap() {
        "md" => "md",
        "pdf" => "pdf",
        "docx" | "xlsx" | "pptx" => "office",
        "json" | "jsonl" | "csv" => "data",
        "py" => "code",
        "html" => "html",
        _ => "log",
    }
}

/// Bytes the kernel stores for `files` in one repository planned at
/// `ARCHIVE_READ_WEIGHT`, after repack, and the repack's cost. Every file
/// must read back byte-exact and fsck must be clean (the hard gates).
fn north_store(name: &str, files: &[&(String, Vec<u8>)]) -> (usize, Cost, Repo<MemStore>) {
    let mut repo = Repo::new(MemStore::default());
    repo.short_records = SHORT_RECORDS.load(Relaxed);
    repo.markup_layers = MARKUP_LAYERS.load(Relaxed);
    repo.read_weight = ARCHIVE_READ_WEIGHT;
    planner_options(&mut repo, true);
    let entries: Vec<TreeEntry> = files
        .iter()
        .map(|(file, bytes)| TreeEntry {
            name: file.replace('/', "|"),
            kind: Kind::File,
            id: repo.put_content(bytes).unwrap().id,
        })
        .collect();
    let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
    repo.commit("main", tree, "").unwrap();
    let (_, repack) = measure(1, || repo.repack().unwrap());
    let exact = files
        .iter()
        .all(|(_, b)| repo.read_content(&Id::of_content(b)).unwrap() == *b);
    let fsck = repo.fsck().unwrap().is_empty();
    assert!(exact && fsck, "{name}: verification failed");
    write_plan_log(name);
    (stored(&repo), repack, repo)
}

/// The distinct contents of `files`, as the baseline stores them.
fn distinct<'a>(files: &[&'a (String, Vec<u8>)]) -> Vec<&'a Vec<u8>> {
    let unique: BTreeMap<Id, &Vec<u8>> =
        files.iter().map(|(_, b)| (Id::of_content(b), b)).collect();
    unique.into_values().collect()
}

/// The role of a file in a north corpus, from its name (E101).
fn file_role(name: &str) -> &'static str {
    match family(name) {
        "md" => "text:md",
        "data" => "text:data",
        "html" => "text:html",
        "code" => "text:code",
        "pdf" => "pdf:structure",
        "office" => "office:zip",
        _ => "text:other",
    }
}

/// A role a content's own bytes show, if they show one (E101). Slices
/// rarely do, so they inherit their parent's.
fn sniff(b: &[u8]) -> Option<&'static str> {
    let has = |n: &[u8]| b.windows(n.len()).any(|w| w == n);
    let office = b.starts_with(b"<") && has(b"schemas.openxmlformats.org");
    let xml = |roots: &[&[u8]]| office && roots.iter().any(|r| has(r));
    if b.starts_with(&[0x37, 0xA4, 0x30, 0xEC]) {
        Some("dictionary")
    } else if b.len() > 12
        && [&[0, 1, 0, 0][..], b"true", b"OTTO"]
            .iter()
            .any(|m| b.starts_with(m))
    {
        Some("pdf:font")
    } else if has(b"begincmap") {
        Some("pdf:cmap")
    } else if b.starts_with(b"%PDF") {
        Some("pdf:structure")
    } else if b.starts_with(b"PK\x03\x04") {
        Some("office:zip")
    } else if xml(&[b"<w:document"]) {
        Some("office:docx-body")
    } else if xml(&[b"<worksheet", b"<sst"]) {
        Some("office:sheet-cells")
    } else if office {
        Some("office:parts")
    } else if has(b" Tf") && has(b"BT") && has(b"ET") {
        Some("pdf:text-stream")
    } else {
        None
    }
}

/// E101: where a one-graph store's bytes go. Each stored object is charged
/// to a role (what its bytes are: facts such as `text:*`, `office:docx-body`,
/// `office:sheet-cells` and `pdf:text-stream`, or format), found by walking
/// every file through its derivations and contexts: a part takes the role
/// its own bytes show, else its parent's. A group's bytes are split over its
/// members by length; objects no walk reaches are sniffed alone. The second
/// number is the bytes of objects reached from files of two or more
/// families: what the one graph stores once across file types. The third is
/// the bytes of groups whose members come from two or more families: content
/// of different types compressed together. Reported, not scored.
/// `{"role":[bytes,shared,mixed],...}`.
fn roles(repo: &Repo<MemStore>, files: &[&(String, Vec<u8>)]) -> String {
    let store = repo.store();
    let encoded: BTreeMap<Id, Vec<u8>> = store
        .ids()
        .unwrap()
        .into_iter()
        .map(|id| (id, store.read(&id).unwrap()))
        .collect();
    let plain = |e: &[u8]| e.first().is_some_and(|t| b"BWZYXRPKSQM".contains(t));
    let mut shown: BTreeMap<Id, Option<&'static str>> = BTreeMap::new();
    let mut role: BTreeMap<Id, &'static str> = BTreeMap::new();
    for (r, name) in [
        ("dictionary", "meta/zstd-dict"),
        ("functions", "meta/functions"),
    ] {
        if let Some(id) = store.get_ref(name).unwrap() {
            role.insert(id, r);
        }
    }
    let mut fams: BTreeMap<Id, BTreeSet<&'static str>> = BTreeMap::new();
    for (name, bytes) in files {
        let fam = family(name);
        let mut seen = BTreeSet::new();
        let mut stack = vec![(Id::of_content(bytes), file_role(name))];
        while let Some((id, parent)) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let own = *shown
                .entry(id)
                .or_insert_with(|| repo.read_content(&id).ok().and_then(|b| sniff(&b)));
            let r = *role.entry(id).or_insert(own.unwrap_or(parent));
            fams.entry(id).or_default().insert(fam);
            for d in repo.derivations(&id).unwrap() {
                stack.extend(d.args.iter().map(|a| (a.id(), r)));
                stack.push((d.func, "functions"));
            }
            if let Some(e) = encoded.get(&id).filter(|e| matches!(e[0], b'Q' | b'M')) {
                let n = if e[0] == b'Q' { 1 } else { 2 };
                for i in 0..n {
                    let at = 1 + 32 * i;
                    stack.push((Id::from_bytes(e[at..at + 32].try_into().unwrap()), r));
                }
            }
        }
    }
    // Group members: group prefix -> (member, length).
    let mut members: BTreeMap<&[u8], Vec<(Id, usize)>> = BTreeMap::new();
    for (id, e) in &encoded {
        if e[0] == b'S' {
            let mut rest = &e[9..];
            let _start = varint(&mut rest);
            members
                .entry(&e[1..9])
                .or_default()
                .push((*id, varint(&mut rest)));
        }
    }
    let mut out: BTreeMap<&'static str, (f64, f64, f64)> = BTreeMap::new();
    let mut structure: BTreeMap<&'static str, f64> = BTreeMap::new();
    let mut charge = |id: &Id, bytes: f64, mixed: bool| {
        let r = role.get(id).copied().unwrap_or_else(|| {
            repo.read_content(id)
                .ok()
                .and_then(|b| sniff(&b))
                .unwrap_or("unreached")
        });
        let shared = fams.get(id).is_some_and(|f| f.len() > 1);
        let e = out.entry(r).or_default();
        e.0 += bytes;
        e.1 += if shared { bytes } else { 0.0 };
        e.2 += if mixed { bytes } else { 0.0 };
    };
    for (id, e) in &encoded {
        let len = e.len() as f64;
        if !plain(e) {
            let kind: &'static str = match e[0].to_ascii_uppercase() {
                b'T' => "structure:trees",
                b'C' => "structure:commits",
                b'D' => "structure:derivations",
                b'L' => "structure:claims",
                _ => "structure:graphs",
            };
            *structure.entry(kind).or_default() += len;
        } else if let Some(ms) = members.get(&id.as_bytes()[..8]) {
            // Each member's share: its size compressed alone, a stand-in for
            // what it would cost outside the group.
            let alone: Vec<f64> = ms
                .iter()
                .map(|(m, _)| {
                    zstd::bulk::compress(&repo.read_content(m).unwrap(), 19)
                        .unwrap()
                        .len() as f64
                })
                .collect();
            let total: f64 = alone.iter().sum();
            let spanned: BTreeSet<&str> = ms
                .iter()
                .flat_map(|(m, _)| fams.get(m).into_iter().flatten().copied())
                .collect();
            ms.iter()
                .zip(&alone)
                .for_each(|((m, _), a)| charge(m, len * a / total.max(1.0), spanned.len() > 1));
        } else {
            charge(id, len, false);
        }
    }
    structure
        .into_iter()
        .for_each(|(k, b)| out.entry(k).or_default().0 += b);
    let parts: Vec<String> = out
        .iter()
        .map(|(r, (b, s, m))| format!("\"{r}\":[{},{},{}]", b.round(), s.round(), m.round()))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// LEB128 varint, as group member entries store their ranges.
fn varint(b: &mut &[u8]) -> usize {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let Some((&byte, rest)) = b.split_first() else {
            break;
        };
        *b = rest;
        n |= ((byte & 0x7f) as usize) << shift;
        if byte < 0x80 {
            break;
        }
    }
    n
}

/// One north corpus: the kernel and the baseline over every file as one
/// store, and as one store per `family`. Returns (kernel one store, baseline
/// one store, kernel per-type sum, baseline per-type sum, one-store repack).
fn north_run(name: &str, all: &Snapshot, json: bool) -> (usize, usize, usize, usize, Cost) {
    let mut by_family: BTreeMap<&str, Vec<&(String, Vec<u8>)>> = BTreeMap::new();
    all.iter()
        .for_each(|f| by_family.entry(family(&f.0)).or_default().push(f));
    let (mut split_k, mut split_b, mut families) = (0, 0, Vec::new());
    for (fam, files) in &by_family {
        let (k, _, _) = north_store(name, files);
        let b = with_dict(&distinct(files));
        (split_k, split_b) = (split_k + k, split_b + b);
        families.push(format!("\"{fam}\":[{},{k},{b}]", files.len()));
    }
    let refs: Vec<&(String, Vec<u8>)> = all.iter().collect();
    let (k, repack, repo) = north_store(name, &refs);
    let roles = roles(&repo, &refs);
    let b = with_dict(&distinct(&refs));
    let input: usize = all.iter().map(|f| f.1.len()).sum();
    let (ratio, share_k, share_b) = (
        k as f64 / b as f64,
        k as f64 / split_k as f64,
        b as f64 / split_b as f64,
    );
    if json {
        println!(
            "{{\"corpus\":\"{name}\",\"files\":{},\"input\":{input},\"kernel\":{k},\"baseline\":{b},\"vs_dict\":{ratio:.4},\"kernel_split\":{split_k},\"baseline_split\":{split_b},\"sharing_kernel\":{share_k:.4},\"sharing_baseline\":{share_b:.4},\"families\":{{{}}},\"roles\":{roles},\"repack\":{},\"exact\":true,\"fsck\":true}}",
            all.len(),
            families.join(","),
            cost_json(repack)
        );
    } else {
        println!(
            "{name:<18} input={input:>9} kernel={k:>8} zstd+dict={b:>8}  vs_dict={ratio:.3}  sharing kernel={share_k:.3} baseline={share_b:.3}  repack {:.0} ms  exact=true fsck=true",
            repack.ms
        );
    }
    (k, b, split_k, split_b, repack)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    SHORT_RECORDS.store(args.iter().any(|a| a == "--short-records"), Relaxed);
    MARKUP_LAYERS.store(args.iter().any(|a| a == "--markup-layers"), Relaxed);
    WRITE_FRAMES.store(args.iter().any(|a| a == "--write-frames"), Relaxed);
    let value = |flag: &str| args.iter().position(|a| a == flag).map(|i| &args[i + 1]);
    PLANNER
        .set(value("--planner").map(|f| {
            let text = std::fs::read_to_string(f).unwrap();
            std::sync::Arc::new(ikam_kernel::planner::Planner::parse(&text).unwrap())
        }))
        .unwrap();
    PLAN_LOG
        .set(value("--plan-log").map(|f| (PathBuf::from(f), Default::default())))
        .unwrap();
    // Not a scoring option: writes the generated corpus out as input for an
    // offline program writer (functions/write_programs.py), then exits.
    if let Some(i) = args.iter().position(|a| a == "--dump-generated") {
        let dir = Path::new(&args[i + 1]);
        std::fs::create_dir_all(dir).unwrap();
        for (name, bytes) in generated().concat() {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        return;
    }
    let only: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| {
            !a.starts_with("--")
                && (*i == 0
                    || !["--dump-generated", "--planner", "--plan-log"]
                        .contains(&args[i - 1].as_str()))
        })
        .map(|(_, a)| a)
        .collect();
    let corpora: Vec<Corpus> = vec![
        ("md", || fixtures(&["md"]), false),
        ("pdf", || fixtures(&["pdf"]), false),
        ("office", || fixtures(&["xlsx", "docx", "pptx"]), false),
        ("invoices", invoices, false),
        ("synthetic-history", synthetic_history, false),
        ("repo-history", repo_history, false),
        ("repo-graph", repo_graph, true),
        ("generated", generated, false),
        ("structured", structured, false),
        ("transcripts", transcripts, false),
        ("multiformat", multiformat, false),
    ];
    // Before any work: a corpus built from a missing history would come out
    // empty or short, and the run would fail or score a different corpus.
    if let Some(why) = missing_history(&|name| only.is_empty() || only.iter().any(|o| *o == name)) {
        eprintln!("bench: {why}");
        std::process::exit(2);
    }
    let (mut log_cost, mut log_ratio, mut log_read, mut log_bytes, mut n, mut total_ms) =
        (0.0, 0.0, 0.0, 0.0, 0, 0);
    for (name, build, graph) in corpora {
        if !only.is_empty() && !only.iter().any(|o| *o == name) {
            continue;
        }
        let snapshots = build();
        let input: usize = snapshots.iter().flatten().map(|(_, b)| b.len()).sum();
        // Ingest and repack run once per store, so they are measured on
        // `PIPELINE_RUNS` fresh stores and the fastest of each kept (E098);
        // the stores are identical (the planner is deterministic).
        let (mut kept, mut ingest) = (None, 0);
        let fastest = |a: Cost, b: Cost| if b.cpu_ms < a.cpu_ms { b } else { a };
        for run in 0..PIPELINE_RUNS {
            let mut repo = Repo::new(MemStore::default());
            repo.short_records = SHORT_RECORDS.load(Relaxed);
            repo.markup_layers = MARKUP_LAYERS.load(Relaxed);
            repo.read_weight = READ_WEIGHT;
            planner_options(&mut repo, run == 0);
            let ((), ingest_cost) = measure(1, || {
                snapshots.iter().for_each(|s| commit(&mut repo, s, graph))
            });
            ingest = stored(&repo);
            propose_programs(&mut repo, &snapshots);
            propose_quotes(&mut repo, &snapshots);
            repo.proposed_order = proposed_order();
            if !graph {
                // The workload, as the kernel is told it (E065).
                let files: BTreeMap<Id, &Vec<u8>> = (snapshots.iter().flatten())
                    .map(|(_, b)| (Id::of_content(b), b))
                    .collect();
                repo.search_rate = SEARCH_RATE;
                repo.search_sample = grep_queries(&files, 20, SAMPLE_QUERIES);
            }
            let (_, repack_cost) = measure(1, || repo.repack().unwrap());
            // A daily repack mostly finds the store as the last one left it (E067).
            let (_, repack_again) = measure(1, || repo.repack().unwrap());
            if run == 0 {
                write_plan_log(name);
            }
            repo.plan_log = None;
            kept = Some(match kept {
                None => (repo, ingest_cost, repack_cost, repack_again),
                Some((r, i, p, a)) => (
                    r,
                    fastest(i, ingest_cost),
                    fastest(p, repack_cost),
                    fastest(a, repack_again),
                ),
            });
        }
        let (repo, ingest_cost, repack_cost, repack_again) = kept.unwrap();
        let ingest_ms = ingest_cost.ms as u128;
        let (repack, repack_ms) = (stored(&repo), repack_cost.ms as u128);
        let exact = match graph {
            // Every version's graph, read back from its commit, is the one stored.
            true => repo
                .log(repo.resolve("main").unwrap())
                .unwrap()
                .iter()
                .rev()
                .zip(&snapshots)
                .all(|((_, c), s)| {
                    let Object::Tree(entries) = repo.get(&c.tree).unwrap() else {
                        return false;
                    };
                    repo.graph_nodes(&entries[0].id).unwrap() == graph_of(&s[0].1)
                }),
            false => snapshots
                .iter()
                .flatten()
                .all(|(_, b)| repo.read_content(&Id::of_content(b)).unwrap() == *b),
        };
        let (read_whole, read_4k, range_exact) = match graph {
            true => (graph_read_cost(&repo), 0, true),
            false => read_costs(&repo, &snapshots),
        };
        let exact = exact && range_exact;
        let fsck = repo.fsck().unwrap().is_empty();
        let ((zstd_files, zstd_dict), baseline_ingest) = measure(1, || baselines(&snapshots));
        let (mut kernel_ops, mut baseline_ops) = operation_profile(&repo, &snapshots, graph);
        kernel_ops.splice(
            0..0,
            [
                ("ingest", ingest_cost),
                ("repack", repack_cost),
                ("repack_again", repack_again),
            ],
        );
        baseline_ops.insert(0, ("ingest", baseline_ingest));
        // The score (E064): monthly cost under the heavy workload, kernel
        // against baseline, with real CPU time, memory and storage.
        let (kernel_parts, kernel_usd) = monthly_cost(repack, &kernel_ops);
        let (baseline_parts, baseline_usd) = monthly_cost(zstd_dict, &baseline_ops);
        let cost_ratio = kernel_usd / baseline_usd;
        let ops = format!(
            "{{\"kernel\":{},\"baseline\":{},\"kernel_usd\":{},\"baseline_usd\":{}}}",
            ops_json(&kernel_ops),
            ops_json(&baseline_ops),
            parts_json(&kernel_parts),
            parts_json(&baseline_parts),
        );
        let ratio = repack as f64 / zstd_dict as f64;
        // With read cost (E034): the baseline reads each distinct file by
        // decoding its zstd frame once; the kernel's read cost is
        // `read_whole`. For a graph corpus (E039) the files are each
        // version's edge list and the kernel reads each version's graph.
        let w = ikam_kernel::DEFAULT_READ_WEIGHT;
        let baseline_read = distinct_bytes(&snapshots);
        let read_ratio =
            (repack as f64 + w * read_whole as f64) / (zstd_dict as f64 + w * baseline_read as f64);
        // With search (E062): `SEARCH_RATE` searches per read pass. The
        // baseline searches by decoding every distinct file; the kernel
        // through `Repo::search` (an index it stores is in `repack`).
        let (search, search_exact) = match graph {
            true => (0, true),
            false => search_cost(&repo, &snapshots),
        };
        let rate = if graph { 0.0 } else { SEARCH_RATE };
        let search_ratio = (repack as f64 + w * (read_whole as f64 + rate * search as f64))
            / (zstd_dict as f64 + w * (1.0 + rate) * baseline_read as f64);
        let exact = exact && search_exact;
        let kinds = by_kind(&repo);
        if json {
            println!(
                "{{\"corpus\":\"{name}\",\"input\":{input},\"ingest\":{ingest},\"repack\":{repack},\"ingest_ms\":{ingest_ms},\"repack_ms\":{repack_ms},\"zstd_files\":{zstd_files},\"zstd_dict\":{zstd_dict},\"vs_dict\":{ratio:.4},\"vs_dict_read\":{read_ratio:.4},\"vs_dict_search\":{search_ratio:.4},\"vs_baseline_cost\":{cost_ratio:.4},\"search\":{search},\"read_baseline\":{baseline_read},\"exact\":{exact},\"fsck\":{fsck},\"read_whole\":{read_whole},\"read_4k\":{read_4k},\"ops\":{ops},\"by_kind\":{kinds}}}"
            );
        } else {
            println!(
                "{name:<18} input={input:>9} ingest={ingest:>8} repack={repack:>8} ({:.3})  zstd/file={zstd_files:>8} zstd+dict={zstd_dict:>8}  vs_dict={ratio:.3}  {ingest_ms}+{repack_ms} ms  exact={exact} fsck={fsck}",
                repack as f64 / input as f64
            );
        }
        // Hard gates: an inexact or fsck-failing result is a failure, not a score.
        assert!(exact && fsck, "{name}: verification failed");
        (log_cost, log_ratio, log_read, log_bytes, n, total_ms) = (
            log_cost + cost_ratio.ln(),
            log_ratio + search_ratio.ln(),
            log_read + read_ratio.ln(),
            log_bytes + ratio.ln(),
            n + 1,
            total_ms + ingest_ms + repack_ms,
        );
    }
    // The experiment score (since E064): geometric mean across corpora of
    // the kernel's monthly cost over the baseline's (`monthly_cost`: real
    // CPU time, memory and storage at list prices, under the heavy
    // `MONTHLY` workload); every corpus weighs the same; lower is better;
    // below 1.0 beats the baseline. Reported for continuity, all
    // deterministic proxies: `proxy_score` (E062: bytes + weighted decode
    // work, with search), `read_score` (E034-E061, no search) and
    // `bytes_score` (before E034, bytes only).
    let score = (log_cost / n.max(1) as f64).exp();
    let proxy_score = (log_ratio / n.max(1) as f64).exp();
    let read_score = (log_read / n.max(1) as f64).exp();
    let bytes_score = (log_bytes / n.max(1) as f64).exp();
    if n > 0 && json {
        println!(
            "{{\"corpus\":\"_summary\",\"corpora\":{n},\"score\":{score:.4},\"proxy_score\":{proxy_score:.4},\"read_score\":{read_score:.4},\"bytes_score\":{bytes_score:.4},\"total_ms\":{total_ms}}}"
        );
    } else if n > 0 {
        println!(
            "score (geometric mean of monthly cost / baseline's, heavy workload) = {score:.4}; proxies: with search = {proxy_score:.4}, without = {read_score:.4}, bytes only = {bytes_score:.4}; over {n} corpora, {total_ms} ms"
        );
    }

    // The north score (since E099): each north corpus stored as one graph
    // under the archive workload, against the baseline over the same files.
    // Bytes only, so deterministic. `sharing` is one store over the sum of
    // per-type stores (below 1.0: one graph pays); the guard is the one-store
    // repacks' CPU time and peak memory, so a bytes win bought with CPU shows.
    let north: Vec<NorthCorpus> = vec![
        ("north/cases", north_cases),
        ("north/multiformat", north_multiformat),
        ("north/tables", north_tables),
    ];
    let (mut log_north, mut log_share_k, mut log_share_b, mut m) = (0.0, 0.0, 0.0, 0);
    let (mut cpu_ms, mut peak, mut north_ms) = (0.0, 0, 0.0);
    for (name, build) in north {
        if !only.is_empty() && !only.iter().any(|o| *o == name || *o == "north") {
            continue;
        }
        let started = Instant::now();
        let (k, b, split_k, split_b, repack) = north_run(name, &build(), json);
        log_north += (k as f64 / b as f64).ln();
        log_share_k += (k as f64 / split_k as f64).ln();
        log_share_b += (b as f64 / split_b as f64).ln();
        (cpu_ms, peak, m) = (cpu_ms + repack.cpu_ms, peak.max(repack.peak), m + 1);
        north_ms += started.elapsed().as_secs_f64() * 1000.0;
    }
    if m == 0 {
        return;
    }
    let mean = |log: f64| (log / m as f64).exp();
    let (north_score, share_k, share_b) = (mean(log_north), mean(log_share_k), mean(log_share_b));
    if json {
        println!(
            "{{\"corpus\":\"_north\",\"corpora\":{m},\"north_score\":{north_score:.4},\"sharing_kernel\":{share_k:.4},\"sharing_baseline\":{share_b:.4},\"read_weight\":{ARCHIVE_READ_WEIGHT:.6},\"tolerance\":{NORTH_TOLERANCE},\"repack_cpu_ms\":{cpu_ms:.0},\"repack_peak\":{peak},\"total_ms\":{north_ms:.0}}}"
        );
    } else {
        println!(
            "north score (geometric mean of one-graph bytes / baseline's, archive workload) = {north_score:.4}; sharing: kernel {share_k:.4}, baseline {share_b:.4}; repack {cpu_ms:.0} ms CPU, peak {peak} B; over {m} corpora, {north_ms:.0} ms"
        );
    }
}
