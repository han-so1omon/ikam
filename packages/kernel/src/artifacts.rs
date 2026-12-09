//! Artifacts as render chains over shared fragments (E566, E567; plan in
//! `docs/plans/2026-11-30-render-chains.md`).
//!
//! An artifact (a page, a slide, a card, a chart) lives in its project's
//! corpus like any other file. What makes it is a render chain: a graph of
//! steps over fragments of the project, and of linked projects in the
//! scope they grant. Every fact an artifact shows sits behind one node or
//! edge of that graph: a data point or a paragraph (a `src` node, the
//! fragment it selects), a computational process (an `op` node's text, a
//! template, a WASM module) or the structure itself (which node feeds
//! which, by its edges). One fragment feeds every chain that names it, so
//! an edit is made once and reaches every artifact that shows it.
//!
//! A chain is written as a `kind: Render` spec (YAML, the build-spec
//! format) and lowered to a stored ikam graph, so its structure is
//! versioned, diffed and edited like any other graph:
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: Render
//! metadata:
//!   name: quarter
//! spec:
//!   node:
//!     sales: {from: file:data/sales.csv}
//!     intro: {from: file:notes/summary.md, select: "block:1"}
//!     page_design: {from: file:design/page.html}
//!     table: {op: table-html, in: [sales]}
//!     chart: {op: svg-bars, with: {label: region, value: q2}, in: [sales]}
//!     page: {op: slots, in: [template=page_design, intro, table, chart]}
//!   artifact:
//!     report: {node: page, to: out/report.html}
//! ```
//!
//! Nodes, by label prefix in the graph:
//! - `src/<name>`: the fragment a source selects, `from` a file of this
//!   project (a store path at `main` unless a revision is given) or,
//!   through a host resolver, a linked project's share; `select` is
//!   `whole` (default), `block:N` (paragraph block N, from 1),
//!   `lines:A-B`, `header` or `row:KEY` (the line whose first field is
//!   KEY). Its target is that fragment's content.
//! - `op/<name>`: a render op (the builtin `artifact-op/1`). Its target is
//!   the op's text (its name, its `with` parameters and its slot names),
//!   itself a fragment, so a changed parameter is an edit to one fragment.
//! - `wasm/<name>`: a pure WASM module (`exec.rs`) run on its inputs; its
//!   target is the module.
//! - `join/<name>`: its inputs rendered in order, a fact like E155's
//!   `render`, so the output stays addressable by its parts.
//! - `out/<name>`: an artifact; its target is the path it is placed at.
//!
//! Inputs are edges labelled `in/000`, `in/001`, ... in order. Every op's
//! output is a derivation through the ledger, so a step drawn once is
//! reused by every chain and every option with the same inputs. A redraw
//! after an edit reads only the graph chunks the edit changed
//! (`graph_diff`), recomputes the nodes the edit reaches in dependency
//! order, and stops wherever an output comes out the same.
//!
//! How a filled template is kept is an option of its op: `slots` with
//! `with: {keep: parts}` keeps the output as a render of the template's
//! literal pieces and its inputs (the same bytes, the same id), so a table
//! or chart shown on many pages is stored once; the default, `bytes`,
//! stores each filled page. Changing it changes no artifact.
//!
//! Laws (tests/artifacts.rs): a redraw equals a cold draw of the new graph
//! in a fresh store, byte for byte; no artifact the edit does not reach
//! changes; `decompose` then a draw gives back the bytes it was given.
//!
//! A design shared (E568): `decompose_shared` cuts a page's `<style>`
//! blocks out as `src/design_N` fragments, one for every page that holds
//! the same block, so one edit to a design redraws every page that uses
//! it. The `design-check` op lists an artifact's defects against a palette
//! (colours off it, text below a contrast floor) as its output, so a check
//! is a node like any other and is redrawn when the page or the palette
//! changes.
//!
//! Off by default: nothing here runs unless a caller lowers a Render spec
//! or draws a chain graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use crate::spec::{Origin, Ref, Resolve, Spec, SpecKind, Value};
use crate::worktree::split_path;
use crate::{
    Arg, Derivation, Edge, Edit, Error, Id, Kind, Node, Repo, Store, Target, blocks, func, markup,
    node_key,
};

pub const SRC: &str = "src/";
pub const OP: &str = "op/";
pub const WASM: &str = "wasm/";
pub const JOIN: &str = "join/";
pub const OUT: &str = "out/";

/// The slot a `slots` op reads its template from.
pub const TEMPLATE: &str = "template";

fn spec_err(what: impl std::fmt::Display) -> Error {
    Error::Spec(what.to_string())
}

fn op_err(what: impl std::fmt::Display) -> Error {
    Error::Exec(format!("artifact-op: {what}"))
}

/// Which part of a file a source stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Select {
    Whole,
    /// Paragraph block N (`fragment::blocks`), counted from 1.
    Block(usize),
    /// Lines A to B, counted from 1, inclusive.
    Lines(usize, usize),
    /// The first line.
    Header,
    /// The one line whose first field (comma or tab separated) is KEY.
    Row(String),
}

impl Select {
    pub fn parse(s: &str) -> Result<Select, Error> {
        let bad = || {
            spec_err(format!(
                "select {s:?}: whole, block:N, lines:A-B, header or row:KEY"
            ))
        };
        let num = |t: &str| t.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(bad);
        Ok(match s.split_once(':') {
            None if s == "whole" => Select::Whole,
            None if s == "header" => Select::Header,
            Some(("block", n)) => Select::Block(num(n)?),
            Some(("lines", r)) => {
                let (a, b) = r.split_once('-').ok_or_else(bad)?;
                let (a, b) = (num(a)?, num(b)?);
                if b < a {
                    return Err(bad());
                }
                Select::Lines(a, b)
            }
            Some(("row", k)) if !k.is_empty() => Select::Row(k.into()),
            _ => return Err(bad()),
        })
    }

    /// The bytes of `b` this selects.
    pub fn pick<'a>(&self, b: &'a [u8]) -> Result<&'a [u8], Error> {
        let lines = line_spans(b);
        let span = match self {
            Select::Whole => 0..b.len(),
            Select::Block(n) => blocks(b)
                .get(n - 1)
                .cloned()
                .ok_or_else(|| spec_err(format!("block:{n}: the file has fewer blocks")))?,
            Select::Lines(a, z) => {
                if *z > lines.len() {
                    return Err(spec_err(format!(
                        "lines:{a}-{z}: the file has {} lines",
                        lines.len()
                    )));
                }
                lines[a - 1].start..lines[z - 1].end
            }
            Select::Header => lines
                .first()
                .cloned()
                .ok_or_else(|| spec_err("header: the file is empty"))?,
            Select::Row(key) => {
                let mut hits = lines
                    .iter()
                    .filter(|r| first_field(&b[(*r).clone()]) == key.as_bytes());
                let hit = hits
                    .next()
                    .cloned()
                    .ok_or_else(|| spec_err(format!("row:{key}: no line has that key")))?;
                if hits.next().is_some() {
                    return Err(spec_err(format!("row:{key}: more than one line has it")));
                }
                hit
            }
        };
        Ok(&b[span])
    }
}

/// Each line of `b` with its newline.
fn line_spans(b: &[u8]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut s = 0;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            out.push(s..i + 1);
            s = i + 1;
        }
    }
    if s < b.len() {
        out.push(s..b.len());
    }
    out
}

fn first_field(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .position(|&c| matches!(c, b',' | b'\t' | b'\n' | b'\r'))
        .unwrap_or(line.len());
    &line[..end]
}

/// One input of a step: the node it reads and the slot it fills.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub slot: String,
    pub node: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Source {
        from: Ref,
        select: Select,
    },
    Op {
        op: String,
        with: BTreeMap<String, String>,
        inputs: Vec<Input>,
    },
    Module {
        module: Ref,
        inputs: Vec<Input>,
    },
    Join {
        inputs: Vec<Input>,
    },
}

impl Step {
    fn prefix(&self) -> &'static str {
        match self {
            Step::Source { .. } => SRC,
            Step::Op { .. } => OP,
            Step::Module { .. } => WASM,
            Step::Join { .. } => JOIN,
        }
    }

    fn inputs(&self) -> &[Input] {
        match self {
            Step::Source { .. } => &[],
            Step::Op { inputs, .. } | Step::Module { inputs, .. } | Step::Join { inputs } => inputs,
        }
    }
}

/// An artifact: the node that draws it and the path it is placed at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub node: String,
    pub to: String,
}

/// A parsed render chain.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chain {
    pub steps: BTreeMap<String, Step>,
    pub artifacts: BTreeMap<String, Artifact>,
}

