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

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use ikam_kernel::spec::{self, Key, Loader, Local, Origin, Source, Ty, Value};
use ikam_kernel::{
    Arg, Edge, Error, Id, Kind, MemStore, Node, Object, ReadSession, Repo, Store, Target, node_key,
};
use serde_json::json;

struct Counting;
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
            HEAP.fetch_sub(layout.size(), Relaxed);
            let now = HEAP.fetch_add(size, Relaxed) + size;
            PEAK.fetch_max(now, Relaxed);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const fn key(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key {
        name,
        ty,
        default,
        doc,
        since: "E541",
    }
}

/// The two loaders a spec's `as` may name. Every word either reads is a
/// key, so another tagged text or another attribute needs a spec, not code.
const LOADERS: &[Loader] = &[
    Loader {
        name: "tagged-text",
        doc: "text files whose labels a tags file names: a node per tag, edges for references",
        keys: &[
            key(
                "tags",
                Ty::Str,
                "\"tags/tags\"",
                "the tags file in the corpus: tag,label lines",
            ),
            key(
                "ext",
                Ty::Str,
                "\".tex\"",
                "files read, by suffix, at the corpus top",
            ),
            key(
                "label_cmd",
                Ty::Str,
                "\"label\"",
                "the command that names a label",
            ),
            key(
                "ref_cmd",
                Ty::Str,
                "\"ref\"",
                "the command that refers to one",
            ),
            key(
                "qualify",
                Ty::Bool,
                "true",
                "labels are qualified by the file's stem",
            ),
            key("nodes", Ty::Str, "\"tag:\"", "label prefix of tag nodes"),
            key("edge", Ty::Str, "\"cites\"", "label of reference edges"),
            key(
                "spans",
                Ty::Word(&["content", "range"]),
                "content",
                "a tag's text as its own content, or as a range of its file",
            ),
        ],
    },
    Loader {
        name: "lean-tags",
        doc: "Lean files: a node per module and per tagged declaration, joined to the graphs it needs",
        keys: &[
            key(
                "attributes",
                Ty::List(&Ty::Str),
                "[stacks, stacks_fixed]",
                "attributes that tag a declaration",
            ),
            key(
                "register",
                Ty::Str,
                "\"add_to_stacks\"",
                "command that tags a declaration made elsewhere",
            ),
            key("root", Ty::Str, "\"\"", "module name of the corpus folder"),
            key("ext", Ty::Str, "\".lean\"", "files read, by suffix"),
            key(
                "tags",
                Ty::Str,
                "\"tag:\"",
                "label prefix of tag nodes in the graphs it needs",
            ),
            key(
                "edge",
                Ty::Str,
                "\"formalizes\"",
                "edge from a declaration to its tag",
            ),
            key(
                "back",
                Ty::Str,
                "\"formalized_by\"",
                "edge from a tag to its declarations",
            ),
        ],
    },
];

fn text<'a>(src: &'a Source, k: &str) -> &'a str {
    match &src.params[k] {
        Value::Str(s) | Value::Word(s) => s,
        v => panic!("{k}: {v}"),
    }
}

