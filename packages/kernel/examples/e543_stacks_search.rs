//! E543: a labeled search task from E541's graph. Each Stacks statement
//! that a Lean declaration formalizes is a query over every declaration of
//! the library, each tagged declaration a query over every statement, and
//! a sample of statements a query for the statements their proofs cite
//! (docs/research/formal-math.md, H2).
//!
//!   cargo run --release [--features embed] --example e543_stacks_search -- \
//!       SPEC ROOT [MODEL_DIR]
//!
//! SPEC is a build spec (`examples/e543_stacks.yaml`) whose `local:`
//! sources resolve against ROOT, as E541's do; its `search.*` keys say how
//! the tasks are read and ranked, each with a default. The graph is built
//! with E541's loaders, every Lean declaration loaded (`decls: all`) with
//! its doc comment (`docs: true`). Ground truth is the graph's own edges:
//! `formalizes` for the first two tasks, `cites` for the third. Tag
//! strings, Stacks links and attribute lists are cut from the Lean text
//! first, since the library's doc comments name their tags. Each arm of
//! `search.decl.texts` reads the declarations whole or as their doc
//! comment and signature.
//!
//! Methods: BM25 on the text as it is; BM25 with names split at dots,
//! underscores and case changes, and Porter stems (`search.split.*`);
//! with MODEL_DIR and the `embed` feature, a WordLlama folder as
//! `TextEmbedder::open` takes it, vectors, their convex fusion with the
//! split BM25 (`search.alpha`) and reciprocal rank fusion; and one step
//! over the graph's edges added to the convex list (`search.graph.*`).
//! The citation task also has a baseline with no text, the tags just
//! before the query in its chapter, and that baseline fused with the
//! graph step's list. Nothing is downloaded and nothing is
//! written to disk. One JSON line per measure on stdout.

#[path = "stacks_common/mod.rs"]
mod stacks;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use ikam_kernel::bm25::Analyzer;
use ikam_kernel::spec::{Key, Ty, Value};
use ikam_kernel::{Arg, Event, MemStore, Node, Repo, Store, Target, fusion, node_key};
use serde_json::json;
use stacks::{build, close, code_mask, key_since, ms, span_text, store_bytes};

const fn key(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    key_since(name, ty, default, doc, "E543")
}

/// How the tasks are read and ranked: the spec's own keys.
const KEYS: &[Key] = &[
    key(
        "search.statement.envs",
        Ty::List(&Ty::Str),
        "[lemma, theorem, proposition, definition, remark, remarks, example, situation, exercise]",
        "environments whose end closes a statement",
    ),
    key(
        "search.statement.proof",
        Ty::Str,
        "\"proof\"",
        "the environment whose start closes a statement",
    ),
    key(
        "search.strip",
        Ty::List(&Ty::Str),
        "[label, ref]",
        "commands cut from the text with their argument",
    ),
    key(
        "search.split.stem",
        Ty::Word(&["plain", "plural", "porter"]),
        "porter",
        "the analyzer of the split BM25",
    ),
    key(
        "search.depth",
        Ty::Int,
        "1000",
        "rows each method's list holds before fusion",
    ),
    key(
        "search.alpha",
        Ty::Float,
        "0.7",
        "weight on the keyword list in convex fusion (WordLlama's range)",
    ),
    key(
        "search.rrf_k",
        Ty::Float,
        "60",
        "reciprocal rank fusion's k",
    ),
    key(
        "search.graph.beta",
        Ty::Float,
        "0.2",
        "weight of a one-step graph match added to the convex score",
    ),
    key(
        "search.graph.hits",
        Ty::Int,
        "10",
        "how many of its best rows the citation task follows",
    ),
    key(
        "search.cite.every",
        Ty::Int,
        "10",
        "one citation query per this many tags that cite",
    ),
    key(
        "search.decl.texts",
        Ty::List(&Ty::Word(&["whole", "signature"])),
        "[whole, signature]",
        "the Lean text each arm reads: the whole declaration, or its doc comment and signature (up to `:=` or `where`)",
    ),
    key(
        "search.dims",
        Ty::Int,
        "256",
        "vector width (Matryoshka cut)",
    ),
];