fn text_of(key: &str, v: &Value) -> Result<String, Error> {
    match v {
        Value::Word(s) | Value::Str(s) => Ok(s.clone()),
        Value::Num(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(spec_err(format!("{key}: expected text"))),
    }
}

fn ref_of(key: &str, v: &Value) -> Result<Ref, Error> {
    match v {
        Value::Ref(r) => Ok(r.clone()),
        _ => Err(spec_err(format!(
            "{key}: expected a reference such as file:data/sales.csv"
        ))),
    }
}

fn valid_name(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_lowercase())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn inputs_of(key: &str, v: &Value) -> Result<Vec<Input>, Error> {
    let items = match v {
        Value::List(vs) => vs.iter().collect(),
        v => vec![v],
    };
    let mut out = Vec::new();
    for item in items {
        let t = text_of(key, item)?;
        let (slot, node) = t.split_once('=').unwrap_or((&t, &t));
        if !valid_name(slot) || !valid_name(node) {
            return Err(spec_err(format!(
                "{key}: {t:?} is a node name, or slot=node (lowercase, digits and _)"
            )));
        }
        out.push(Input {
            slot: slot.into(),
            node: node.into(),
        });
    }
    Ok(out)
}

impl Chain {
    /// Read a `kind: Render` spec.
    pub fn parse(text: &str) -> Result<Chain, Error> {
        let spec = Spec::parse(text)?;
        if spec.kind != SpecKind::Render {
            return Err(spec_err(format!(
                "a render chain is a kind: Render spec, not {}",
                spec.kind.name()
            )));
        }
        if !spec.uses.is_empty() {
            return Err(spec_err("use is not read in a Render spec yet"));
        }
        Chain::from_entries(&spec.entries)
    }

    /// A chain from a spec's flattened entries: `node.<name>.<field>` and
    /// `artifact.<name>.<field>`.
    pub fn from_entries(entries: &BTreeMap<String, Value>) -> Result<Chain, Error> {
        type Fields<'a> = BTreeMap<String, (&'a str, &'a Value)>;
        let mut groups: BTreeMap<(String, String), Fields> = BTreeMap::new();
        for (k, v) in entries {
            let parts = k.splitn(3, '.').collect::<Vec<_>>();
            let [section @ ("node" | "artifact"), name, field] = parts[..] else {
                return Err(spec_err(format!(
                    "{k}: keys are node.<name>.<field> or artifact.<name>.<field>"
                )));
            };
            groups
                .entry((section.into(), name.into()))
                .or_default()
                .insert(field.into(), (k.as_str(), v));
        }
        let mut chain = Chain::default();
        for ((section, name), fields) in groups {
            if section == "artifact" {
                chain
                    .artifacts
                    .insert(name.clone(), artifact(&name, &fields)?);
            } else {
                chain.steps.insert(name.clone(), step(&name, &fields)?);
            }
        }
        for (name, s) in &chain.steps {
            for i in s.inputs() {
                if !chain.steps.contains_key(&i.node) {
                    return Err(spec_err(format!(
                        "node {name}: input {} names no node",
                        i.node
                    )));
                }
            }
        }
        for (name, a) in &chain.artifacts {
            if !chain.steps.contains_key(&a.node) {
                return Err(spec_err(format!(
                    "artifact {name}: node {} names no node",
                    a.node
                )));
            }
        }
        Ok(chain)
    }
}

fn artifact(name: &str, f: &BTreeMap<String, (&str, &Value)>) -> Result<Artifact, Error> {
    if let Some(k) = f.keys().find(|k| !matches!(k.as_str(), "node" | "to")) {
        return Err(spec_err(format!(
            "artifact.{name}.{k}: an artifact has node and to"
        )));
    }
    let get = |field: &str| {
        f.get(field)
            .ok_or_else(|| spec_err(format!("artifact.{name}.{field} is not set")))
            .and_then(|(k, v)| text_of(k, v))
    };
    let (node, to) = (get("node")?, get("to")?);
    split_path(&to)?;
    Ok(Artifact { node, to })
}

fn step(name: &str, f: &BTreeMap<String, (&str, &Value)>) -> Result<Step, Error> {
    let kinds: Vec<&str> = ["from", "op", "module", "join"]
        .into_iter()
        .filter(|k| f.contains_key(*k))
        .collect();
    let [kind] = kinds[..] else {
        return Err(spec_err(format!(
            "node {name}: set exactly one of from, op, module or join"
        )));
    };
    let allowed: &[&str] = match kind {
        "from" => &["from", "select"],
        "op" => &["op", "in"],
        "module" => &["module", "in"],
        _ => &["join"],
    };
    for field in f.keys() {
        if !allowed.contains(&field.as_str()) && !(kind == "op" && field.starts_with("with.")) {
            return Err(spec_err(format!(
                "node.{name}.{field}: a {kind} node takes {}",
                allowed.join(", ")
            )));
        }
    }
    let ins = |field: &str| {
        f.get(field)
            .map(|(k, v)| inputs_of(k, v))
            .transpose()
            .map(Option::unwrap_or_default)
    };
    let (k, v) = f[kind];
    Ok(match kind {
        "from" => Step::Source {
            from: ref_of(k, v)?,
            select: match f.get("select") {
                Some((k, v)) => Select::parse(&text_of(k, v)?)?,
                None => Select::Whole,
            },
        },
        "op" => {
            let mut with = BTreeMap::new();
            for (field, (k, v)) in f {
                if let Some(p) = field.strip_prefix("with.") {
                    with.insert(p.to_string(), text_of(k, v)?);
                }
            }
            Step::Op {
                op: text_of(k, v)?,
                with,
                inputs: ins("in")?,
            }
        }
        "module" => Step::Module {
            module: ref_of(k, v)?,
            inputs: ins("in")?,
        },
        _ => Step::Join {
            inputs: ins("join")?,
        },
    })
}

/// An op's text: its name, then `key=value` per parameter (sorted), then
/// `in=<slot>` per input in order. The process fragment an op node names.
pub fn op_text(op: &str, with: &BTreeMap<String, String>, inputs: &[Input]) -> String {
    let mut t = format!("{op}\n");
    for (k, v) in with {
        t.push_str(&format!("{k}={v}\n"));
    }
    for i in inputs {
        t.push_str(&format!("in={}\n", i.slot));
    }
    t
}

/// Store `chain` as a graph, resolving each source to the fragment it
/// selects. Sources resolve as `resolver` resolves references from the
/// store (`local:` files are refused; `share:` needs a host resolver).
pub fn lower<S: Store>(
    repo: &mut Repo<S>,
    chain: &Chain,
    resolver: &mut impl Resolve<S>,
) -> Result<Id, Error> {
    let label = |name: &str| format!("{}{name}", chain.steps[name].prefix());
    let edges = |inputs: &[Input]| -> Vec<Edge> {
        inputs
            .iter()
            .enumerate()
            .map(|(i, input)| Edge {
                to: node_key(&label(&input.node)),
                label: format!("in/{i:03}"),
            })
            .collect()
    };
    let file = |repo: &mut Repo<S>, resolver: &mut _, name: &str, r: &Ref| -> Result<Id, Error> {
        let ctx = |e: Error| spec_err(format!("node {name}: {e}"));
        match Resolve::resolve(resolver, repo, r, &Origin::Store).map_err(ctx)? {
            (Kind::File, id) => Ok(id),
            _ => Err(spec_err(format!("node {name}: {r} is not a file"))),
        }
    };
    let mut nodes = Vec::with_capacity(chain.steps.len() + chain.artifacts.len());
    for (name, step) in &chain.steps {
        let target = match step {
            Step::Source { from, select } => {
                let id = file(repo, resolver, name, from)?;
                let id = match select {
                    Select::Whole => id,
                    s => {
                        let bytes = repo.read_content(&id)?;
                        let picked = s
                            .pick(&bytes)
                            .map_err(|e| spec_err(format!("node {name}: {e}")))?;
                        repo.put_content(picked)?.id
                    }
                };
                Target::Content(Arg::Whole(id))
            }
            Step::Op { op, with, inputs } => {
                let t = op_text(op, with, inputs);
                Target::Content(Arg::Whole(repo.put_content(t.as_bytes())?.id))
            }
            Step::Module { module, .. } => {
                Target::Content(Arg::Whole(file(repo, resolver, name, module)?))
            }
            Step::Join { .. } => Target::None,
        };
        nodes.push(Node {
            label: label(name),
            target,
            edges: edges(step.inputs()),
        });
    }
    for (name, a) in &chain.artifacts {
        nodes.push(Node {
            label: format!("{OUT}{name}"),
            target: Target::Content(Arg::Whole(repo.put_content(a.to.as_bytes())?.id)),
            edges: vec![Edge {
                to: node_key(&label(&a.node)),
                label: "in/000".into(),
            }],
        });
    }
    repo.put_graph(nodes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Src,
    Op,
    Wasm,
    Join,
    Out,
}

#[derive(Clone, Debug)]
struct Planned {
    role: Role,
    target: Option<Id>,
    inputs: Vec<String>,
    /// A `slots` op with `keep=parts`: its slot names.
    parts: Option<Vec<String>>,
}

fn role(label: &str) -> Result<Role, Error> {
    [
        (SRC, Role::Src),
        (OP, Role::Op),
        (WASM, Role::Wasm),
        (JOIN, Role::Join),
        (OUT, Role::Out),
    ]
    .into_iter()
    .find(|(p, _)| label.starts_with(p) && label.len() > p.len())
    .map(|(_, r)| r)
    .ok_or_else(|| {
        spec_err(format!(
            "{label}: a chain node's label starts src/, op/, wasm/, join/ or out/"
        ))
    })
}

fn planned(node: &Node, keys: &HashMap<[u8; 8], String>) -> Result<Planned, Error> {
    let label = &node.label;
    let role = role(label)?;
    let target = match &node.target {
        Target::None => None,
        Target::Content(Arg::Whole(id)) => Some(*id),
        _ => {
            return Err(spec_err(format!(
                "{label}: a chain node's target is whole content or none"
            )));
        }
    };
    let mut edges: Vec<&Edge> = node.edges.iter().collect();
    edges.sort_by(|a, b| a.label.cmp(&b.label));
    let mut inputs = Vec::with_capacity(edges.len());
    for e in edges {
        if !e.label.starts_with("in/") {
            return Err(spec_err(format!(
                "{label}: edge {} is not an input (in/NNN)",
                e.label
            )));
        }
        let to = keys
            .get(&e.to)
            .ok_or_else(|| spec_err(format!("{label}: input {} names no node", e.label)))?;
        inputs.push(to.clone());
    }
    let ok = match role {
        Role::Src => target.is_some() && inputs.is_empty(),
        Role::Op | Role::Wasm => target.is_some(),
        Role::Join => target.is_none(),
        Role::Out => target.is_some() && inputs.len() == 1,
    };
    if !ok {
        return Err(spec_err(format!(
            "{label}: wrong target or inputs for its kind"
        )));
    }
    Ok(Planned {
        role,
        target,
        inputs,
        parts: None,
    })
}

/// What drawing a chain did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Nodes in the chain.
    pub nodes: usize,
    /// Nodes looked at (evaluated or found in the ledger).
    pub visited: usize,
    /// Steps actually run.
    pub ran: usize,
    /// Steps found already drawn in the ledger.
    pub reused: usize,
    /// Nodes whose output changed (a redraw), added or removed.
    pub moved: usize,
}

/// A drawn chain: its graph read into memory, with every node's output.
/// A projection of the graph and the ledger, rebuilt by [`draw`] and
/// carried forward by [`redraw`].
#[derive(Clone, Debug, Default)]
pub struct Drawn {
    root: Option<Id>,
    nodes: BTreeMap<String, Planned>,
    keys: HashMap<[u8; 8], String>,
    users: BTreeMap<String, BTreeSet<String>>,
    values: BTreeMap<String, Id>,
    paths: BTreeMap<String, String>,
}

impl Drawn {
    pub fn root(&self) -> Option<Id> {
        self.root
    }

    /// The output of the node labelled `label`.
    pub fn value(&self, label: &str) -> Option<Id> {
        self.values.get(label).copied()
    }

    /// Each artifact by name: its path and its content.
    pub fn artifacts(&self) -> BTreeMap<String, (String, Id)> {
        self.paths
            .iter()
            .filter_map(|(label, path)| {
                let name = label.strip_prefix(OUT)?;
                Some((name.to_string(), (path.clone(), *self.values.get(label)?)))
            })
            .collect()
    }

    /// The artifacts whose chains read the node labelled `label`.
    pub fn reach(&self, label: &str) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![label.to_string()];
        let mut out = BTreeSet::new();
        while let Some(l) = stack.pop() {
            if !seen.insert(l.clone()) {
                continue;
            }
            if let Some(name) = l.strip_prefix(OUT) {
                out.insert(name.to_string());
            }
            stack.extend(self.users.get(&l).into_iter().flatten().cloned());
        }
        out
    }

    /// Each source fragment and the artifacts that show it.
    pub fn fragments(&self) -> BTreeMap<Id, BTreeSet<String>> {
        let mut out: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
        for (label, p) in &self.nodes {
            if let (Role::Src, Some(t)) = (p.role, p.target) {
                out.entry(t).or_default().extend(self.reach(label));
            }
        }
        out
    }

    fn insert<S: Store>(
        &mut self,
        repo: &Repo<S>,
        label: &str,
        mut p: Planned,
    ) -> Result<(), Error> {
        if p.role == Role::Op {
            // A malformed text is left for the op itself to refuse.
            let text = repo.read_content(&p.target.expect("checked by planned"))?;
            if let Ok(op) = OpText::parse(&text)
                && op.name == "slots"
                && op.get("keep") == Some("parts")
            {
                p.parts = Some(op.slots);
            }
        }
        for i in &p.inputs {
            self.users
                .entry(i.clone())
                .or_default()
                .insert(label.into());
        }
        if p.role == Role::Out {
            let id = p.target.expect("checked by planned");
            let path = String::from_utf8(repo.read_content(&id)?)
                .map_err(|_| spec_err(format!("{label}: its path is not text")))?;
            split_path(&path)?;
            self.paths.insert(label.into(), path);
        }
        self.nodes.insert(label.into(), p);
        Ok(())
    }

    fn remove(&mut self, label: &str) {
        if let Some(p) = self.nodes.remove(label) {
            for i in &p.inputs {
                if let Some(us) = self.users.get_mut(i) {
                    us.remove(label);
                }
            }
        }
        self.values.remove(label);
        self.paths.remove(label);
    }

    /// `labels` in dependency order (inputs first), counting only inputs
    /// among `labels`.
    fn order(&self, labels: &BTreeSet<String>) -> Result<Vec<String>, Error> {
        let mut waiting: BTreeMap<&str, usize> = BTreeMap::new();
        for l in labels {
            let n = self.nodes[l]
                .inputs
                .iter()
                .filter(|i| labels.contains(*i))
                .count();
            waiting.insert(l, n);
        }
        let mut ready: Vec<&str> = waiting
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(l, _)| *l)
            .collect();
        let mut out = Vec::with_capacity(labels.len());
        while let Some(l) = ready.pop() {
            out.push(l.to_string());
            for u in self.users.get(l).into_iter().flatten() {
                if let Some(n) = waiting.get_mut(u.as_str()) {
                    // Count each edge: a node may read the same input twice.
                    *n -= self.nodes[u].inputs.iter().filter(|i| *i == l).count();
                    if *n == 0 {
                        ready.push(u.as_str());
                    }
                }
            }
        }
        if out.len() < labels.len() {
            let stuck: Vec<&str> = waiting
                .iter()
                .filter(|(_, n)| **n > 0)
                .map(|(l, _)| *l)
                .take(4)
                .collect();
            return Err(spec_err(format!(
                "the chain has a cycle through {}",
                stuck.join(", ")
            )));
        }
        Ok(out)
    }

    /// Evaluate one node from its inputs' outputs: its output and whether
    /// a step ran (false: a source, an artifact, or found in the ledger).
    fn eval<S: Store>(&self, repo: &mut Repo<S>, label: &str) -> Result<(Id, bool), Error> {
        let p = &self.nodes[label];
        let ins: Vec<Arg> = p
            .inputs
            .iter()
            .map(|i| Arg::Whole(self.values[i]))
            .collect();
        let ctx = |e: Error| Error::Exec(format!("{label}: {e}"));
        match p.role {
            Role::Src => Ok((p.target.expect("checked"), false)),
            Role::Out => Ok((self.values[&p.inputs[0]], false)),
            Role::Join if ins.len() == 1 => Ok((ins[0].id(), false)),
            Role::Join => derive(repo, func::render(), ins, true).map_err(ctx),
            Role::Op if p.parts.is_some() => {
                let slots = p.parts.as_deref().expect("matched");
                parts(repo, slots, &ins).map_err(ctx)
            }
            Role::Op => {
                let mut args = vec![Arg::Whole(p.target.expect("checked"))];
                args.extend(ins);
                derive(repo, func::artifact_op(), args, false).map_err(ctx)
            }
            Role::Wasm => derive(repo, p.target.expect("checked"), ins, false).map_err(ctx),
        }
    }
}

