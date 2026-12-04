//! E616-E617: the studio's graph editor on the server, made to stay quick
//! on a graph of any size (off with the studio; `ikam live --studio`).
//!
//! - A graph opened in the editor is held as an [`Index`]: its nodes by
//!   label, by edge key and by who reads them. When the graph changes, the
//!   index is patched with what changed (`graph_diff`, which skips the
//!   chunks the two versions share), not built again.
//! - `GET view` answers a diagram, not the graph: labels are cut into
//!   groups where the graph's kind says (`/`, a chain's `_`), a group too
//!   wide for one screen into ranges of labels, and a group or a range is
//!   one box until it is opened. Edges between boxes are counted. Nodes
//!   the client pins (a search's hits, a selection) are shown on their own
//!   wherever they sit. So what is sent stays near what a screen shows,
//!   whatever the graph's size.
//! - `GET node` is one node in full: its fragment, edges, readers and
//!   lens; `GET find` finds labels; `GET changes` lists what changed since
//!   a commit, a version or the last commit.
//! - `POST batch` applies a list of edits (set, rename, connect, remove
//!   and more) at once, against the version the client last saw: an edit
//!   to a node changed since is refused with the nodes in conflict, any
//!   other goes on the current graph. It answers the edits that undo it.
//!   A chain is drawn again and placed, a net must still read as one, as
//!   the graph's kind in the studio spec says (`studiospec.rs`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use ikam_kernel::{Arg, Edge, Edit, Id, Kind, Node, Object, Target, node_key};

use crate::http::{Request, Response};
use crate::json::{self as jsonfmt, Json};
use crate::live::{Live, norm};
use crate::studio::{obj, s};
use crate::studiospec::{Fragment, GraphKind, Part, Registry};

/// Most bytes of a fragment `node` sends.
const MAX_TEXT: usize = 256 * 1024;
/// Graphs held at once.
const HELD: usize = 4;
/// Most edits in one batch.
const MAX_OPS: usize = 10_000;

/// Graphs held for the editor and the studio spec, each with what it was
/// made from, so it is used again while that is unchanged.
#[derive(Default)]
pub struct Cache {
    graphs: Vec<(String, Arc<Index>)>,
    spec: Option<(Option<Id>, Arc<Registry>)>,
    /// E623: each graph's last run, by path, so the next runs only what
    /// changed.
    pub flows: Vec<(String, crate::flow::Memo)>,
}

/// One graph's nodes by label (in order), by edge key and by reader.
#[derive(Clone)]
pub struct Index {
    pub root: Id,
    order: BTreeMap<String, u32>,
    slots: Vec<Option<Node>>,
    free: Vec<u32>,
    keys: HashMap<[u8; 8], u32>,
    readers: HashMap<[u8; 8], Vec<u32>>,
    edges: usize,
    parts: Held,
}

/// The kinds the parts were found with, and the parts.
type Found = (Vec<GraphKind>, Arc<Vec<Part>>);

/// E620: an index's parts, with the kinds they were found by; worked out
/// when first asked for, and again after the graph changes.
#[derive(Default)]
struct Held(Mutex<Option<Found>>);

impl Clone for Held {
    fn clone(&self) -> Held {
        Held::default()
    }
}

impl Index {
    fn new(root: Id, nodes: Vec<Node>) -> Index {
        let mut ix = Index {
            root,
            order: BTreeMap::new(),
            slots: Vec::with_capacity(nodes.len()),
            free: Vec::new(),
            keys: HashMap::with_capacity(nodes.len()),
            readers: HashMap::new(),
            edges: 0,
            parts: Held::default(),
        };
        for n in nodes {
            ix.insert(n);
        }
        ix
    }

    fn insert(&mut self, n: Node) {
        self.remove(&n.label.clone());
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            (self.slots.len() - 1) as u32
        });
        for e in &n.edges {
            self.readers.entry(e.to).or_default().push(slot);
        }
        self.edges += n.edges.len();
        self.keys.insert(node_key(&n.label), slot);
        self.order.insert(n.label.clone(), slot);
        self.slots[slot as usize] = Some(n);
    }

    fn remove(&mut self, label: &str) -> Option<Node> {
        let slot = self.order.remove(label)?;
        let n = self.slots[slot as usize].take()?;
        self.keys.remove(&node_key(label));
        for e in &n.edges {
            if let Some(v) = self.readers.get_mut(&e.to) {
                if let Some(p) = v.iter().position(|x| *x == slot) {
                    v.swap_remove(p);
                }
                if v.is_empty() {
                    self.readers.remove(&e.to);
                }
            }
        }
        self.edges -= n.edges.len();
        self.free.push(slot);
        Some(n)
    }

    fn patch(&mut self, root: Id, changes: Changes) {
        for (label, _, after) in changes {
            self.remove(&label);
            if let Some(n) = after {
                self.insert(n);
            }
        }
        self.root = root;
        self.parts = Held::default();
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn get(&self, label: &str) -> Option<&Node> {
        let slot = *self.order.get(label)?;
        self.slots[slot as usize].as_ref()
    }

    fn at(&self, slot: u32) -> &Node {
        self.slots[slot as usize].as_ref().expect("a live slot")
    }

    /// The label an edge key names, if a node here has it.
    pub fn label_of(&self, key: &[u8; 8]) -> Option<&str> {
        self.keys.get(key).map(|s| self.at(*s).label.as_str())
    }

    /// Who reads `label`: each reader's label and the edge's label.
    pub fn readers(&self, label: &str) -> Vec<(&str, &str)> {
        let key = node_key(label);
        let mut slots: Vec<u32> = self.readers.get(&key).cloned().unwrap_or_default();
        slots.sort_unstable();
        slots.dedup();
        let mut out = Vec::new();
        for slot in slots {
            let n = self.at(slot);
            for e in n.edges.iter().filter(|e| e.to == key) {
                out.push((n.label.as_str(), e.label.as_str()));
            }
        }
        out.sort();
        out
    }

    pub fn labels(&self) -> impl Iterator<Item = &str> + Clone {
        self.order.keys().map(String::as_str)
    }

    /// E620: the graph's parts, by the kinds `reg` names.
    pub fn parts(&self, reg: &Registry) -> Arc<Vec<Part>> {
        let mut held = self.parts.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((kinds, p)) = held.as_ref()
            && *kinds == reg.kinds
        {
            return p.clone();
        }
        let labels: Vec<&str> = self.labels().collect();
        let p = Arc::new(reg.parts(&labels));
        *held = Some((reg.kinds.clone(), p.clone()));
        p
    }
}

/// E620: the part `label` is in, if any (parts are folders, sorted, and
/// none is inside another).
pub fn part_of<'p>(parts: &'p [Part], label: &str) -> Option<&'p Part> {
    let i = parts.partition_point(|p| p.prefix.as_str() <= label);
    parts[..i]
        .last()
        .filter(|p| label.starts_with(p.prefix.as_str()))
}

/// E620: what `label` is read as: its part's kind and the length of the
/// part's folder, or the kind for what no part holds.
pub fn read_as<'r>(reg: &'r Registry, parts: &[Part], label: &str) -> (&'r GraphKind, usize) {
    match part_of(parts, label) {
        Some(p) => (&reg.kinds[p.kind], p.prefix.len()),
        None => (reg.fallback(), 0),
    }
}

/// E620: the graph as a batch leaves it: the index with its edits over it.
struct Over<'a> {
    ix: &'a Index,
    edits: &'a BTreeMap<String, Option<Node>>,
    keys: HashMap<[u8; 8], &'a str>,
}

impl<'a> Over<'a> {
    fn new(ix: &'a Index, edits: &'a BTreeMap<String, Option<Node>>) -> Over<'a> {
        let keys = edits
            .iter()
            .filter(|(_, n)| n.is_some())
            .map(|(k, _)| (node_key(k), k.as_str()))
            .collect();
        Over { ix, edits, keys }
    }

    fn get(&self, label: &str) -> Option<&'a Node> {
        match self.edits.get(label) {
            Some(n) => n.as_ref(),
            None => self.ix.get(label),
        }
    }

    fn label_of(&self, key: &[u8; 8]) -> Option<&'a str> {
        if let Some(l) = self.keys.get(key) {
            return Some(l);
        }
        let l = self.ix.label_of(key)?;
        (!self.edits.contains_key(l)).then_some(l)
    }

    /// The nodes under `prefix`, in label order.
    fn under(&self, prefix: &str) -> Vec<&'a Node> {
        let ix = self.ix;
        let mut out: Vec<&Node> = ix
            .order
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(l, _)| l.starts_with(prefix))
            .filter(|(l, _)| !self.edits.contains_key(l.as_str()))
            .map(|(_, slot)| ix.at(*slot))
            .collect();
        out.extend(
            self.edits
                .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
                .take_while(|(l, _)| l.starts_with(prefix))
                .filter_map(|(_, n)| n.as_ref()),
        );
        out.sort_by(|a, b| a.label.cmp(&b.label));
        out
    }

    /// Every label, in order.
    fn labels(&self) -> Vec<&'a str> {
        let mut out: Vec<&str> = self
            .ix
            .labels()
            .filter(|l| !self.edits.contains_key(*l))
            .collect();
        out.extend(
            self.edits
                .iter()
                .filter(|(_, n)| n.is_some())
                .map(|(k, _)| k.as_str()),
        );
        out.sort_unstable();
        out
    }
}

/// E620: the nodes of the part at `prefix` as a graph of their own: the
/// folder taken off each label and off what each edge names. With `draw`,
/// an input from outside the part is a source of its own (`src/^LABEL`)
/// holding that node's whole fragment, so the part draws by itself.
/// E621: only the edges `kind` owns are kept; free semantic links are
/// not the check's to read.
fn part_nodes(g: &Over, prefix: &str, kind: &GraphKind, draw: bool) -> Result<Vec<Node>, String> {
    let mut out: BTreeMap<String, Node> = BTreeMap::new();
    let mut outside: BTreeMap<String, Node> = BTreeMap::new();
    for n in g.under(prefix) {
        let mut m = n.clone();
        m.label = n.label[prefix.len()..].to_string();
        m.edges.retain(|e| kind.owns(&e.label));
        for e in &mut m.edges {
            let Some(t) = g.label_of(&e.to) else { continue };
            if let Some(rel) = t.strip_prefix(prefix) {
                e.to = node_key(rel);
            } else if draw {
                let src = format!("{}^{t}", ikam_kernel::artifacts::SRC);
                if !outside.contains_key(&src) {
                    let x = g.get(t).ok_or_else(|| format!("{t}: no such node"))?;
                    if !matches!(x.target, Target::Content(Arg::Whole(_))) {
                        return Err(format!(
                            "{} reads {t}, which is not one whole fragment",
                            n.label
                        ));
                    }
                    outside.insert(
                        src.clone(),
                        Node {
                            label: src.clone(),
                            target: x.target.clone(),
                            edges: Vec::new(),
                        },
                    );
                }
                e.to = node_key(&src);
            }
        }
        out.insert(m.label.clone(), m);
    }
    for (label, n) in outside {
        out.entry(label).or_insert(n);
    }
    Ok(out.into_values().collect())
}

/// E623: the part at `prefix` of the graph `ix` as a graph of its own,
/// as `part_nodes` makes it.
pub fn part_graph(
    ix: &Index,
    prefix: &str,
    kind: &GraphKind,
    draw: bool,
) -> Result<Vec<Node>, String> {
    part_nodes(&Over::new(ix, &BTreeMap::new()), prefix, kind, draw)
}

/// E621: whether a node of the graph has an edge `kind` does not own.
fn has_free(ix: &Index, kind: &GraphKind) -> bool {
    !kind.own.is_empty()
        && ix
            .slots
            .iter()
            .flatten()
            .any(|n| n.edges.iter().any(|e| !kind.owns(&e.label)))
}

/// The index of the graph `root` held at `path`: the one held, patched by
/// what changed since, or a new one.
pub fn index(l: &mut Live, path: &str, root: Id) -> Result<Arc<Index>, String> {
    let held = &mut l.studio_cache.graphs;
    if let Some(p) = held.iter().position(|(k, _)| k == path) {
        let (k, ix) = held.remove(p);
        if ix.root == root {
            held.insert(0, (k, ix.clone()));
            return Ok(ix);
        }
        let mut ix = Arc::try_unwrap(ix).unwrap_or_else(|a| (*a).clone());
        let changes = diff(l, &ix.root, &root)?;
        ix.patch(root, changes);
        let ix = Arc::new(ix);
        l.studio_cache.graphs.insert(0, (k, ix.clone()));
        return Ok(ix);
    }
    let nodes = l.repo.graph_nodes(&root).map_err(|e| e.to_string())?;
    let ix = Arc::new(Index::new(root, nodes));
    let held = &mut l.studio_cache.graphs;
    held.insert(0, (path.to_string(), ix.clone()));
    held.truncate(HELD);
    Ok(ix)
}

/// Each label added, changed or removed, with the node before and after.
type Changes = Vec<(String, Option<Node>, Option<Node>)>;

/// What changed between two graphs, skipping the chunks they share (E249).
fn diff(l: &Live, a: &Id, b: &Id) -> Result<Changes, String> {
    let (d, _) = l
        .repo
        .graph_diff_counted(a, b, true)
        .map_err(|e| e.to_string())?;
    Ok(d)
}