fn words(src: &Source, k: &str) -> Vec<String> {
    match &src.params[k] {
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

fn store_bytes<S: Store>(r: &Repo<S>) -> usize {
    let s = r.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.stored_len(i).unwrap())
        .sum()
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// What a load found and cost, beyond the graph it made.
#[derive(Default)]
struct Log {
    out: BTreeMap<&'static str, serde_json::Value>,
}

impl Log {
    fn put(&mut self, k: &'static str, v: impl Into<serde_json::Value>) {
        self.out.insert(k, v.into());
    }
}

/// The files of `tree` whose names end in `ext`, by path, `deep` into
/// folders or at the top only.
fn files<S: Store>(
    repo: &Repo<S>,
    tree: Id,
    ext: &str,
    deep: bool,
) -> Result<Vec<(String, Id)>, Error> {
    let mut out = Vec::new();
    let mut todo = vec![(String::new(), tree)];
    while let Some((at, id)) = todo.pop() {
        let Object::Tree(entries) = repo.get(&id)? else {
            return Err(Error::WrongKind(id));
        };
        for e in entries {
            let path = if at.is_empty() {
                e.name.clone()
            } else {
                format!("{at}/{}", e.name)
            };
            match e.kind {
                Kind::Tree if deep => todo.push((path, e.id)),
                Kind::File if e.name.ends_with(ext) => out.push((path, e.id)),
                _ => {}
            }
        }
    }
    out.sort();
    Ok(out)
}

/// How the tagged-text loader reads labels and references.
struct Cmds {
    label: String,
    refer: String,
    qualify: bool,
}

/// One file as the tagged-text loader reads it: where each tagged label's
/// span starts (its line), and the references between tags. A reference
/// belongs to the label seen last, so a proof's references land on the
/// statement before it; one from an untagged label, to an unknown label or
/// to its own tag is counted, not kept.
#[derive(Default)]
struct Chapter {
    starts: Vec<(String, usize)>,
    refs: Vec<(String, String)>,
    unresolved: usize,
}

fn read_chapter(stem: &str, bytes: &[u8], tags: &HashMap<String, String>, c: &Cmds) -> Chapter {
    let (lab, rf) = (format!("\\{}{{", c.label), format!("\\{}{{", c.refer));
    let qual = |n: &str| match c.qualify {
        true => format!("{stem}-{n}"),
        false => n.to_string(),
    };
    let mut ch = Chapter::default();
    let (mut current, mut seen) = (None::<String>, false);
    for i in memchr::memchr_iter(b'\\', bytes) {
        let rest = &bytes[i..];
        let (is_label, n) = if rest.starts_with(lab.as_bytes()) {
            (true, lab.len())
        } else if rest.starts_with(rf.as_bytes()) {
            (false, rf.len())
        } else {
            continue;
        };
        let Some(end) = memchr::memchr(b'}', &rest[n..]) else {
            continue;
        };
        let name = String::from_utf8_lossy(&rest[n..n + end]);
        if is_label {
            seen = true;
            current = tags.get(&qual(&name)).cloned();
            if let Some(t) = &current {
                let line = bytes[..i]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |p| p + 1);
                ch.starts.push((t.clone(), line));
            }
        } else if seen {
            let dst = tags.get(&qual(&name)).or_else(|| tags.get(name.as_ref()));
            match (&current, dst) {
                (Some(s), Some(d)) if s != d => ch.refs.push((s.clone(), d.clone())),
                _ => ch.unresolved += 1,
            }
        }
    }
    ch
}

fn read_tags<S: Store>(
    repo: &Repo<S>,
    tree: Id,
    path: &str,
) -> Result<HashMap<String, String>, Error> {
    let (_, id) = spec::at_path(repo, tree, path)?;
    let bytes = repo.read_content(&id)?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(','))
        .map(|(t, l)| (l.to_string(), t.to_string()))
        .collect())
}