fn num(p: &BTreeMap<String, Value>, k: &str) -> f64 {
    match &p[k] {
        Value::Num(n) => *n,
        v => panic!("{k}: {v}"),
    }
}

fn list(p: &BTreeMap<String, Value>, k: &str) -> Vec<String> {
    match &p[k] {
        Value::List(v) => v
            .iter()
            .map(|w| match w {
                Value::Str(s) | Value::Word(s) => s.clone(),
                w => w.to_string(),
            })
            .collect(),
        v => panic!("{k}: {v}"),
    }
}

fn word(p: &BTreeMap<String, Value>, k: &str) -> String {
    match &p[k] {
        Value::Str(s) | Value::Word(s) => s.clone(),
        v => panic!("{k}: {v}"),
    }
}

/// The joined graph, read once: nodes by index, edges by label as indices.
struct Graph {
    nodes: Vec<Node>,
    edges: Vec<BTreeMap<String, Vec<usize>>>,
    texts: Vec<String>,
}

impl Graph {
    fn read<S: Store>(repo: &Repo<S>, root: &ikam_kernel::Id) -> Graph {
        let nodes = repo.graph_nodes(root).unwrap();
        let at: HashMap<[u8; 8], usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (node_key(&n.label), i))
            .collect();
        let edges = nodes
            .iter()
            .map(|n| {
                let mut m: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                for e in &n.edges {
                    if let Some(&j) = at.get(&e.to) {
                        m.entry(e.label.clone()).or_default().push(j);
                    }
                }
                m
            })
            .collect();
        let s = repo.session(64 << 20);
        let texts = nodes
            .iter()
            .map(|n| match n.label.starts_with("mod:") {
                true => String::new(),
                false => String::from_utf8_lossy(&span_text(&s, &n.target).unwrap()).into_owned(),
            })
            .collect();
        Graph {
            nodes,
            edges,
            texts,
        }
    }

    fn out(&self, i: usize, label: &str) -> &[usize] {
        self.edges[i].get(label).map_or(&[], Vec::as_slice)
    }

    fn is(&self, i: usize, prefix: &str) -> bool {
        self.nodes[i].label.starts_with(prefix)
    }
}

/// A statement: the text up to its proof or the end of its environment,
/// with the commands `strip` names cut with their argument.
fn statement(tex: &str, envs: &[String], proof: &str, strip: &[String]) -> String {
    let mut end = tex.len();
    let mut cut = |pat: String| {
        if let Some(p) = tex.find(&pat) {
            end = end.min(p);
        }
    };
    cut(format!("\\begin{{{proof}}}"));
    for e in envs {
        cut(format!("\\end{{{e}}}"));
    }
    cut_commands(&tex[..end], strip)
}