/// The studio spec, read again only when the project's file changes.
pub fn registry(l: &mut Live) -> Result<Arc<Registry>, String> {
    let at = match l.stat(&norm(&l.studio_spec.clone()))? {
        Some((Kind::File, id)) => Some(id),
        _ => None,
    };
    if let Some((id, r)) = &l.studio_cache.spec
        && *id == at
    {
        return Ok(r.clone());
    }
    let r = Arc::new(crate::studiospec::load(l)?);
    l.studio_cache.spec = Some((at, r.clone()));
    Ok(r)
}

/// `/api/studio/{view,node,find,changes}` and `POST /api/studio/batch`.
pub fn api(l: &mut Live, name: &str, req: &Request) -> Response {
    if req.method == "POST" && req.header("x-ikam").is_none() {
        return Response::text(403, "missing X-Ikam header");
    }
    let r = registry(l)
        .map_err(|e| (400, e))
        .and_then(|reg| match name {
            "view" => view(l, &reg, req),
            "node" => node(l, &reg, req),
            "find" => find(l, req),
            "changes" => changes(l, req),
            "decompose" => decompose(l, &reg, req),
            "flow" => crate::flow::api(l, &reg, req),
            _ => batch(l, &reg, &req.body),
        });
    match r {
        Ok(j) => Response::new(200).body("application/json", j.encode()),
        Err((code, e)) => Response::text(code, e),
    }
}

pub type Answer = Result<Json, (u16, String)>;

fn not_found(e: String) -> (u16, String) {
    (404, e)
}

/// The graph a call reads: `path` in the tree, or (read only) `root`, a
/// graph's id, such as a node's target that is a graph.
pub fn graph_of(l: &mut Live, req: &Request) -> Result<(String, Id), (u16, String)> {
    if let Some(hex) = req.param("root").filter(|r| !r.is_empty()) {
        let id = hex
            .parse::<Id>()
            .map_err(|_| (400, format!("{hex}: not an id")))?;
        return match l.repo.get(&id) {
            Ok(Object::Graph(_)) => Ok((format!("@{hex}"), id)),
            _ => Err((404, format!("{hex}: no graph"))),
        };
    }
    let path = norm(&req.param("path").unwrap_or_default());
    match l.stat(&path).map_err(not_found)? {
        Some((Kind::Graph, root)) => Ok((path, root)),
        _ => Err((404, format!("{path}: no graph there"))),
    }
}

fn num(n: usize) -> Json {
    Json::Num(n as f64)
}

fn list_param(req: &Request, key: &str) -> Result<HashSet<String>, (u16, String)> {
    let Some(text) = req.param(key).filter(|t| !t.is_empty()) else {
        return Ok(HashSet::new());
    };
    let j = jsonfmt::parse(&text).map_err(|e| (400, format!("{key}: {e}")))?;
    Ok(j.as_arr()
        .iter()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect())
}

/// A box of the diagram: a node, or a group or range of nodes.
struct Item {
    id: String,
    kind: &'static str,
    name: String,
    first: String,
    last: String,
    n: usize,
    slot: Option<u32>,
    inner: usize,
}

/// One child of a group: a node, or the labels that share its next part.
struct Kid<'a> {
    key: &'a str,
    first: &'a str,
    last: &'a str,
    n: usize,
    slot: u32,
}

/// The children of the group `prefix` among the labels `lo..=hi`.
fn kids<'a>(ix: &'a Index, prefix: &str, lo: &str, hi: &str, split: &[String]) -> Vec<Kid<'a>> {
    let mut out: Vec<Kid> = Vec::new();
    let range = ix
        .order
        .range::<str, _>((Bound::Included(lo), Bound::Included(hi)));
    for (label, slot) in range {
        let rest = &label[prefix.len()..];
        let cut = split
            .iter()
            .filter(|s| !s.is_empty())
            .filter_map(|s| rest.find(s.as_str()).map(|i| i + s.len()))
            .filter(|&i| i < rest.len())
            .min();
        let key = match cut {
            Some(i) => &label[..prefix.len() + i],
            None => label.as_str(),
        };
        match out.last_mut() {
            Some(k) if k.key == key || (cut.is_none() && label.starts_with(k.key) && k.n > 1) => {
                k.last = label;
                k.n += 1;
            }
            _ => out.push(Kid {
                key,
                first: label,
                last: label,
                n: 1,
                slot: *slot,
            }),
        }
    }
    out
}

/// The shared start of two labels, cut at a character boundary.
fn common(a: &str, b: &str) -> String {
    let mut n = 0;
    for ((i, x), y) in a.char_indices().zip(b.chars()) {
        if x != y {
            break;
        }
        n = i + x.len_utf8();
    }
    a[..n].to_string()
}

/// The walk that cuts the graph into the boxes of a diagram.
struct Walk<'a> {
    ix: &'a Index,
    reg: &'a Registry,
    parts: &'a [Part],
    open: &'a HashSet<String>,
    shut: &'a HashSet<String>,
    auto: bool,
    pin: &'a HashSet<String>,
    fan: usize,
    cap: usize,
    items: Vec<Item>,
    item_of: Vec<u32>,
    cut: bool,
}

impl Walk<'_> {
    fn node(&mut self, slot: u32) {
        let label = self.ix.at(slot).label.clone();
        self.item_of[slot as usize] = self.items.len() as u32;
        self.items.push(Item {
            id: format!("n:{label}"),
            kind: "node",
            name: label.clone(),
            first: label.clone(),
            last: label,
            n: 1,
            slot: Some(slot),
            inner: 0,
        });
    }

    fn shut(&mut self, id: String, kind: &'static str, name: String, first: &str, last: &str) {
        let i = self.items.len() as u32;
        let mut n = 0;
        let mut pinned = Vec::new();
        let range = self
            .ix
            .order
            .range::<str, _>((Bound::Included(first), Bound::Included(last)));
        for (label, slot) in range {
            n += 1;
            self.item_of[*slot as usize] = i;
            if self.pin.contains(label) {
                pinned.push(*slot);
            }
        }
        self.items.push(Item {
            id,
            kind,
            name,
            first: first.to_string(),
            last: last.to_string(),
            n,
            slot: None,
            inner: 0,
        });
        for slot in pinned {
            self.node(slot);
        }
    }

    fn opens(&mut self, id: &str) -> bool {
        let open = self.open.contains(id) || (self.auto && !self.shut.contains(id));
        if open && self.items.len() >= self.cap {
            self.cut = true;
            return false;
        }
        open
    }

    /// Whether a group opened by id lies inside these children, so the
    /// range around it opens too and a caller needs no range ids.
    fn holds_open(&mut self, chunk: &[Kid]) -> bool {
        let inside = self.open.iter().any(|id| {
            id.strip_prefix("g:")
                .is_some_and(|g| chunk.iter().any(|k| k.n > 1 && g.starts_with(k.key)))
        });
        inside && self.opens_any()
    }

    fn opens_any(&mut self) -> bool {
        if self.items.len() >= self.cap {
            self.cut = true;
            return false;
        }
        true
    }

    fn group(&mut self, prefix: &str, first: &str, last: &str) {
        let ix = self.ix;
        // E620: a group is cut as the part it is in says.
        let split = &read_as(self.reg, self.parts, prefix).0.split;
        let kids = kids(ix, prefix, first, last, split);
        if kids.len() > self.fan {
            for chunk in kids.chunks(kids.len().div_ceil(self.fan)) {
                let (f, la) = (chunk[0].first, chunk[chunk.len() - 1].last);
                let id = format!("b:{f}\u{1}{la}");
                if self.opens(&id) || self.holds_open(chunk) {
                    self.group(prefix, f, la);
                } else {
                    let name = format!("{}…", common(f, la));
                    self.shut(id, "range", name, f, la);
                }
            }
            return;
        }
        for k in kids {
            if k.n == 1 {
                self.node(k.slot);
                continue;
            }
            let id = format!("g:{}", k.key);
            if self.opens(&id) {
                self.group(k.key, k.first, k.last);
            } else {
                self.shut(id, "group", k.key.to_string(), k.first, k.last);
            }
        }
    }
}

/// What a node points at, as JSON: its kind and id, and a range's place.
fn target_json(t: &Target) -> Json {
    let (kind, id, range) = match t {
        Target::None => ("none", None, None),
        Target::Content(Arg::Whole(id)) => ("content", Some(*id), None),
        Target::Content(Arg::Range { id, start, len }) => {
            ("range", Some(*id), Some((*start, *len)))
        }
        Target::Content(Arg::Graph(id)) => ("graph", Some(*id), None),
        Target::Object(id) => ("object", Some(*id), None),
        Target::Inline(_) => ("inline", None, None),
    };
    let mut f = vec![("type", s(kind))];
    if let Some(id) = id {
        f.push(("id", s(&id.to_hex())));
    }
    if let Some((start, len)) = range {
        f.push(("start", Json::Num(start as f64)));
        f.push(("len", Json::Num(len as f64)));
    }
    obj(f)
}

/// Up to `max` bytes of a node's fragment from its start, and its size
/// when that read reached the end (none when there is more).
fn head_of(l: &mut Live, t: &Target, max: usize) -> Option<(Vec<u8>, Option<usize>)> {
    let (id, start, len) = match t {
        Target::Inline(b) => return Some((b[..b.len().min(max)].to_vec(), Some(b.len()))),
        Target::Content(Arg::Whole(id)) => (*id, 0, None),
        Target::Content(Arg::Range { id, start, len }) => (*id, *start, Some(*len as usize)),
        _ => return None,
    };
    let want = len.map_or(max, |n| n.min(max));
    if let Ok((b, _)) = l.repo.read_range(&id, start, want as u64) {
        let size = len.or((b.len() < max).then_some(b.len()));
        return Some((b, size));
    }
    // Shorter than `max`: read whole (it is small).
    let b = l.read(&id).ok()?;
    let end = b.len().min(start as usize + want);
    let part = b.get(start as usize..end)?.to_vec();
    let n = part.len();
    Some((part, Some(n)))
}

/// A short line of a fragment's text for a box.
fn line_of(b: &[u8], chars: usize) -> Option<String> {
    let t = match std::str::from_utf8(b) {
        Ok(t) => t,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&b[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(t.chars().take(chars).collect())
}

fn ext_of(label: &str) -> Option<&str> {
    let last = label.rsplit('/').next()?;
    last.rsplit_once('.')
        .map(|(_, e)| e)
        .filter(|e| !e.is_empty() && e.len() <= 8)
}

/// The box a node is drawn as: role, target, size and a line of its text.
fn summary(l: &mut Live, reg: &Registry, parts: &[Part], n: &Node) -> Vec<(&'static str, Json)> {
    let mut f = Vec::new();
    let (kind, cut) = read_as(reg, parts, &n.label);
    let role = kind.role(&n.label[cut..]);
    if let Some(r) = role {
        f.push(("role", s(&format!("{}{r}", &n.label[..cut]))));
    }
    f.push(("type", s(&kind.type_of(&n.label[cut..]))));
    f.push(("target", target_json(&n.target)));
    let lim = &reg.limits;
    if let Some((b, size)) = head_of(l, &n.target, lim.head * 4) {
        f.push(("size", size.map_or(Json::Null, num)));
        match line_of(&b, lim.head) {
            Some(t) => f.push(("head", s(&t))),
            None => f.push(("binary", Json::Bool(true))),
        }
        let frag = Fragment {
            ext: ext_of(&n.label),
            role,
            kind: Some(&kind.name),
            bytes: Some(&b),
        };
        if let Some(lens) = reg.lens_for(&frag) {
            f.push(("lens", s(&lens.name)));
        }
    }
    f
}

/// `GET view?path=G[&open=[ids]][&shut=[ids]][&pin=[labels]]`: the diagram
/// of the graph at `G` (or `root=ID`): its boxes, and the edges between
/// them counted. A graph of at most `open_below` nodes has every group
/// open but those in `shut`.
fn view(l: &mut Live, reg: &Registry, req: &Request) -> Answer {
    let (path, root) = graph_of(l, req)?;
    let ix = index(l, &path, root).map_err(not_found)?;
    let open = list_param(req, "open")?;
    let shut = list_param(req, "shut")?;
    let pin = list_param(req, "pin")?;
    let parts = ix.parts(reg);
    let lim = &reg.limits;
    let mut walk = Walk {
        ix: &ix,
        reg,
        parts: &parts,
        open: &open,
        shut: &shut,
        auto: ix.len() <= lim.open_below,
        pin: &pin,
        fan: lim.fan,
        cap: lim.items,
        items: Vec::new(),
        item_of: vec![u32::MAX; ix.slots.len()],
        cut: false,
    };
    if let (Some(first), Some(last)) = (ix.order.keys().next(), ix.order.keys().next_back()) {
        walk.group("", &first.clone(), &last.clone());
    }
    let (mut items, item_of, cut) = (walk.items, walk.item_of, walk.cut);
    let (arrows, drawn) = arcs(l, reg, &parts, &ix);
    let (edges, dangling, edges_cut) = links(
        (reg, &parts),
        &ix,
        &arrows,
        &drawn,
        &mut items,
        &item_of,
        lim.edges,
    );
    let mut out = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let mut f = vec![
            ("id", s(&it.id)),
            ("kind", s(it.kind)),
            ("name", s(&it.name)),
            ("n", num(it.n)),
        ];
        if it.kind != "node" {
            f.push(("first", s(&it.first)));
            f.push(("last", s(&it.last)));
            f.push(("inner", num(it.inner)));
        }
        if it.kind == "group"
            && let Some(p) = parts.iter().find(|p| p.prefix == it.name)
        {
            f.push(("part", s(&reg.kinds[p.kind].name)));
        }
        if let Some(d) = dangling.get(&(i as u32)) {
            f.push(("dangling", num(*d)));
        }
        if let Some(slot) = it.slot.filter(|_| i < lim.summaries) {
            f.extend(summary(l, reg, &parts, ix.at(slot)));
        }
        out.push(obj(f));
    }
    // E620: a graph that is one part answers as before; one of several
    // parts is `mixed`, and each part says its kind, roles and order.
    let whole = match parts.as_slice() {
        [p] if p.prefix.is_empty() => Some(&reg.kinds[p.kind]),
        _ => None,
    };
    let name = match (whole, parts.is_empty()) {
        (Some(k), _) => k.name.as_str(),
        (None, true) => reg.fallback().name.as_str(),
        (None, false) => "mixed",
    };
    let mut roles: Vec<Json> = Vec::new();
    let mut part_list = Vec::new();
    for p in parts.iter() {
        let k = &reg.kinds[p.kind];
        let rs: Vec<Json> = k
            .roles
            .iter()
            .map(|r| s(&format!("{}{r}", p.prefix)))
            .collect();
        for r in &rs {
            if !roles.contains(r) {
                roles.push(r.clone());
            }
        }
        part_list.push(obj(vec![
            ("prefix", s(&p.prefix)),
            ("kind", s(&k.name)),
            ("n", num(p.n)),
            ("roles", Json::Arr(rs)),
            ("order", k.order.as_deref().map_or(Json::Null, s)),
            (
                "arcs",
                s(if drawn.contains(&p.prefix) {
                    &k.links
                } else {
                    "stored"
                }),
            ),
        ]));
    }
    let whole_arcs = match whole {
        Some(k) if drawn.iter().any(String::is_empty) => k.links.as_str(),
        _ => "stored",
    };
    Ok(obj(vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("kind", s(name)),
        ("roles", Json::Arr(roles)),
        (
            "order",
            whole.and_then(|k| k.order.as_deref()).map_or(Json::Null, s),
        ),
        ("parts", Json::Arr(part_list)),
        ("nodes", num(ix.len())),
        ("edges", num(ix.edges)),
        ("items", Json::Arr(out)),
        ("links", Json::Arr(edges)),
        ("cut", Json::Bool(cut || edges_cut)),
        ("auto", Json::Bool(ix.len() <= lim.open_below)),
        (
            "layout",
            obj(vec![
                ("rows", num(lim.rows)),
                ("wrap", num(lim.wrap)),
                ("readable", num(lim.readable)),
            ]),
        ),
        ("arcs", s(whole_arcs)),
    ]))
}