/// The tagged-text loader: a node per tag whose label a file has, holding
/// the tag's span (as its own content or as a range of its file, as
/// `spans` says), with an edge to each tag it cites.
fn load_text<S: Store>(
    repo: &mut Repo<S>,
    src: &Source,
    log: &mut Log,
) -> Result<(Kind, Id), Error> {
    let tree = src.input.1;
    let tags = read_tags(repo, tree, text(src, "tags"))?;
    let cmds = Cmds {
        label: text(src, "label_cmd").into(),
        refer: text(src, "ref_cmd").into(),
        qualify: src.params["qualify"] == Value::Bool(true),
    };
    let (prefix, edge, ext) = (text(src, "nodes"), text(src, "edge"), text(src, "ext"));
    let ranges = text(src, "spans") == "range";
    let (before, t) = (store_bytes(repo), Instant::now());
    let (mut spans, mut cites) = (
        BTreeMap::<String, Target>::new(),
        BTreeMap::<String, BTreeSet<String>>::new(),
    );
    let (mut unresolved, mut span_bytes, mut verify) = (0, 0usize, 0.0);
    let mut forms = BTreeMap::<String, usize>::new();
    let chapters = files(repo, tree, ext, false)?;
    for (name, id) in &chapters {
        let bytes = repo.read_content(id)?;
        let ch = read_chapter(name.trim_end_matches(ext), &bytes, &tags, &cmds);
        for (k, (tag, start)) in ch.starts.iter().enumerate() {
            let end = ch.starts.get(k + 1).map_or(bytes.len(), |n| n.1);
            let seg = match ranges {
                true => Target::Content(Arg::Range {
                    id: *id,
                    start: *start as u64,
                    len: (end - start) as u64,
                }),
                false => {
                    let put = repo.put_content(&bytes[*start..end])?;
                    *forms.entry(format!("{:?}", put.form)).or_insert(0) += 1;
                    Target::Content(Arg::Whole(put.id))
                }
            };
            let v = Instant::now();
            assert_eq!(
                span_text(&repo.session(0), &seg)?,
                &bytes[*start..end],
                "{tag}"
            );
            verify += ms(v);
            span_bytes += end - start;
            spans.entry(tag.clone()).or_insert(seg);
        }
        for (s, d) in ch.refs {
            cites.entry(s).or_default().insert(d);
        }
        unresolved += ch.unresolved;
    }
    let spans_stored = store_bytes(repo) - before;
    let (mut nodes, mut kept, mut dropped) = (Vec::new(), 0, 0);
    for (tag, seg) in &spans {
        let mut edges = Vec::new();
        for d in cites.get(tag).into_iter().flatten() {
            match spans.contains_key(d) {
                true => edges.push(Edge {
                    to: node_key(&format!("{prefix}{d}")),
                    label: edge.into(),
                }),
                false => dropped += 1,
            }
        }
        kept += edges.len();
        nodes.push(Node {
            label: format!("{prefix}{tag}"),
            target: seg.clone(),
            edges,
        });
    }
    let mid = store_bytes(repo);
    let g = repo.put_graph(nodes)?;
    log.put("text_files", chapters.len());
    log.put("tags_in_tags_file", tags.len());
    log.put("tag_nodes", spans.len());
    log.put("cites_edges", kept);
    log.put("cites_to_tags_without_text", dropped);
    log.put("refs_unresolved", unresolved);
    log.put("span_bytes", span_bytes);
    log.put("span_stored_bytes", spans_stored);
    log.put("span_forms", json!(forms));
    log.put("text_graph_bytes", store_bytes(repo) - mid);
    log.put("text_load_ms", ms(t) - verify);
    log.put("text_verify_ms", verify);
    Ok((Kind::Graph, g))
}

/// The text a node's target holds (none for a node with no content).
fn span_text<S: Store>(s: &ReadSession<S>, t: &Target) -> Result<Vec<u8>, Error> {
    match t {
        Target::Content(Arg::Whole(id)) => s.read_content(id),
        Target::Content(Arg::Range { id, start, len }) => s.read_range(id, *start, *len),
        _ => Ok(Vec::new()),
    }
}

/// Which bytes of a Lean file are code: not in a string or a comment.
fn code_mask(b: &[u8]) -> Vec<bool> {
    let mut mask = vec![false; b.len()];
    let (mut i, mut depth, mut string) = (0, 0usize, false);
    while i < b.len() {
        let two = &b[i..(i + 2).min(b.len())];
        if string {
            match b[i] {
                b'\\' => i += 1,
                b'"' => string = false,
                _ => {}
            }
        } else if depth > 0 {
            match two {
                b"/-" => (depth, i) = (depth + 1, i + 1),
                b"-/" => (depth, i) = (depth - 1, i + 1),
                _ => {}
            }
        } else if two == b"/-" {
            (depth, i) = (1, i + 1);
        } else if two == b"--" {
            i = memchr::memchr(b'\n', &b[i..]).map_or(b.len(), |p| i + p);
            continue;
        } else if b[i] == b'"' {
            string = true;
        } else {
            mask[i] = true;
        }
        i += 1;
    }
    mask
}

