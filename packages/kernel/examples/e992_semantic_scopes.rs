//! E992: semantic scopes against a path scope and a keyword scope, on this
//! repository's own experiment records (public).
//!
//! `cargo run --release --example e992_semantic_scopes -- REGISTRY LOG [HISTORY_DIR]`
//!
//! REGISTRY is `docs/experiments/registry.tsv`, LOG `docs/experiments/log.md`,
//! HISTORY_DIR (optional) holds earlier copies of the registry, one file per
//! commit, named so that they sort in commit order.
//!
//! The graph: a node per experiment (`exp/E123`, naming its log entry's
//! bytes as content), a node per mechanism (`mech/search`); `touches` edges
//! from the registry's mechanisms column, `parent` edges from each entry's
//! "Branch / parent" line and `cites` edges from the other experiments its
//! text names. The scope wanted is "the experiments about mechanism M",
//! with the registry's tags as the answer. For the most used mechanisms it
//! prints, per scope kind, how many entries the scope covers, how many of
//! them are outside the answer (a leak) and how many of the answer it
//! misses:
//!
//! - `path`: the log is one file, so a path scope covers all of it or none;
//! - `semantic-1`: `mech/M` and what reaches it by `touches` (pinned);
//! - `semantic-2`: the same, then one more step along `cites` and `parent`;
//! - `bm25-top`: the top |answer| entries by BM25 for the mechanism's name;
//! - `bm25-any`: every entry BM25 finds for it.
//!
//! With HISTORY_DIR it also replays the registry's history: a `follow`
//! scope's size at each copy against a `pinned` scope made at the first.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use ikam_kernel::access::{MemLinks, Policy, Resource};
use ikam_kernel::bm25::Bm25Mem;

fn registry(text: &str) -> BTreeMap<String, Vec<String>> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let mech = f.get(6)?.split(',').map(|m| m.trim().to_string());
            Some((f[0].to_string(), mech.filter(|m| !m.is_empty()).collect()))
        })
        .collect()
}

/// Each experiment's log text (entries recorded twice are joined).
fn entries(log: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut cur: Option<String> = None;
    for l in log.lines() {
        if let Some(rest) = l.strip_prefix("### E") {
            let id: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            cur = (!id.is_empty()).then(|| format!("E{id}"));
        } else if l.starts_with("## ") {
            cur = None;
        }
        if let Some(c) = &cur {
            let t = out.entry(c.clone()).or_default();
            t.push_str(l);
            t.push('\n');
        }
    }
    out
}