/// A `slots` op kept as a render of the template's literal pieces (ranges
/// of the template) and its inputs, so the output is a record over stored
/// parts and an input drawn once (a table, a chart) is stored once
/// however many artifacts show it.
fn parts<S: Store>(repo: &mut Repo<S>, slots: &[String], ins: &[Arg]) -> Result<(Id, bool), Error> {
    if slots.len() != ins.len() {
        return Err(op_err("slots: one slot name per input"));
    }
    let t = ins[template_slot(slots)?].id();
    let template = repo.read_content(&t)?;
    let args: Vec<Arg> = slot_plan(&template, slots)?
        .into_iter()
        .map(|piece| match piece {
            Piece::Lit(r) => Arg::Range {
                id: t,
                start: r.start as u64,
                len: r.len() as u64,
            },
            Piece::Slot(k) => ins[k],
        })
        .collect();
    match &args[..] {
        [] => Ok((repo.put_content(b"")?.id, false)),
        [Arg::Whole(id)] => Ok((*id, false)),
        _ => derive(repo, func::render(), args, true),
    }
}

/// `func(args)` through the ledger: a recorded output is reused, else the
/// step runs and is recorded. With `fact`, the output is kept as the
/// derivation alone (a render of its parts, as E155 stores files), its
/// bytes rebuilt from the parts when read. An
/// output equal to one of its own inputs is not recorded, so no record
/// names its output as its input.
fn derive<S: Store>(
    repo: &mut Repo<S>,
    func: Id,
    args: Vec<Arg>,
    fact: bool,
) -> Result<(Id, bool), Error> {
    if let Some(out) = repo
        .ledger()?
        .by_key
        .get(&Derivation::key(&func, &args))
        .copied()
        && repo.has_content(&out)?
    {
        return Ok((out, false));
    }
    let (bytes, _) = repo.evaluate(&func, &args)?;
    let output = Id::of_content(&bytes);
    if args.iter().any(|a| a.id() == output) {
        return Ok((output, true));
    }
    // The step was just run on these arguments, so the record needs no
    // second evaluation to verify it (`put_derivation` would run it again).
    if !fact {
        repo.put_content(&bytes)?;
    }
    repo.record(Derivation { output, func, args })?;
    Ok((output, true))
}