fn cut_commands(t: &str, strip: &[String]) -> String {
    let mut out = String::with_capacity(t.len());
    let mut i = 0;
    'outer: while i < t.len() {
        if t.as_bytes()[i] == b'\\' {
            for c in strip {
                let pat = format!("\\{c}{{");
                if t[i..].starts_with(&pat) {
                    let close = t[i + pat.len()..]
                        .find('}')
                        .map_or(t.len(), |p| i + pat.len() + p + 1);
                    out.push(' ');
                    i = close;
                    continue 'outer;
                }
            }
        }
        let ch = t[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const NEAR_TAG: &[&str] = &["Stacks", "Project", "Tag", "Tags", "tag", "tags"];

/// A Lean declaration's text with what names its tag cut: attribute lists,
/// links, every known tag string and the words just before one ("Stacks
/// Project, Tag").
fn lean_text(src: &str, tags: &HashSet<String>) -> String {
    let (b, mask) = (src.as_bytes(), code_mask(src.as_bytes()));
    let mut keep = vec![true; b.len()];
    let mut i = 0;
    while i + 1 < b.len() {
        if mask[i] && b[i] == b'@' && b[i + 1] == b'[' {
            let c = close(b, &mask, i + 1).unwrap_or(b.len() - 1);
            keep[i..=c].iter_mut().for_each(|k| *k = false);
            i = c + 1;
            continue;
        }
        if b[i..].starts_with(b"http") {
            let e = src[i..]
                .find(|c: char| c.is_whitespace() || c == ')' || c == '>')
                .map_or(src.len(), |p| i + p);
            keep[i..e].iter_mut().for_each(|k| *k = false);
            i = e;
            continue;
        }
        i += 1;
    }
    let kept: String = src
        .char_indices()
        .map(|(j, c)| if keep[j] { c } else { ' ' })
        .collect();
    // Words, with their byte ranges, and the tags among them.
    let words: Vec<(usize, usize)> = word_spans(&kept);
    let mut drop = vec![false; words.len()];
    for (w, &(s, e)) in words.iter().enumerate() {
        if tags.contains(&kept[s..e]) {
            drop[w] = true;
            let mut v = w;
            while v > 0 {
                let (ps, pe) = words[v - 1];
                let gap = &kept[pe..words[v].0];
                if !NEAR_TAG.contains(&&kept[ps..pe]) || gap.contains('\n') {
                    break;
                }
                drop[v - 1] = true;
                v -= 1;
            }
        }
    }
    let mut out = kept.into_bytes();
    for (w, &(s, e)) in words.iter().enumerate() {
        if drop[w] {
            out[s..e].iter_mut().for_each(|c| *c = b' ');
        }
    }
    String::from_utf8(out).unwrap()
}

/// A declaration's doc comment and signature: its text up to the first
/// `:=`, `where` or line-starting `|` that is code at bracket depth 0.
fn signature(src: &str) -> &str {
    let (b, mask) = (src.as_bytes(), code_mask(src.as_bytes()));
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'\'' || c >= 0x80;
    let mut depth = 0i32;
    for i in 0..b.len() {
        if !mask[i] {
            continue;
        }
        let at = &b[i..];
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ if at.starts_with("⟨".as_bytes()) => depth += 1,
            _ if at.starts_with("⟩".as_bytes()) => depth -= 1,
            _ => {}
        }
        if depth > 0 {
            continue;
        }
        let word_start = i == 0 || !ident(b[i - 1]);
        let line_start = b[..i]
            .iter()
            .rev()
            .take_while(|&&c| c != b'\n')
            .all(|c| c.is_ascii_whitespace());
        if at.starts_with(b":=")
            || (word_start && at.starts_with(b"where") && !at.get(5).is_some_and(|&c| ident(c)))
            || (b[i] == b'|' && line_start)
        {
            return &src[..i];
        }
    }
    src
}

fn word_spans(t: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in t.char_indices() {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push((s, i));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push((s, t.len()));
    }
    out
}

/// Names split for keyword search: each run of letters, digits, `_`, `.`
/// and `'` also gives its parts at dots, underscores and case changes
/// (`IsLocalRing.maximalIdeal` gives `Is Local Ring maximal Ideal`).
fn split_names(t: &str) -> String {
    let mut out = String::with_capacity(t.len() * 2);
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.is_empty() {
            return;
        }
        out.push_str(run);
        out.push(' ');
        if run.contains(['.', '_', '\'']) || run.chars().skip(1).any(char::is_uppercase) {
            let cs: Vec<char> = run.chars().collect();
            for (k, &c) in cs.iter().enumerate() {
                let prev = k.checked_sub(1).map(|p| cs[p]);
                let next = cs.get(k + 1).copied();
                let boundary = matches!(c, '.' | '_' | '\'')
                    || prev.is_some_and(|p| p.is_lowercase() && c.is_uppercase())
                    || prev.is_some_and(|p| p.is_uppercase() && c.is_uppercase())
                        && next.is_some_and(char::is_lowercase);
                if boundary {
                    out.push(' ');
                }
                if !matches!(c, '.' | '_' | '\'') {
                    out.push(c);
                }
            }
            out.push(' ');
        }
        run.clear();
    };
    for c in t.chars() {
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '\'') {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// A ranked list: pool positions, best first, with scores.
type Ranked = Vec<(usize, f32)>;

/// A BM25 index over a pool's texts, kept in the store.
struct Keyword {
    index: ikam_kernel::bm25::Bm25,
}

impl Keyword {
    fn build(repo: &mut Repo<MemStore>, name: &str, texts: &[String], a: Analyzer) -> Keyword {
        let (t, before) = (Instant::now(), store_bytes(repo));
        let mut db = repo.db_empty().unwrap();
        for (c, chunk) in texts.chunks(5000).enumerate() {
            let events: Vec<Event> = chunk
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let k = c * 5000 + i;
                    Event::upsert(&format!("r/{k:06}"), text.as_bytes(), &format!("{name}{k}"))
                })
                .collect();
            db = repo.db_append(&db, &events).unwrap();
        }
        let (rows_bytes, rows_ms, t) = (store_bytes(repo) - before, ms(t), Instant::now());
        let id = repo.bm25_build_with(&db, "r/", a).unwrap();
        let index = repo.bm25_load(&id).unwrap();
        println!(
            "{}",
            json!({"measure": "index", "index": name, "rows": texts.len(),
                "rows_stored_bytes": rows_bytes,
                "index_stored_bytes": store_bytes(repo) - before - rows_bytes,
                "rows_ms": rows_ms, "index_ms": ms(t)})
        );
        Keyword { index }
    }

    fn search(&self, q: &str, k: usize) -> Ranked {
        self.index
            .search(q, k)
            .into_iter()
            .map(|(key, s)| (key.trim_start_matches("r/").parse().unwrap(), s))
            .collect()
    }
}

