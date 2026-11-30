//! Shared by E541 (`e541_stacks_graph.rs`) and E543 (`e543_stacks_search.rs`):
//! the two loaders a build spec names for the Stacks Project's text and a
//! Lean library tagged with Stacks tags, the spec's build, and a heap
//! counter. Nothing here is downloaded or written to disk.

#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use ikam_kernel::spec::{self, Key, Loader, Local, Origin, Source, Ty, Value};
use ikam_kernel::{
    Arg, Edge, Error, Id, Kind, MemStore, Node, Object, ReadSession, Repo, Store, Target, node_key,
};
use serde_json::json;

pub struct Counting;
pub static HEAP: AtomicUsize = AtomicUsize::new(0);
pub static PEAK: AtomicUsize = AtomicUsize::new(0);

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
pub static GLOBAL: Counting = Counting;

pub const fn key(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    key_since(name, ty, default, doc, "E541")
}

pub const fn key_since(
    name: &'static str,
    ty: Ty,
    default: &'static str,
    doc: &'static str,
    since: &'static str,
) -> Key {
    Key {
        name,
        ty,
        default,
        doc,
        since,
    }
}

/// The two loaders a spec's `as` may name. Every word either reads is a
/// key, so another tagged text or another attribute needs a spec, not code.
pub const LOADERS: &[Loader] = &[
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
            key_since(
                "decls",
                Ty::Word(&["tagged", "all"]),
                "tagged",
                "a node for each tagged declaration, or for every declaration",
                "E543",
            ),
            key_since(
                "docs",
                Ty::Bool,
                "false",
                "a declaration's span starts at its doc comment",
                "E543",
            ),
        ],
    },
];

pub fn text<'a>(src: &'a Source, k: &str) -> &'a str {
    match &src.params[k] {
        Value::Str(s) | Value::Word(s) => s,
        v => panic!("{k}: {v}"),
    }
}

pub fn words(src: &Source, k: &str) -> Vec<String> {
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

pub fn store_bytes<S: Store>(r: &Repo<S>) -> usize {
    let s = r.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.stored_len(i).unwrap())
        .sum()
}

pub fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// What a load found and cost, beyond the graph it made.
#[derive(Default)]
pub struct Log {
    pub out: BTreeMap<&'static str, serde_json::Value>,
}

impl Log {
    pub fn put(&mut self, k: &'static str, v: impl Into<serde_json::Value>) {
        self.out.insert(k, v.into());
    }
}