/// A declaration a Lean file tags: its name as written, the tags, and its
/// span (None: tagged by `register`, made elsewhere).
struct Decl {
    name: String,
    tags: Vec<String>,
    span: Option<(usize, usize)>,
}

#[derive(Default)]
struct LeanFile {
    imports: Vec<String>,
    decls: Vec<Decl>,
}

const MODIFIERS: &[&str] = &[
    "private",
    "protected",
    "noncomputable",
    "nonrec",
    "partial",
    "unsafe",
    "public",
    "meta",
    "scoped",
    "local",
];

fn token(t: &str) -> &str {
    let end = t
        .find(|c: char| c.is_whitespace() || "()[]{}:,=".contains(c))
        .unwrap_or(t.len());
    &t[..end]
}

/// The end of the bracket opened at `open` (code bytes only), or None.
fn close(b: &[u8], mask: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0;
    for i in open..b.len() {
        match (mask[i], b[i]) {
            (true, b'[') => depth += 1,
            (true, b']') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The tags of one attribute list `[..]`, for the attribute names given.
fn attr_tags(b: &[u8], mask: &[bool], lo: usize, hi: usize, attrs: &[String]) -> Vec<String> {
    let mut items = vec![String::new()];
    for i in lo..hi {
        match (mask[i], b[i]) {
            (true, b',') => items.push(String::new()),
            (true, c) => items.last_mut().unwrap().push(c as char),
            (false, _) => {}
        }
    }
    items
        .iter()
        .filter_map(|it| {
            let mut w = it.split_whitespace();
            let (a, tag) = (w.next()?, w.next()?);
            attrs.iter().any(|x| x == a).then(|| tag.to_string())
        })
        .collect()
}

/// The declaration after `at` (past further attribute lists and
/// modifiers): its name, or None, and the end of its span, the next line
/// that starts at column 0.
fn decl_after(t: &str, b: &[u8], mask: &[bool], mut at: usize) -> (Option<String>, usize) {
    loop {
        at += t[at..].len() - t[at..].trim_start().len();
        if t[at..].starts_with("@[") {
            at = close(b, mask, at + 1).map_or(t.len(), |c| c + 1);
            continue;
        }
        let w = token(&t[at..]);
        if w.is_empty() || !MODIFIERS.contains(&w) {
            break;
        }
        at += w.len();
    }
    let kw = token(&t[at..]);
    at += kw.len();
    let rest = t[at..].trim_start();
    let name = match token(rest) {
        "" => None,
        n => Some(n.to_string()),
    };
    let line_end = t[at..].find('\n').map_or(t.len(), |p| at + p);
    let mut end = t.len();
    let mut pos = line_end + 1;
    while pos < t.len() {
        let next = t[pos..].find('\n').map_or(t.len(), |p| pos + p);
        if next > pos && !b[pos].is_ascii_whitespace() {
            end = pos;
            break;
        }
        pos = next + 1;
    }
    (name, end)
}

/// A Lean file as the lean-tags loader reads it: imports, declarations
/// tagged by `attrs` (named within their namespaces) and by `register`.
fn read_lean(t: &str, attrs: &[String], register: &str) -> LeanFile {
    let (b, mask) = (t.as_bytes(), code_mask(t.as_bytes()));
    let mut f = LeanFile::default();
    let mut pos = 0;
    while pos < t.len() {
        let end = t[pos..].find('\n').map_or(t.len(), |p| pos + p);
        if mask.get(pos) == Some(&true) {
            let line = &t[pos..end];
            let mut w = line
                .split_whitespace()
                .skip_while(|w| MODIFIERS.contains(w) || w.starts_with("@["));
            match w.next() {
                Some("import") => f.imports.extend(w.last().map(String::from)),
                Some(r) if r == register => {
                    let tag = w.next().unwrap_or_default().to_string();
                    let after = pos + line.find(&tag).map_or(line.len(), |p| p + tag.len());
                    f.decls.push(Decl {
                        name: registered_name(t, &mask, after),
                        tags: vec![tag],
                        span: None,
                    });
                }
                _ => {}
            }
        }
        pos = end + 1;
    }
    let mut ns: Vec<(usize, Vec<Option<String>>)> = Vec::new();
    track_scopes(t, &mask, &mut ns);
    for (i, _) in t.match_indices("@[").filter(|(i, _)| mask[*i]) {
        let Some(c) = close(b, &mask, i + 1) else {
            continue;
        };
        let tags = attr_tags(b, &mask, i + 2, c, attrs);
        if tags.is_empty() {
            continue;
        }
        let (name, end) = decl_after(t, b, &mask, c + 1);
        let start = t[..i].rfind('\n').map_or(0, |p| p + 1);
        let line = t[..i].matches('\n').count() + 1;
        let scope = ns
            .iter()
            .rev()
            .find(|(at, _)| *at <= i)
            .map(|s| s.1.clone())
            .unwrap_or_default();
        let name = full_name(name, &scope, line);
        f.decls.push(Decl {
            name,
            tags,
            span: Some((start, end - start)),
        });
    }
    f
}

/// The name a `register` command tags: the first code word after `from`,
/// past the command's comment string if it has one (which may span lines).
fn registered_name(t: &str, mask: &[bool], from: usize) -> String {
    let b = t.as_bytes();
    let mut i = from;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if b.get(i) == Some(&b'"') {
        i += 1;
        while i < b.len() && b[i] != b'"' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        i += 1;
    }
    (i..b.len())
        .find(|&j| mask[j] && !b[j].is_ascii_whitespace())
        .map(|j| token(&t[j..]).to_string())
        .unwrap_or_default()
}

/// The namespace stack in force from each scope line on.
fn track_scopes(t: &str, mask: &[bool], out: &mut Vec<(usize, Vec<Option<String>>)>) {
    let mut scopes: Vec<Option<String>> = Vec::new();
    let mut pos = 0;
    while pos < t.len() {
        let end = t[pos..].find('\n').map_or(t.len(), |p| pos + p);
        if mask.get(pos) == Some(&true) {
            let mut w = t[pos..end]
                .split_whitespace()
                .skip_while(|w| MODIFIERS.contains(w) || w.starts_with("@["));
            match w.next() {
                Some("namespace") => scopes.push(w.next().map(String::from)),
                Some("section") | Some("mutual") => scopes.push(None),
                Some("end") => drop(scopes.pop()),
                _ => {
                    pos = end + 1;
                    continue;
                }
            }
            out.push((pos, scopes.clone()));
        }
        pos = end + 1;
    }
}

fn full_name(name: Option<String>, scope: &[Option<String>], line: usize) -> String {
    let Some(n) = name.filter(|n| !n.starts_with('(')) else {
        return format!("#L{line}");
    };
    if let Some(root) = n.strip_prefix("_root_.") {
        return root.into();
    }
    let mut parts: Vec<&str> = scope.iter().flatten().map(String::as_str).collect();
    parts.push(&n);
    parts.join(".")
}

fn module_name(root: &str, path: &str, ext: &str) -> String {
    let m = path.trim_end_matches(ext).replace('/', ".");
    match root {
        "" => m,
        r => format!("{r}.{m}"),
    }
}

/// The joined graph as the lean-tags loader builds it.
#[derive(Default)]
struct Join {
    graph: BTreeMap<String, Node>,
    decls: BTreeMap<String, Node>,
    /// (tag node, declaration node) for each `formalizes` edge.
    backs: Vec<(String, String)>,
    missing: BTreeSet<String>,
    tagged: usize,
    registered: usize,
}

impl Join {
    /// A file's declarations as nodes: their span in file `id`, an edge to
    /// `module` and an `edge` to each tag the graph has (others counted).
    fn add(&mut self, module: &str, id: Id, decls: Vec<Decl>, prefix: &str, edge: &str) {
        for d in decls {
            let label = match d.name.starts_with('#') {
                true => format!("decl:{}{}", &module[4..], d.name),
                false => format!("decl:{}", d.name),
            };
            let node = self.decls.entry(label.clone()).or_insert_with(|| Node {
                label: label.clone(),
                target: Target::None,
                edges: Vec::new(),
            });
            match d.span {
                Some((start, len)) => {
                    let (start, len) = (start as u64, len as u64);
                    node.target = Target::Content(Arg::Range { id, start, len });
                    self.tagged += 1;
                }
                None => self.registered += 1,
            }
            node.edges.push(Edge {
                to: node_key(module),
                label: "in".into(),
            });
            for tag in d.tags {
                let tl = format!("{prefix}{tag}");
                if !self.graph.contains_key(&tl) {
                    self.missing.insert(tag);
                    continue;
                }
                node.edges.push(Edge {
                    to: node_key(&tl),
                    label: edge.into(),
                });
                self.backs.push((tl, label.clone()));
            }
        }
    }
}

fn empty(label: &str) -> Node {
    Node {
        label: label.into(),
        target: Target::None,
        edges: Vec::new(),
    }
}

/// The lean-tags loader: the graphs it needs, joined with a node per
/// module (its file) and per tagged declaration (its span), with edges
/// from a declaration to its module and its tags and back from each tag.
/// Imports from outside the corpus point at module nodes with no content.
fn load_lean<S: Store>(
    repo: &mut Repo<S>,
    src: &Source,
    needs: &BTreeMap<String, (Kind, Id)>,
    log: &mut Log,
) -> Result<(Kind, Id), Error> {
    let attrs = words(src, "attributes");
    let (register, root, ext) = (text(src, "register"), text(src, "root"), text(src, "ext"));
    let (prefix, edge, back) = (text(src, "tags"), text(src, "edge"), text(src, "back"));
    let t = Instant::now();
    let mut j = Join::default();
    for (_, id) in needs.values().filter(|(k, _)| *k == Kind::Graph) {
        let nodes = repo.graph_nodes(id)?;
        j.graph
            .extend(nodes.into_iter().map(|n| (n.label.clone(), n)));
    }
    let (mut modules, mut imports) = (0, BTreeSet::new());
    for (path, id) in files(repo, src.input.1, ext, true)? {
        let module = format!("mod:{}", module_name(root, &path, ext));
        let bytes = repo.read_content(&id)?;
        let f = read_lean(&String::from_utf8_lossy(&bytes), &attrs, register);
        let to = |m: &String| Edge {
            to: node_key(&format!("mod:{m}")),
            label: "imports".into(),
        };
        let mut node = empty(&module);
        node.target = Target::Content(Arg::Whole(id));
        node.edges = f.imports.iter().map(to).collect();
        j.graph.insert(module.clone(), node);
        imports.extend(f.imports);
        j.add(&module, id, f.decls, prefix, edge);
        modules += 1;
    }
    let outside: Vec<String> = imports
        .iter()
        .map(|m| format!("mod:{m}"))
        .filter(|m| !j.graph.contains_key(m))
        .collect();
    for m in &outside {
        j.graph.insert(m.clone(), empty(m));
    }
    let formalized: BTreeSet<&String> = j.backs.iter().map(|(t, _)| t).collect();
    log.put("lean_files", modules);
    log.put("decls_tagged_here", j.tagged);
    log.put("tags_registered_elsewhere", j.registered);
    log.put("decl_nodes", j.decls.len());
    log.put("formalizes_edges", j.backs.len());
    log.put("tags_formalized", formalized.len());
    log.put("lean_tags_missing_from_text", j.missing.len());
    let sample: Vec<&String> = j.missing.iter().take(8).collect();
    log.put("lean_tags_missing_sample", json!(sample));
    log.put("modules_outside", outside.len());
    for (tl, dl) in std::mem::take(&mut j.backs) {
        let to = node_key(&dl);
        let label = back.into();
        j.graph.get_mut(&tl).unwrap().edges.push(Edge { to, label });
    }
    j.graph.append(&mut j.decls);
    let mid = store_bytes(repo);
    let g = repo.put_graph(j.graph.into_values().collect())?;
    log.put("joined_graph_bytes", store_bytes(repo) - mid);
    log.put("lean_load_ms", ms(t));
    Ok((Kind::Graph, g))
}

/// zstd 3 with a dictionary trained on `files` (distinct contents),
/// dictionary included: the bench's baseline (examples/bench.rs).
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

/// One build of the spec at `root` onto `into`.
struct Built {
    text_tree: Id,
    text: Id,
    joined: Id,
}

fn build(
    repo: &mut Repo<MemStore>,
    spec_text: &str,
    root: &Path,
    into: &str,
) -> Result<Built, Error> {
    let (s0, base) = (store_bytes(repo), HEAP.load(Relaxed));
    PEAK.store(base, Relaxed);
    let t = Instant::now();
    let lock = spec::lock_with(
        repo,
        spec_text,
        Origin::Disk(root.into()),
        &[],
        LOADERS,
        &mut Local,
    )?;
    let mut log = Log::default();
    log.put("build", into);
    log.put("lock_ms", ms(t));
    let s1 = store_bytes(repo);
    log.put("inputs_stored_bytes", s1 - s0);
    let mut plain: BTreeMap<Id, Vec<u8>> = BTreeMap::new();
    for src in lock.sources.values() {
        for (_, id) in files(repo, src.input.1, "", true)? {
            plain.insert(id, repo.read_content(&id)?);
        }
    }
    log.put(
        "inputs_plain_bytes",
        plain.values().map(Vec::len).sum::<usize>(),
    );
    log.put(
        "inputs_zstd_dict_bytes",
        with_dict(&plain.values().collect::<Vec<_>>()),
    );
    drop(plain);
    let t = Instant::now();
    let c = lock.lower(repo, into, "E541", |repo, _, src, needs| {
        match src.loader.as_str() {
            "tagged-text" => load_text(repo, src, &mut log),
            "lean-tags" => load_lean(repo, src, needs, &mut log),
            l => Err(Error::Spec(format!("no loader {l}"))),
        }
    })?;
    log.put("lower_ms", ms(t));
    log.put("lowered_stored_bytes", store_bytes(repo) - s1);
    log.put("peak_heap_mb", (PEAK.load(Relaxed) - base) as f64 / 1e6);
    let Object::Commit(commit) = repo.get(&c)? else {
        return Err(Error::WrongKind(c));
    };
    let by = |loader: &str| lock.sources.values().find(|s| s.loader == loader).unwrap();
    let at = |loader: &str| spec::at_path(repo, commit.tree, by(loader).at.as_deref().unwrap());
    let built = Built {
        text_tree: by("tagged-text").input.1,
        text: at("tagged-text")?.1,
        joined: at("lean-tags")?.1,
    };
    println!("{}", json!(log.out));
    Ok(built)
}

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
    let before = rest
        .first()
        .map(|b| build(&mut repo, &spec_text, Path::new(b), "e541-before").unwrap());
    let now = build(&mut repo, &spec_text, Path::new(root), "e541").unwrap();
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