/// Unit vectors of a pool, searched by dot product.
struct Vectors {
    dims: usize,
    flat: Vec<f32>,
}

impl Vectors {
    fn new(vs: Vec<Vec<f32>>) -> Vectors {
        let dims = vs.first().map_or(0, Vec::len);
        Vectors {
            dims,
            flat: vs.into_iter().flatten().collect(),
        }
    }

    fn search(&self, q: &[f32], k: usize) -> Ranked {
        let mut all: Ranked = self
            .flat
            .chunks(self.dims)
            .enumerate()
            .map(|(i, v)| (i, v.iter().zip(q).map(|(a, b)| a * b).sum()))
            .collect();
        let k = k.min(all.len());
        all.select_nth_unstable_by(k.saturating_sub(1), |a, b| {
            b.1.total_cmp(&a.1).then(a.0.cmp(&b.0))
        });
        all.truncate(k);
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        all
    }
}

/// Embeds texts when the example is built with `embed` and given a model.
type Embed = Box<dyn Fn(&[&str], bool) -> Vec<Vec<f32>>>;

#[cfg(feature = "embed")]
fn embedder(model: Option<&Path>, dims: usize) -> Option<(Embed, String)> {
    use ikam_kernel::embed_graph::{Role, TextEmbedder};
    let e = TextEmbedder::open(model?, Some(dims)).expect("open model folder");
    let id = e.id().to_string();
    let f = move |texts: &[&str], query: bool| {
        let role = if query { Role::Query } else { Role::Passage };
        e.embed(texts, role).unwrap()
    };
    Some((Box::new(f), id))
}

#[cfg(not(feature = "embed"))]
fn embedder(model: Option<&Path>, _dims: usize) -> Option<(Embed, String)> {
    if model.is_some() {
        eprintln!("built without the embed feature: no vectors");
    }
    None
}

/// One task: queries (a graph node and the pool positions that answer it)
/// over a pool of graph nodes.
struct Task {
    name: &'static str,
    pool: Vec<usize>,
    queries: Vec<(usize, BTreeSet<usize>)>,
    /// A query's own node is in the pool and is never an answer.
    own: bool,
}

#[derive(Default)]
struct Score {
    n: usize,
    hit1: f64,
    r10: f64,
    r100: f64,
    mrr: f64,
}

