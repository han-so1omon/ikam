//! E615: the studio (off; `ikam live --studio`, a host's `studio NAME`):
//! one editor, at `/studio`, for a project's artifacts, the fragments they
//! are drawn from and the graphs that hold them.
//!
//! - A render chain (E566) opens on a canvas: each page it draws, at a
//!   desktop, tablet or phone width. Clicking a word selects the fragment
//!   it came from and double-clicking edits it in place. Through the ops
//!   that drew it (a table, a paragraph of notes, one field of a row, a
//!   chart), a word is traced back to its source, and the edit goes there:
//!   a file the chain's spec reads is written and the spec drawn again; a
//!   fragment held only in the graph (a decomposed page's line of words, a
//!   design fragment) is edited with `render_edit`. Either way every page
//!   that reads the fragment is drawn again, and only those.
//! - Design: the colours and sizes in a page's styles (custom properties
//!   first) are knobs, previewed in the page while they move and saved to
//!   the fragment that holds them; a check lists text below AA contrast.
//! - Any graph in the tree (a chain, a net kept as fragments, any other)
//!   opens as a diagram of its nodes and edges, and a node's fragment is
//!   edited in the inspector: a chain's through `render_edit`, a net's
//!   checked to still read as a net, any other's written as given.
//! - Any file opens as a fragment: html and svg on the canvas with their
//!   words editable in place, a table as a grid, other text as text.
//!
//! Edits take the paths that already check roles: WebDAV for files,
//! `/api/tool/render*` for chains and `POST /api/studio/graph` for other
//! graphs, which a host counts as a write. A reader gets the same views
//! with nothing that changes the project. Pages are drawn in a frame whose
//! own policy turns scripts, forms and loads from other sites off.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Mutex;

use ikam_kernel::artifacts::{self, Chain, OUT, SRC, Select, Step};
use ikam_kernel::spec::Loc;
use ikam_kernel::{Arg, Edge, Edit, Id, Kind, Node, Target, node_key};

use crate::http::{Request, Response};
use crate::json::{self as jsonfmt, Json};
use crate::live::{Live, norm};

/// What `/studio` answers while the studio is off.
pub const OFF: &str = "the studio is off; start ikam live with --studio (E615)";

const STYLE: &str = include_str!("studio/studio.css");
const SCRIPT: &str = include_str!("studio/studio.js");
/// E618: the graph editor, mounted by the studio in its Graph view.
const GRAPH_STYLE: &str = include_str!("studio/graph.css");
const GRAPH_SCRIPT: &str = include_str!("studio/graph.js");

/// A fragment's text is sent whole up to this size, and named past it.
const MAX_TEXT: usize = 256 * 1024;
/// At most this many files and graphs are listed.
const MAX_LIST: usize = 5000;
/// Folders deeper than this are not listed.
const MAX_DEPTH: usize = 64;

/// The policy put first in every page the canvas draws: no scripts, no
/// forms, nothing loaded from another site.
pub const FRAME_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline' 'self'; \
img-src 'self' data:; font-src 'self' data:; form-action 'none'";

/// `GET /studio[?open=PATH]`: the editor. `write` is whether the user may
/// change the project; `render` whether the render tools are on.
pub fn page(open: &str, write: bool, render: bool, patches: bool) -> Response {
    let boot = Json::Obj(vec![
        ("open".into(), Json::Str(open.to_string())),
        ("write".into(), Json::Bool(write)),
        ("render".into(), Json::Bool(render)),
        // E911: specs are saved through the patch route.
        ("patches".into(), Json::Bool(patches)),
    ]);
    let html = format!(
        "<!doctype html><meta charset=utf-8><base href=\"/\"><meta name=viewport content=\"width=device-width,initial-scale=1\">\
<title>Studio</title><style>{STYLE}\n{GRAPH_STYLE}</style><div id=app></div>\
<script>const BOOT={};\n{GRAPH_SCRIPT}\n{SCRIPT}</script>",
        in_script(&boot.encode())
    );
    Response::new(200).body("text/html; charset=utf-8", html.into_bytes())
}

