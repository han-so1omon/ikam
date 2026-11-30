//! E541: the Stacks Project's text and a Lean library tagged with Stacks
//! tags, loaded from a YAML build spec into one ikam graph, then read
//! through it (docs/research/formal-math.md, H1).
//!
//!   cargo run --release --example e541_stacks_graph -- SPEC ROOT [BEFORE]
//!
//! SPEC is a build spec (`examples/e541_stacks.yaml`) whose `local:`
//! sources resolve against ROOT: a checkout of the Stacks Project and a
//! folder of Lean files that carry `@[stacks TAG]` attributes (Axiom's Lean
//! Stacks library, for one). BEFORE, a folder laid out like ROOT with
//! another version of the text, is loaded first into the same store, so
//! the run also measures moving from one version to the other. The two
//! loaders are this example's, a run-time list as build specs take them.
//! Nothing is downloaded and nothing is written to disk. One JSON line per
//! measure on stdout.

#[path = "stacks_common/mod.rs"]
mod stacks;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::time::Instant;

use ikam_kernel::{Edge, Error, Id, MemStore, Repo, Store, node_key};
use serde_json::json;
use stacks::{Built, Cmds, build, files, ms, read_chapter, read_tags, span_text, store_bytes};

/// The tags `start` cites, directly or not, read from the chapters with
/// no graph: every chapter read and parsed, then walked in memory.
fn closure_from_text<S: Store>(repo: &Repo<S>, tree: Id, start: &str) -> Result<usize, Error> {
    let tags = read_tags(repo, tree, "tags/tags")?;
    let cmds = Cmds {
        label: "label".into(),
        refer: "ref".into(),
        qualify: true,
    };
    let (mut cites, mut with_text) = (HashMap::<String, Vec<String>>::new(), BTreeSet::new());
    for (name, id) in files(repo, tree, ".tex", false)? {
        let ch = read_chapter(
            name.trim_end_matches(".tex"),
            &repo.read_content(&id)?,
            &tags,
            &cmds,
        );
        with_text.extend(ch.starts.into_iter().map(|s| s.0));
        for (s, d) in ch.refs {
            cites.entry(s).or_default().push(d);
        }
    }
    let (mut seen, mut todo) = (
        BTreeSet::from([start.to_string()]),
        VecDeque::from([start.to_string()]),
    );
    while let Some(t) = todo.pop_front() {
        for d in cites.get(&t).into_iter().flatten() {
            if with_text.contains(d) && seen.insert(d.clone()) {
                todo.push_back(d.clone());
            }
        }
    }
    Ok(seen.len())
}

/// Read through the joined graph: what a tag rests on (its closure along
/// `cites`), the text of it, and the declarations that formalize it, timed
/// against parsing every chapter for the same closure.
fn reads<S: Store>(repo: &Repo<S>, b: &Built, starts: &[&str]) -> Result<(), Error> {
    let t = Instant::now();
    let keys: HashMap<[u8; 8], String> = repo
        .graph_nodes(&b.joined)?
        .into_iter()
        .map(|n| (node_key(&n.label), n.label))
        .collect();
    println!(
        "{}",
        json!({"measure": "key_index", "nodes": keys.len(), "ms": ms(t)})
    );
    for start in starts {
        let label = format!("tag:{start}");
        let t = Instant::now();
        let follow = |e: &Edge| {
            (e.label == "cites")
                .then(|| keys.get(&e.to).cloned())
                .flatten()
        };
        let nodes = repo.graph_hops(
            &b.joined,
            std::slice::from_ref(&label),
            usize::MAX - 1,
            follow,
        )?;
        let walk = ms(t);
        let (mut bytes, mut decls, mut formalized) = (0, 0, 0);
        let session = repo.session(64 << 20);
        for n in nodes.values() {
            bytes += span_text(&session, &n.target)?.len();
            let d = n
                .edges
                .iter()
                .filter(|e| e.label == "formalized_by")
                .count();
            decls += d;
            formalized += (d > 0) as usize;
        }
        let read = ms(t);
        let t = Instant::now();
        let from_text = closure_from_text(repo, b.text_tree, start)?;
        let parse = ms(t);
        println!(
            "{}",
            json!({"measure": "closure", "tag": start, "tags": nodes.len(), "text_bytes": bytes,
                   "tags_formalized": formalized, "decls": decls, "graph_walk_ms": walk,
                   "graph_walk_and_text_ms": read, "parse_all_chapters_ms": parse,
                   "parse_all_chapters_tags": from_text})
        );
    }
    Ok(())
}