/// Draw every node of the chain graph at `root`.
pub fn draw<S: Store>(repo: &mut Repo<S>, root: Id) -> Result<(Drawn, Work), Error> {
    let nodes = repo.graph_nodes(&root)?;
    let mut d = Drawn {
        root: Some(root),
        ..Drawn::default()
    };
    for n in &nodes {
        d.keys.insert(node_key(&n.label), n.label.clone());
    }
    for n in &nodes {
        let p = planned(n, &d.keys)?;
        d.insert(repo, &n.label, p)?;
    }
    let all: BTreeSet<String> = d.nodes.keys().cloned().collect();
    let mut w = Work {
        nodes: d.nodes.len(),
        moved: d.nodes.len(),
        ..Work::default()
    };
    for label in d.order(&all)? {
        let (v, ran) = d.eval(repo, &label)?;
        count(&mut w, d.nodes[&label].role, ran);
        d.values.insert(label, v);
    }
    Ok((d, w))
}

fn count(w: &mut Work, role: Role, ran: bool) {
    w.visited += 1;
    if matches!(role, Role::Op | Role::Wasm | Role::Join) {
        if ran {
            w.ran += 1;
        } else {
            w.reused += 1;
        }
    }
}

/// Draw the chain graph at `root`, carrying `old` forward: only the nodes
/// that differ between `old`'s graph and `root` are read, and only the
/// nodes they reach are evaluated, in dependency order, stopping wherever
/// an output comes out as it was.
pub fn redraw<S: Store>(repo: &mut Repo<S>, old: &Drawn, root: Id) -> Result<(Drawn, Work), Error> {
    let Some(was) = old.root else {
        return draw(repo, root);
    };
    let mut d = old.clone();
    d.root = Some(root);
    let mut w = Work {
        nodes: d.nodes.len(),
        ..Work::default()
    };
    if was == root {
        return Ok((d, w));
    }
    let changes = repo.graph_diff(&was, &root)?;
    let mut touched = BTreeSet::new();
    let mut gone = BTreeSet::new();
    for (label, before, after) in &changes {
        touched.insert(label.clone());
        if before.is_some() {
            d.remove(label);
        }
        match after {
            Some(_) => {
                d.keys.insert(node_key(label), label.clone());
            }
            None => {
                d.keys.remove(&node_key(label));
                gone.insert(label.clone());
            }
        }
    }
    for (label, _, after) in &changes {
        if let Some(n) = after {
            let p = planned(n, &d.keys)?;
            d.insert(repo, label, p)?;
        }
    }
    for label in &gone {
        if let Some(u) = d
            .users
            .get(label)
            .into_iter()
            .flatten()
            .find(|u| d.nodes.contains_key(*u))
        {
            return Err(spec_err(format!(
                "{u}: an input names {label}, which is gone"
            )));
        }
        d.users.remove(label);
    }
    w.nodes = d.nodes.len();
    w.moved = gone.len();
    let mut reached = BTreeSet::new();
    let mut stack: Vec<String> = touched
        .iter()
        .filter(|l| d.nodes.contains_key(*l))
        .cloned()
        .collect();
    while let Some(l) = stack.pop() {
        if reached.insert(l.clone()) {
            stack.extend(d.users.get(&l).into_iter().flatten().cloned());
        }
    }
    let mut moved: BTreeSet<String> = gone;
    for label in d.order(&reached)? {
        let p = &d.nodes[&label];
        if !touched.contains(&label) && !p.inputs.iter().any(|i| moved.contains(i)) {
            continue;
        }
        let (v, ran) = d.eval(repo, &label)?;
        count(&mut w, p.role, ran);
        if old.values.get(&label) != Some(&v) || !old.nodes.contains_key(&label) {
            moved.insert(label.clone());
            w.moved += 1;
        }
        d.values.insert(label, v);
    }
    Ok((d, w))
}

/// The artifacts that differ between two draws: added, changed or gone.
pub fn changed(old: &Drawn, new: &Drawn) -> BTreeSet<String> {
    let (a, b) = (old.artifacts(), new.artifacts());
    a.keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect()
}

/// Place `drawn`'s artifacts in the project tree `tree` (`None`: an empty
/// tree), and its chain graph at `graph_at` if given. With `since`, only
/// artifacts that differ from it are written, and artifacts it had that
/// are gone are removed from their paths.
pub fn place<S: Store>(
    repo: &mut Repo<S>,
    tree: Option<Id>,
    drawn: &Drawn,
    since: Option<&Drawn>,
    graph_at: Option<&str>,
) -> Result<Id, Error> {
    let now = drawn.artifacts();
    let mut edits = Vec::new();
    if let Some(old) = since {
        let kept: BTreeSet<&String> = now.values().map(|(p, _)| p).collect();
        for (name, (path, _)) in old.artifacts() {
            if !now.contains_key(&name) && !kept.contains(&path) {
                edits.push(Edit::Remove { path });
            }
        }
    }
    let before = since.map(Drawn::artifacts).unwrap_or_default();
    for (name, (path, id)) in &now {
        if before.get(name) != Some(&(path.clone(), *id)) {
            edits.push(Edit::Put {
                path: path.clone(),
                id: *id,
            });
        }
    }
    if let (Some(at), Some(root)) = (graph_at, drawn.root) {
        edits.push(Edit::PutGraph {
            path: at.into(),
            id: root,
        });
    }
    repo.edit_tree(tree, &edits)
}

/// The chain nodes that rebuild `bytes` exactly as artifact `name`, placed
/// at `to` (E567's decompose): its markup skeleton (the layout) and its
/// text runs (the words, one fragment per line), composed by
/// `markup-build`. Markup that does not split (`markup::split`) is cut
/// into paragraph blocks and joined. The fragments are stored; the nodes
/// go into a chain graph by `put_graph` or `graph_edit`.
pub fn decompose<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    to: &str,
    bytes: &[u8],
) -> Result<Vec<Node>, Error> {
    decompose_with(repo, name, to, bytes, None)
}

fn decompose_with<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    to: &str,
    bytes: &[u8],
    design: Option<&mut Design>,
) -> Result<Vec<Node>, Error> {
    split_path(to)?;
    let src = |repo: &mut Repo<S>, label: String, b: &[u8]| -> Result<Node, Error> {
        Ok(Node {
            label,
            target: Target::Content(Arg::Whole(repo.put_content(b)?.id)),
            edges: vec![],
        })
    };
    let ins = |labels: &[String]| -> Vec<Edge> {
        labels
            .iter()
            .enumerate()
            .map(|(i, l)| Edge {
                to: node_key(l),
                label: format!("in/{i:03}"),
            })
            .collect()
    };
    let mut nodes = Vec::new();
    let top = match markup::split(bytes) {
        Some((skeleton, text)) => {
            let skel = match design {
                Some(d) if !style_spans(&skeleton).is_empty() => {
                    let (parts, top) = shared_skeleton(repo, name, &skeleton, d)?;
                    nodes.extend(parts);
                    top
                }
                _ => {
                    let skel = format!("{SRC}{name}_skeleton");
                    nodes.push(src(repo, skel.clone(), &skeleton)?);
                    skel
                }
            };
            let mut lines = Vec::new();
            for (i, r) in line_spans(&text).into_iter().enumerate() {
                let l = format!("{SRC}{name}_t{i:04}");
                nodes.push(src(repo, l.clone(), &text[r])?);
                lines.push(l);
            }
            let joined = format!("{JOIN}{name}_text");
            nodes.push(Node {
                label: joined.clone(),
                target: Target::None,
                edges: ins(&lines),
            });
            let compose = format!("{OP}{name}_compose");
            let t = op_text("markup-build", &BTreeMap::new(), &[]);
            nodes.push(Node {
                label: compose.clone(),
                target: Target::Content(Arg::Whole(repo.put_content(t.as_bytes())?.id)),
                edges: ins(&[skel, joined]),
            });
            compose
        }
        None => {
            let mut parts = Vec::new();
            for (i, r) in blocks(bytes).into_iter().enumerate() {
                let l = format!("{SRC}{name}_b{i:04}");
                nodes.push(src(repo, l.clone(), &bytes[r])?);
                parts.push(l);
            }
            if parts.is_empty() {
                let l = format!("{SRC}{name}_b0000");
                nodes.push(src(repo, l.clone(), b"")?);
                parts.push(l);
            }
            let joined = format!("{JOIN}{name}");
            nodes.push(Node {
                label: joined.clone(),
                target: Target::None,
                edges: ins(&parts),
            });
            joined
        }
    };
    nodes.push(Node {
        label: format!("{OUT}{name}"),
        target: Target::Content(Arg::Whole(repo.put_content(to.as_bytes())?.id)),
        edges: ins(&[top]),
    });
    Ok(nodes)
}