impl Score {
    fn add(&mut self, list: &[(usize, f32)], rel: &BTreeSet<usize>) {
        let rank = list.iter().position(|(p, _)| rel.contains(p));
        let within = |k: usize| list.iter().take(k).filter(|(p, _)| rel.contains(p)).count();
        self.n += 1;
        self.hit1 += f64::from(rank == Some(0));
        self.r10 += within(10) as f64 / rel.len() as f64;
        self.r100 += within(100) as f64 / rel.len() as f64;
        self.mrr += rank.map_or(0.0, |r| 1.0 / (r as f64 + 1.0));
    }

    fn line(&self, task: &str, method: &str, ms: f64) -> serde_json::Value {
        let n = self.n.max(1) as f64;
        let r = |x: f64| (x / n * 1e4).round() / 1e4;
        json!({"measure": "search", "task": task, "method": method, "queries": self.n,
            "hit_at_1": r(self.hit1), "recall_at_10": r(self.r10),
            "recall_at_100": r(self.r100), "mrr": r(self.mrr),
            "ms_per_query": (ms / n * 1e3).round() / 1e3})
    }
}

fn keyed(l: &Ranked) -> Vec<(String, f32)> {
    l.iter().map(|(p, s)| (format!("{p:06}"), *s)).collect()
}

fn unkeyed(l: Vec<(String, f32)>) -> Ranked {
    l.into_iter()
        .map(|(k, s)| (k.parse().unwrap(), s))
        .collect()
}