fn ids_in(text: &str) -> BTreeSet<String> {
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    for i in 0..b.len() {
        let start = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        if start && b[i] == b'E' {
            let n: String = text[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if n.len() == 3 {
                out.insert(format!("E{n}"));
            }
        }
    }
    out
}

fn graph(reg: &BTreeMap<String, Vec<String>>, log: &BTreeMap<String, String>) -> MemLinks {
    let mut m = MemLinks::default();
    for (id, text) in log {
        let me = format!("exp/{id}");
        m.node(
            &me,
            Some(blake3::hash(text.as_bytes()).to_hex().to_string()),
        );
        for mech in reg.get(id).into_iter().flatten() {
            m.node(&format!("mech/{mech}"), None);
            m.edge(&me, "touches", &format!("mech/{mech}"));
        }
        let parent = text
            .lines()
            .find(|l| l.contains("Branch / parent:"))
            .and_then(|l| l.rsplit('/').next())
            .map(ids_in)
            .unwrap_or_default();
        for other in ids_in(text) {
            if other != *id && log.contains_key(&other) {
                let e = if parent.contains(&other) {
                    "parent"
                } else {
                    "cites"
                };
                m.edge(&me, e, &format!("exp/{other}"));
            }
        }
    }
    m
}

fn policy(mech: &str, follow: &str, depth: u32, mode: &str) -> Policy {
    Policy::parse(&format!(
        "apiVersion: ikam/v1\nkind: Access\nspec:\n  scopes:\n    about:\n      graph: g\n      \
         from: [mech/{mech}]\n      follow: [{follow}]\n      depth: {depth}\n      mode: {mode}\n  \
         grants:\n    - {{name: r, allow: [project:other], can: [read], on: semantic:about}}\n"
    ))
    .unwrap()
}

fn line(mech: &str, kind: &str, got: &BTreeSet<String>, want: &BTreeSet<String>, extra: &str) {
    let leak = got.difference(want).count();
    let miss = want.difference(got).count();
    println!(
        "{{\"mech\": \"{mech}\", \"scope\": \"{kind}\", \"answer\": {}, \"covers\": {}, \
         \"leak\": {leak}, \"miss\": {miss}{extra}}}",
        want.len(),
        got.len()
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [reg_path, log_path, rest @ ..] = &args[..] else {
        eprintln!("usage: e992_semantic_scopes REGISTRY LOG [HISTORY_DIR]");
        std::process::exit(2);
    };
    let reg = registry(&std::fs::read_to_string(reg_path).unwrap());
    let log = entries(&std::fs::read_to_string(log_path).unwrap());
    let links = graph(&reg, &log);
    let all: BTreeSet<String> = log.keys().cloned().collect();
    let mut bm = Bm25Mem::new();
    for (id, text) in &log {
        bm.put(id, text);
    }
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for id in log.keys() {
        for m in reg.get(id).into_iter().flatten() {
            *count.entry(m).or_default() += 1;
        }
    }
    let mut top: Vec<(&str, usize)> = count
        .into_iter()
        .filter(|(m, _)| *m != "benchmark")
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    println!(
        "{{\"entries\": {}, \"registry_rows\": {}}}",
        log.len(),
        reg.len()
    );
    for (mech, _) in top.iter().take(8) {
        let want: BTreeSet<String> = log
            .keys()
            .filter(|id| reg.get(*id).is_some_and(|m| m.iter().any(|x| x == mech)))
            .cloned()
            .collect();
        line(mech, "path", &all, &want, "");
        for (kind, follow, depth) in [
            ("semantic-1", "~touches", 1),
            ("semantic-2", "~touches, cites, parent", 2),
        ] {
            let mut p = policy(mech, follow, depth, "pinned");
            let t = Instant::now();
            p.resolve("about", &links).unwrap();
            let us = t.elapsed().as_secs_f64() * 1e6;
            let got: BTreeSet<String> = p.resolved["about"]
                .labels
                .iter()
                .filter_map(|l| l.strip_prefix("exp/").map(String::from))
                .collect();
            // Every covered entry is readable through the grant, by content id.
            let ids: Vec<Resource> = got
                .iter()
                .map(|id| Resource::Fragment(blake3::hash(log[id].as_bytes()).to_hex().to_string()))
                .collect();
            let t = Instant::now();
            let readable = ids
                .iter()
                .filter(|r| p.check("project:other", "read", r, 0).allowed)
                .count();
            let check_ns = t.elapsed().as_secs_f64() * 1e9 / got.len().max(1) as f64;
            assert_eq!(readable, got.len());
            line(
                mech,
                kind,
                &got,
                &want,
                &format!(", \"resolve_us\": {us:.0}, \"check_ns\": {check_ns:.0}"),
            );
        }
        let hits = bm.search(mech, all.len());
        let top_k: BTreeSet<String> = hits.iter().take(want.len()).map(|h| h.0.clone()).collect();
        line(mech, "bm25-top", &top_k, &want, "");
        let any: BTreeSet<String> = hits.iter().map(|h| h.0.clone()).collect();
        line(mech, "bm25-any", &any, &want, "");
    }

    let Some(dir) = rest.first() else { return };
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for (mech, _) in top.iter().take(8) {
        let mut pinned = policy(mech, "~touches", 1, "pinned");
        let mut follow = policy(mech, "~touches", 1, "follow");
        let (mut first, mut last, mut added, mut removed, mut held) = (None, 0, 0, 0, 0);
        for (i, f) in files.iter().enumerate() {
            let reg = registry(&std::fs::read_to_string(f).unwrap());
            let g = graph(&reg, &log);
            let d = follow.resolve("about", &g).unwrap();
            pinned.resolve("about", &g).unwrap();
            // Sizes count experiments, not the mechanism's own node.
            let n = d.size.saturating_sub(1);
            first.get_or_insert(n);
            if i > 0 {
                added += d.added;
                removed += d.removed;
            }
            last = n;
            held = pinned.resolved["about"].labels.len().saturating_sub(1);
        }
        println!(
            "{{\"mech\": \"{mech}\", \"history\": {}, \"follow_first\": {}, \"follow_last\": {last}, \
             \"follow_added\": {added}, \"follow_removed\": {removed}, \"pinned_holds\": {held}}}",
            files.len(),
            first.unwrap_or(0)
        );
    }
}