/// The label prefix of a shared design fragment (E568): `src/design_N`.
pub const DESIGN: &str = "src/design_";

/// The design fragments a chain graph holds (E568), for
/// `decompose_shared`: each `src/design_N` label by the content it holds,
/// and every label taken.
#[derive(Clone, Debug, Default)]
pub struct Design {
    pub by_id: BTreeMap<Id, String>,
    pub taken: BTreeSet<String>,
}

impl Design {
    /// The design fragments among a chain graph's `nodes`.
    pub fn of(nodes: &[Node]) -> Design {
        let mut d = Design::default();
        for n in nodes {
            d.taken.insert(n.label.clone());
            if let (true, Target::Content(Arg::Whole(id))) =
                (n.label.starts_with(DESIGN), &n.target)
            {
                d.by_id.entry(*id).or_insert_with(|| n.label.clone());
            }
        }
        d
    }

    /// The label for a design fragment holding `id`: the one already
    /// holding it, else the next free `src/design_N` (`true`: new).
    fn label(&mut self, id: Id) -> (String, bool) {
        if let Some(l) = self.by_id.get(&id) {
            return (l.clone(), false);
        }
        let l = (0..)
            .map(|n| format!("{DESIGN}{n}"))
            .find(|l| !self.taken.contains(l))
            .expect("a free label");
        self.taken.insert(l.clone());
        self.by_id.insert(id, l.clone());
        (l, true)
    }
}

/// Each `<style>...</style>` block of `b` (ASCII case ignored).
fn style_spans(b: &[u8]) -> Vec<Range<usize>> {
    let low = b.to_ascii_lowercase();
    let find = |from: usize, pat: &[u8]| {
        low[from..]
            .windows(pat.len())
            .position(|w| w == pat)
            .map(|i| from + i)
    };
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(s) = find(at, b"<style") {
        let after = low.get(s + 6).copied();
        if !matches!(after, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            at = s + 6;
            continue;
        }
        let Some(e) = find(s, b"</style") else { break };
        let Some(close) = low[e..].iter().position(|&c| c == b'>') else {
            break;
        };
        out.push(s..e + close + 1);
        at = e + close + 1;
    }
    out
}

/// `decompose` with the page's design shared (E568, off unless a caller
/// asks): each `<style>` block of a markup page's skeleton is its own
/// fragment, `src/design_N`, and a block equal to one `design` holds takes
/// that one's label, so pages that share a stylesheet share one node and
/// an edit to it redraws every page that reads it. The rest of the
/// skeleton is cut around the blocks (`src/NAME_skelNN`) and joined back
/// (`join/NAME_skeleton`), so the page draws to the same bytes. Only new
/// design nodes are returned; `design` takes their labels.
pub fn decompose_shared<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    to: &str,
    bytes: &[u8],
    design: &mut Design,
) -> Result<Vec<Node>, Error> {
    decompose_with(repo, name, to, bytes, Some(design))
}

/// A skeleton cut around its `<style>` blocks, in order: each piece and
/// whether it is a style block. Empty pieces are left out.
fn cut(skeleton: &[u8]) -> Vec<(bool, Range<usize>)> {
    let mut out = Vec::new();
    let mut from = 0;
    for r in style_spans(skeleton) {
        if from < r.start {
            out.push((false, from..r.start));
        }
        from = r.end;
        out.push((true, r));
    }
    if from < skeleton.len() {
        out.push((false, from..skeleton.len()));
    }
    out
}

/// The fragment edits that make artifact `name` of the chain graph `root`
/// (drawn as `drawn`) draw to `bytes` (E583), for a page `decompose` made:
/// each line of words that differs goes into its run's fragment, and a
/// layout change into the skeleton's fragment or, for a page whose design
/// is shared (`decompose_shared`), into the skeleton's own pieces. Refused,
/// with nothing to apply, when the artifact is not a decomposed page, when
/// its words or layout no longer line up with its fragments (a line of
/// words added or split, a style block added or removed), or when the
/// change is to a design fragment other pages may share: that is edited as
/// the fragment itself, so the choice to change every page is made there.
pub fn absorb<S: Store>(
    repo: &mut Repo<S>,
    root: &Id,
    drawn: &Drawn,
    name: &str,
    bytes: &[u8],
) -> Result<BTreeMap<String, Option<Node>>, Error> {
    let no = |why: String| Err(spec_err(format!("{name}: {why}")));
    let nodes = repo.graph_nodes(root)?;
    let keys: HashMap<[u8; 8], &str> = nodes
        .iter()
        .map(|n| (node_key(&n.label), n.label.as_str()))
        .collect();
    let by: BTreeMap<&str, &Node> = nodes.iter().map(|n| (n.label.as_str(), n)).collect();
    let inputs = |label: &str| -> Vec<String> {
        let mut e: Vec<&Edge> = by
            .get(label)
            .map(|n| n.edges.iter().collect())
            .unwrap_or_default();
        e.sort_by(|a, b| a.label.cmp(&b.label));
        e.iter()
            .filter_map(|e| keys.get(&e.to).map(|l| l.to_string()))
            .collect()
    };
    let value = |repo: &Repo<S>, label: &str| -> Result<Vec<u8>, Error> {
        let id = drawn
            .value(label)
            .ok_or_else(|| spec_err(format!("{label}: not drawn")))?;
        repo.read_content(&id)
    };
    let content = |label: &str| {
        label.starts_with(SRC)
            && matches!(
                by.get(label).map(|n| &n.target),
                Some(Target::Content(Arg::Whole(_)))
            )
    };
    let out = format!("{OUT}{name}");
    let [top] = &inputs(&out)[..] else {
        return no("not an artifact of this graph".into());
    };
    let op = match by.get(top.as_str()).map(|n| &n.target) {
        Some(Target::Content(Arg::Whole(id))) if top.starts_with(OP) => repo.read_content(id)?,
        _ => return no("its changes cannot be taken back: it is not a decomposed page".into()),
    };
    let [skel_l, text_l] = &inputs(top)[..] else {
        return no("its changes cannot be taken back: it is not a decomposed page".into());
    };
    if op.split(|&b| b == b'\n').next() != Some(&b"markup-build"[..]) {
        return no("its changes cannot be taken back: it is not a decomposed page".into());
    }
    let Some((skel, text)) = markup::split(bytes) else {
        return no("it is no longer markup with words in it".into());
    };
    let mut edits = BTreeMap::new();
    let mut put = |repo: &mut Repo<S>, label: &str, b: &[u8]| -> Result<(), Error> {
        let id = repo.put_content(b)?.id;
        edits.insert(
            label.to_string(),
            Some(Node {
                label: label.to_string(),
                target: Target::Content(Arg::Whole(id)),
                edges: vec![],
            }),
        );
        Ok(())
    };
    if text != value(repo, text_l)? {
        let runs = if text_l.starts_with(JOIN) {
            inputs(text_l)
        } else {
            vec![text_l.clone()]
        };
        let lines: Vec<Range<usize>> = line_spans(&text);
        if lines.len() != runs.len() || !runs.iter().all(|r| content(r)) {
            return no(format!(
                "its words have {} runs where its fragments hold {}; edit it by its fragments",
                lines.len(),
                runs.len()
            ));
        }
        for (r, span) in runs.iter().zip(lines) {
            if value(repo, r)? != text[span.clone()] {
                put(repo, r, &text[span])?;
            }
        }
    }
    if skel != value(repo, skel_l)? {
        if content(skel_l) {
            put(repo, skel_l, &skel)?;
        } else if skel_l.starts_with(JOIN) {
            let parts = inputs(skel_l);
            let pieces = cut(&skel);
            let lined_up = pieces.len() == parts.len()
                && parts
                    .iter()
                    .zip(&pieces)
                    .all(|(p, (style, _))| content(p) && p.starts_with(DESIGN) == *style);
            if !lined_up {
                return no("its layout no longer lines up with its pieces (a style block added or removed); edit it by its fragments".into());
            }
            for (p, (style, r)) in parts.iter().zip(pieces) {
                if value(repo, p)? != skel[r.clone()] {
                    if style {
                        return no(format!(
                            "its stylesheet was changed, and {p} may be shared with other pages; edit {p} to change them all"
                        ));
                    }
                    put(repo, p, &skel[r])?;
                }
            }
        } else {
            return no("its layout cannot be taken back".into());
        }
    }
    Ok(edits)
}