type Links = (Vec<Json>, HashMap<u32, usize>, bool);
/// An arrow drawn in place of stored edges: reader slot, input slot, label.
type Arrow = (u32, u32, String);

/// Each net part's arcs as arrows, where its kind says its arrows are its
/// net's: a transition reads the places it takes from, a place reads the
/// transitions that put into it. Also the parts drawn so; a part whose net
/// does not read has its stored edges drawn.
fn arcs(l: &Live, reg: &Registry, parts: &[Part], ix: &Index) -> (Vec<Arrow>, Vec<String>) {
    let mut out = Vec::new();
    let mut drawn = Vec::new();
    let none = BTreeMap::new();
    for p in parts {
        let kind = &reg.kinds[p.kind];
        let whole = p.prefix.is_empty();
        let nodes = || part_nodes(&Over::new(ix, &none), &p.prefix, kind, false).ok();
        let whole = whole && !has_free(ix, kind);
        let net = match kind.links.as_str() {
            "net" if whole => l.repo.net_fragments(&ix.root).ok(),
            "net_graph" if whole => l.repo.net_at(&ix.root).ok(),
            "net" => nodes().and_then(|n| l.repo.net_fragments_of(n).ok()),
            "net_graph" => nodes().and_then(|n| l.repo.net_at_nodes(n).ok()),
            _ => None,
        };
        let (Some(net), [place, tr, ..]) = (net, kind.roles.as_slice()) else {
            continue;
        };
        drawn.push(p.prefix.clone());
        let pre = &p.prefix;
        let slot = |role: &str, name: &str| ix.order.get(&format!("{pre}{role}{name}")).copied();
        let w = |n: u32| {
            if n == 1 {
                String::new()
            } else {
                format!(" ×{n}")
            }
        };
        for t in &net.transitions {
            let Some(ts) = slot(tr, &t.name) else {
                continue;
            };
            for a in &t.inputs {
                out.extend(slot(place, &a.place).map(|x| (ts, x, format!("in{}", w(a.weight)))));
            }
            for a in &t.outputs {
                out.extend(slot(place, &a.place).map(|x| (x, ts, format!("out{}", w(a.weight)))));
            }
        }
    }
    (out, drawn)
}

/// The edges between boxes, counted (most first, at most `max`), the
/// edges each box has to no node, and whether some were left out. The
/// `arcs` are drawn in place of the stored edges of nodes in the parts
/// `by_arcs` names.
fn links(
    (reg, parts): (&Registry, &[Part]),
    ix: &Index,
    arcs: &[Arrow],
    by_arcs: &[String],
    items: &mut [Item],
    item_of: &[u32],
    max: usize,
) -> Links {
    // E621: each edge with the relation it stands for; a count of many
    // keeps its relation only while they all share it.
    let mut agg: HashMap<(u32, u32), (usize, String, String)> = HashMap::new();
    let mut dangling: HashMap<u32, usize> = HashMap::new();
    let mut add = |a: u32, b: u32, label: &str, rel: String| {
        let e = agg
            .entry((a, b))
            .or_insert_with(|| (0, label.to_string(), rel.clone()));
        e.0 += 1;
        if e.2 != rel {
            e.2.clear();
        }
    };
    for (r, i, label) in arcs {
        let (a, b) = (item_of[*r as usize], item_of[*i as usize]);
        if a == b {
            items[a as usize].inner += 1;
        } else {
            // An arc runs from its transition (`in`) or to it (`out`).
            let (t, dir) = if label.starts_with("out") {
                (*i, "out")
            } else {
                (*r, "in")
            };
            let kind = read_as(reg, parts, &ix.at(t).label).0;
            add(a, b, label, kind.arc_relation(dir));
        }
    }
    for (slot, n) in ix.slots.iter().enumerate() {
        let Some(n) = n else { continue };
        let drawn = by_arcs.iter().any(|p| n.label.starts_with(p.as_str()));
        let kind = read_as(reg, parts, &n.label).0;
        let a = item_of[slot];
        for e in &n.edges {
            // A part drawn by its arcs keeps its own edges for order only;
            // its free links are drawn like any other.
            if drawn && kind.owns(&e.label) {
                continue;
            }
            match ix.keys.get(&e.to) {
                Some(t) if item_of[*t as usize] == a => items[a as usize].inner += 1,
                Some(t) => add(a, item_of[*t as usize], &e.label, kind.relation(&e.label)),
                None => *dangling.entry(a).or_default() += 1,
            }
        }
    }
    let mut all: Vec<_> = agg.into_iter().collect();
    all.sort_by(|x, y| y.1.0.cmp(&x.1.0).then(x.0.cmp(&y.0)));
    let cut = all.len() > max;
    all.truncate(max);
    let out = all
        .into_iter()
        .map(|((a, b), (n, label, rel))| {
            let mut f = vec![
                ("from", s(&items[a as usize].id)),
                ("to", s(&items[b as usize].id)),
                ("n", num(n)),
            ];
            if n == 1 {
                f.push(("label", s(&label)));
            }
            if !rel.is_empty() {
                f.push(("rel", s(&rel)));
            }
            obj(f)
        })
        .collect();
    (out, dangling, cut)
}

/// A fragment's bytes, whole.
pub fn fragment_bytes(l: &mut Live, t: &Target) -> Option<Vec<u8>> {
    match t {
        Target::Inline(b) => Some(b.clone()),
        Target::Content(Arg::Whole(id)) => l.read(id).ok().map(|b| b.to_vec()),
        Target::Content(Arg::Range { id, start, len }) => {
            l.repo.read_range(id, *start, *len).ok().map(|(b, _)| b)
        }
        _ => None,
    }
}

/// E622: every node of the graph as the decompositions see it, in label
/// order: its type, its part (or first folder), its links with their
/// relations (stored edges and a net's arcs), its node bytes and its
/// fragment.
pub fn records(
    l: &mut Live,
    reg: &Registry,
    parts: &[Part],
    ix: &Index,
) -> Vec<crate::decompose::Rec> {
    let (arrows, _) = arcs(l, reg, parts, ix);
    let mut arc_links: HashMap<u32, Vec<(String, String)>> = HashMap::new();
    for (r, i, label) in &arrows {
        let (t, dir) = if label.starts_with("out") {
            (*i, "out")
        } else {
            (*r, "in")
        };
        let kind = read_as(reg, parts, &ix.at(t).label).0;
        arc_links
            .entry(*r)
            .or_default()
            .push((kind.arc_relation(dir), ix.at(*i).label.clone()));
    }
    let mut out = Vec::with_capacity(ix.order.len());
    for (label, &slot) in &ix.order {
        let n = ix.at(slot);
        let (kind, cut) = read_as(reg, parts, label);
        let part = match part_of(parts, label) {
            Some(p) => p.prefix.clone(),
            None => label
                .find('/')
                .map_or(String::new(), |i| label[..=i].to_string()),
        };
        let mut links: Vec<(String, String)> = n
            .edges
            .iter()
            .filter_map(|e| Some((kind.relation(&e.label), ix.label_of(&e.to)?.to_string())))
            .collect();
        links.extend(arc_links.remove(&slot).unwrap_or_default());
        let mut node = label.as_bytes().to_vec();
        for e in &n.edges {
            node.push(b'\n');
            node.extend_from_slice(&e.to);
            node.extend_from_slice(e.label.as_bytes());
        }
        let frag_id = match &n.target {
            Target::Content(Arg::Whole(id)) => Some(*id.as_bytes()),
            _ => None,
        };
        out.push(crate::decompose::Rec {
            label: label.clone(),
            ty: kind.type_of(&label[cut..]),
            part,
            links,
            node,
            frag: fragment_bytes(l, &n.target).unwrap_or_default(),
            frag_id,
        });
    }
    out
}

/// `GET decompose?path=G`: E622: every decomposition the spec sets,
/// scored on this graph, and the one in use (by name, or the best by the
/// spec's weights with `auto`).
fn decompose(l: &mut Live, reg: &Registry, req: &Request) -> Answer {
    let (path, root) = graph_of(l, req)?;
    let ix = index(l, &path, root).map_err(not_found)?;
    let parts = ix.parts(reg);
    let recs = records(l, reg, &parts, &ix);
    let spec = &reg.decompose;
    let scores: Vec<crate::decompose::Score> = spec
        .decomps
        .iter()
        .map(|d| crate::decompose::score(d, &recs))
        .collect();
    let best = crate::decompose::best(&scores, &spec.choose).map(|b| b.name.clone());
    // The one in use is packed and unpacked, so its score is of something
    // that holds the graph.
    let held = best
        .as_ref()
        .and_then(|b| spec.decomps.iter().find(|d| d.name == *b))
        .map(|d| crate::decompose::round_trips(d, &recs));
    let f = |x: f64| Json::Num((x * 10.0).round() / 10.0);
    let rows = scores
        .iter()
        .map(|sc| {
            obj(vec![
                ("name", s(&sc.name)),
                ("groups", num(sc.groups)),
                ("raw", num(sc.raw)),
                ("packed", num(sc.packed)),
                ("edit", f(sc.edit)),
                ("read", f(sc.read)),
                ("ms", f(sc.ms)),
            ])
        })
        .collect();
    Ok(obj(vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("nodes", num(recs.len())),
        ("pick", s(&spec.choose.pick)),
        ("use", best.as_deref().map_or(Json::Null, s)),
        (
            "round_trip",
            match held {
                Some(Ok(())) => Json::Bool(true),
                Some(Err(e)) => s(&e),
                None => Json::Null,
            },
        ),
        ("scores", Json::Arr(rows)),
    ]))
}

/// A node's whole fragment, up to `MAX_TEXT` bytes, and whether it was cut.
fn fragment(l: &mut Live, t: &Target) -> Option<(Vec<u8>, bool)> {
    let (b, size) = head_of(l, t, MAX_TEXT + 1)?;
    let cut = b.len() > MAX_TEXT || size.is_none();
    Some((b[..b.len().min(MAX_TEXT)].to_vec(), cut))
}