/// JSON text inside a `<script>` element: nothing in it can close the
/// element (E602's rule, for a JSON value).
fn in_script(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// `/api/studio/NAME`: `project` (the files and graphs), `graph` (one
/// graph's nodes, edges and artifacts), `canvas` (a page marked for the
/// canvas) and, with POST, `graph` (edit a node of a graph that is not a
/// chain); and the graph editor's `view`, `node`, `find`, `changes` and,
/// with POST, `batch` (E616-E617, `graphed.rs`).
pub fn api(live: &Mutex<Live>, name: &str, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.studio {
        return Response::text(404, OFF);
    }
    let r = match (req.method.as_str(), name) {
        ("GET", "project") => project(&mut l),
        ("GET", "graph") => {
            let spec = req.param("spec").filter(|s| !s.is_empty());
            graph(
                &mut l,
                &req.param("path").unwrap_or_default(),
                spec.as_deref(),
            )
        }
        ("GET", "canvas") => canvas(&mut l, req),
        ("GET", "view" | "node" | "find" | "changes" | "decompose" | "flow")
        | ("POST", "batch") => {
            return crate::graphed::api(&mut l, name, req);
        }
        ("POST", "graph") => {
            if req.header("x-ikam").is_none() {
                return Response::text(403, "missing X-Ikam header");
            }
            return match edit_graph(&mut l, &req.body) {
                Ok(t) => Response::text(200, t),
                Err(e) => Response::text(400, e),
            };
        }
        _ => return Response::text(404, "no such call"),
    };
    match r {
        Ok(j) => Response::new(200).body("application/json", j.encode()),
        Err(e) => Response::text(404, e),
    }
}

pub(crate) fn s(x: &str) -> Json {
    Json::Str(x.to_string())
}

pub(crate) fn obj(fields: Vec<(&str, Json)>) -> Json {
    Json::Obj(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn walk(
    l: &mut Live,
    tree: Id,
    prefix: &str,
    depth: usize,
    out: &mut Vec<(String, Kind, Id)>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    for e in l.entries(&tree)?.iter() {
        if out.len() >= MAX_LIST {
            return Ok(());
        }
        let path = format!("{prefix}{}", e.name);
        match e.kind {
            Kind::Tree => walk(l, e.id, &format!("{path}/"), depth + 1, out)?,
            k => out.push((path, k, e.id)),
        }
    }
    Ok(())
}

/// The Render specs in `files`, by path.
fn specs(l: &mut Live, files: &[(String, Kind, Id)]) -> Vec<(String, Chain)> {
    let mut out = Vec::new();
    for (path, kind, id) in files {
        if *kind != Kind::File || !(path.ends_with(".yaml") || path.ends_with(".yml")) {
            continue;
        }
        let Ok(b) = l.read(id) else { continue };
        let Ok(t) = std::str::from_utf8(&b) else {
            continue;
        };
        if !t.contains("Render") {
            continue;
        }
        if let Ok(c) = Chain::parse(t) {
            out.push((path.clone(), c));
        }
    }
    out
}

/// The spec among `specs` that draws the same artifacts, to the same
/// paths, as the chain drawn as `drawn`.
fn spec_for<'a>(
    specs: &'a [(String, Chain)],
    drawn: &artifacts::Drawn,
) -> Option<&'a (String, Chain)> {
    let ours: BTreeSet<(String, String)> = drawn
        .artifacts()
        .into_iter()
        .map(|(name, (path, _))| (name, path))
        .collect();
    if ours.is_empty() {
        return None;
    }
    specs.iter().find(|(_, c)| {
        let theirs: BTreeSet<(String, String)> = c
            .artifacts
            .iter()
            .map(|(n, a)| (n.clone(), a.to.clone()))
            .collect();
        theirs == ours
    })
}

/// `GET /api/studio/project`: every file and graph in the tree; for each
/// chain, the pages it draws and the spec it is drawn from (the Render
/// spec in the tree that draws the same pages to the same paths).
fn project(l: &mut Live) -> Result<Json, String> {
    let mut all = Vec::new();
    let work = l.work;
    walk(l, work, "", 0, &mut all)?;
    let specs = specs(l, &all);
    let mut files = Vec::new();
    let mut graphs = Vec::new();
    let mut drawn_by: BTreeMap<String, String> = BTreeMap::new();
    let reg = crate::graphed::registry(l)?;
    for (path, kind, id) in &all {
        if *kind != Kind::Graph {
            continue;
        }
        let nodes = l.repo.graph_nodes(id).map_err(|e| e.to_string())?;
        let k = reg.kind_of(nodes.iter().map(|n| n.label.as_str()));
        let mut fields = vec![
            ("path", s(path)),
            ("kind", s(&k.name)),
            ("nodes", Json::Num(nodes.len() as f64)),
        ];
        if k.check == "draw"
            && let Ok((d, _)) = artifacts::draw(&mut l.repo, *id)
        {
            let pages: Vec<Json> = d
                .artifacts()
                .into_iter()
                .map(|(name, (to, _))| {
                    drawn_by.insert(to.clone(), path.clone());
                    obj(vec![("name", s(&name)), ("path", s(&to))])
                })
                .collect();
            fields.push(("pages", Json::Arr(pages)));
            if let Some((sp, _)) = spec_for(&specs, &d) {
                fields.push(("spec", s(sp)));
            }
        }
        graphs.push(obj(fields));
    }
    for (path, kind, _) in &all {
        if *kind != Kind::File {
            continue;
        }
        let mut f = vec![("path", s(path))];
        if let Some(g) = drawn_by.get(path) {
            f.push(("drawn_by", s(g)));
        }
        if specs.iter().any(|(p, _)| p == path) {
            f.push(("spec", Json::Bool(true)));
        }
        files.push(obj(f));
    }
    Ok(obj(vec![
        ("files", Json::Arr(files)),
        ("graphs", Json::Arr(graphs)),
        ("listed_all", Json::Bool(all.len() < MAX_LIST)),
    ]))
}

fn select_text(s: &Select) -> String {
    match s {
        Select::Whole => "whole".into(),
        Select::Block(n) => format!("block:{n}"),
        Select::Lines(a, b) => format!("lines:{a}-{b}"),
        Select::Header => "header".into(),
        Select::Row(k) => format!("row:{k}"),
    }
}

/// A node's bytes: its content, or an inline target.
fn bytes_of(l: &mut Live, n: &Node) -> Option<Vec<u8>> {
    match &n.target {
        Target::Content(Arg::Whole(id)) => l.read(id).ok().map(|b| b.to_vec()),
        Target::Inline(b) => Some(b.clone()),
        _ => None,
    }
}

/// A node's inputs (or a graph node's edges) in label order.
fn edges_of(n: &Node) -> Vec<&Edge> {
    let mut e: Vec<&Edge> = n.edges.iter().collect();
    e.sort_by(|a, b| a.label.cmp(&b.label));
    e
}

/// Each source's file and part, by label, and the spec's path.
pub(crate) type Origins = (BTreeMap<String, (String, String)>, Option<String>);

/// The file and part each source of the chain drawn as `d` reads, by the
/// Render spec at `spec`, and that spec's path. A spec that does not draw
/// the same pages to the same paths is not this chain's: nothing then.
pub(crate) fn origins(l: &mut Live, spec: &str, d: &artifacts::Drawn) -> Result<Origins, String> {
    let mut origin: BTreeMap<String, (String, String)> = BTreeMap::new();
    let sp = norm(spec);
    let text = match l.stat(&sp)? {
        Some((Kind::File, id)) => String::from_utf8(l.read(&id)?.to_vec()).ok(),
        _ => None,
    };
    let Some(c) = text.and_then(|t| Chain::parse(&t).ok()) else {
        return Ok((origin, None));
    };
    let pair = [(sp.clone(), c)];
    let Some((_, c)) = spec_for(&pair, d) else {
        return Ok((origin, None));
    };
    for (name, step) in &c.steps {
        if let Step::Source { from, select } = step
            && let Loc::Path { path, rev: None } = &from.loc
        {
            origin.insert(format!("{SRC}{name}"), (path.clone(), select_text(select)));
        }
    }
    Ok((origin, Some(sp)))
}

/// `GET /api/studio/graph?path=G[&spec=S]`: the graph at `G`, its nodes
/// with their edges and text, and for a chain the pages it draws, which
/// pages read each node and, with the chain's spec `S`, the file and part
/// each source reads.
fn graph(l: &mut Live, path: &str, spec: Option<&str>) -> Result<Json, String> {
    let path = norm(path);
    let Some((Kind::Graph, root)) = l.stat(&path)? else {
        return Err(format!("{path}: no graph there"));
    };
    let nodes = l.repo.graph_nodes(&root).map_err(|e| e.to_string())?;
    let keys: HashMap<[u8; 8], String> = nodes
        .iter()
        .map(|n| (node_key(&n.label), n.label.clone()))
        .collect();
    let reg = crate::graphed::registry(l)?;
    let k = reg.kind_of(nodes.iter().map(|n| n.label.as_str())).clone();
    let kind = k.name.as_str();
    let drawn = (k.check == "draw")
        .then(|| artifacts::draw(&mut l.repo, root).ok().map(|(d, _)| d))
        .flatten();
    let (origin, spec_used) = match (spec, &drawn) {
        (Some(sp), Some(d)) => origins(l, sp, d)?,
        _ => (BTreeMap::new(), None),
    };
    let mut out_nodes = Vec::new();
    for n in &nodes {
        let b = bytes_of(l, n);
        let mut f = vec![("label", s(&n.label))];
        let edges: Vec<Json> = edges_of(n)
            .iter()
            .map(|e| {
                obj(vec![
                    ("label", s(&e.label)),
                    ("to", keys.get(&e.to).map_or(Json::Null, |t| s(t))),
                ])
            })
            .collect();
        f.push(("edges", Json::Arr(edges)));
        match &b {
            Some(b) => {
                f.push(("size", Json::Num(b.len() as f64)));
                match std::str::from_utf8(b) {
                    Ok(t) if b.len() <= MAX_TEXT => f.push(("text", s(t))),
                    Ok(_) => f.push(("cut", Json::Bool(true))),
                    Err(_) => f.push(("binary", Json::Bool(true))),
                }
            }
            None => f.push(("size", Json::Null)),
        }
        if let Some(d) = &drawn {
            let reach: Vec<Json> = d.reach(&n.label).iter().map(|x| s(x)).collect();
            f.push(("reach", Json::Arr(reach)));
        }
        if let Some((file, sel)) = origin.get(&n.label) {
            f.push(("file", s(file)));
            f.push(("select", s(sel)));
        }
        out_nodes.push(obj(f));
    }
    let mut fields = vec![
        ("path", s(&path)),
        ("kind", s(kind)),
        ("version", s(&root.to_hex())),
        ("nodes", Json::Arr(out_nodes)),
    ];
    if let Some(d) = &drawn {
        let pages: Vec<Json> = d
            .artifacts()
            .into_iter()
            .map(|(name, (to, _))| obj(vec![("name", s(&name)), ("path", s(&to))]))
            .collect();
        fields.push(("pages", Json::Arr(pages)));
    } else if k.check == "draw" {
        fields.push(("draws", Json::Bool(false)));
    }
    if let Some(sp) = spec_used {
        fields.push(("spec", s(&sp)));
    }
    Ok(obj(fields))
}

/// The runs of `b` (text between tags, one line, as `markup::split` takes
/// them, so a decomposed page's run N is its fragment `_tNNNN`), whether
/// each sits in an element whose text is not markup (style, script,
/// title, textarea), and at which positions a mark may go: not inside a
/// tag and not inside such an element.
pub struct Scan {
    pub runs: Vec<(Range<usize>, bool)>,
    pub ok: Vec<bool>,
}

const RAW: [&str; 4] = ["style", "script", "title", "textarea"];

pub fn scan(b: &[u8]) -> Scan {
    let mut runs = Vec::new();
    let mut ok = vec![false; b.len() + 1];
    let mut raw: Option<&str> = None;
    let mut at = 0;
    while at < b.len() {
        let end = b[at..]
            .iter()
            .position(|&c| c == b'<')
            .map_or(b.len(), |e| at + e);
        let run = &b[at..end];
        if raw.is_none() {
            for p in ok.iter_mut().take(end + 1).skip(at) {
                *p = true;
            }
        }
        if !run.is_empty() && !run.contains(&b'\n') {
            runs.push((at..end, raw.is_some()));
        }
        at = end;
        if at >= b.len() {
            break;
        }
        let tag_end = b[at..]
            .iter()
            .position(|&c| c == b'>')
            .map_or(b.len(), |e| at + e + 1);
        let tag = &b[at..tag_end];
        let name = |t: &[u8]| -> String {
            t.iter()
                .take_while(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase() as char)
                .collect()
        };
        match raw {
            Some(r) => {
                if tag.starts_with(b"</") && name(&tag[2..]) == r {
                    raw = None;
                }
            }
            None => {
                let n = name(&tag[1..]);
                if let Some(r) = RAW.iter().find(|r| **r == n)
                    && !tag.ends_with(b"/>")
                {
                    raw = Some(r);
                }
            }
        }
        at = tag_end;
        if raw.is_none() && at <= b.len() {
            ok[at] = true;
        }
    }
    if raw.is_none() {
        ok[b.len()] = true;
    }
    Scan { runs, ok }
}

/// A mark for the canvas: a run (`r`), a region's start (`b`) or end (`e`).
struct Mark {
    at: usize,
    order: u8,
    size: usize,
    text: String,
}

/// `b` with marks the canvas finds: `<!--ikam r=N-->` before run N's words
/// (runs listed in `runs`), `<!--ikam b=K-->` and `<!--ikam e=K-->` around
/// region K, the frame policy after the doctype and `<!--ikam head-->`
/// after it, where the canvas puts the page's base.
pub fn annotate(
    b: &[u8],
    runs: &[(usize, Range<usize>)],
    regions: &[(usize, Range<usize>)],
) -> String {
    let mut marks = Vec::new();
    for (k, r) in regions {
        let size = r.len();
        marks.push(Mark {
            at: r.start,
            order: 1,
            size: usize::MAX - size,
            text: format!("<!--ikam b={k}-->"),
        });
        marks.push(Mark {
            at: r.end,
            order: 0,
            size,
            text: format!("<!--ikam e={k}-->"),
        });
    }
    for (i, r) in runs {
        marks.push(Mark {
            at: r.start,
            order: 2,
            size: 0,
            text: format!("<!--ikam r={i}-->"),
        });
    }
    marks.sort_by_key(|a| (a.at, a.order, a.size));
    let head = doctype_end(b);
    let mut out = Vec::with_capacity(b.len() + marks.len() * 20 + 256);
    let mut at = 0;
    let put_head = |out: &mut Vec<u8>| {
        out.extend_from_slice(
            format!(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"{FRAME_POLICY}\"><!--ikam head-->"
            )
            .as_bytes(),
        );
    };
    let mut headed = false;
    for m in &marks {
        if !headed && m.at >= head {
            out.extend_from_slice(&b[at..head]);
            at = head;
            put_head(&mut out);
            headed = true;
        }
        out.extend_from_slice(&b[at..m.at]);
        at = m.at;
        out.extend_from_slice(m.text.as_bytes());
    }
    if !headed {
        out.extend_from_slice(&b[at..head.max(at)]);
        at = head.max(at);
        put_head(&mut out);
    }
    out.extend_from_slice(&b[at..]);
    String::from_utf8_lossy(&out).into_owned()
}

/// Where the head marks go: after a leading `<!doctype ...>` (so the page
/// keeps its mode), or at the start.
fn doctype_end(b: &[u8]) -> usize {
    let lead = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    let rest = &b[lead..];
    if rest.len() > 9 && rest[..9].eq_ignore_ascii_case(b"<!doctype") {
        rest.iter()
            .position(|&c| c == b'>')
            .map_or(0, |e| lead + e + 1)
    } else {
        0
    }
}

/// `GET /api/studio/canvas?path=F` or `?graph=G&page=NAME`: a page marked
/// for the canvas (see `annotate`), with what each mark stands for: for a
/// file, each run's byte range (an edit replaces it); for a chain's page,
/// each run's fragment (a decomposed page) and each region's node (what a
/// `slots` op filled each hole with).
fn canvas(l: &mut Live, req: &Request) -> Result<Json, String> {
    if let Some(g) = req.param("graph") {
        let g = norm(&g);
        let page = req.param("page").unwrap_or_default();
        let Some((Kind::Graph, root)) = l.stat(&g)? else {
            return Err(format!("{g}: no graph there"));
        };
        let (d, _) = artifacts::draw(&mut l.repo, root).map_err(|e| format!("{g}: {e}"))?;
        let out = format!("{OUT}{page}");
        let id = d
            .value(&out)
            .ok_or_else(|| format!("{g}: no page {page}"))?;
        let b = l.read(&id)?.to_vec();
        let node = |l: &mut Live, label: &str| -> Result<Option<Node>, String> {
            l.repo.graph_node(&root, label).map_err(|e| e.to_string())
        };
        let nodes = l.repo.graph_nodes(&root).map_err(|e| e.to_string())?;
        let keys: HashMap<[u8; 8], String> = nodes
            .iter()
            .map(|n| (node_key(&n.label), n.label.clone()))
            .collect();
        let label = |e: &Edge| keys.get(&e.to).cloned().unwrap_or_default();
        let top = node(l, &out)?
            .and_then(|n| edges_of(&n).first().map(|e| label(e)))
            .unwrap_or_default();
        let top_node = node(l, &top)?;
        let op = top_node
            .as_ref()
            .and_then(|n| bytes_of(l, n))
            .unwrap_or_default();
        let op_name = op
            .split(|&c| c == b'\n')
            .next()
            .unwrap_or_default()
            .to_vec();
        let sc = scan(&b);
        let mut runs = Vec::new();
        let mut run_json = Vec::new();
        let mut regions = Vec::new();
        let mut region_json = Vec::new();
        if op_name == b"markup-build" {
            // A decomposed page: run N is the fragment its join's input N.
            let ins: Vec<String> = top_node
                .as_ref()
                .map(|n| edges_of(n).iter().map(|e| label(e)).collect())
                .unwrap_or_default();
            let lines: Vec<String> = match ins.get(1) {
                Some(j) => node(l, j)?
                    .map(|n| edges_of(&n).iter().map(|e| label(e)).collect())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            if lines.len() == sc.runs.len() {
                for (i, (r, raw)) in sc.runs.iter().enumerate() {
                    if *raw || b[r.clone()].iter().all(|c| c.is_ascii_whitespace()) {
                        continue;
                    }
                    runs.push((run_json.len(), r.clone()));
                    run_json.push(obj(vec![("node", s(&lines[i]))]));
                }
            }
        } else if op_name == b"slots" {
            let n = top_node.as_ref().map(edges_of).unwrap_or_default();
            let labels: Vec<String> = n.iter().map(|e| label(e)).collect();
            let mut ins = Vec::new();
            for lb in &labels {
                let v = d.value(lb).ok_or_else(|| format!("{lb}: not drawn"))?;
                ins.push(l.read(&v)?.to_vec());
            }
            let slots = slot_names(&op);
            let spans = artifacts::slot_spans(&op, &ins).unwrap_or_default();
            let tpl = slots
                .iter()
                .position(|x| x == artifacts::TEMPLATE)
                .map(|k| labels[k].clone())
                .unwrap_or_default();
            for (slot, r, _) in &spans {
                let Some(k) = slots.iter().position(|x| x == slot) else {
                    continue;
                };
                if r.is_empty() || !sc.ok[r.start] || !sc.ok[r.end] {
                    continue;
                }
                regions.push((region_json.len(), r.clone()));
                region_json.push(obj(vec![("node", s(&labels[k])), ("slot", s(slot))]));
            }
            // Words inside one input are marked with that input; the
            // template's own words with where they sit in the template, so
            // an edit there changes those bytes and no others.
            for (r, raw) in &sc.runs {
                if *raw || b[r.clone()].iter().all(|c| c.is_ascii_whitespace()) {
                    continue;
                }
                let cut = spans.iter().any(|(_, g, _)| {
                    (g.start > r.start && g.start < r.end) || (g.end > r.start && g.end < r.end)
                });
                if cut {
                    continue;
                }
                let inside = spans
                    .iter()
                    .find(|(_, g, _)| g.start <= r.start && r.end <= g.end);
                let f = match inside {
                    Some((slot, _, _)) => {
                        let k = slots.iter().position(|x| x == slot).unwrap_or(0);
                        vec![("in", s(&labels[k]))]
                    }
                    None => {
                        let before = spans.iter().rfind(|(_, g, _)| g.end <= r.start);
                        let at = match before {
                            Some((_, g, t)) => t.end + (r.start - g.end),
                            None => r.start,
                        };
                        vec![
                            ("node", s(&tpl)),
                            (
                                "tpl",
                                Json::Arr(vec![
                                    Json::Num(at as f64),
                                    Json::Num((at + r.len()) as f64),
                                ]),
                            ),
                        ]
                    }
                };
                runs.push((run_json.len(), r.clone()));
                run_json.push(obj(f));
            }
        } else {
            for (r, raw) in &sc.runs {
                if *raw || b[r.clone()].iter().all(|c| c.is_ascii_whitespace()) {
                    continue;
                }
                runs.push((run_json.len(), r.clone()));
                run_json.push(obj(vec![]));
            }
        }
        return Ok(obj(vec![
            ("html", s(&annotate(&b, &runs, &regions))),
            ("runs", Json::Arr(run_json)),
            ("regions", Json::Arr(region_json)),
            ("top", s(&top)),
            ("op", s(&String::from_utf8_lossy(&op_name))),
        ]));
    }
    let path = norm(&req.param("path").unwrap_or_default());
    let Some((Kind::File, id)) = l.stat(&path)? else {
        return Err(format!("no file {path}"));
    };
    let b = l.read(&id)?.to_vec();
    let sc = scan(&b);
    let mut runs = Vec::new();
    let mut run_json = Vec::new();
    for (r, raw) in &sc.runs {
        if *raw || b[r.clone()].iter().all(|c| c.is_ascii_whitespace()) {
            continue;
        }
        runs.push((run_json.len(), r.clone()));
        run_json.push(obj(vec![(
            "at",
            Json::Arr(vec![Json::Num(r.start as f64), Json::Num(r.end as f64)]),
        )]));
    }
    Ok(obj(vec![
        ("html", s(&annotate(&b, &runs, &[]))),
        ("runs", Json::Arr(run_json)),
        ("regions", Json::Arr(vec![])),
        ("version", s(&id.to_hex())),
    ]))
}

/// The slot names of a `slots` op's text, in input order.
fn slot_names(op: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(op)
        .lines()
        .skip(1)
        .filter_map(|l| l.strip_prefix("in=").map(str::to_string))
        .collect()
}

/// `POST /api/studio/graph {path, node, text?, edges?, remove?}`: set the
/// fragment and edges of one node of the graph at `path` (a node not there
/// is added), or remove it. `edges` is a list of `[label, node]` pairs.
/// Chains are edited with `render_edit`, which draws them again; a net's
/// edit must leave a graph that reads as a net. Nothing changes on a
/// refusal.
fn edit_graph(l: &mut Live, body: &[u8]) -> Result<String, String> {
    let j = std::str::from_utf8(body)
        .map_err(|e| e.to_string())
        .and_then(jsonfmt::parse)?;
    let path = norm(
        j.get("path")
            .and_then(Json::as_str)
            .ok_or("path is missing")?,
    );
    let label = j
        .get("node")
        .and_then(Json::as_str)
        .ok_or("node is missing")?
        .trim()
        .to_string();
    if label.is_empty() {
        return Err("node is empty".into());
    }
    let Some((Kind::Graph, root)) = l.stat(&path)? else {
        return Err(format!("{path}: no graph there"));
    };
    let nodes = l.repo.graph_nodes(&root).map_err(|e| e.to_string())?;
    let reg = crate::graphed::registry(l)?;
    // E620: a node in a chain, the whole graph or a part of it, is edited
    // where it is drawn again.
    let mut labels: Vec<&str> = nodes.iter().map(|n| n.label.as_str()).collect();
    labels.sort_unstable();
    let part = reg
        .parts(&labels)
        .into_iter()
        .find(|p| label.starts_with(p.prefix.as_str()));
    let k = part
        .as_ref()
        .map_or_else(|| reg.fallback(), |p| &reg.kinds[p.kind])
        .clone();
    if k.write == "render" {
        return Err(format!(
            "{path} is a render chain: edit it with render_edit, which draws it again"
        ));
    }
    if let Some(p) = part.filter(|p| !p.prefix.is_empty() && k.check != "none") {
        return Err(format!(
            "{label} is in {}, a {}: edit it in the graph editor, which checks the part",
            p.prefix, k.name
        ));
    }
    let current = nodes.iter().find(|n| n.label == label);
    let remove = matches!(j.get("remove"), Some(Json::Bool(true)));
    let mut edits = BTreeMap::new();
    if remove {
        if current.is_none() {
            return Err(format!("{label}: no such node in {path}"));
        }
        edits.insert(label.clone(), None);
    } else {
        let target = match j.get("text") {
            Some(Json::Str(t)) => {
                if !l.has_room(t.len()) {
                    return Err("the store is full (--max-store)".into());
                }
                let id = l
                    .repo
                    .put_content(t.as_bytes())
                    .map_err(|e| e.to_string())?
                    .id;
                Target::Content(Arg::Whole(id))
            }
            Some(_) => return Err("text is a string".into()),
            None => current.map_or(Target::None, |n| n.target.clone()),
        };
        let edges = match j.get("edges") {
            Some(Json::Arr(list)) => {
                let mut out = Vec::new();
                for e in list {
                    let pair = e.as_arr();
                    let (Some(el), Some(to)) = (
                        pair.first().and_then(Json::as_str),
                        pair.get(1).and_then(Json::as_str),
                    ) else {
                        return Err("edges is a list of [label, node] pairs".into());
                    };
                    out.push(Edge {
                        to: node_key(to),
                        label: el.to_string(),
                    });
                }
                out
            }
            Some(_) => return Err("edges is a list of [label, node] pairs".into()),
            None => current.map(|n| n.edges.clone()).unwrap_or_default(),
        };
        edits.insert(
            label.clone(),
            Some(Node {
                label: label.clone(),
                target,
                edges,
            }),
        );
    }
    let new = l.repo.graph_edit(&root, edits).map_err(|e| e.to_string())?;
    let reads = match k.check.as_str() {
        "net" => l.repo.net_fragments(&new).map(|_| ()),
        "net_graph" => l.repo.net_at(&new).map(|_| ()),
        _ => Ok(()),
    };
    reads.map_err(|e| {
        format!("{label}: the net would not read after this edit ({e}); nothing changed")
    })?;
    if new == root {
        return Ok(format!("{label}: nothing changed"));
    }
    let what = if remove {
        "removed"
    } else if current.is_some() {
        "edited"
    } else {
        "added"
    };
    l.apply_edits(
        vec![Edit::PutGraph {
            path: path.clone(),
            id: new,
        }],
        &format!("{what} {label} in {path}"),
    )?;
    Ok(format!("{what} {label} in {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_runs_as_split_does_and_skips_raw_text() {
        let b = b"<!doctype html><title>T</title><style>p{color:red}</style><p>Hello <b>world</b></p>\n<p>a &amp; b</p>";
        let sc = scan(b);
        let texts: Vec<(&str, bool)> = sc
            .runs
            .iter()
            .map(|(r, raw)| (std::str::from_utf8(&b[r.clone()]).unwrap(), *raw))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("T", true),
                ("p{color:red}", true),
                ("Hello ", false),
                ("world", false),
                ("a &amp; b", false)
            ]
        );
        // Inside a tag or a style element no mark may go.
        let style = b.windows(7).position(|w| w == b"<style>").unwrap();
        assert!(!sc.ok[style + 8] && !sc.ok[3] && sc.ok[style]);
    }

    #[test]
    fn annotate_marks_runs_and_regions_and_keeps_the_doctype_first() {
        let b = b"<!DOCTYPE html><p>One</p><div><p>Two</p></div>";
        let sc = scan(b);
        let runs: Vec<(usize, Range<usize>)> = sc
            .runs
            .iter()
            .enumerate()
            .map(|(i, (r, _))| (i, r.clone()))
            .collect();
        let div = b.windows(5).position(|w| w == b"<div>").unwrap();
        let html = annotate(b, &runs, &[(0, div..b.len())]);
        assert!(html.starts_with("<!DOCTYPE html><meta http-equiv=\"Content-Security-Policy\""));
        assert!(html.contains("<!--ikam head--><p><!--ikam r=0-->One</p><!--ikam b=0--><div><p><!--ikam r=1-->Two</p></div><!--ikam e=0-->"));
        // Without a doctype the head goes first.
        assert!(annotate(b"<p>x</p>", &[], &[]).starts_with("<meta "));
    }

    fn live(name: &str, on: bool) -> Mutex<Live> {
        let dir = std::env::temp_dir().join(format!("ikam-studio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.studio = on;
        Mutex::new(l)
    }

    fn call(live: &Mutex<Live>, method: &str, target: &str, body: &str, header: bool) -> Response {
        let (name, query) = target.split_once('?').unwrap_or((target, ""));
        let req = Request {
            method: method.into(),
            path: format!("/api/studio/{name}"),
            query: query.into(),
            headers: if header {
                vec![("X-Ikam".into(), "1".into())]
            } else {
                Vec::new()
            },
            body: body.as_bytes().to_vec(),
        };
        api(live, name, &req)
    }

    fn text(r: &Response) -> String {
        String::from_utf8_lossy(&r.body).into_owned()
    }

    /// A graph at `path` whose nodes each hold their text.
    fn put_graph(live: &Mutex<Live>, path: &str, nodes: &[(&str, &str)]) {
        let mut l = live.lock().unwrap();
        let mut list = Vec::new();
        for (label, t) in nodes {
            let id = l.repo.put_content(t.as_bytes()).unwrap().id;
            list.push(Node {
                label: (*label).into(),
                target: Target::Content(Arg::Whole(id)),
                edges: vec![],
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

    #[test]
    fn the_studio_answers_nothing_while_it_is_off() {
        let off = live("off", false);
        assert_eq!(call(&off, "GET", "project", "", false).status, 404);
        assert_eq!(text(&call(&off, "GET", "project", "", false)), OFF);
        assert_eq!(call(&off, "POST", "graph", "{}", true).status, 404);
        let on = live("on", true);
        let r = call(&on, "GET", "project", "", false);
        assert_eq!(r.status, 200, "{}", text(&r));
        assert_eq!(call(&on, "GET", "nothing", "", false).status, 404);
    }

    #[test]
    fn graph_edits_add_change_and_remove_nodes() {
        let lv = live("edit", true);
        put_graph(&lv, "notes/g.graph", &[("a", "alpha")]);
        let add = r#"{"path":"notes/g.graph","node":"b","text":"beta","edges":[["reads","a"]]}"#;
        // A change needs the header a page sends; a link or form cannot.
        assert_eq!(call(&lv, "POST", "graph", add, false).status, 403);
        let r = call(&lv, "POST", "graph", add, true);
        assert_eq!(
            (r.status, text(&r).as_str()),
            (200, "added b in notes/g.graph")
        );
        let g = text(&call(&lv, "GET", "graph?path=notes/g.graph", "", false));
        assert!(g.contains("beta") && g.contains("\"reads\""), "{g}");
        let edit = r#"{"path":"notes/g.graph","node":"a","text":"alpha two"}"#;
        assert_eq!(
            text(&call(&lv, "POST", "graph", edit, true)),
            "edited a in notes/g.graph"
        );
        assert_eq!(
            text(&call(&lv, "POST", "graph", edit, true)),
            "a: nothing changed"
        );
        // b keeps its edge when only its text changes.
        let keep = r#"{"path":"notes/g.graph","node":"b","text":"beta two"}"#;
        assert_eq!(call(&lv, "POST", "graph", keep, true).status, 200);
        let g = text(&call(&lv, "GET", "graph?path=notes/g.graph", "", false));
        assert!(g.contains("beta two") && g.contains("\"reads\""), "{g}");
        let rm = r#"{"path":"notes/g.graph","node":"b","remove":true}"#;
        assert_eq!(
            text(&call(&lv, "POST", "graph", rm, true)),
            "removed b in notes/g.graph"
        );
        let again = call(&lv, "POST", "graph", rm, true);
        assert_eq!(again.status, 400);
        assert!(text(&again).contains("no such node"));
        for bad in [
            r#"{"path":"notes/g.graph"}"#,
            r#"{"path":"notes/g.graph","node":"  "}"#,
            r#"{"path":"notes/g.graph","node":"c","text":3}"#,
            r#"{"path":"notes/g.graph","node":"c","edges":"a"}"#,
            r#"{"path":"notes/none.graph","node":"c","text":"x"}"#,
            "not json",
        ] {
            assert_eq!(call(&lv, "POST", "graph", bad, true).status, 400, "{bad}");
        }
        assert!(lv.lock().unwrap().pending() > 0);
    }

    #[test]
    fn a_render_chain_is_not_edited_through_the_graph_call() {
        let lv = live("chain", true);
        put_graph(
            &lv,
            "render/c.graph",
            &[("src/a", "alpha"), ("out/a", "alpha")],
        );
        let r = call(
            &lv,
            "POST",
            "graph",
            r#"{"path":"render/c.graph","node":"src/a","text":"beta"}"#,
            true,
        );
        assert_eq!(r.status, 400);
        assert!(text(&r).contains("render_edit"), "{}", text(&r));
        let g = text(&call(&lv, "GET", "graph?path=render/c.graph", "", false));
        assert!(g.contains("\"chain\"") && !g.contains("beta"), "{g}");
    }

    #[test]
    fn the_page_keeps_its_boot_data_inside_the_script() {
        let r = page("a</script><b>.html", true, false, true);
        let body = String::from_utf8(r.body.clone()).unwrap();
        assert!(
            body.contains("\"patches\":true"),
            "the page knows edits are spec patches"
        );
        assert!(!body.contains("a</script>"));
        assert!(body.contains("a\\u003c/script\\u003e\\u003cb\\u003e.html"));
        assert!(body.starts_with("<!doctype html><meta charset=utf-8><base href=\"/\">"));
    }
}