/// Moving the text from `before` to `now`: the tags whose text or
/// citations changed, and the declarations that formalize them (what a
/// checker would look at again).
fn moved<S: Store>(repo: &Repo<S>, before: &Built, now: &Built) -> Result<(), Error> {
    let t = Instant::now();
    let (changes, reads) = repo.graph_diff_counted(&before.text, &now.text, true)?;
    let diff = ms(t);
    let (mut text, mut edges_only, mut added, mut removed, mut same_text) =
        (BTreeSet::new(), 0, 0, 0, 0);
    let session = repo.session(64 << 20);
    for (label, a, b) in &changes {
        match (a, b) {
            (None, Some(_)) => added += 1,
            (Some(_), None) => removed += 1,
            (Some(a), Some(b)) if a.target != b.target => {
                let same = span_text(&session, &a.target)? == span_text(&session, &b.target)?;
                match (same, a.edges == b.edges) {
                    (true, true) => same_text += 1,
                    (true, false) => edges_only += 1,
                    (false, _) => drop(text.insert(label.clone())),
                }
            }
            _ => edges_only += 1,
        }
    }
    let compare = ms(t);
    let nodes = repo.graph_nodes_in(&now.joined, &text)?;
    let backs: Vec<usize> = nodes
        .iter()
        .map(|n| {
            n.edges
                .iter()
                .filter(|e| e.label == "formalized_by")
                .count()
        })
        .collect();
    let sample: Vec<&str> = nodes
        .iter()
        .zip(&backs)
        .filter(|(_, b)| **b > 0)
        .map(|(n, _)| &n.label[4..])
        .take(8)
        .collect();
    println!(
        "{}",
        json!({"measure": "move", "changed_nodes": changes.len(), "text_changed": text.len(),
               "edges_only": edges_only, "added": added, "removed": removed,
               "target_moved_same_text": same_text, "diff_ms": diff, "diff_and_compare_ms": compare,
               "diff_chunk_reads": reads,
               "text_changed_and_formalized": backs.iter().filter(|b| **b > 0).count(),
               "decls_to_recheck": backs.iter().sum::<usize>(), "sample": sample})
    );
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [spec_path, root, rest @ ..] = args.as_slice() else {
        eprintln!("usage: e541_stacks_graph SPEC ROOT [BEFORE]");
        std::process::exit(2);
    };
    let spec_text = std::fs::read_to_string(spec_path).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let before = rest.first().map(|b| {
        build(
            &mut repo,
            &spec_text,
            Path::new(b),
            "e541-before",
            "E541",
            &[],
        )
        .unwrap()
    });
    let now = build(&mut repo, &spec_text, Path::new(root), "e541", "E541", &[]).unwrap();
    // Closures of one tag, of the most cited, of a tag at the 90th
    // percentile of closure size and of the largest (E541's own count).
    reads(&repo, &now, &["00DV", "02QL", "0301", "0E9C"]).unwrap();
    if let Some(b) = &before {
        moved(&repo, b, &now).unwrap();
    }
    let t = Instant::now();
    let bad = repo.fsck().unwrap();
    println!(
        "{}",
        json!({"measure": "fsck", "failures": bad.len(), "ms": ms(t), "stored_bytes": store_bytes(&repo)})
    );
    assert!(bad.is_empty());
}