/// `GET node?path=G&label=L[&spec=S]`: one node in full: its fragment and
/// lens, its edges in order, who reads it and, in a chain, the pages that
/// read it and the file it is loaded from (by the chain's spec `S`).
fn node(l: &mut Live, reg: &Registry, req: &Request) -> Answer {
    let (path, root) = graph_of(l, req)?;
    let ix = index(l, &path, root).map_err(not_found)?;
    let label = req.param("label").unwrap_or_default();
    let n = ix
        .get(&label)
        .cloned()
        .ok_or_else(|| (404, format!("{label}: no such node in {path}")))?;
    let parts = ix.parts(reg);
    let (kind, cut) = read_as(reg, &parts, &n.label);
    let part = part_of(&parts, &n.label);
    let role = kind.role(&n.label[cut..]);
    let mut f = vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("kind", s(&kind.name)),
        ("label", s(&n.label)),
        ("target", target_json(&n.target)),
    ];
    if let Some(p) = part {
        f.push(("part", s(&p.prefix)));
    }
    f.push(("order", kind.order.as_deref().map_or(Json::Null, s)));
    if let Some(r) = role {
        f.push(("role", s(&format!("{}{r}", &n.label[..cut]))));
    }
    f.push(("type", s(&kind.type_of(&n.label[cut..]))));
    f.push(("semantics", semantics_json(l, reg, &parts, &ix, &n)));
    let frag = fragment(l, &n.target);
    if let Some((b, cut)) = &frag {
        f.push(("bytes", num(b.len())));
        f.push(("cut", Json::Bool(*cut)));
        match std::str::from_utf8(b) {
            Ok(t) => f.push(("text", s(t))),
            Err(_) => f.push(("hex", s(&hex(&b[..b.len().min(4096)])))),
        }
    }
    let spec = req.param("spec").filter(|x| !x.is_empty());
    let origin = if part.is_some_and(|p| p.prefix.is_empty()) {
        chain_extras(l, kind, root, &n.label, spec.as_deref(), &mut f)?
    } else {
        let reach = reach_in(reg, &parts, &ix, &n.label);
        if !reach.is_empty() {
            f.push(("reach", Json::Arr(reach.iter().map(|x| s(x)).collect())));
        }
        None
    };
    let ext = origin
        .as_deref()
        .and_then(ext_of)
        .or_else(|| ext_of(&n.label));
    let fr = Fragment {
        ext,
        role,
        kind: Some(&kind.name),
        bytes: frag.as_ref().map(|(b, _)| b.as_slice()),
    };
    if let Some(lens) = reg.lens_for(&fr) {
        let mut lf = vec![
            ("name", s(&lens.name)),
            ("view", s(&lens.view)),
            ("edit", s(&lens.edit)),
        ];
        if let Some(lang) = &lens.language {
            lf.push(("language", s(lang)));
        }
        f.push(("lens", obj(lf)));
    }
    f.push(("edges", edges_json(reg, &ix, kind, &n)));
    let readers = ix.readers(&n.label);
    f.push(("readers_total", num(readers.len())));
    let rs = readers
        .iter()
        .take(reg.limits.readers)
        .map(|(r, e)| {
            let rel = read_as(reg, &parts, r).0.relation(e);
            obj(vec![
                ("node", s(r)),
                ("edge", s(e)),
                ("flow", s(reg.semantics.flow(&rel))),
                ("rel", s(&rel)),
            ])
        })
        .collect();
    f.push(("readers", Json::Arr(rs)));
    Ok(obj(f))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A node's edges, in the kind's order and then by label, each with the
/// relation it stands for (E621), what that means for computing, and
/// whether the kind's check reads it (`own`) or it is a free link.
fn edges_json(reg: &Registry, ix: &Index, kind: &GraphKind, n: &Node) -> Json {
    let mut es: Vec<&Edge> = n.edges.iter().collect();
    es.sort_by_key(|e| {
        (
            kind.order_index(&e.label).unwrap_or(usize::MAX),
            e.label.clone(),
        )
    });
    Json::Arr(
        es.into_iter()
            .map(|e| {
                let rel = kind.relation(&e.label);
                let mut f = vec![
                    ("label", s(&e.label)),
                    ("rel", s(&rel)),
                    ("flow", s(reg.semantics.flow(&rel))),
                    ("own", Json::Bool(kind.owns(&e.label))),
                ];
                match ix.label_of(&e.to) {
                    Some(t) => f.push(("to", s(t))),
                    None => f.push(("key", s(&hex(&e.to)))),
                }
                obj(f)
            })
            .collect(),
    )
}

/// E621: every semantic link of `n` not among its stored edges: the part
/// it belongs to (or, outside any part, its folder or the graph), and the
/// arcs that touch it when its part is a net drawn by its arcs.
fn semantics_json(l: &Live, reg: &Registry, parts: &[Part], ix: &Index, n: &Node) -> Json {
    let rel = &reg.semantics.part;
    let mut out = Vec::new();
    let to = match part_of(parts, &n.label) {
        Some(p) => p.prefix.clone(),
        None => n
            .label
            .rfind('/')
            .map_or(String::new(), |i| n.label[..=i].to_string()),
    };
    out.push(obj(vec![
        ("rel", s(rel)),
        ("to", s(&to)),
        ("how", s("part")),
        ("flow", s(reg.semantics.flow(rel))),
    ]));
    let (kind, cut) = read_as(reg, parts, &n.label);
    if let ([place, tr, ..], "net" | "net_graph") = (kind.roles.as_slice(), kind.links.as_str()) {
        let pre = &n.label[..cut];
        let none = BTreeMap::new();
        let nodes = part_nodes(&Over::new(ix, &none), pre, kind, false).ok();
        let net = nodes.and_then(|ns| match kind.links.as_str() {
            "net" => l.repo.net_fragments_of(ns).ok(),
            _ => l.repo.net_at_nodes(ns).ok(),
        });
        let me = &n.label[cut..];
        for t in net.iter().flat_map(|net| &net.transitions) {
            let tl = format!("{tr}{}", t.name);
            let arcs = t
                .inputs
                .iter()
                .map(|a| ("in", a))
                .chain(t.outputs.iter().map(|a| ("out", a)));
            for (dir, a) in arcs {
                let pl = format!("{place}{}", a.place);
                // Along the arrow: from what depends to what it depends on.
                let (from, to) = match dir {
                    "in" => (format!("{pre}{tl}"), format!("{pre}{pl}")),
                    _ => (format!("{pre}{pl}"), format!("{pre}{tl}")),
                };
                if me != tl && me != pl {
                    continue;
                }
                let rel = kind.arc_relation(dir);
                out.push(obj(vec![
                    ("rel", s(&rel)),
                    ("from", s(&from)),
                    ("to", s(&to)),
                    ("weight", num(a.weight as usize)),
                    ("how", s("arc")),
                    ("flow", s(reg.semantics.flow(&rel))),
                ]));
            }
        }
    }
    Json::Arr(out)
}

/// E620: the pages of chain parts that read `label`, outright or through
/// other nodes of those parts, each as its part's folder and its name.
fn reach_in(reg: &Registry, parts: &[Part], ix: &Index, label: &str) -> BTreeSet<String> {
    let out_role = ikam_kernel::artifacts::OUT;
    let mut seen = BTreeSet::new();
    let mut stack = vec![label.to_string()];
    let mut out = BTreeSet::new();
    while let Some(x) = stack.pop() {
        if !seen.insert(x.clone()) {
            continue;
        }
        for (r, _) in ix.readers(&x) {
            let (kind, cut) = read_as(reg, parts, r);
            if kind.write != "render" || cut == 0 {
                continue;
            }
            if let Some(name) = r[cut..].strip_prefix(out_role) {
                out.insert(format!("{}{name}", &r[..cut]));
            }
            stack.push(r.to_string());
        }
    }
    out
}

/// For a node of a chain: the pages that read it, and the file it is
/// loaded from by the chain's spec (returned too, for its lens).
fn chain_extras(
    l: &mut Live,
    kind: &GraphKind,
    root: Id,
    label: &str,
    spec: Option<&str>,
    f: &mut Vec<(&'static str, Json)>,
) -> Result<Option<String>, (u16, String)> {
    if kind.check != "draw" {
        return Ok(None);
    }
    let Ok((d, _)) = ikam_kernel::artifacts::draw(&mut l.repo, root) else {
        f.push(("draws", Json::Bool(false)));
        return Ok(None);
    };
    let reach = d.reach(label).iter().map(|x| s(x)).collect();
    f.push(("reach", Json::Arr(reach)));
    let Some(sp) = spec else {
        return Ok(None);
    };
    let (origin, used) = crate::studio::origins(l, sp, &d).map_err(not_found)?;
    let Some((file, select)) = origin.get(label).cloned() else {
        return Ok(None);
    };
    f.push(("file", s(&file)));
    f.push(("select", s(&select)));
    if let Some(u) = used {
        f.push(("spec", s(&u)));
    }
    Ok(Some(file))
}

/// `GET find?path=G&q=TEXT[&limit=N]`: labels holding `TEXT` (any case),
/// in label order, and how many there are.
fn find(l: &mut Live, req: &Request) -> Answer {
    let (path, root) = graph_of(l, req)?;
    let ix = index(l, &path, root).map_err(not_found)?;
    let q = req.param("q").unwrap_or_default().to_lowercase();
    let limit = req
        .param("limit")
        .and_then(|x| x.parse::<usize>().ok())
        .unwrap_or(50)
        .min(1000);
    let mut hits = Vec::new();
    let mut total = 0;
    for label in ix.labels() {
        if q.is_empty() || label.to_lowercase().contains(&q) {
            total += 1;
            if hits.len() < limit {
                hits.push(s(label));
            }
        }
    }
    Ok(obj(vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("hits", Json::Arr(hits)),
        ("total", num(total)),
    ]))
}

/// The graph at `path` as of `since`: a commit or a tree (the graph at
/// `path` in it) or a graph's id; none if it was not there.
fn graph_then(l: &mut Live, path: &str, since: Option<&str>) -> Result<Option<Id>, (u16, String)> {
    let tree = match since {
        None => match l.base_tree() {
            Some(t) => t,
            None => return Ok(None),
        },
        Some(spec) => {
            let id = crate::corpus::lookup(&l.repo, spec).map_err(|e| (404, e))?;
            match l.repo.get(&id).map_err(|e| (404, e.to_string()))? {
                Object::Graph(_) => return Ok(Some(id)),
                _ => crate::corpus::tree(&l.repo, &id).map_err(|e| (404, e))?,
            }
        }
    };
    Ok(match ikam_kernel::spec::at_path(&l.repo, tree, path) {
        Ok((Kind::Graph, id)) => Some(id),
        _ => None,
    })
}

/// `GET changes?path=G[&since=REV]`: the nodes added, removed and changed
/// since `REV` (a commit, a tree or a graph's id; the last commit if not
/// given).
fn changes(l: &mut Live, req: &Request) -> Answer {
    let (path, root) = graph_of(l, req)?;
    let since = req.param("since").filter(|x| !x.is_empty());
    let then = graph_then(l, &path, since.as_deref())?;
    let delta = match then {
        Some(t) => diff(l, &t, &root).map_err(|e| (500, e))?,
        None => l
            .repo
            .graph_nodes(&root)
            .map_err(|e| (500, e.to_string()))?
            .into_iter()
            .map(|n| (n.label.clone(), None, Some(n)))
            .collect(),
    };
    let (mut added, mut removed, mut changed) = (Vec::new(), Vec::new(), Vec::new());
    for (label, before, after) in &delta {
        match (before, after) {
            (None, Some(_)) => added.push(s(label)),
            (Some(_), None) => removed.push(s(label)),
            _ => changed.push(s(label)),
        }
    }
    Ok(obj(vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("since", then.map_or(Json::Null, |t| s(&t.to_hex()))),
        ("added", Json::Arr(added)),
        ("removed", Json::Arr(removed)),
        ("changed", Json::Arr(changed)),
    ]))
}

/// The edits a batch makes, node by node, over the graph as it was.
struct Draft<'a> {
    ix: &'a Index,
    reg: &'a Registry,
    /// E620: the graph's parts, and the parts it would have with every
    /// label the batch names (so a folder it makes is read as its kind).
    parts: &'a [Part],
    named: &'a [Part],
    edits: BTreeMap<String, Option<Node>>,
    touched: BTreeSet<String>,
}

impl<'a> Draft<'a> {
    /// What `label` is read as: the part it is in, or would be in.
    fn at(&self, label: &str) -> (&'a GraphKind, usize) {
        match part_of(self.parts, label).or_else(|| part_of(self.named, label)) {
            Some(p) => (&self.reg.kinds[p.kind], p.prefix.len()),
            None => (self.reg.fallback(), 0),
        }
    }

    fn get(&self, label: &str) -> Option<Node> {
        match self.edits.get(label) {
            Some(n) => n.clone(),
            None => self.ix.get(label).cloned(),
        }
    }

    fn put(&mut self, n: Node) {
        self.touched.insert(n.label.clone());
        self.edits.insert(n.label.clone(), Some(n));
    }

    fn drop(&mut self, label: &str) {
        self.touched.insert(label.to_string());
        self.edits.insert(label.to_string(), None);
    }

    fn need(&self, label: &str) -> Result<Node, String> {
        self.get(label)
            .ok_or_else(|| format!("{label}: no such node"))
    }

    /// Who reads `label` now: the graph's readers less those edited away,
    /// and the edited nodes that read it.
    fn readers(&self, label: &str) -> Vec<String> {
        let key = node_key(label);
        let mut out: BTreeSet<String> = self
            .ix
            .readers(label)
            .into_iter()
            .map(|(r, _)| r.to_string())
            .filter(|r| !self.edits.contains_key(r))
            .collect();
        for n in self.edits.values().flatten() {
            if n.edges.iter().any(|e| e.to == key) {
                out.insert(n.label.clone());
            }
        }
        out.into_iter().collect()
    }