/// A skeleton cut around its `<style>` blocks: the nodes (its pieces, the
/// new design fragments, the join) and the join's label.
fn shared_skeleton<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    skeleton: &[u8],
    design: &mut Design,
) -> Result<(Vec<Node>, String), Error> {
    let mut nodes = Vec::new();
    let mut order = Vec::new();
    let mut piece = 0;
    for (style, r) in cut(skeleton) {
        let id = repo.put_content(&skeleton[r])?.id;
        let l = if style {
            let (l, fresh) = design.label(id);
            if !fresh {
                order.push(l);
                continue;
            }
            l
        } else {
            piece += 1;
            format!("{SRC}{name}_skel{:02}", piece - 1)
        };
        nodes.push(Node {
            label: l.clone(),
            target: Target::Content(Arg::Whole(id)),
            edges: vec![],
        });
        order.push(l);
    }
    let joined = format!("{JOIN}{name}_skeleton");
    nodes.push(Node {
        label: joined.clone(),
        target: Target::None,
        edges: order
            .iter()
            .enumerate()
            .map(|(i, l)| Edge {
                to: node_key(l),
                label: format!("in/{i:03}"),
            })
            .collect(),
    });
    Ok((nodes, joined))
}

// ---- Render ops (the builtin `artifact-op/1`) ----

/// An op's parsed text.
struct OpText {
    name: String,
    with: BTreeMap<String, String>,
    slots: Vec<String>,
}

impl OpText {
    fn parse(b: &[u8]) -> Result<OpText, Error> {
        let t = std::str::from_utf8(b).map_err(|_| op_err("op text is not UTF-8"))?;
        let mut lines = t.lines();
        let name = lines
            .next()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| op_err("no op name"))?
            .to_string();
        let (mut with, mut slots) = (BTreeMap::new(), Vec::new());
        for l in lines {
            let (k, v) = l
                .split_once('=')
                .ok_or_else(|| op_err(format!("{name}: line {l:?} is not key=value")))?;
            if k == "in" {
                slots.push(v.to_string());
            } else {
                with.insert(k.to_string(), v.to_string());
            }
        }
        Ok(OpText { name, with, slots })
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.with.get(k).map(String::as_str)
    }

    fn need(&self, k: &str) -> Result<&str, Error> {
        self.get(k)
            .ok_or_else(|| op_err(format!("{}: needs with.{k}", self.name)))
    }

    fn num(&self, k: &str, default: f64) -> Result<f64, Error> {
        match self.get(k) {
            None => Ok(default),
            Some(v) => v
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .ok_or_else(|| op_err(format!("{}: with.{k} {v:?} is not a number", self.name))),
        }
    }
}

/// The ops `artifact-op/1` runs, by name.
pub const OPS: [&str; 9] = [
    "slots",
    "escape-html",
    "md-html",
    "table-html",
    "field",
    "sum",
    "svg-bars",
    "markup-build",
    "design-check",
];

/// Run a render op: `args[0]` is the op's text, the rest its inputs.
pub(crate) fn run_op(args: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
    let (text, inputs) = args.split_first().ok_or_else(|| op_err("no op text"))?;
    let op = OpText::parse(text)?;
    let all = || inputs.concat();
    match op.name.as_str() {
        "slots" => slots(&op, inputs),
        "escape-html" => Ok(escape(&all())),
        "md-html" => md_html(&utf8(&all())?),
        "table-html" => table_html(&op, &table(&op, &all())?),
        "field" => {
            let t = table(&op, &all())?;
            let col = t.col(op.need("name")?)?;
            let row = t.rows.first().ok_or_else(|| op_err("field: no data row"))?;
            Ok(row[col].as_bytes().to_vec())
        }
        "sum" => {
            let t = table(&op, &all())?;
            let col = t.col(op.need("col")?)?;
            let mut total = 0.0;
            for row in &t.rows {
                total += number(&row[col])?;
            }
            Ok(match op.get("digits") {
                Some(d) => {
                    let d: usize = d.parse().map_err(|_| op_err("sum: digits is a count"))?;
                    format!("{total:.d$}")
                }
                None if total.fract() == 0.0 && total.abs() < 9.0e15 => {
                    format!("{}", total as i64)
                }
                None => format!("{total}"),
            }
            .into_bytes())
        }
        "svg-bars" => svg_bars(&op, &table(&op, &all())?),
        "markup-build" => match inputs {
            [skeleton, text] => markup::build(skeleton, text),
            _ => Err(op_err("markup-build takes a skeleton and its text")),
        },
        "design-check" => match inputs {
            [palette, rest @ ..] if !rest.is_empty() => design_check(&op, palette, &rest.concat()),
            _ => Err(op_err(
                "design-check takes a palette and the artifact it checks",
            )),
        },
        other => Err(op_err(format!("unknown op {other} ({})", OPS.join(", ")))),
    }
}

fn utf8(b: &[u8]) -> Result<String, Error> {
    String::from_utf8(b.to_vec()).map_err(|_| op_err("input is not UTF-8"))
}

fn number(s: &str) -> Result<f64, Error> {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or_else(|| op_err(format!("{s:?} is not a number")))
}