/// `base` (scores min-max normalized) with `beta * boost` added, the
/// boosted rows that `base` lacks included.
fn boosted(base: &Ranked, boost: &HashMap<usize, f32>, beta: f32) -> Ranked {
    let (lo, hi) = base.iter().fold((f32::MAX, f32::MIN), |(l, h), (_, s)| {
        (l.min(*s), h.max(*s))
    });
    let span = if hi > lo { hi - lo } else { 1.0 };
    let mut m: HashMap<usize, f32> = base.iter().map(|(p, s)| (*p, (s - lo) / span)).collect();
    for (p, b) in boost {
        *m.entry(*p).or_insert(0.0) += beta * b;
    }
    let mut out: Ranked = m.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: SPEC ROOT [MODEL_DIR]");
        std::process::exit(2);
    }
    let spec_text = std::fs::read_to_string(&args[0]).expect("read spec");
    let model = args.get(2).map(Path::new);
    let mut repo = Repo::new(MemStore::default());
    let built = build(
        &mut repo,
        &spec_text,
        Path::new(&args[1]),
        "e543",
        "E543",
        KEYS,
    )
    .unwrap();
    let p = &built.params;
    let t = Instant::now();
    let g = Graph::read(&repo, &built.joined);
    let tags: Vec<usize> = (0..g.nodes.len()).filter(|&i| g.is(i, "tag:")).collect();
    let decls: Vec<usize> = (0..g.nodes.len())
        .filter(|&i| g.is(i, "decl:") && !g.texts[i].is_empty())
        .collect();
    let tag_strings: HashSet<String> = tags
        .iter()
        .map(|&i| g.nodes[i].label[4..].to_string())
        .collect();

    // Texts, as each side is searched.
    let (envs, proof, strip) = (
        list(p, "search.statement.envs"),
        word(p, "search.statement.proof"),
        list(p, "search.strip"),
    );
    let mut text: Vec<String> = vec![String::new(); g.nodes.len()];
    for &i in &tags {
        text[i] = statement(&g.texts[i], &envs, &proof, &strip);
    }
    let split_tags: Vec<String> = text.iter().map(|s| split_names(s)).collect();
    println!(
        "{}",
        json!({"measure": "graph_read", "nodes": g.nodes.len(), "tags": tags.len(),
            "decls_with_text": decls.len(), "ms": ms(t)})
    );
    let stem = Analyzer::named(&word(p, "search.split.stem")).unwrap();
    let arms = list(p, "search.decl.texts");
    // Each arm's texts: the tags' as above, the declarations' as the arm
    // reads them.
    let sides: Vec<(Vec<String>, Vec<String>)> = arms
        .iter()
        .map(|arm| {
            let t = Instant::now();
            let (mut text, mut split) = (text.clone(), split_tags.clone());
            let (mut left_tags, mut left_stacks) = (0, 0);
            for &i in &decls {
                let src = match arm.as_str() {
                    "signature" => signature(&g.texts[i]),
                    _ => g.texts[i].as_str(),
                };
                text[i] = lean_text(src, &tag_strings);
                split[i] = split_names(&text[i]);
                let ws = word_spans(&text[i]);
                left_tags += usize::from(
                    ws.iter()
                        .any(|&(s, e)| tag_strings.contains(&text[i][s..e])),
                );
                left_stacks += usize::from(text[i].to_lowercase().contains("stacks"));
            }
            let tagged = decls
                .iter()
                .filter(|&&d| !g.out(d, "formalizes").is_empty())
                .count();
            println!(
                "{}",
                json!({"measure": "texts", "decl_text": arm, "tag_nodes": tags.len(),
                    "decls_with_text": decls.len(), "decls_tagged": tagged,
                    "statement_bytes": tags.iter().map(|&i| text[i].len()).sum::<usize>(),
                    "decl_bytes": decls.iter().map(|&i| text[i].len()).sum::<usize>(),
                    "decls_with_a_tag_string_left": left_tags,
                    "decls_with_the_word_stacks_left": left_stacks,
                    "ms": ms(t)})
            );
            (text, split)
        })
        .collect();

    // The three tasks, their answers from the graph's edges.
    let pos = |pool: &[usize]| -> HashMap<usize, usize> {
        pool.iter().enumerate().map(|(k, &i)| (i, k)).collect()
    };
    let (decl_at, tag_at) = (pos(&decls), pos(&tags));
    let s2d = Task {
        name: "statement_to_decl",
        queries: tags
            .iter()
            .filter_map(|&q| {
                let rel: BTreeSet<usize> = g
                    .out(q, "formalized_by")
                    .iter()
                    .filter_map(|d| decl_at.get(d).copied())
                    .collect();
                (!rel.is_empty()).then_some((q, rel))
            })
            .collect(),
        pool: decls.clone(),
        own: false,
    };
    let d2s = Task {
        name: "decl_to_statement",
        queries: decls
            .iter()
            .filter_map(|&q| {
                let rel: BTreeSet<usize> = g
                    .out(q, "formalizes")
                    .iter()
                    .filter_map(|t| tag_at.get(t).copied())
                    .collect();
                (!rel.is_empty()).then_some((q, rel))
            })
            .collect(),
        pool: tags.clone(),
        own: false,
    };
    let every = num(p, "search.cite.every") as usize;
    let cite = Task {
        name: "statement_to_cited",
        queries: tags
            .iter()
            .filter(|&&q| !g.out(q, "cites").is_empty())
            .step_by(every)
            .map(|&q| (q, g.out(q, "cites").iter().map(|t| tag_at[t]).collect()))
            .collect(),
        pool: tags.clone(),
        own: true,
    };

    // Indexes: each pool as it is and with names split, the declarations'
    // once an arm; vectors likewise.
    let pool_texts = |pool: &[usize], from: &[String]| -> Vec<String> {
        pool.iter().map(|&i| from[i].clone()).collect()
    };
    let tag_index = (
        Keyword::build(
            &mut repo,
            "tags_plain",
            &pool_texts(&tags, &text),
            Analyzer::Plain,
        ),
        Keyword::build(
            &mut repo,
            "tags_split",
            &pool_texts(&tags, &split_tags),
            stem,
        ),
    );
    let decl_index: Vec<(Keyword, Keyword)> = arms
        .iter()
        .zip(&sides)
        .map(|(arm, (text, split))| {
            (
                Keyword::build(
                    &mut repo,
                    &format!("decls_plain_{arm}"),
                    &pool_texts(&decls, text),
                    Analyzer::Plain,
                ),
                Keyword::build(
                    &mut repo,
                    &format!("decls_split_{arm}"),
                    &pool_texts(&decls, split),
                    stem,
                ),
            )
        })
        .collect();
    let dims = num(p, "search.dims") as usize;
    type Set = (Vectors, HashMap<usize, Vec<f32>>);
    let embedded = embedder(model, dims).map(|(embed, id)| {
        let set = |pool: &[usize], text: &[String], name: &str| -> Set {
            let t = Instant::now();
            let mut order = pool.to_vec();
            order.sort_by_key(|&i| text[i].len());
            let mut by: HashMap<usize, Vec<f32>> = HashMap::new();
            for chunk in order.chunks(512) {
                let ts: Vec<&str> = chunk.iter().map(|&i| text[i].as_str()).collect();
                by.extend(chunk.iter().copied().zip(embed(&ts, false)));
            }
            println!(
                "{}",
                json!({"measure": "vectors", "pool": name, "model": id, "dims": dims,
                    "texts": pool.len(), "ms": ms(t)})
            );
            (
                Vectors::new(pool.iter().map(|i| by[i].clone()).collect()),
                by,
            )
        };
        let tag_set = set(&tags, &text, "tags");
        let decl_sets: Vec<Set> = arms
            .iter()
            .zip(&sides)
            .map(|(arm, (text, _))| set(&decls, text, &format!("decls_{arm}")))
            .collect();
        (tag_set, decl_sets)
    });

    // Every run: a task, the arm whose declaration text it reads, its
    // pool's indexes and vectors, and its queries' vectors.
    let mut runs = Vec::new();
    for (a, arm) in arms.iter().enumerate() {
        let (tv, dv) = match &embedded {
            Some((tags, decls)) => (Some(tags), Some(&decls[a])),
            None => (None, None),
        };
        runs.push((&s2d, arm.as_str(), &decl_index[a], dv, tv, &sides[a]));
        runs.push((&d2s, arm.as_str(), &tag_index, tv, dv, &sides[a]));
    }
    let base = (text.clone(), split_tags.clone());
    let tv = embedded.as_ref().map(|e| &e.0);
    runs.push((&cite, "-", &tag_index, tv, tv, &base));

    let depth = num(p, "search.depth") as usize;
    let (alpha, rrf_k) = (num(p, "search.alpha") as f32, num(p, "search.rrf_k") as f32);
    let (beta, hits) = (
        num(p, "search.graph.beta") as f32,
        num(p, "search.graph.hits") as usize,
    );
    let module_of = |d: usize| g.out(d, "in").first().copied();
    let ids = |l: &Ranked| l.iter().map(|(x, _)| format!("{x:06}")).collect::<Vec<_>>();
    for (task, arm, (plain, splitk), pool_set, query_set, (text, split)) in runs {
        let mut scores: BTreeMap<&str, (Score, f64)> = BTreeMap::new();
        let mut put = |m: &'static str, l: &Ranked, rel: &BTreeSet<usize>, ms: f64| {
            let e = scores.entry(m).or_default();
            e.0.add(&l[..l.len().min(100)], rel);
            e.1 += ms;
        };
        for (q, rel) in &task.queries {
            let own = |l: Ranked| -> Ranked {
                match task.own {
                    true => l.into_iter().filter(|(x, _)| task.pool[*x] != *q).collect(),
                    false => l,
                }
            };
            let t = Instant::now();
            let a = own(plain.search(&text[*q], depth + 1));
            put("bm25", &a, rel, ms(t));
            let t = Instant::now();
            let b = own(splitk.search(&split[*q], depth + 1));
            put("bm25_split", &b, rel, ms(t));
            let near = (task.name == "statement_to_cited").then(|| {
                let t = Instant::now();
                let near = nearby(&g, *q, &tag_at);
                put("same_chapter_before", &near, rel, ms(t));
                near
            });
            let (Some((vs, _)), Some((_, qs))) = (pool_set, query_set) else {
                continue;
            };
            let t = Instant::now();
            let v = own(vs.search(&qs[q], depth + 1));
            let tv = ms(t);
            put("vectors", &v, rel, tv);
            let t = Instant::now();
            let c = unkeyed(fusion::convex(&keyed(&b), &keyed(&v), alpha));
            let tc = ms(t) + tv;
            put("convex", &c, rel, tc);
            let t = Instant::now();
            let r = unkeyed(fusion::rrf(&[ids(&b), ids(&v)], rrf_k));
            put("rrf", &r, rel, ms(t) + tv);
            // One step over the graph, never along the query's own answers.
            let t = Instant::now();
            let mut boost: HashMap<usize, f32> = HashMap::new();
            match task.name {
                "statement_to_decl" => {
                    // Modules holding declarations of the tags it cites,
                    // other than its own declarations.
                    let mods: BTreeSet<usize> = g
                        .out(*q, "cites")
                        .iter()
                        .flat_map(|&c| g.out(c, "formalized_by"))
                        .filter(|&&d| !g.out(d, "formalizes").contains(q))
                        .filter_map(|&d| module_of(d))
                        .collect();
                    for (k, &d) in task.pool.iter().enumerate() {
                        if module_of(d).is_some_and(|m| mods.contains(&m)) {
                            boost.insert(k, 1.0);
                        }
                    }
                }
                "decl_to_statement" => {
                    // Tags of the other declarations in its module, and
                    // the tags those cite or are cited by.
                    let m = module_of(*q);
                    let near: BTreeSet<usize> = decls
                        .iter()
                        .filter(|&&d| d != *q && module_of(d) == m)
                        .flat_map(|&d| g.out(d, "formalizes"))
                        .copied()
                        .filter(|t| !rel.contains(&tag_at[t]))
                        .collect();
                    for &t in &near {
                        boost.insert(tag_at[&t], 1.0);
                        for &c in g.out(t, "cites") {
                            boost.insert(tag_at[&c], 1.0);
                        }
                    }
                    for (k, &t) in tags.iter().enumerate() {
                        if g.out(t, "cites").iter().any(|c| near.contains(c)) {
                            boost.insert(k, 1.0);
                        }
                    }
                }
                _ => {
                    // What the best rows cite, by how well they matched.
                    let top = boosted(&c, &HashMap::new(), 0.0);
                    for &(k, s) in top.iter().take(hits) {
                        for &cited in g.out(task.pool[k], "cites") {
                            let e = boost.entry(tag_at[&cited]).or_insert(0.0);
                            *e = e.max(s);
                        }
                    }
                }
            }
            let gl = own(boosted(&c, &boost, beta));
            let tg = ms(t) + tc;
            put("convex_graph", &gl, rel, tg);
            // The citation task's two signals together: the text and graph
            // list and the tags just before it in its chapter.
            if let Some(near) = &near {
                let t = Instant::now();
                let both = unkeyed(fusion::rrf(&[ids(&gl), ids(near)], rrf_k));
                put("convex_graph_and_chapter", &both, rel, ms(t) + tg);
            }
        }
        for (m, (s, total)) in &scores {
            let mut line = s.line(task.name, m, *total);
            line["decl_text"] = json!(arm);
            println!("{line}");
        }
        let rels: Vec<usize> = task.queries.iter().map(|(_, r)| r.len()).collect();
        println!(
            "{}",
            json!({"measure": "task", "task": task.name, "decl_text": arm,
                "queries": task.queries.len(), "pool": task.pool.len(),
                "answers": rels.iter().sum::<usize>(), "max_answers": rels.iter().max()})
        );
    }
    let bad = repo.fsck().unwrap();
    assert!(bad.is_empty(), "fsck: {bad:?}");
}

/// The tags before `q` in its chapter, nearest first: where a proof's
/// references most often are, with no text read.
fn nearby(g: &Graph, q: usize, tag_at: &HashMap<usize, usize>) -> Ranked {
    let Target::Content(Arg::Range { id, start, .. }) = g.nodes[q].target else {
        return Vec::new();
    };
    let mut before: Vec<(u64, usize)> = tag_at
        .keys()
        .filter_map(|&t| match g.nodes[t].target {
            Target::Content(Arg::Range {
                id: c, start: s, ..
            }) if c == id && s < start => Some((s, t)),
            _ => None,
        })
        .collect();
    before.sort_by_key(|b| std::cmp::Reverse(b.0));
    before
        .into_iter()
        .enumerate()
        .map(|(r, (_, t))| (tag_at[&t], 1.0 / (r as f32 + 1.0)))
        .collect()
}