    /// Edits that differ from the graph as it was.
    fn changes(&self) -> BTreeMap<String, Option<Node>> {
        self.edits
            .iter()
            .filter(|(k, v)| v.as_ref() != self.ix.get(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

fn field<'a>(op: &'a Json, key: &str) -> Result<&'a str, String> {
    op.get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| format!("{key} is missing"))
}

fn content(
    l: &mut Live,
    (kind, cut): (&GraphKind, usize),
    label: &str,
    text: &str,
) -> Result<Target, String> {
    let text = if kind.write == "render" {
        crate::render::fragment_text(&label[cut..], text.to_string())?
    } else {
        text.to_string()
    };
    if !l.has_room(text.len()) {
        return Err("the store is full (--max-store)".into());
    }
    let id = l
        .repo
        .put_content(text.as_bytes())
        .map_err(|e| e.to_string())?
        .id;
    Ok(Target::Content(Arg::Whole(id)))
}

/// A target given as JSON, as `target_json` writes it (`inline` takes
/// `hex`): only what is in the store is taken.
fn raw_target(l: &mut Live, j: Option<&Json>) -> Result<Target, String> {
    let Some(j) = j.filter(|j| !matches!(j, Json::Null)) else {
        return Ok(Target::None);
    };
    let ty = field(j, "type")?;
    if ty == "none" {
        return Ok(Target::None);
    }
    if ty == "inline" {
        let h = field(j, "hex")?;
        let b = (0..h.len())
            .step_by(2)
            .map(|i| h.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok()))
            .collect::<Option<Vec<u8>>>()
            .ok_or("hex: pairs of hex digits")?;
        return Ok(Target::Inline(b));
    }
    let id = field(j, "id")?.parse::<Id>().map_err(|_| "id: not an id")?;
    let known = l.repo.has_content(&id).unwrap_or(false) || l.repo.get(&id).is_ok();
    if !known {
        return Err(format!("{}: not in the store", id.to_hex()));
    }
    let n = |k: &str| match j.get(k) {
        Some(Json::Num(x)) if *x >= 0.0 => Ok(*x as u64),
        _ => Err(format!("{k}: a number")),
    };
    Ok(match ty {
        "content" => Target::Content(Arg::Whole(id)),
        "range" => Target::Content(Arg::Range {
            id,
            start: n("start")?,
            len: n("len")?,
        }),
        "graph" => Target::Content(Arg::Graph(id)),
        "object" => Target::Object(id),
        _ => return Err(format!("type: {ty} is not a target")),
    })
}

/// Edges given as `[[label, node]]`, or by key as `[[label, {"key": HEX}]]`.
fn edges_given(j: &Json) -> Result<Vec<Edge>, String> {
    let mut out = Vec::new();
    for e in j.as_arr() {
        let pair = e.as_arr();
        let label = pair
            .first()
            .and_then(Json::as_str)
            .ok_or("an edge is [label, node]")?;
        let to = match pair.get(1) {
            Some(Json::Str(t)) => node_key(t),
            Some(k) => {
                let h = field(k, "key")?;
                let b: Vec<u8> = (0..h.len())
                    .step_by(2)
                    .filter_map(|i| h.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok()))
                    .collect();
                b.try_into().map_err(|_| "key: 16 hex digits")?
            }
            None => return Err("an edge is [label, node]".into()),
        };
        out.push(Edge {
            to,
            label: label.to_string(),
        });
    }
    Ok(out)
}

/// Inputs in order, labelled by the kind's `order`.
fn inputs(kind: &GraphKind, j: &Json) -> Result<Vec<Edge>, String> {
    let mut out = Vec::new();
    for (i, to) in j.as_arr().iter().enumerate() {
        let to = to.as_str().ok_or("inputs: a list of nodes")?;
        let label = kind
            .order_label(i)
            .ok_or_else(|| format!("a {} orders no inputs: give edges", kind.name))?;
        out.push(Edge {
            to: node_key(to),
            label,
        });
    }
    Ok(out)
}

fn new_label(d: &Draft, label: &str) -> Result<String, String> {
    let label = label.trim().to_string();
    if label.is_empty() {
        return Err("a node's label is empty".into());
    }
    let (kind, cut) = d.at(&label);
    let rel = &label[cut..];
    let role = kind.role(rel);
    let head = kind.head.as_deref() == Some(rel);
    if kind.every && !head && role.is_none_or(|r| r.len() == rel.len()) {
        let roles: Vec<String> = kind
            .roles
            .iter()
            .map(|r| format!("{}{r}", &label[..cut]))
            .collect();
        return Err(format!(
            "{label}: a node's label in a {} starts with {} and goes on",
            kind.name,
            roles.join(", ")
        ));
    }
    Ok(label)
}

/// `set {node, text | file | target, edges | inputs}`: a node's fragment
/// and edges (a node not there is added; what is not given is kept).
fn op_set(l: &mut Live, d: &mut Draft, op: &Json) -> Result<(), String> {
    let label = new_label(d, field(op, "node")?)?;
    let at = d.at(&label);
    let mut n = d.get(&label).unwrap_or(Node {
        label: label.clone(),
        target: Target::None,
        edges: Vec::new(),
    });
    match (op.get("text"), op.get("file"), op.get("target")) {
        (Some(Json::Str(t)), None, None) => n.target = content(l, at, &label, t)?,
        (None, Some(Json::Str(f)), None) => {
            let f = norm(f);
            let Some((Kind::File, id)) = l.stat(&f)? else {
                return Err(format!("{f}: no such file"));
            };
            n.target = Target::Content(Arg::Whole(id));
        }
        (None, None, Some(t)) => n.target = raw_target(l, Some(t))?,
        (None, None, None) => {}
        _ => return Err(format!("{label}: give one of text, file or target")),
    }
    match (op.get("edges"), op.get("inputs")) {
        (Some(e), None) => n.edges = edges_given(e)?,
        (None, Some(i)) => n.edges = inputs(at.0, i)?,
        (None, None) => {}
        _ => return Err(format!("{label}: give edges or inputs, not both")),
    }
    d.put(n);
    Ok(())
}