/// HTML-escaped bytes (`&`, `<`, `>`, `"`, `'`); other bytes as they are.
fn escape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    for &c in b {
        match c {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'\'' => out.extend_from_slice(b"&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn esc(s: &str) -> String {
    String::from_utf8(escape(s.as_bytes())).expect("escaping keeps UTF-8")
}

/// `{{slot}}` in the template (the input in slot `template`) replaced by
/// the input in that slot. A slot with no input is refused, so a chain
/// never draws an artifact with a hole in it. With `keep=parts`, a chain
/// keeps the output as a render of the template's pieces and the inputs
/// (`Drawn::eval`), the same bytes; this op is what it runs otherwise.
fn slots(op: &OpText, inputs: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
    match op.get("keep") {
        None | Some("bytes" | "parts") => {}
        Some(k) => return Err(op_err(format!("slots: keep {k:?} is bytes or parts"))),
    }
    if op.slots.len() != inputs.len() {
        return Err(op_err("slots: one slot name per input"));
    }
    let t = template_slot(&op.slots)?;
    let mut out = Vec::with_capacity(inputs[t].len());
    for piece in slot_plan(&inputs[t], &op.slots)? {
        match piece {
            Piece::Lit(r) => out.extend_from_slice(&inputs[t][r]),
            Piece::Slot(k) => out.extend_from_slice(&inputs[k]),
        }
    }
    Ok(out)
}

/// E615: where each slot's input lands in what a `slots` op draws: the
/// slot's name, its byte range in the output and the range of its hole
/// (`{{name}}`) in the template, in output order. `op` is the op's text and
/// `inputs` its inputs in order, as `slots` takes them; a slot filled
/// twice is listed twice. For the studio, which marks the part of a page
/// each input drew and finds the template's own words.
#[allow(clippy::type_complexity)]
pub fn slot_spans(
    op: &[u8],
    inputs: &[Vec<u8>],
) -> Result<Vec<(String, Range<usize>, Range<usize>)>, Error> {
    let op = OpText::parse(op)?;
    if op.name != "slots" {
        return Err(op_err(format!("{}: not a slots op", op.name)));
    }
    if op.slots.len() != inputs.len() {
        return Err(op_err("slots: one slot name per input"));
    }
    let t = template_slot(&op.slots)?;
    let (mut at, mut tpl, mut out) = (0, 0, Vec::new());
    for piece in slot_plan(&inputs[t], &op.slots)? {
        match piece {
            Piece::Lit(r) => {
                at += r.len();
                tpl = r.end;
            }
            Piece::Slot(k) => {
                // The hole runs from where the literal before it ended to
                // its closing braces.
                let close = find(&inputs[t][tpl..], b"}}").map_or(tpl, |j| tpl + j + 2);
                out.push((op.slots[k].clone(), at..at + inputs[k].len(), tpl..close));
                at += inputs[k].len();
                tpl = close;
            }
        }
    }
    Ok(out)
}

/// A template cut at its `{{slot}}` holes: literal byte ranges, and for
/// each hole the index of the input in that slot.
enum Piece {
    Lit(Range<usize>),
    Slot(usize),
}

fn template_slot(slots: &[String]) -> Result<usize, Error> {
    if let Some((_, s)) = slots
        .iter()
        .enumerate()
        .find(|(i, s)| slots[..*i].contains(s))
    {
        return Err(op_err(format!("slots: slot {s} is named twice")));
    }
    slots
        .iter()
        .position(|s| s == TEMPLATE)
        .ok_or_else(|| op_err("slots: no input in slot template"))
}

fn slot_plan(template: &[u8], slots: &[String]) -> Result<Vec<Piece>, Error> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = find(&template[at..], b"{{").map(|i| at + i) {
        let Some(j) = find(&template[i + 2..], b"}}").map(|j| i + 2 + j) else {
            break;
        };
        let name = std::str::from_utf8(&template[i + 2..j])
            .map_err(|_| op_err("slots: a slot name is not UTF-8"))?
            .trim();
        let k = slots
            .iter()
            .position(|s| s == name)
            .filter(|_| name != TEMPLATE)
            .ok_or_else(|| op_err(format!("slots: slot {name} has no input")))?;
        if at < i {
            out.push(Piece::Lit(at..i));
        }
        out.push(Piece::Slot(k));
        at = j + 2;
    }
    if at < template.len() {
        out.push(Piece::Lit(at..template.len()));
    }
    Ok(out)
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// Plain markdown to HTML: `#` to `###` headings, `- ` lists and
/// paragraphs separated by blank lines; text escaped, no inline markup.
fn md_html(t: &str) -> Result<Vec<u8>, Error> {
    let mut out = String::new();
    for block in t.split("\n\n").map(str::trim).filter(|b| !b.is_empty()) {
        let lines: Vec<&str> = block.lines().collect();
        if lines.iter().all(|l| l.starts_with("- ")) {
            out.push_str("<ul>\n");
            for l in lines {
                out.push_str(&format!("<li>{}</li>\n", esc(&l[2..])));
            }
            out.push_str("</ul>\n");
            continue;
        }
        let mut para: Vec<&str> = Vec::new();
        let flush = |para: &mut Vec<&str>, out: &mut String| {
            if !para.is_empty() {
                out.push_str(&format!("<p>{}</p>\n", esc(&para.join("\n"))));
                para.clear();
            }
        };
        for l in lines {
            let level = l.bytes().take_while(|&b| b == b'#').count();
            if (1..=3).contains(&level) && l[level..].starts_with(' ') {
                flush(&mut para, &mut out);
                out.push_str(&format!(
                    "<h{level}>{}</h{level}>\n",
                    esc(l[level..].trim())
                ));
            } else {
                para.push(l);
            }
        }
        flush(&mut para, &mut out);
    }
    Ok(out.into_bytes())
}

/// A small table: a header line and data lines, comma or tab separated
/// (plain fields; quoted fields are not read).
struct Table {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn col(&self, name: &str) -> Result<usize, Error> {
        self.header
            .iter()
            .position(|h| h == name)
            .ok_or_else(|| op_err(format!("no column {name}")))
    }
}

fn table(op: &OpText, b: &[u8]) -> Result<Table, Error> {
    let t = utf8(b)?;
    let lines: Vec<&str> = t
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    let first = lines.first().ok_or_else(|| op_err("no header line"))?;
    let sep = match op.get("sep") {
        Some("tab") => '\t',
        Some("comma") => ',',
        Some(s) => return Err(op_err(format!("sep {s:?}: tab or comma"))),
        None if first.contains('\t') => '\t',
        None => ',',
    };
    let split = |l: &str| {
        l.split(sep)
            .map(|c| c.trim().to_string())
            .collect::<Vec<_>>()
    };
    let header = split(first);
    let mut rows = Vec::new();
    for l in &lines[1..] {
        let r = split(l);
        if r.len() != header.len() {
            return Err(op_err(format!(
                "a row has {} fields, the header {}",
                r.len(),
                header.len()
            )));
        }
        rows.push(r);
    }
    Ok(Table { header, rows })
}

fn table_html(op: &OpText, t: &Table) -> Result<Vec<u8>, Error> {
    let cols: Vec<usize> = match op.get("cols") {
        Some(c) => c
            .split(',')
            .map(|n| t.col(n.trim()))
            .collect::<Result<_, _>>()?,
        None => (0..t.header.len()).collect(),
    };
    let mut out = String::from("<table>\n<thead><tr>");
    for &c in &cols {
        out.push_str(&format!("<th>{}</th>", esc(&t.header[c])));
    }
    out.push_str("</tr></thead>\n<tbody>\n");
    for row in &t.rows {
        out.push_str("<tr>");
        for &c in &cols {
            out.push_str(&format!("<td>{}</td>", esc(&row[c])));
        }
        out.push_str("</tr>\n");
    }
    out.push_str("</tbody>\n</table>\n");
    Ok(out.into_bytes())
}

/// A horizontal bar chart as SVG: one bar per row, `label` and `value`
/// columns, scaled to the largest value.
/// A colour written `#rgb` or `#rrggbb` at the start of `s`, as
/// `#rrggbb` in lower case, and how many bytes it took.
fn hex_at(s: &[u8]) -> Option<(String, usize)> {
    if s.first() != Some(&b'#') {
        return None;
    }
    let n = s[1..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
    let next = s.get(1 + n).copied();
    if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
        return None;
    }
    let h = std::str::from_utf8(&s[1..1 + n]).ok()?.to_ascii_lowercase();
    let full = match n {
        3 => h.chars().flat_map(|c| [c, c]).collect(),
        6 => h,
        _ => return None,
    };
    Some((format!("#{full}"), 1 + n))
}

/// Every hex colour in `s`, in order.
fn hex_colours(s: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        match hex_at(&s[i..]) {
            Some((c, n)) if i == 0 || !s[i - 1].is_ascii_alphanumeric() => {
                out.push(c);
                i += n;
            }
            _ => i += 1,
        }
    }
    out
}

/// WCAG relative luminance of `#rrggbb`.
fn luminance(c: &str) -> f64 {
    let ch = |i: usize| {
        let v = u8::from_str_radix(&c[i..i + 2], 16).unwrap_or(0) as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(1) + 0.7152 * ch(3) + 0.0722 * ch(5)
}

/// WCAG contrast ratio of two `#rrggbb` colours (1 to 21).
fn contrast(a: &str, b: &str) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// CSS `text` as `(selector, declarations)` rules, innermost blocks only
/// (so a rule inside `@media` keeps its own selector); comments dropped.
fn css_rules(text: &str) -> Vec<(String, String)> {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("/*") {
        clean.push_str(&rest[..i]);
        rest = rest[i + 2..]
            .find("*/")
            .map_or("", |j| &rest[i + 2 + j + 2..]);
    }
    clean.push_str(rest);
    let mut out = Vec::new();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let (mut start, mut inner) = (0, false);
    for (i, c) in clean.char_indices() {
        match c {
            '{' => {
                stack.push((clean[start..i].trim().to_string(), i + 1));
                start = i + 1;
                inner = true;
            }
            '}' => {
                if let Some((sel, open)) = stack.pop()
                    && inner
                {
                    out.push((sel, clean[open..i].to_string()));
                }
                start = i + 1;
                inner = false;
            }
            _ => {}
        }
    }
    out
}

/// The CSS an artifact carries: its `<style>` blocks and `style`
/// attributes (as `[style]` rules), or all of it if it holds no markup.
fn artifact_css(art: &[u8]) -> Vec<(String, String)> {
    if !art.contains(&b'<') {
        return css_rules(&String::from_utf8_lossy(art));
    }
    let mut rules = Vec::new();
    for r in style_spans(art) {
        let b = &art[r];
        let open = b.iter().position(|&c| c == b'>').map_or(0, |i| i + 1);
        let close = b.len() - b.iter().rev().position(|&c| c == b'<').map_or(0, |i| i + 1);
        rules.extend(css_rules(&String::from_utf8_lossy(
            &b[open..close.max(open)],
        )));
    }
    let low = art.to_ascii_lowercase();
    let mut i = 0;
    while let Some(j) = low[i..].windows(6).position(|w| w == b"style=") {
        let at = i + j;
        i = at + 6;
        if at > 0 && !low[at - 1].is_ascii_whitespace() {
            continue;
        }
        let Some(&q) = art.get(i).filter(|q| matches!(q, b'"' | b'\'')) else {
            continue;
        };
        if let Some(end) = art[i + 1..].iter().position(|&c| c == q) {
            rules.push((
                "[style]".to_string(),
                String::from_utf8_lossy(&art[i + 1..i + 1 + end]).into_owned(),
            ));
            i += 1 + end;
        }
    }
    rules
}

/// SVG paint attributes' hex colours (`fill`, `stroke`, `stop-color`,
/// `color`).
fn svg_paints(art: &[u8]) -> Vec<String> {
    let low = art.to_ascii_lowercase();
    let mut out = Vec::new();
    for attr in [&b"fill="[..], b"stroke=", b"stop-color=", b" color="] {
        let mut i = 0;
        while let Some(j) = low[i..].windows(attr.len()).position(|w| w == attr) {
            i += j + attr.len();
            if matches!(art.get(i), Some(b'"' | b'\''))
                && let Some((c, _)) = hex_at(&art[i + 1..])
            {
                out.push(c);
            }
        }
    }
    out
}

/// `design-check` (E568): an artifact's defects against a design system,
/// a list like any other output, so a chain can show it, place it or feed
/// it on. Its first input is the palette (every `#rgb` or `#rrggbb` in it
/// is on the system); the rest is the artifact. The output's first line
/// counts the defects; then one a line: each colour the artifact's CSS or
/// SVG paints with that the palette lacks (`off-system`), and each CSS
/// rule whose text colour on its background (its own, else
/// `with.background`, else the `body` or `html` rule's, else `#ffffff`)
/// is below `with.min-contrast` (default 4.5, WCAG AA for body text).
/// Only hex colours are read: named colours, `rgb()`, layout, overflow
/// and text fit are not checked.
fn design_check(op: &OpText, palette: &[u8], art: &[u8]) -> Result<Vec<u8>, Error> {
    let on: BTreeSet<String> = hex_colours(palette).into_iter().collect();
    let min = op.num("min-contrast", 4.5)?;
    let rules = artifact_css(art);
    let first = |decls: &str, props: &[&str]| -> Option<String> {
        decls.split(';').find_map(|d| {
            let (k, v) = d.split_once(':')?;
            props
                .contains(&k.trim().to_ascii_lowercase().as_str())
                .then(|| hex_colours(v.as_bytes()).into_iter().next())
                .flatten()
        })
    };
    let page = match op.get("background") {
        Some(b) => Some(
            hex_colours(b.as_bytes())
                .into_iter()
                .next()
                .ok_or_else(|| op_err(format!("design-check: background {b:?} is not a colour")))?,
        ),
        None => rules
            .iter()
            .filter(|(sel, _)| {
                sel.split(',')
                    .any(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "body" | "html"))
            })
            .find_map(|(_, d)| first(d, &["background-color", "background"])),
    }
    .unwrap_or_else(|| "#ffffff".to_string());
    let mut uses: BTreeMap<String, usize> = BTreeMap::new();
    for (_, d) in &rules {
        for c in hex_colours(d.as_bytes()) {
            *uses.entry(c).or_default() += 1;
        }
    }
    for c in svg_paints(art) {
        *uses.entry(c).or_default() += 1;
    }
    let mut defects = Vec::new();
    for (c, n) in &uses {
        if !on.contains(c) {
            defects.push(format!(
                "off-system {c} ({n} use{})",
                if *n == 1 { "" } else { "s" }
            ));
        }
    }
    for (sel, d) in &rules {
        let Some(fg) = first(d, &["color"]) else {
            continue;
        };
        let bg = first(d, &["background-color", "background"]).unwrap_or_else(|| page.clone());
        let r = contrast(&fg, &bg);
        if r < min {
            defects.push(format!("contrast {r:.2} < {min:.2}: {sel} ({fg} on {bg})"));
        }
    }
    let mut out = format!(
        "{} defect{}\n",
        defects.len(),
        if defects.len() == 1 { "" } else { "s" }
    );
    for d in defects {
        out.push_str(&d);
        out.push('\n');
    }
    Ok(out.into_bytes())
}

fn svg_bars(op: &OpText, t: &Table) -> Result<Vec<u8>, Error> {
    let (lc, vc) = (t.col(op.need("label")?)?, t.col(op.need("value")?)?);
    let width = op.num("width", 480.0)?;
    let bar = op.num("bar", 18.0)?;
    let gap = op.num("gap", 4.0)?;
    let fill = op.get("fill").unwrap_or("#4c78a8");
    if !fill.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'#') {
        return Err(op_err("svg-bars: fill is a colour name or #hex"));
    }
    let values: Vec<f64> = t
        .rows
        .iter()
        .map(|r| number(&r[vc]))
        .collect::<Result<_, _>>()?;
    let max = values.iter().cloned().fold(0.0_f64, f64::max);
    let (left, right) = (100.0, 56.0);
    let span = (width - left - right).max(1.0);
    let height = (bar + gap) * t.rows.len() as f64 + gap;
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.1}\" height=\"{height:.1}\" \
         viewBox=\"0 0 {width:.1} {height:.1}\" role=\"img\">\n<g font-family=\"sans-serif\" font-size=\"12\">\n"
    );
    for (i, (row, v)) in t.rows.iter().zip(&values).enumerate() {
        let y = gap + (bar + gap) * i as f64;
        let w = if max > 0.0 {
            span * v.max(0.0) / max
        } else {
            0.0
        };
        let ty = y + bar - 5.0;
        out.push_str(&format!(
            "<text x=\"0.0\" y=\"{ty:.1}\">{}</text>\n<rect x=\"{left:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" \
             height=\"{bar:.1}\" fill=\"{fill}\"/>\n<text x=\"{:.1}\" y=\"{ty:.1}\">{}</text>\n",
            esc(&row[lc]),
            left + w + 4.0,
            esc(&row[vc]),
        ));
    }
    out.push_str("</g>\n</svg>\n");
    Ok(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_spans_place_each_input_and_its_hole() {
        let op = op_text(
            "slots",
            &BTreeMap::new(),
            &[
                Input {
                    slot: TEMPLATE.into(),
                    node: "t".into(),
                },
                Input {
                    slot: "a".into(),
                    node: "x".into(),
                },
                Input {
                    slot: "b".into(),
                    node: "y".into(),
                },
            ],
        );
        let tpl = b"<p>{{a}} and {{ b }}, {{a}}</p>".to_vec();
        let ins = vec![tpl.clone(), b"ONE".to_vec(), b"<i>2</i>".to_vec()];
        let out = run_op(&[vec![op.as_bytes().to_vec()], ins.clone()].concat()).unwrap();
        let spans = slot_spans(op.as_bytes(), &ins).unwrap();
        assert_eq!(spans.len(), 3);
        for (slot, o, t) in &spans {
            let want: &[u8] = if slot == "a" { b"ONE" } else { b"<i>2</i>" };
            assert_eq!(&out[o.clone()], want);
            let hole = std::str::from_utf8(&tpl[t.clone()]).unwrap();
            assert!(hole.starts_with("{{") && hole.ends_with("}}") && hole.contains(slot.as_str()));
        }
        assert!(slot_spans(b"md-html\n", &[]).is_err());
    }

    fn op(text: &str, inputs: &[&str]) -> Result<String, Error> {
        let mut args = vec![text.as_bytes().to_vec()];
        args.extend(inputs.iter().map(|s| s.as_bytes().to_vec()));
        run_op(&args).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn selects_pick_their_bytes() {
        let csv = b"region,q2\nnorth,5\nsouth,7\n";
        assert_eq!(
            Select::parse("header").unwrap().pick(csv).unwrap(),
            b"region,q2\n"
        );
        assert_eq!(
            Select::parse("row:south").unwrap().pick(csv).unwrap(),
            b"south,7\n"
        );
        assert_eq!(
            Select::parse("lines:2-3").unwrap().pick(csv).unwrap(),
            b"north,5\nsouth,7\n"
        );
        let md = b"# Title\n\nFirst para.\n\nSecond.\n";
        assert_eq!(
            Select::parse("block:2").unwrap().pick(md).unwrap(),
            b"First para.\n\n"
        );
        for bad in ["block:0", "lines:3-2", "row:", "rows", "block:x"] {
            assert!(Select::parse(bad).is_err(), "{bad}");
        }
        assert!(Select::parse("row:east").unwrap().pick(csv).is_err());
        assert!(Select::parse("row:a").unwrap().pick(b"a,1\na,2\n").is_err());
    }

    #[test]
    fn ops_draw_what_they_say() {
        let csv = "region,q2\nnorth,5\nsouth,7.5\n";
        assert_eq!(op("sum\ncol=q2\n", &[csv]).unwrap(), "12.5");
        assert_eq!(op("sum\ncol=q2\ndigits=2\n", &[csv]).unwrap(), "12.50");
        assert_eq!(
            op("field\nname=q2\n", &["region,q2\n", "north,5\n"]).unwrap(),
            "5"
        );
        assert_eq!(
            op("slots\nin=template\nin=a\n", &["<p>{{ a }}</p>{{", "x<y"]).unwrap(),
            "<p>x<y</p>{{"
        );
        assert!(op("slots\nin=template\n", &["{{missing}}"]).is_err());
        assert_eq!(
            op("escape-html\n", &["a<b & \"c\""]).unwrap(),
            "a&lt;b &amp; &quot;c&quot;"
        );
        assert_eq!(
            op("md-html\n", &["# T\n\npara <x>\n\n- a\n- b\n"]).unwrap(),
            "<h1>T</h1>\n<p>para &lt;x&gt;</p>\n<ul>\n<li>a</li>\n<li>b</li>\n</ul>\n"
        );
        let t = op("table-html\ncols=q2\n", &[csv]).unwrap();
        assert!(t.contains("<th>q2</th>") && t.contains("<td>7.5</td>") && !t.contains("north"));
        let svg = op("svg-bars\nlabel=region\nvalue=q2\n", &[csv]).unwrap();
        assert!(svg.starts_with("<svg") && svg.matches("<rect").count() == 2);
        assert!(op("svg-bars\nlabel=region\nvalue=q2\nfill=red\"/>\n", &[csv]).is_err());
        assert!(op("nope\n", &[]).is_err());
    }
}