/// The files of `tree` whose names end in `ext`, by path, `deep` into
/// folders or at the top only.
pub fn files<S: Store>(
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
pub struct Cmds {
    pub label: String,
    pub refer: String,
    pub qualify: bool,
}

/// One file as the tagged-text loader reads it: where each tagged label's
/// span starts (its line), and the references between tags. A reference
/// belongs to the label seen last, so a proof's references land on the
/// statement before it; one from an untagged label, to an unknown label or
/// to its own tag is counted, not kept.
#[derive(Default)]
pub struct Chapter {
    pub starts: Vec<(String, usize)>,
    pub refs: Vec<(String, String)>,
    pub unresolved: usize,
}

pub fn read_chapter(stem: &str, bytes: &[u8], tags: &HashMap<String, String>, c: &Cmds) -> Chapter {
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

pub fn read_tags<S: Store>(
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
pub fn load_text<S: Store>(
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
pub fn span_text<S: Store>(s: &ReadSession<S>, t: &Target) -> Result<Vec<u8>, Error> {
    match t {
        Target::Content(Arg::Whole(id)) => s.read_content(id),
        Target::Content(Arg::Range { id, start, len }) => s.read_range(id, *start, *len),
        _ => Ok(Vec::new()),
    }
}

/// Which bytes of a Lean file are code: not in a string or a comment.
pub fn code_mask(b: &[u8]) -> Vec<bool> {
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
pub struct Decl {
    pub name: String,
    pub tags: Vec<String>,
    pub span: Option<(usize, usize)>,
}

#[derive(Default)]
pub struct LeanFile {
    pub imports: Vec<String>,
    pub decls: Vec<Decl>,
}

pub const MODIFIERS: &[&str] = &[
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

pub fn token(t: &str) -> &str {
    let end = t
        .find(|c: char| c.is_whitespace() || "()[]{}:,=".contains(c))
        .unwrap_or(t.len());
    &t[..end]
}

/// The end of the bracket opened at `open` (code bytes only), or None.
pub fn close(b: &[u8], mask: &[bool], open: usize) -> Option<usize> {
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
pub fn attr_tags(b: &[u8], mask: &[bool], lo: usize, hi: usize, attrs: &[String]) -> Vec<String> {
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
pub fn decl_after(t: &str, b: &[u8], mask: &[bool], mut at: usize) -> (Option<String>, usize) {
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

/// Which declarations the lean-tags loader keeps, and where their spans
/// start (E543's keys `decls` and `docs`).
#[derive(Clone, Copy, Default)]
pub struct Read {
    pub all: bool,
    pub docs: bool,
}

/// A Lean file as the lean-tags loader reads it: imports, declarations
/// tagged by `attrs` (named within their namespaces) or, with `read.all`,
/// every declaration, and those tagged by `register`.
pub fn read_lean(t: &str, attrs: &[String], register: &str, read: Read) -> LeanFile {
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
    let scope_at = |i: usize| {
        ns.iter()
            .rev()
            .find(|(at, _)| *at <= i)
            .map(|s| s.1.clone())
            .unwrap_or_default()
    };
    if read.all {
        every_decl(t, b, &mask, attrs, read.docs, &scope_at, &mut f);
        return f;
    }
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
        let start = match read.docs {
            true => doc_start(t, start),
            false => start,
        };
        let line = t[..i].matches('\n').count() + 1;
        let name = full_name(name, &scope_at(i), line);
        f.decls.push(Decl {
            name,
            tags,
            span: Some((start, end - start)),
        });
    }
    f
}

/// The keywords that start a declaration, for `decls: all`.
pub const KEYWORDS: &[&str] = &[
    "theorem",
    "lemma",
    "def",
    "abbrev",
    "instance",
    "structure",
    "class",
    "inductive",
    "opaque",
    "axiom",
    "irreducible_def",
];

/// Every declaration of a file: a head is a column-0 code line from which
/// attribute lists and modifiers lead to a keyword. Its tags are those its
/// attribute lists carry; its span runs to the next column-0 line after
/// the keyword's line, from its doc comment when `docs` says so.
fn every_decl(
    t: &str,
    b: &[u8],
    mask: &[bool],
    attrs: &[String],
    docs: bool,
    scope_at: &dyn Fn(usize) -> Vec<Option<String>>,
    f: &mut LeanFile,
) {
    let (mut pos, mut skip) = (0, 0);
    while pos < t.len() {
        let end = t[pos..].find('\n').map_or(t.len(), |p| pos + p);
        let head = pos >= skip && mask.get(pos) == Some(&true) && !b[pos].is_ascii_whitespace();
        if let Some((kw, name, tags)) = head.then(|| head_at(t, b, mask, pos, attrs)).flatten() {
            let (name, span_end) = (name, decl_after(t, b, mask, kw).1);
            let start = match docs {
                true => doc_start(t, pos),
                false => pos,
            };
            let line = t[..pos].matches('\n').count() + 1;
            f.decls.push(Decl {
                name: full_name(name, &scope_at(pos), line),
                tags,
                span: Some((start, span_end - start)),
            });
            skip = t[kw..].find('\n').map_or(t.len(), |p| kw + p);
        }
        pos = end + 1;
    }
}

/// From `pos`, past attribute lists (their tags kept) and modifiers, to a
/// declaration keyword: where it is, the name after it and the tags.
fn head_at(
    t: &str,
    b: &[u8],
    mask: &[bool],
    mut at: usize,
    attrs: &[String],
) -> Option<(usize, Option<String>, Vec<String>)> {
    let mut tags = Vec::new();
    loop {
        at += t[at..].len() - t[at..].trim_start().len();
        if t[at..].starts_with("@[") {
            let c = close(b, mask, at + 1)?;
            tags.extend(attr_tags(b, mask, at + 2, c, attrs));
            at = c + 1;
            continue;
        }
        let w = token(&t[at..]);
        if w.is_empty() || !MODIFIERS.contains(&w) {
            break;
        }
        at += w.len();
    }
    let kw = token(&t[at..]);
    if !KEYWORDS.contains(&kw) {
        return None;
    }
    let name = match token(t[at + kw.len()..].trim_start()) {
        "" => None,
        n => Some(n.to_string()),
    };
    Some((at, name, tags))
}

/// The start of the line where the doc comment `/-- .. -/` right before
/// `pos` begins (`pos` if there is none).
fn doc_start(t: &str, pos: usize) -> usize {
    let before = t[..pos].trim_end();
    let Some(body) = before.strip_suffix("-/") else {
        return pos;
    };
    match body.rfind("/--") {
        Some(s) if !body[s + 3..].contains("-/") => t[..s].rfind('\n').map_or(0, |p| p + 1),
        _ => pos,
    }
}

/// The name a `register` command tags: the first code word after `from`,
/// past the command's comment string if it has one (which may span lines).
pub fn registered_name(t: &str, mask: &[bool], from: usize) -> String {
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
pub fn track_scopes(t: &str, mask: &[bool], out: &mut Vec<(usize, Vec<Option<String>>)>) {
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

pub fn full_name(name: Option<String>, scope: &[Option<String>], line: usize) -> String {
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

pub fn module_name(root: &str, path: &str, ext: &str) -> String {
    let m = path.trim_end_matches(ext).replace('/', ".");
    match root {
        "" => m,
        r => format!("{r}.{m}"),
    }
}

/// The joined graph as the lean-tags loader builds it.
#[derive(Default)]
pub struct Join {
    pub graph: BTreeMap<String, Node>,
    pub decls: BTreeMap<String, Node>,
    /// Declarations with a span, tagged or not.
    pub with_text: usize,
    /// (tag node, declaration node) for each `formalizes` edge.
    pub backs: Vec<(String, String)>,
    pub missing: BTreeSet<String>,
    pub tagged: usize,
    pub registered: usize,
}

impl Join {
    /// A file's declarations as nodes: their span in file `id`, an edge to
    /// `module` and an `edge` to each tag the graph has (others counted).
    pub fn add(&mut self, module: &str, id: Id, decls: Vec<Decl>, prefix: &str, edge: &str) {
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
                    self.with_text += 1;
                    self.tagged += usize::from(!d.tags.is_empty());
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

pub fn empty(label: &str) -> Node {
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
pub fn load_lean<S: Store>(
    repo: &mut Repo<S>,
    src: &Source,
    needs: &BTreeMap<String, (Kind, Id)>,
    log: &mut Log,
) -> Result<(Kind, Id), Error> {
    let attrs = words(src, "attributes");
    let (register, root, ext) = (text(src, "register"), text(src, "root"), text(src, "ext"));
    let read = Read {
        all: text(src, "decls") == "all",
        docs: src.params["docs"] == Value::Bool(true),
    };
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
        let f = read_lean(&String::from_utf8_lossy(&bytes), &attrs, register, read);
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
    if read.all {
        log.put("decl_nodes_with_text", j.with_text);
    }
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
pub fn with_dict(files: &[&Vec<u8>]) -> usize {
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
pub struct Built {
    pub text_tree: Id,
    pub text: Id,
    pub joined: Id,
    /// Every key of the lock with its value, defaults filled.
    pub params: BTreeMap<String, Value>,
}

pub fn build(
    repo: &mut Repo<MemStore>,
    spec_text: &str,
    root: &Path,
    into: &str,
    message: &str,
    keys: &[Key],
) -> Result<Built, Error> {
    let (s0, base) = (store_bytes(repo), HEAP.load(Relaxed));
    PEAK.store(base, Relaxed);
    let t = Instant::now();
    let lock = spec::lock_with(
        repo,
        spec_text,
        Origin::Disk(root.into()),
        keys,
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
    let c = lock.lower(repo, into, message, |repo, _, src, needs| {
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
        params: spec::Spec::parse(&lock.text)?.entries,
    };
    println!("{}", json!(log.out));
    Ok(built)
}