/// `remove {node[, detach]}`: refused while a node reads it, unless
/// `detach`, which takes those edges away too.
fn op_remove(d: &mut Draft, op: &Json) -> Result<(), String> {
    let label = field(op, "node")?.to_string();
    d.need(&label)?;
    let readers = d.readers(&label);
    let readers: Vec<String> = readers.into_iter().filter(|r| *r != label).collect();
    if !readers.is_empty() && !matches!(op.get("detach"), Some(Json::Bool(true))) {
        return Err(format!(
            "{label} is read by {} ({}): remove with detach to take those edges away",
            readers.len(),
            readers
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let key = node_key(&label);
    for r in readers {
        let mut n = d.need(&r)?;
        n.edges.retain(|e| e.to != key);
        renumber(d.at(&r).0, &mut n.edges);
        d.put(n);
    }
    d.drop(&label);
    Ok(())
}

/// `rename {node, to}`: the node under a new label, with every edge that
/// named it naming the new one.
fn op_rename(d: &mut Draft, op: &Json) -> Result<(), String> {
    let from = field(op, "node")?.to_string();
    let to = new_label(d, field(op, "to")?)?;
    if d.get(&to).is_some() {
        return Err(format!("{to}: there is a node with that label"));
    }
    let mut n = d.need(&from)?;
    let readers = d.readers(&from);
    let (old, new) = (node_key(&from), node_key(&to));
    n.label = to.clone();
    for e in n.edges.iter_mut().filter(|e| e.to == old) {
        e.to = new;
    }
    d.drop(&from);
    d.put(n);
    for r in readers.into_iter().filter(|r| *r != from) {
        let mut rn = d.need(&r)?;
        for e in rn.edges.iter_mut().filter(|e| e.to == old) {
            e.to = new;
        }
        d.put(rn);
    }
    Ok(())
}

/// Ordered edges numbered again from 0, in the order they had.
fn renumber(kind: &GraphKind, edges: &mut [Edge]) {
    let mut ordered: Vec<(usize, usize)> = edges
        .iter()
        .enumerate()
        .filter_map(|(i, e)| kind.order_index(&e.label).map(|p| (p, i)))
        .collect();
    ordered.sort();
    for (pos, (_, i)) in ordered.into_iter().enumerate() {
        if let Some(label) = kind.order_label(pos) {
            edges[i].label = label;
        }
    }
}

/// `connect {node, to[, edge][, at]}`: an edge from `node` to `to`; with no
/// `edge`, the next input in the kind's order (or input `at`, moving those
/// after it on).
fn op_connect(d: &mut Draft, op: &Json) -> Result<(), String> {
    let label = field(op, "node")?.to_string();
    let to = field(op, "to")?.to_string();
    let mut n = d.need(&label)?;
    let key = node_key(&to);
    let kind = d.at(&label).0;
    let edge = match op.get("edge").and_then(Json::as_str) {
        Some(e) => e.to_string(),
        None => {
            let count = n
                .edges
                .iter()
                .filter(|e| kind.order_index(&e.label).is_some())
                .count();
            let at = match op.get("at") {
                Some(Json::Num(a)) if *a >= 0.0 => (*a as usize).min(count),
                _ => count,
            };
            for e in n.edges.iter_mut() {
                if let Some(p) = kind.order_index(&e.label).filter(|p| *p >= at) {
                    e.label = kind.order_label(p + 1).unwrap_or_default();
                }
            }
            kind.order_label(at)
                .ok_or_else(|| format!("a {} orders no inputs: give edge", kind.name))?
        }
    };
    if n.edges.iter().any(|e| e.to == key && e.label == edge) {
        return Err(format!("{label} already has {edge} to {to}"));
    }
    n.edges.push(Edge {
        to: key,
        label: edge,
    });
    d.put(n);
    Ok(())
}

/// `disconnect {node, edge | to}`: take edges away; ordered inputs left
/// are numbered again.
fn op_disconnect(d: &mut Draft, op: &Json) -> Result<(), String> {
    let label = field(op, "node")?.to_string();
    let mut n = d.need(&label)?;
    let before = n.edges.len();
    match (
        op.get("edge").and_then(Json::as_str),
        op.get("to").and_then(Json::as_str),
    ) {
        (Some(e), None) => n.edges.retain(|x| x.label != e),
        (None, Some(t)) => {
            let k = node_key(t);
            n.edges.retain(|x| x.to != k)
        }
        (Some(e), Some(t)) => {
            let k = node_key(t);
            n.edges.retain(|x| !(x.label == e && x.to == k))
        }
        (None, None) => return Err("disconnect takes edge or to".into()),
    }
    if n.edges.len() == before {
        return Err(format!("{label}: no such edge"));
    }
    renumber(d.at(&label).0, &mut n.edges);
    d.put(n);
    Ok(())
}

/// `put {node, target, edges}` and `delete {node}`: a node exactly as
/// given, or gone, with no checks of readers; what undo sends.
fn op_put(l: &mut Live, d: &mut Draft, op: &Json, delete: bool) -> Result<(), String> {
    let label = field(op, "node")?.to_string();
    if delete {
        d.drop(&label);
        return Ok(());
    }
    let target = raw_target(l, op.get("target"))?;
    let edges = edges_given(op.get("edges").unwrap_or(&Json::Arr(Vec::new())))?;
    d.put(Node {
        label,
        target,
        edges,
    });
    Ok(())
}

/// The edits that put back each node a batch changed.
fn undo_of(ix: &Index, changes: &BTreeMap<String, Option<Node>>) -> Json {
    let ops = changes
        .keys()
        .map(|label| match ix.get(label) {
            None => obj(vec![("op", s("delete")), ("node", s(label))]),
            Some(n) => {
                let mut t = target_json(&n.target);
                if let (Target::Inline(b), Json::Obj(f)) = (&n.target, &mut t) {
                    f.push(("hex".into(), s(&hex(b))));
                }
                let edges = n
                    .edges
                    .iter()
                    .map(|e| Json::Arr(vec![s(&e.label), obj(vec![("key", s(&hex(&e.to)))])]))
                    .collect();
                obj(vec![
                    ("op", s("put")),
                    ("node", s(label)),
                    ("target", t),
                    ("edges", Json::Arr(edges)),
                ])
            }
        })
        .collect();
    Json::Arr(ops)
}

/// Nodes the batch touches that changed between `version` and the graph
/// now.
fn conflicts(
    l: &mut Live,
    version: Id,
    root: Id,
    touched: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    if version == root {
        return Ok(Vec::new());
    }
    Ok(diff(l, &version, &root)?
        .into_iter()
        .map(|(label, _, _)| label)
        .filter(|label| touched.contains(label))
        .collect())
}

/// `POST batch {path, version?, create?, ops: [{op, ...}]}`: see the top.
fn batch(l: &mut Live, reg: &Registry, body: &[u8]) -> Answer {
    let bad = |e: String| (400, e);
    let j = std::str::from_utf8(body)
        .map_err(|e| e.to_string())
        .and_then(jsonfmt::parse)
        .map_err(bad)?;
    let path = norm(field(&j, "path").map_err(bad)?);
    let ops = j.get("ops").map(Json::as_arr).unwrap_or(&[]);
    if ops.is_empty() || ops.len() > MAX_OPS {
        return Err((400, format!("ops: 1 to {MAX_OPS} edits")));
    }
    let root = match l.stat(&path).map_err(bad)? {
        Some((Kind::Graph, root)) => root,
        None if matches!(j.get("create"), Some(Json::Bool(true))) => {
            l.repo
                .put_graph(Vec::new())
                .map_err(|e| (500, e.to_string()))?
        }
        _ => return Err((404, format!("{path}: no graph there"))),
    };
    let ix = index(l, &path, root).map_err(not_found)?;
    let parts = ix.parts(reg);
    // E620: labels the batch names that the graph does not have may make
    // a folder of a kind; they are read as the parts would read them.
    let named: Vec<&str> = ops
        .iter()
        .flat_map(|o| ["node", "to"].map(|k| o.get(k).and_then(Json::as_str)))
        .flatten()
        .map(str::trim)
        .filter(|x| ix.get(x).is_none())
        .collect();
    let wide = if named.is_empty() {
        Vec::new()
    } else {
        let mut all: Vec<&str> = ix.labels().chain(named.iter().copied()).collect();
        all.sort_unstable();
        all.dedup();
        reg.parts(&all)
    };
    if let [p] = parts.as_slice()
        && p.prefix.is_empty()
        && reg.kinds[p.kind].write == "render"
        && !l.render_tools
    {
        return Err(render_off(&path, &reg.kinds[p.kind].name));
    }
    let mut d = Draft {
        ix: &ix,
        reg,
        parts: &parts,
        named: &wide,
        edits: BTreeMap::new(),
        touched: BTreeSet::new(),
    };
    for (i, op) in ops.iter().enumerate() {
        apply_op(l, &mut d, op).map_err(|e| (400, format!("edit {}: {e}", i + 1)))?;
    }
    if let Some(v) = j.get("version").and_then(Json::as_str) {
        let v = v
            .parse::<Id>()
            .map_err(|_| (400, "version: not an id".to_string()))?;
        let clash = conflicts(l, v, root, &d.touched).map_err(bad)?;
        if !clash.is_empty() {
            return Err((
                409,
                format!("changed since you opened it: {}", clash.join(", ")),
            ));
        }
    }
    let changes = d.changes();
    if changes.is_empty() {
        return Ok(obj(vec![
            ("version", s(&root.to_hex())),
            ("summary", s("nothing changed")),
        ]));
    }
    let checks = checks(l, reg, &ix, &parts, &changes)?;
    let undo = undo_of(&ix, &changes);
    let names: Vec<Json> = changes.keys().map(|k| s(k)).collect();
    let summary = write(l, &path, root, changes, checks).map_err(bad)?;
    let version = match l.stat(&path).map_err(bad)? {
        Some((Kind::Graph, id)) => id,
        _ => root,
    };
    Ok(obj(vec![
        ("version", s(&version.to_hex())),
        ("summary", s(&summary)),
        ("changed", Json::Arr(names)),
        ("undo", undo),
    ]))
}

fn render_off(path: &str, kind: &str) -> (u16, String) {
    (
        403,
        format!(
            "{path} is a {kind}: its edits are drawn with the render tools on (--render-tools)"
        ),
    )
}

/// E620: what a batch's edits must still pass, part by part.
enum Check {
    /// The graph is one part: checked and written as its kind says.
    Whole(GraphKind),
    /// A part of a graph of several, as a graph of its own; for a chain,
    /// as it was too (if it was one), so only what changed is drawn.
    Part {
        prefix: String,
        kind: GraphKind,
        old: Option<Vec<Node>>,
        new: Vec<Node>,
    },
}

/// E620: the checks a batch's edits run: every part that holds a node they
/// change, and every chain part that reads one; refused if a part they
/// change no longer fits its kind (unless they empty its folder).
fn checks(
    l: &mut Live,
    reg: &Registry,
    ix: &Index,
    old: &[Part],
    changes: &BTreeMap<String, Option<Node>>,
) -> Result<Vec<Check>, (u16, String)> {
    let g = Over::new(ix, changes);
    let labels = g.labels();
    let under = |prefix: &str| {
        let a = labels.partition_point(|x| *x < prefix);
        let b = a + labels[a..].partition_point(|x| x.starts_with(prefix));
        &labels[a..b]
    };
    for p in old {
        if !changes.keys().any(|c| c.starts_with(p.prefix.as_str())) {
            continue;
        }
        let k = &reg.kinds[p.kind];
        let now = under(&p.prefix);
        if !now.is_empty() && !k.fits_at(&p.prefix, now) {
            let what = if p.prefix.is_empty() {
                "the graph".to_string()
            } else {
                p.prefix.clone()
            };
            return Err((
                400,
                format!(
                    "{what} is a {}: after this {}; nothing changed",
                    k.name,
                    k.misfit(&p.prefix, now)
                ),
            ));
        }
    }
    let new = reg.parts(&labels);
    if let [p] = new.as_slice()
        && p.prefix.is_empty()
        && !has_free(ix, &reg.kinds[p.kind])
        && !g.labels().iter().any(|x| {
            g.get(x)
                .is_some_and(|n| n.edges.iter().any(|e| !reg.kinds[p.kind].owns(&e.label)))
        })
    {
        return Ok(vec![Check::Whole(reg.kinds[p.kind].clone())]);
    }
    let mut run: BTreeSet<usize> = BTreeSet::new();
    let index_of = |label: &str| {
        let i = new.partition_point(|p| p.prefix.as_str() <= label);
        (i > 0 && label.starts_with(new[i - 1].prefix.as_str())).then(|| i - 1)
    };
    let draws = new.iter().any(|p| reg.kinds[p.kind].write == "render");
    let mut read_by: HashMap<[u8; 8], Vec<&str>> = HashMap::new();
    if draws {
        for n in changes.values().flatten() {
            for e in &n.edges {
                read_by.entry(e.to).or_default().push(&n.label);
            }
        }
    }
    for c in changes.keys() {
        run.extend(index_of(c));
        if !draws {
            continue;
        }
        let mut readers: Vec<&str> = ix
            .readers(c)
            .into_iter()
            .map(|(r, _)| r)
            .filter(|r| !changes.contains_key(*r))
            .collect();
        readers.extend(read_by.get(&node_key(c)).into_iter().flatten());
        for r in readers {
            if let Some(i) = index_of(r)
                && reg.kinds[new[i].kind].write == "render"
            {
                run.insert(i);
            }
        }
    }
    let none = BTreeMap::new();
    let before = Over::new(ix, &none);
    let mut out = Vec::new();
    let (mut settled, mut was_settled) = (HashMap::new(), HashMap::new());
    for i in run {
        let p = &new[i];
        let kind = reg.kinds[p.kind].clone();
        let draw = kind.write == "render";
        if draw && !l.render_tools {
            return Err(render_off(
                &format!("{}, {}", "the graph", p.prefix),
                &kind.name,
            ));
        }
        let was = old.iter().any(|o| o.prefix == p.prefix && o.kind == p.kind);
        let fail = |e: String| (400, format!("{}: {e}; nothing changed", p.prefix));
        let mut new_nodes = part_nodes(&g, &p.prefix, &kind, draw).map_err(fail)?;
        let mut old_nodes = (draw && was)
            .then(|| part_nodes(&before, &p.prefix, &kind, true).ok())
            .flatten();
        if draw {
            net_inputs(l, reg, &g, &new, &mut new_nodes, &mut settled).map_err(fail)?;
            if let Some(o) = &mut old_nodes {
                net_inputs(l, reg, &before, old, o, &mut was_settled).map_err(fail)?;
            }
        }
        out.push(Check::Part {
            prefix: p.prefix.clone(),
            kind,
            old: old_nodes,
            new: new_nodes,
        });
    }
    Ok(out)
}

/// E623: a chain part's inputs from a net part (`src/^LABEL` nodes) read
/// what the net settles to, as a run of the graph reads them: a place
/// as its tokens. Each net is settled once (`cache`, by its prefix).
fn net_inputs(
    l: &mut Live,
    reg: &Registry,
    g: &Over,
    parts: &[Part],
    nodes: &mut [Node],
    cache: &mut HashMap<String, HashMap<String, Id>>,
) -> Result<(), String> {
    let src = format!("{}^", ikam_kernel::artifacts::SRC);
    for n in nodes {
        let Some(t) = n.label.strip_prefix(src.as_str()) else {
            continue;
        };
        let i = parts.partition_point(|p| p.prefix.as_str() <= t);
        let Some(p) = i
            .checked_sub(1)
            .map(|i| &parts[i])
            .filter(|p| t.starts_with(p.prefix.as_str()))
        else {
            continue;
        };
        let kind = &reg.kinds[p.kind];
        if !matches!(kind.check.as_str(), "net" | "net_graph") {
            continue;
        }
        if !cache.contains_key(&p.prefix) {
            let part = part_nodes(g, &p.prefix, kind, false)?;
            let vals = crate::flow::settled(l, kind, part, reg.flow.fires)
                .map_err(|e| format!("reads {t}, in {}, which {e}", p.prefix))?;
            cache.insert(p.prefix.clone(), vals);
        }
        if let Some(v) = cache[&p.prefix].get(&t[p.prefix.len()..]) {
            n.target = Target::Content(Arg::Whole(*v));
        }
    }
    Ok(())
}

fn apply_op(l: &mut Live, d: &mut Draft, op: &Json) -> Result<(), String> {
    match field(op, "op")? {
        "set" => op_set(l, d, op),
        "remove" => op_remove(d, op),
        "rename" => op_rename(d, op),
        "connect" => op_connect(d, op),
        "disconnect" => op_disconnect(d, op),
        "put" => op_put(l, d, op, false),
        "delete" => op_put(l, d, op, true),
        o => Err(format!(
            "{o}: not an edit (set, remove, rename, connect, disconnect, put, delete)"
        )),
    }
}

/// Write a batch's edits as its checks say: the graph's kind, or each
/// part's (a net must still read, a chain is drawn and its pages placed),
/// then put in the tree. Nothing changes on a refusal.
fn write(
    l: &mut Live,
    path: &str,
    root: Id,
    changes: BTreeMap<String, Option<Node>>,
    checks: Vec<Check>,
) -> Result<String, String> {
    let n = changes.len();
    let what = match n {
        1 => format!("edited {}", changes.keys().next().unwrap()),
        _ => format!("edited {n} nodes"),
    };
    let new = l
        .repo
        .graph_edit(&root, changes)
        .map_err(|e| e.to_string())?;
    let mut draws = Vec::new();
    for c in checks {
        match c {
            Check::Whole(kind) => {
                match kind.check.as_str() {
                    "net" => {
                        l.repo.net_fragments(&new).map_err(|e| {
                            format!("the net would not read after this ({e}); nothing changed")
                        })?;
                    }
                    "net_graph" => {
                        l.repo.net_at(&new).map_err(|e| {
                            format!("the net would not read after this ({e}); nothing changed")
                        })?;
                    }
                    _ => {}
                }
                if kind.write == "render" {
                    return crate::render::place_edited(l, path, root, new, &format!("{what} in"));
                }
            }
            Check::Part {
                prefix,
                kind,
                old,
                new: nodes,
            } => {
                let net = match kind.check.as_str() {
                    "net" => l.repo.net_fragments_of(nodes.clone()).err(),
                    "net_graph" => l.repo.net_at_nodes(nodes.clone()).err(),
                    _ => None,
                };
                if let Some(e) = net {
                    return Err(format!(
                        "{prefix} would not read as a net after this ({e}); nothing changed"
                    ));
                }
                if kind.write == "render" {
                    let put =
                        |l: &mut Live, n: Vec<Node>| l.repo.put_graph(n).map_err(|e| e.to_string());
                    let old = match old {
                        Some(o) => Some(put(l, o)?),
                        None => None,
                    };
                    draws.push((prefix, old, put(l, nodes)?));
                }
            }
        }
    }
    if !draws.is_empty() {
        return crate::render::place_parts(l, path, new, draws, &format!("{what} in"));
    }
    l.apply_edits(
        vec![Edit::PutGraph {
            path: path.to_string(),
            id: new,
        }],
        &format!("{what} in {path}"),
    )?;
    Ok(format!("{what} in {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn live(name: &str) -> Mutex<Live> {
        let dir = std::env::temp_dir().join(format!("ikam-graphed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.studio = true;
        Mutex::new(l)
    }

    fn call(lv: &Mutex<Live>, method: &str, target: &str, body: &str) -> (u16, String) {
        let (name, query) = target.split_once('?').unwrap_or((target, ""));
        let req = Request {
            method: method.into(),
            path: format!("/api/studio/{name}"),
            query: query.into(),
            headers: vec![("X-Ikam".into(), "1".into())],
            body: body.as_bytes().to_vec(),
        };
        let r = crate::studio::api(lv, name, &req);
        (r.status, String::from_utf8_lossy(&r.body).into_owned())
    }

    fn json(lv: &Mutex<Live>, target: &str) -> Json {
        let (code, body) = call(lv, "GET", target, "");
        assert_eq!(code, 200, "{target}: {body}");
        jsonfmt::parse(&body).unwrap()
    }

    fn post(lv: &Mutex<Live>, body: &str) -> Json {
        let (code, text) = call(lv, "POST", "batch", body);
        assert_eq!(code, 200, "{body}: {text}");
        jsonfmt::parse(&text).unwrap()
    }

    /// `(label, text, [(edge, to)])`: one node of a test graph.
    type Row<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    /// A graph of rows at `path`.
    fn put(lv: &Mutex<Live>, path: &str, nodes: &[Row]) {
        let mut l = lv.lock().unwrap();
        let mut list = Vec::new();
        for (label, t, edges) in nodes {
            let id = l.repo.put_content(t.as_bytes()).unwrap().id;
            list.push(Node {
                label: (*label).into(),
                target: Target::Content(Arg::Whole(id)),
                edges: edges
                    .iter()
                    .map(|(e, to)| Edge {
                        to: node_key(to),
                        label: (*e).into(),
                    })
                    .collect(),
            });
        }
        let g = l.repo.put_graph(list).unwrap();
        l.apply_edits(
            vec![Edit::PutGraph {
                path: path.into(),
                id: g,
            }],
            "a graph",
        )
        .unwrap();
    }

    fn q(v: &[&str]) -> String {
        crate::http::enc(&Json::Arr(v.iter().map(|x| s(x)).collect()).encode())
    }

    fn ids(view: &Json) -> Vec<String> {
        view.get("items")
            .unwrap()
            .as_arr()
            .iter()
            .map(|i| i.get("id").and_then(Json::as_str).unwrap().to_string())
            .collect()
    }

    /// 300 nodes under `a/`, each reading `c`; `b/y` reads `a/x000`.
    fn wide(lv: &Mutex<Live>) {
        let texts: Vec<String> = (0..300).map(|i| format!("x{i:03}")).collect();
        let labels: Vec<String> = (0..300).map(|i| format!("a/x{i:03}")).collect();
        let mut nodes: Vec<Row> = Vec::new();
        let to_c: &[(&str, &str)] = &[("reads", "c")];
        for (l, t) in labels.iter().zip(&texts) {
            nodes.push((l, t, to_c));
        }
        nodes.push(("b/y", "why", &[("from", "a/x000")]));
        nodes.push(("c", "sea", &[]));
        put(lv, "g.graph", &nodes);
    }

    #[test]
    fn a_wide_graph_is_sent_as_groups_and_ranges_of_labels() {
        let lv = live("view");
        wide(&lv);
        let v = json(&lv, "view?path=g.graph");
        assert_eq!(v.get("nodes"), Some(&Json::Num(302.0)));
        assert_eq!(ids(&v), ["g:a/", "n:b/y", "n:c"]);
        let links = v.get("links").unwrap().as_arr();
        let n_of = |from: &str, to: &str| {
            links
                .iter()
                .find(|e| {
                    e.get("from").and_then(Json::as_str) == Some(from)
                        && e.get("to").and_then(Json::as_str) == Some(to)
                })
                .and_then(|e| e.get("n").cloned())
        };
        assert_eq!(n_of("g:a/", "n:c"), Some(Json::Num(300.0)));
        assert_eq!(n_of("n:b/y", "g:a/"), Some(Json::Num(1.0)));
        // Opened, 300 children are more than a screen: ranges of labels.
        let v = json(&lv, &format!("view?path=g.graph&open={}", q(&["g:a/"])));
        let ranges: Vec<String> = ids(&v)
            .into_iter()
            .filter(|i| i.starts_with("b:"))
            .collect();
        assert_eq!(ranges.len(), 43, "{ranges:?}");
        let first = ranges[0].clone();
        let v = json(
            &lv,
            &format!("view?path=g.graph&open={}", q(&["g:a/", &first])),
        );
        let shown = ids(&v);
        assert!(shown.contains(&"n:a/x000".to_string()) && shown.contains(&"n:a/x006".to_string()));
        assert!(!shown.contains(&"n:a/x007".to_string()));
        // A pinned node shows on its own inside a shut group.
        let v = json(&lv, &format!("view?path=g.graph&pin={}", q(&["a/x150"])));
        assert_eq!(ids(&v), ["g:a/", "n:a/x150", "n:b/y", "n:c"]);
        let item = &v.get("items").unwrap().as_arr()[1];
        assert_eq!(item.get("head").and_then(Json::as_str), Some("x150"));
        assert_eq!(item.get("size"), Some(&Json::Num(4.0)));
    }

    #[test]
    fn a_small_graph_shows_open_until_a_group_is_shut() {
        let lv = live("auto");
        put(
            &lv,
            "s.graph",
            &[
                ("a/x", "x", &[("reads", "c")]),
                ("a/y", "y", &[("reads", "c")]),
                ("b/z", "z", &[]),
                ("c", "c", &[]),
            ],
        );
        let v = json(&lv, "view?path=s.graph");
        assert_eq!(v.get("auto"), Some(&Json::Bool(true)));
        assert_eq!(ids(&v), ["n:a/x", "n:a/y", "n:b/z", "n:c"]);
        let v = json(&lv, &format!("view?path=s.graph&shut={}", q(&["g:a/"])));
        assert_eq!(ids(&v), ["g:a/", "n:b/z", "n:c"]);
        // Over the limit, groups start shut.
        wide(&lv);
        let v = json(&lv, "view?path=g.graph");
        assert_eq!(v.get("auto"), Some(&Json::Bool(false)));
    }

    #[test]
    fn one_node_in_full_and_finding_labels() {
        let lv = live("node");
        wide(&lv);
        let n = json(&lv, "node?path=g.graph&label=c");
        assert_eq!(n.get("text").and_then(Json::as_str), Some("sea"));
        assert_eq!(n.get("readers_total"), Some(&Json::Num(300.0)));
        assert_eq!(n.get("readers").unwrap().as_arr().len(), 300);
        let lens = n.get("lens").unwrap();
        assert_eq!(lens.get("view").and_then(Json::as_str), Some("text"));
        let n = json(&lv, "node?path=g.graph&label=b/y");
        let e = &n.get("edges").unwrap().as_arr()[0];
        assert_eq!(e.get("to").and_then(Json::as_str), Some("a/x000"));
        let f = json(&lv, "find?path=g.graph&q=X29&limit=3");
        assert_eq!(f.get("total"), Some(&Json::Num(10.0)));
        assert_eq!(f.get("hits").unwrap().as_arr().len(), 3);
        assert_eq!(call(&lv, "GET", "node?path=g.graph&label=nope", "").0, 404);
        assert_eq!(call(&lv, "GET", "view?path=nothing", "").0, 404);
    }

    #[test]
    fn a_batch_edits_at_once_answers_its_undo_and_patches_the_index() {
        let lv = live("batch");
        wide(&lv);
        let v0 = json(&lv, "view?path=g.graph");
        let ver = v0
            .get("version")
            .and_then(Json::as_str)
            .unwrap()
            .to_string();
        let body = format!(
            r#"{{"path":"g.graph","version":"{ver}","ops":[
              {{"op":"set","node":"d/new","text":"dee","edges":[["reads","c"]]}},
              {{"op":"rename","node":"c","to":"sea"}},
              {{"op":"connect","node":"b/y","to":"d/new","edge":"also"}},
              {{"op":"set","node":"a/x001","text":"changed"}}]}}"#
        );
        let r = post(&lv, &body);
        let changed = r.get("changed").unwrap().as_arr().len();
        assert_eq!(
            changed, 304,
            "300 readers of c, b/y, d/new, c and sea less one a/x001 counted once"
        );
        let after = json(&lv, "node?path=g.graph&label=sea");
        assert_eq!(after.get("text").and_then(Json::as_str), Some("sea"));
        assert_eq!(after.get("readers_total"), Some(&Json::Num(301.0)));
        let x1 = json(&lv, "node?path=g.graph&label=a/x001");
        assert_eq!(x1.get("text").and_then(Json::as_str), Some("changed"));
        let ch = json(&lv, &format!("changes?path=g.graph&since={ver}"));
        assert_eq!(ch.get("added").unwrap().as_arr().len(), 2);
        assert_eq!(ch.get("removed").unwrap().as_arr()[0].as_str(), Some("c"));
        // The undo, sent back as a batch, puts every node back as it was.
        let undo = r.get("undo").unwrap().encode();
        post(&lv, &format!(r#"{{"path":"g.graph","ops":{undo}}}"#));
        let back = json(&lv, "view?path=g.graph");
        assert_eq!(
            back.get("version").and_then(Json::as_str),
            Some(ver.as_str())
        );
        assert_eq!(
            json(&lv, "node?path=g.graph&label=c").get("readers_total"),
            Some(&Json::Num(300.0))
        );
    }

    #[test]
    fn a_batch_against_an_old_version_is_refused_only_where_it_clashes() {
        let lv = live("clash");
        wide(&lv);
        let ver = json(&lv, "view?path=g.graph")
            .get("version")
            .and_then(Json::as_str)
            .unwrap()
            .to_string();
        post(
            &lv,
            r#"{"path":"g.graph","ops":[{"op":"set","node":"c","text":"changed by someone"}]}"#,
        );
        let clash = format!(
            r#"{{"path":"g.graph","version":"{ver}","ops":[{{"op":"set","node":"c","text":"mine"}}]}}"#
        );
        let (code, text) = call(&lv, "POST", "batch", &clash);
        assert_eq!(code, 409, "{text}");
        assert!(text.contains(": c"), "{text}");
        let fine = format!(
            r#"{{"path":"g.graph","version":"{ver}","ops":[{{"op":"set","node":"b/y","text":"mine"}}]}}"#
        );
        post(&lv, &fine);
        assert_eq!(
            json(&lv, "node?path=g.graph&label=c")
                .get("text")
                .and_then(Json::as_str),
            Some("changed by someone")
        );
    }

    #[test]
    fn a_node_still_read_is_removed_only_with_its_edges() {
        let lv = live("remove");
        wide(&lv);
        let (code, text) = call(
            &lv,
            "POST",
            "batch",
            r#"{"path":"g.graph","ops":[{"op":"remove","node":"c"}]}"#,
        );
        assert_eq!(code, 400);
        assert!(text.contains("read by 300"), "{text}");
        post(
            &lv,
            r#"{"path":"g.graph","ops":[{"op":"remove","node":"c","detach":true}]}"#,
        );
        let n = json(&lv, "node?path=g.graph&label=a/x005");
        assert!(n.get("edges").unwrap().as_arr().is_empty());
        let (code, _) = call(
            &lv,
            "POST",
            "batch",
            r#"{"path":"g.graph","ops":[{"op":"fly","node":"c"}]}"#,
        );
        assert_eq!(code, 400);
    }

    #[test]
    fn ordered_inputs_and_kinds_come_from_the_project_spec() {
        let lv = live("order");
        let spec = "apiVersion: ikam/v1\nkind: Build\nspec:\n  studio:\n    kind:\n      ops:\n        \
                    rank: 5\n        head: outputs\n        roles: [n]\n        every: true\n        \
                    order: \"a{i}\"\n";
        {
            let mut l = lv.lock().unwrap();
            let id = l.repo.put_content(spec.as_bytes()).unwrap().id;
            l.apply_edits(
                vec![Edit::Put {
                    path: "studio.yaml".into(),
                    id,
                }],
                "spec",
            )
            .unwrap();
        }
        put(
            &lv,
            "ops.graph",
            &[
                ("outputs", "", &[("o", "n3")]),
                ("n1", "add", &[]),
                ("n2", "mul", &[]),
                ("n3", "sub", &[("a0", "n1"), ("a1", "n2")]),
            ],
        );
        let v = json(&lv, "view?path=ops.graph");
        assert_eq!(v.get("kind").and_then(Json::as_str), Some("ops"));
        post(
            &lv,
            r#"{"path":"ops.graph","ops":[{"op":"set","node":"n4","text":"neg"},{"op":"connect","node":"n3","to":"n4","at":0}]}"#,
        );
        let edges = json(&lv, "node?path=ops.graph&label=n3")
            .get("edges")
            .unwrap()
            .encode();
        let order: Vec<String> = jsonfmt::parse(&edges)
            .unwrap()
            .as_arr()
            .iter()
            .map(|e| {
                let f = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {}", f("label"), f("to"))
            })
            .collect();
        assert_eq!(order, ["a0 n4", "a1 n1", "a2 n2"]);
        post(
            &lv,
            r#"{"path":"ops.graph","ops":[{"op":"disconnect","node":"n3","to":"n1"}]}"#,
        );
        let order: Vec<String> = json(&lv, "node?path=ops.graph&label=n3")
            .get("edges")
            .unwrap()
            .as_arr()
            .iter()
            .map(|e| {
                let f = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {}", f("label"), f("to"))
            })
            .collect();
        assert_eq!(order, ["a0 n4", "a1 n2"]);
        // A label outside the kind's roles would make it another kind.
        let (code, text) = call(
            &lv,
            "POST",
            "batch",
            r#"{"path":"ops.graph","ops":[{"op":"set","node":"zz","text":"?"}]}"#,
        );
        assert_eq!(code, 400);
        assert!(text.contains("starts with n"), "{text}");
    }

    #[test]
    fn a_net_is_drawn_by_its_arcs() {
        let lv = live("arcs");
        {
            let mut l = lv.lock().unwrap();
            let text = "net n 1\nplace a 1\nplace b\nplace c\ntransition go pure: a -> b, 2*c\n";
            let net = ikam_kernel::net::Net::parse(text).unwrap();
            let g = l
                .repo
                .put_net_fragments(&net, ikam_kernel::net::Layout::Tree)
                .unwrap();
            l.apply_edits(
                vec![Edit::PutGraph {
                    path: "n.graph".into(),
                    id: g,
                }],
                "a net",
            )
            .unwrap();
        }
        let v = json(&lv, "view?path=n.graph");
        assert_eq!(v.get("kind").and_then(Json::as_str), Some("net"));
        assert_eq!(v.get("arcs").and_then(Json::as_str), Some("net"));
        let mut got: Vec<String> = v
            .get("links")
            .unwrap()
            .as_arr()
            .iter()
            .map(|e| {
                let f = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {} {}", f("from"), f("label"), f("to"))
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            ["n:p/b out n:t/go", "n:p/c out ×2 n:t/go", "n:t/go in n:p/a"]
        );
    }

    #[test]
    fn a_net_must_still_read_and_a_chain_needs_the_render_tools() {
        let lv = live("checks");
        put(
            &lv,
            "c.graph",
            &[
                ("src/a", "words", &[]),
                ("out/a", "a.txt", &[("in/000", "src/a")]),
            ],
        );
        let (code, text) = call(
            &lv,
            "POST",
            "batch",
            r#"{"path":"c.graph","ops":[{"op":"set","node":"src/a","text":"new"}]}"#,
        );
        assert_eq!(code, 403, "{text}");
        put(
            &lv,
            "n.graph",
            &[("net", "not a net head", &[]), ("p/a", "place a", &[])],
        );
        let (code, text) = call(
            &lv,
            "POST",
            "batch",
            r#"{"path":"n.graph","ops":[{"op":"set","node":"t/b","text":"x"}]}"#,
        );
        assert_eq!(code, 400, "{text}");
        assert!(text.contains("would not read"), "{text}");
        // No header: no change (a link or a form cannot send one).
        let req = Request {
            method: "POST".into(),
            path: "/api/studio/batch".into(),
            query: String::new(),
            headers: Vec::new(),
            body: b"{}".to_vec(),
        };
        assert_eq!(crate::studio::api(&lv, "batch", &req).status, 403);
    }

    /// E620: a net, a render chain and plain data in one graph, each part
    /// read, checked and drawn as its own kind.
    #[test]
    fn one_graph_holds_a_net_a_chain_and_plain_data() {
        let lv = live("mixed");
        {
            let mut l = lv.lock().unwrap();
            l.render_tools = true;
            let net = ikam_kernel::net::Net::parse(
                "net n 1\nplace a 1\nplace b\ntransition go pure: a -> b\n",
            )
            .unwrap();
            let g = l
                .repo
                .put_net_fragments(&net, ikam_kernel::net::Layout::Tree)
                .unwrap();
            let mut nodes = Vec::new();
            for mut n in l.repo.graph_nodes(&g).unwrap() {
                n.label = format!("orders/{}", n.label);
                for e in &mut n.edges {
                    let to = e.label.split_once(' ').unwrap().1;
                    e.to = node_key(&format!("orders/{to}"));
                }
                nodes.push(n);
            }
            let csv = l
                .repo
                .put_content(b"Site,Q3\nNorth,165\nHill,81\n")
                .unwrap()
                .id;
            nodes.push(Node {
                label: "data/sales.csv".into(),
                target: Target::Content(Arg::Whole(csv)),
                edges: Vec::new(),
            });
            let g = l.repo.put_graph(nodes).unwrap();
            l.apply_edits(
                vec![Edit::PutGraph {
                    path: "m.graph".into(),
                    id: g,
                }],
                "a mixed graph",
            )
            .unwrap();
        }
        // A chain made in a folder of the graph, reading data outside it.
        let a = post(
            &lv,
            r#"{"path":"m.graph","ops":[
              {"op":"set","node":"report/op/total","text":"sum\ncol=Q3\nin=sales\n","inputs":["data/sales.csv"]},
              {"op":"set","node":"report/out/total","text":"out/total.txt","inputs":["report/op/total"]},
              {"op":"set","node":"notes/why.md","text":"Why Q3 grew.","edges":[["cites","data/sales.csv"]]}]}"#,
        );
        let said = a.get("summary").and_then(Json::as_str).unwrap();
        assert!(
            said.contains("report/") && said.contains("out/total.txt"),
            "{said}"
        );
        let file = |lv: &Mutex<Live>, path: &str| {
            let mut l = lv.lock().unwrap();
            let Some((Kind::File, id)) = l.stat(path).unwrap() else {
                panic!("{path}: no file")
            };
            String::from_utf8(l.read(&id).unwrap().to_vec()).unwrap()
        };
        assert_eq!(file(&lv, "out/total.txt"), "246");
        // E623: a chain that reads a net's place is checked on what the
        // place settles to, as a run of the graph reads it: `go` fires,
        // so `b` holds one token.
        post(
            &lv,
            r#"{"path":"m.graph","ops":[
              {"op":"set","node":"report/op/ready","text":"sum\ncol=count\n","inputs":["orders/p/b"]},
              {"op":"set","node":"report/out/ready","text":"out/ready.txt","inputs":["report/op/ready"]}]}"#,
        );
        assert_eq!(file(&lv, "out/ready.txt"), "1");
        let v = json(&lv, "view?path=m.graph");
        assert_eq!(v.get("kind").and_then(Json::as_str), Some("mixed"));
        let parts: Vec<String> = v
            .get("parts")
            .unwrap()
            .as_arr()
            .iter()
            .map(|p| {
                let f = |k: &str| p.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {} {}", f("prefix"), f("kind"), f("arcs"))
            })
            .collect();
        assert_eq!(parts, ["orders/ net net", "report/ chain stored"]);
        let links: Vec<String> = v
            .get("links")
            .unwrap()
            .as_arr()
            .iter()
            .map(|e| {
                let f = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {} {}", f("from"), f("label"), f("to"))
            })
            .collect();
        assert!(
            links.contains(&"n:orders/t/go in n:orders/p/a".to_string()),
            "{links:?}"
        );
        assert!(
            links.contains(&"n:report/op/total in/000 n:data/sales.csv".to_string()),
            "{links:?}"
        );
        assert!(!links.iter().any(|l| l.contains(" next ")), "{links:?}");
        let n = json(&lv, "node?path=m.graph&label=report/op/total");
        let f = |n: &Json, k: &str| n.get(k).and_then(Json::as_str).map(str::to_string);
        assert_eq!(f(&n, "kind").as_deref(), Some("chain"));
        assert_eq!(f(&n, "part").as_deref(), Some("report/"));
        assert_eq!(f(&n, "role").as_deref(), Some("report/op/"));
        assert_eq!(f(&n, "order").as_deref(), Some("in/{i:03}"));
        let d = json(&lv, "node?path=m.graph&label=data/sales.csv");
        assert_eq!(f(&d, "kind").as_deref(), Some("graph"));
        assert_eq!(
            d.get("reach").map(|r| r.as_arr().len()),
            Some(1),
            "{}",
            d.encode()
        );
        // Data the chain reads, edited: the chain's check runs and its page
        // is drawn again.
        post(
            &lv,
            r#"{"path":"m.graph","ops":[{"op":"set","node":"data/sales.csv","text":"Site,Q3\nNorth,200\nHill,81\n"}]}"#,
        );
        assert_eq!(file(&lv, "out/total.txt"), "281");
        // Plain data no part reads: nothing is drawn.
        let a = post(
            &lv,
            r#"{"path":"m.graph","ops":[{"op":"set","node":"notes/why.md","text":"Why."}]}"#,
        );
        assert!(
            !a.get("summary")
                .and_then(Json::as_str)
                .unwrap()
                .contains("drew")
        );
        // Each part keeps its kind's rules.
        let refused = |body: &str, code: u16, has: &str| {
            let (c, text) = call(&lv, "POST", "batch", body);
            assert_eq!(c, code, "{text}");
            assert!(text.contains(has), "{text}");
        };
        refused(
            r#"{"path":"m.graph","ops":[{"op":"set","node":"orders/t/go","text":"x"}]}"#,
            400,
            "orders/ would not read as a net",
        );
        refused(
            r#"{"path":"m.graph","ops":[{"op":"set","node":"orders/notes","text":"x"}]}"#,
            400,
            "starts with orders/p/, orders/t/",
        );
        refused(
            r#"{"path":"m.graph","ops":[{"op":"remove","node":"orders/net","detach":true}]}"#,
            400,
            "orders/ is a net: after this it has no orders/net",
        );
        refused(
            r#"{"path":"m.graph","ops":[{"op":"set","node":"report/op/total","text":"sum\ncol=Nope\nin=sales\n"}]}"#,
            400,
            "report/",
        );
        assert_eq!(file(&lv, "out/total.txt"), "281");
        // E621: every node and edge reads as a semantic link. A net's place
        // may link to anything: the link is free, so the net still reads,
        // and it is drawn with the relation it stands for.
        post(
            &lv,
            r#"{"path":"m.graph","ops":[{"op":"connect","node":"orders/p/a","to":"notes/why.md","edge":"evidence"},{"op":"connect","node":"report/op/total","to":"notes/why.md","edge":"describes"}]}"#,
        );
        assert_eq!(file(&lv, "out/total.txt"), "281");
        let v = json(&lv, "view?path=m.graph");
        let rels: Vec<String> = v
            .get("links")
            .unwrap()
            .as_arr()
            .iter()
            .map(|e| {
                let f = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                format!("{} {} {}", f("from"), f("rel"), f("to"))
            })
            .collect();
        for want in [
            "n:orders/t/go consumes n:orders/p/a",
            "n:orders/p/b produced_by n:orders/t/go",
            "n:report/op/total reads n:data/sales.csv",
            "n:orders/p/a evidence n:notes/why.md",
        ] {
            assert!(rels.contains(&want.to_string()), "{want}: {rels:?}");
        }
        let a = json(&lv, "node?path=m.graph&label=orders/p/a");
        assert_eq!(f(&a, "type").as_deref(), Some("place"));
        let sem = a.get("semantics").unwrap().encode();
        assert!(sem.contains(r#""rel":"part_of","to":"orders/""#), "{sem}");
        assert!(
            sem.contains(r#""rel":"consumes","from":"orders/t/go","to":"orders/p/a""#),
            "{sem}"
        );
        let edges = a.get("edges").unwrap().encode();
        assert!(
            edges.contains(r#""rel":"then","flow":"none","own":true"#),
            "{edges}"
        );
        assert!(
            edges.contains(r#""rel":"evidence","flow":"watch","own":false"#),
            "{edges}"
        );
        let t = json(&lv, "node?path=m.graph&label=report/op/total");
        assert_eq!(f(&t, "type").as_deref(), Some("operation"));
        assert!(
            t.get("edges")
                .unwrap()
                .encode()
                .contains(r#""rel":"reads","flow":"bind","own":true"#)
        );
        let d = json(&lv, "node?path=m.graph&label=data/sales.csv");
        assert_eq!(f(&d, "type").as_deref(), Some("csv"));
        assert!(
            d.get("semantics")
                .unwrap()
                .encode()
                .contains(r#""rel":"part_of","to":"data/""#)
        );
        assert!(
            d.get("readers")
                .unwrap()
                .encode()
                .contains(r#""rel":"reads""#)
        );
        // The net's own links still keep its rules.
        refused(
            r#"{"path":"m.graph","ops":[{"op":"disconnect","node":"orders/p/a","to":"orders/p/b","edge":"next p/b"}]}"#,
            400,
            "orders/ would not read as a net",
        );
        lv.lock().unwrap().render_tools = false;
        refused(
            r#"{"path":"m.graph","ops":[{"op":"set","node":"data/sales.csv","text":"Site,Q3\nNorth,1\n"}]}"#,
            403,
            "render tools",
        );
    }

    /// E616 timings (`cargo test --release --bin ikam bench_editor --
    /// --ignored --nocapture`): a graph of N nodes in folders of 1,000,
    /// each reading the two before it, through the editor's calls and
    /// through E615's whole-graph call.
    #[test]
    #[ignore]
    fn bench_editor() {
        for n in [2_000usize, 20_000, 200_000] {
            let lv = live(&format!("bench{n}"));
            {
                let mut l = lv.lock().unwrap();
                let label = |i: usize| format!("d{:03}/f{:04}", i / 1000, i % 1000);
                let nodes: Vec<Node> = (0..n)
                    .map(|i| Node {
                        label: label(i),
                        target: Target::Inline(
                            format!("fragment {i} of the bench graph").into_bytes(),
                        ),
                        edges: (1..=2)
                            .filter(|k| i >= *k)
                            .map(|k| Edge {
                                to: node_key(&label(i - k)),
                                label: format!("in/{k:03}"),
                            })
                            .collect(),
                    })
                    .collect();
                let g = l.repo.put_graph(nodes).unwrap();
                l.apply_edits(
                    vec![Edit::PutGraph {
                        path: "b.graph".into(),
                        id: g,
                    }],
                    "bench",
                )
                .unwrap();
            }
            let time = |what: &str, target: &str| {
                let t = std::time::Instant::now();
                let (code, body) = call(&lv, "GET", target, "");
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(code, 200, "{what}: {body}");
                println!("E616 n={n} {what}: {ms:.2} ms, {} bytes", body.len());
                body
            };
            let cold = time("view cold (index built)", "view?path=b.graph");
            let cold = jsonfmt::parse(&cold).unwrap();
            let before = cold
                .get("version")
                .and_then(Json::as_str)
                .unwrap()
                .to_string();
            time("view warm", "view?path=b.graph");
            let opened = time(
                "view one folder open",
                &format!("view?path=b.graph&open={}", q(&["g:d001/"])),
            );
            assert!(opened.contains("\"d001/f0000\""), "the folder did not open");
            time("node", "node?path=b.graph&label=d001/f0500");
            time("find", "find?path=b.graph&q=f099");
            let t = std::time::Instant::now();
            let body = r#"{"path":"b.graph","ops":[{"op":"set","node":"d000/f0001","text":"edited"},{"op":"connect","node":"d000/f0002","to":"d000/f0009","edge":"also"}]}"#;
            let (code, text) = call(&lv, "POST", "batch", body);
            assert_eq!(code, 200, "{text}");
            println!(
                "E616 n={n} batch of 2 edits: {:.2} ms",
                t.elapsed().as_secs_f64() * 1000.0
            );
            time("view after the batch (index patched)", "view?path=b.graph");
            let changed = time(
                "changes made by the batch",
                &format!("changes?path=b.graph&since={before}"),
            );
            assert!(changed.contains("d000/f0001"), "{changed}");
            time("E615 whole graph", "graph?path=b.graph");
        }
    }
}
