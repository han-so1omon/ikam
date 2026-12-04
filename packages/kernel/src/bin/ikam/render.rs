//! E569: Render chains (E566, E567) through the agent tools, so artifacts
//! are made and edited in conversation and every edit keeps them
//! consistent with their chain. Off by default: `ikam mcp --render-tools`
//! (or `mcp.render.tools: true` in an mcp spec), `ikam live
//! --render-tools`, `render-tools NAME` in a host's config.
//!
//! - `render {spec, graph}` lowers the Render spec at `spec` (a YAML file
//!   in the project) against the working tree, draws it and writes its
//!   artifacts to their paths and the chain graph to `graph`. Without
//!   `spec` it draws the graph already at `graph`.
//! - `render_nodes {graph, node?, prefix?, at?}` lists a chain's nodes,
//!   their inputs and what each holds; with `node`, that node in full.
//! - `render_edit {graph, node, text?, file?, inputs?, remove?}` edits the
//!   chain graph directly (a fragment's words, an op's text, a node's
//!   inputs, a node added or removed) and redraws only what the edit
//!   reaches.
//! - `render_decompose {path, name, graph, to?}` turns an existing html or
//!   svg file into chain nodes (its layout and one fragment a line of
//!   words), added to the graph at `graph`, so its words are edited as
//!   fragments.
//!
//! Every change goes through the live tree as one edit (journal, pending,
//! commit), like `write`. A chain that does not draw (a missing input, a
//! cycle, a bad op) is refused and nothing changes. A file at an
//! artifact's path that a person changed since the last draw (a hand
//! edit, a proposal accepted from a share) is, by default, replaced by the
//! new draw and named in the answer. E583 (off): a project may keep such
//! files instead (the call is refused, naming them) or take their changes
//! into the chain first (a decomposed page's words and layout go back
//! into its fragments, then the edit draws over them); see [`HandEdits`].
//! A file left from an artifact that is gone is removed only if it is
//! still the artifact's output.
//! Spec sources read the working tree (`file:PATH`), a revision
//! (`file:PATH@REV`) or the store (`file:id:HEX`); `local:` files, urls
//! not yet stored and `share:` refs are refused here.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ikam_kernel::artifacts::{self, Chain, Drawn, JOIN, OP, OUT, SRC, WASM, Work};
use ikam_kernel::spec::{self, Loc, Local, Origin, Ref, Resolve};
use ikam_kernel::{Arg, Edge, Edit, Error, FsStore, Id, Kind, Node, Repo, Target, node_key};

use crate::live::{self, Live};

/// The render tools, all off unless `Live::render_tools`.
pub const RENDER_TOOLS: &[&str] = &["render", "render_nodes", "render_edit", "render_decompose"];

/// E583: what a draw does with an artifact's file that someone changed
/// since its last draw (a hand edit, a proposal accepted from a share).
/// `--render-hand-edits MODE`, `mcp.render.hand_edits`, a host's
/// `render-hand-edits NAME MODE`; a call's `overwrite: true` replaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HandEdits {
    /// Replace the file and name it in the answer (E569; the default).
    #[default]
    Replace,
    /// Refuse the call, naming the files; nothing changes.
    Keep,
    /// Take the change into the chain's fragments first (a decomposed
    /// page's words and layout), so the draw keeps it; refuse as `Keep`
    /// what cannot be taken back.
    Absorb,
}

impl HandEdits {
    pub fn parse(s: &str) -> Result<HandEdits, String> {
        match s {
            "replace" => Ok(HandEdits::Replace),
            "keep" => Ok(HandEdits::Keep),
            "absorb" => Ok(HandEdits::Absorb),
            _ => Err(format!("{s}: hand edits are replace, keep or absorb")),
        }
    }
    /// Take `--render-hand-edits MODE` out of `args`.
    pub fn take(args: &mut Vec<String>) -> Result<Option<HandEdits>, String> {
        let Some(i) = args.iter().position(|a| a == "--render-hand-edits") else {
            return Ok(None);
        };
        if i + 1 >= args.len() {
            return Err("--render-hand-edits replace|keep|absorb".into());
        }
        let mode = HandEdits::parse(&args.remove(i + 1))?;
        args.remove(i);
        Ok(Some(mode))
    }
}

thread_local! {
    /// E584: the bytes of a spec's `share:` refs, read by a host through
    /// the calling project's shares before the call took the project's
    /// lock, keyed by the ref (`share:SOURCE/SHARE/PATH`).
    static SHARED: std::cell::RefCell<Option<BTreeMap<String, Vec<u8>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` (a render call) with `shared`, a host's reads of the spec's
/// `share:` refs, for the spec's sources to resolve to (E584).
pub fn with_shared<R>(shared: BTreeMap<String, Vec<u8>>, f: impl FnOnce() -> R) -> R {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            SHARED.with(|s| *s.borrow_mut() = None);
        }
    }
    SHARED.with(|s| *s.borrow_mut() = Some(shared));
    let _clear = Clear;
    f()
}

/// The `share:` refs a Render spec names (sources and modules), as
/// (source project, share, path); none if it does not parse.
pub fn share_refs(text: &str) -> Vec<(String, String, String)> {
    let Ok(chain) = Chain::parse(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for step in chain.steps.values() {
        let r = match step {
            artifacts::Step::Source { from, .. } => from,
            artifacts::Step::Module { module, .. } => module,
            _ => continue,
        };
        if let Loc::Share { alias, share, path } = &r.loc {
            let t = (alias.clone(), share.clone(), path.clone());
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// A spec's sources, read from the working tree: `file:PATH` without a
/// revision is the file as it is now; `share:` refs are the bytes a host
/// read through the project's shares for this call (E584), refused
/// outside a host; every other ref resolves as [`Local`] resolves it from
/// the store (so `local:` refs and urls not yet stored are refused).
struct WorkTree {
    work: Id,
}

impl Resolve<FsStore> for WorkTree {
    fn resolve(
        &mut self,
        repo: &mut Repo<FsStore>,
        r: &Ref,
        from: &Origin,
    ) -> Result<(Kind, Id), Error> {
        match &r.loc {
            Loc::Path { path, rev: None } => spec::at_path(repo, self.work, path),
            Loc::Share { alias, share, path } => {
                let key = format!("share:{alias}/{share}/{path}");
                let bytes = SHARED.with(|s| s.borrow().as_ref().map(|m| m.get(&key).cloned()));
                match bytes {
                    None => Err(Error::Spec(format!(
                        "{r}: share refs are read only in a host, through this project's shares"
                    ))),
                    Some(None) => Err(Error::Spec(format!(
                        "{r}: not readable through this project's shares (a share used as a source must give the merge right)"
                    ))),
                    Some(Some(b)) => Ok((Kind::File, repo.put_content(&b)?.id)),
                }
            }
            _ => Local.resolve(repo, r, from),
        }
    }
}

fn graph_at(l: &mut Live, path: &str) -> Result<Option<Id>, String> {
    match l.stat(path)? {
        Some((Kind::Graph, id)) => Ok(Some(id)),
        None => Ok(None),
        Some(_) => Err(format!("{path}: not a chain graph")),
    }
}

fn graph_path(graph: &str) -> Result<String, String> {
    let g = live::norm(graph);
    if g.is_empty() || g.split('/').any(|p| p == "..") {
        return Err(format!("{graph}: not a path for a chain graph"));
    }
    Ok(g)
}

/// What placing a draw changes in the tree.
#[derive(Default)]
struct Plan {
    edits: Vec<Edit>,
    wrote: Vec<(String, String)>,
    removed: Vec<String>,
    left: Vec<String>,
    replaced: Vec<String>,
    absorbed: Vec<String>,
    /// E583: files changed by hand that this draw does not change, left
    /// as they are (keep and absorb modes).
    kept: Vec<String>,
    same: usize,
}

/// The edits that put `new`'s artifacts and graph in the working tree,
/// after `old` (the graph's previous draw, if any). `guard` holds paths no
/// artifact may write (the spec itself). `absorbed` holds files whose hand
/// edits went into the chain; with `keep`, a file changed by hand whose
/// artifact this draw does not change is left as it is.
fn plan(
    l: &mut Live,
    graph: &str,
    old: Option<&Drawn>,
    new: &Drawn,
    guard: &[String],
    absorbed: &BTreeSet<String>,
    keep: bool,
) -> Result<Plan, String> {
    let now = new.artifacts();
    let before = old.map(Drawn::artifacts).unwrap_or_default();
    let mut p = Plan::default();
    let mut paths = BTreeSet::new();
    for (name, (path, _)) in &now {
        let ok =
            !path.is_empty() && live::norm(path) == *path && !path.split('/').any(|x| x == "..");
        if !ok {
            return Err(format!(
                "artifact {name}: {path:?} is not a path in the project"
            ));
        }
        let clash = *path == graph
            || path.starts_with(&format!("{graph}/"))
            || guard.iter().any(|g| g == path);
        if clash {
            return Err(format!(
                "artifact {name}: {path} would overwrite the chain's graph or spec"
            ));
        }
        if !paths.insert(path.clone()) {
            return Err(format!("artifact {name}: another artifact goes to {path}"));
        }
    }
    let ours: BTreeSet<(String, Id)> = before.values().cloned().collect();
    for (name, (path, id)) in &now {
        match l.stat(path)? {
            Some((Kind::File, cur)) if cur == *id => {
                p.same += 1;
                continue;
            }
            Some((Kind::File, cur)) => {
                if !absorbed.contains(path) && !ours.contains(&(path.clone(), cur)) {
                    if keep && before.get(name) == Some(&(path.clone(), *id)) {
                        p.kept.push(path.clone());
                        continue;
                    }
                    p.replaced.push(path.clone());
                }
            }
            Some(_) => {
                return Err(format!(
                    "artifact {name}: {path} is a folder or a graph; nothing changed"
                ));
            }
            None => {}
        }
        p.wrote.push((name.clone(), path.clone()));
        p.edits.push(Edit::Put {
            path: path.clone(),
            id: *id,
        });
    }
    for (path, id) in before.values() {
        if paths.contains(path) {
            continue;
        }
        if l.stat(path)? == Some((Kind::File, *id)) {
            p.removed.push(path.clone());
            p.edits.push(Edit::Remove { path: path.clone() });
        } else {
            p.left.push(path.clone());
        }
    }
    if let Some(root) = new.root()
        && l.stat(graph)? != Some((Kind::Graph, root))
    {
        p.edits.push(Edit::PutGraph {
            path: graph.to_string(),
            id: root,
        });
    }
    Ok(p)
}

/// How a draw is placed: paths no artifact may write (the spec itself),
/// the words for the journal, and what it does with hand edits.
struct Place<'a> {
    guard: &'a [String],
    what: String,
    /// The call's `overwrite: true`: replace hand edits whatever the mode.
    overwrite: bool,
    /// The graph is edited, not lowered from a spec, so hand edits can go
    /// into its fragments.
    graph_edit: bool,
}

/// Draw the chain graph `root` (after `old_root`, the graph at `graph`
/// now, if any) and place it. Nothing changes if it does not draw.
fn draw_and_place(
    l: &mut Live,
    graph: &str,
    old_root: Option<Id>,
    root: Id,
    how: Place,
) -> Result<String, String> {
    // A graph already placed was drawn when it was placed, so its draw is
    // in the ledger; one that no longer draws is drawn afresh.
    let old = old_root.and_then(|r| artifacts::draw(&mut l.repo, r).ok().map(|(d, _)| d));
    let mode = if how.overwrite {
        HandEdits::Replace
    } else {
        l.render_hand_edits
    };
    let mut root = root;
    let mut absorbed = BTreeSet::new();
    let mut why: BTreeMap<String, String> = BTreeMap::new();
    if let (HandEdits::Absorb, Some(o), Some(or)) = (mode, &old, old_root) {
        let mut take: BTreeMap<String, Option<Node>> = BTreeMap::new();
        for (name, (path, id)) in o.artifacts() {
            let Some((Kind::File, cur)) = l.stat(&path)? else {
                continue;
            };
            if cur == id {
                continue;
            }
            if !how.graph_edit {
                why.insert(
                    path,
                    "the chain is drawn from a spec; edit its sources".into(),
                );
                continue;
            }
            let bytes = l.read(&cur)?;
            let edits = match artifacts::absorb(&mut l.repo, &or, o, &name, &bytes) {
                Ok(e) => e,
                Err(e) => {
                    why.insert(path, e.to_string().trim_start_matches("spec: ").to_string());
                    continue;
                }
            };
            // Taken back, the old chain must draw the file exactly as it
            // is now, or the change would be lost on the way.
            let back = l
                .repo
                .graph_edit(&or, edits.clone())
                .map_err(|e| e.to_string())?;
            let same = artifacts::redraw(&mut l.repo, o, back)
                .ok()
                .and_then(|(d, _)| d.artifacts().get(&name).map(|(_, i)| *i))
                == Some(cur);
            if !same {
                why.insert(
                    path,
                    "taken back, its chain would not draw it as it is".into(),
                );
                continue;
            }
            for (label, n) in edits {
                let mine = l
                    .repo
                    .graph_node(&root, &label)
                    .map_err(|e| e.to_string())?;
                let was = l.repo.graph_node(&or, &label).map_err(|e| e.to_string())?;
                if mine != was {
                    return Err(format!(
                        "{path} was changed by hand and this call changes {label} too; nothing changed"
                    ));
                }
                take.insert(label, n);
            }
            absorbed.insert(path);
        }
        if !take.is_empty() {
            root = l.repo.graph_edit(&root, take).map_err(|e| e.to_string())?;
        }
    }
    let drawn = match &old {
        Some(o) => artifacts::redraw(&mut l.repo, o, root),
        None => artifacts::draw(&mut l.repo, root),
    };
    let (new, work) = drawn.map_err(|e| format!("{graph}: {e}; nothing changed"))?;
    if !l.has_room(0) {
        return Err("the store is full (--max-store); nothing changed".into());
    }
    let keep = mode != HandEdits::Replace;
    let mut p = plan(l, graph, old.as_ref(), &new, how.guard, &absorbed, keep)?;
    p.absorbed = absorbed.into_iter().collect();
    if keep && !p.replaced.is_empty() {
        let list: Vec<String> = p
            .replaced
            .iter()
            .map(|path| match why.get(path) {
                Some(w) => format!("{path} ({w})"),
                None => path.clone(),
            })
            .collect();
        return Err(format!(
            "changed since the last draw, and this draw would replace: {}; nothing changed (overwrite: true replaces them)",
            list.join("; ")
        ));
    }
    let edits = std::mem::take(&mut p.edits);
    let n = edits.len();
    l.apply_edits(edits, &format!("{} {graph}", how.what))?;
    Ok(answer(graph, &work, &p, n, old_root.is_some()))
}

fn answer(graph: &str, w: &Work, p: &Plan, edits: usize, had: bool) -> String {
    let mut out = vec![format!(
        "{} {graph}: {} nodes, {} steps run, {} reused from earlier draws",
        if had { "redrew" } else { "drew" },
        w.nodes,
        w.ran,
        w.reused
    )];
    for (name, path) in &p.wrote {
        out.push(format!("wrote {path} ({name})"));
    }
    for path in &p.removed {
        out.push(format!("removed {path} (its artifact is gone)"));
    }
    if !p.absorbed.is_empty() {
        out.push(format!(
            "took changes made by hand into the chain: {}",
            p.absorbed.join(", ")
        ));
    }
    if !p.replaced.is_empty() {
        out.push(format!(
            "replaced changes made by hand since the last draw: {}",
            p.replaced.join(", ")
        ));
    }
    if !p.kept.is_empty() {
        out.push(format!(
            "kept changes made by hand (this draw does not change them): {}",
            p.kept.join(", ")
        ));
    }
    if !p.left.is_empty() {
        out.push(format!(
            "left as they are (changed since their artifact's last draw): {}",
            p.left.join(", ")
        ));
    }
    if p.same > 0 {
        out.push(format!("{} artifact(s) unchanged", p.same));
    }
    if edits == 0 {
        out.push("nothing changed".into());
    }
    out.join("\n")
}

/// `render`: lower the spec at `spec_path` (or take the graph at `graph`)
/// and draw it into the tree.
pub fn render(
    l: &mut Live,
    spec_path: Option<&str>,
    graph: &str,
    overwrite: bool,
) -> Result<String, String> {
    let graph = graph_path(graph)?;
    let old_root = graph_at(l, &graph)?;
    let mut guard = Vec::new();
    let root = match spec_path {
        Some(sp) => {
            let sp = live::norm(sp);
            let Some((Kind::File, id)) = l.stat(&sp)? else {
                return Err(format!("{sp}: no such file"));
            };
            let bytes = l.read(&id)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| format!("{sp}: not a text file"))?;
            let chain = Chain::parse(text).map_err(|e| format!("{sp}: {e}"))?;
            let mut r = WorkTree { work: l.work };
            let root =
                artifacts::lower(&mut l.repo, &chain, &mut r).map_err(|e| format!("{sp}: {e}"))?;
            guard.push(sp);
            root
        }
        None => old_root
            .ok_or_else(|| format!("{graph}: no chain graph there; give spec to make one"))?,
    };
    draw_and_place(
        l,
        &graph,
        old_root,
        root,
        Place {
            guard: &guard,
            what: "rendered".into(),
            overwrite,
            graph_edit: spec_path.is_none(),
        },
    )
}

fn role(label: &str) -> &'static str {
    [SRC, OP, WASM, JOIN, OUT]
        .into_iter()
        .find(|p| label.starts_with(p))
        .unwrap_or("?")
}

/// `render_nodes`: the chain graph at `graph` in the tree `tree`.
pub fn nodes(
    l: &mut Live,
    tree: Id,
    graph: &str,
    node: Option<&str>,
    prefix: Option<&str>,
) -> Result<String, String> {
    let graph = graph_path(graph)?;
    let root = match spec::at_path(&l.repo, tree, &graph) {
        Ok((Kind::Graph, id)) => id,
        _ => return Err(format!("{graph}: no chain graph there")),
    };
    let all = l.repo.graph_nodes(&root).map_err(|e| e.to_string())?;
    let keys: HashMap<[u8; 8], String> = all
        .iter()
        .map(|n| (node_key(&n.label), n.label.clone()))
        .collect();
    let inputs = |n: &Node| -> Vec<String> {
        let mut e: Vec<&Edge> = n.edges.iter().collect();
        e.sort_by(|a, b| a.label.cmp(&b.label));
        e.iter()
            .map(|e| {
                keys.get(&e.to)
                    .cloned()
                    .unwrap_or_else(|| "(missing)".into())
            })
            .collect()
    };
    let bytes = |repo: &Repo<FsStore>, n: &Node| -> Option<Vec<u8>> {
        match &n.target {
            Target::Content(Arg::Whole(id)) => repo.read_content(id).ok(),
            Target::Inline(b) => Some(b.clone()),
            _ => None,
        }
    };
    if let Some(label) = node {
        let Some(n) = all.iter().find(|n| n.label == label) else {
            return Err(format!("{label}: no such node in {graph}"));
        };
        let mut out = format!(
            "{label} ({})\ninputs: {}\n",
            role(label),
            inputs(n).join(", ")
        );
        match bytes(&l.repo, n) {
            Some(b) if role(label) == WASM => {
                out.push_str(&format!("a WASM module, {} bytes", b.len()))
            }
            Some(b) => out.push_str(&String::from_utf8_lossy(&b)),
            None => out.push_str("(no content: a join)"),
        }
        return Ok(out);
    }
    let mut out = vec![format!("{graph}: {} nodes", all.len())];
    for n in all
        .iter()
        .filter(|n| prefix.is_none_or(|p| n.label.starts_with(p)))
    {
        let what = match (role(&n.label), bytes(&l.repo, n)) {
            (r, Some(b)) if r == WASM => format!("module, {} bytes", b.len()),
            (r, Some(b)) if r == OUT => format!("to {}", String::from_utf8_lossy(&b)),
            (r, Some(b)) if r == OP => String::from_utf8_lossy(&b)
                .lines()
                .filter(|x| !x.starts_with("in="))
                .collect::<Vec<_>>()
                .join("; "),
            (_, Some(b)) => {
                let t = String::from_utf8_lossy(&b);
                let first: String = t.lines().next().unwrap_or("").chars().take(60).collect();
                format!("{} bytes: {first}", b.len())
            }
            (_, None) => "join".into(),
        };
        let ins = inputs(n);
        if ins.is_empty() {
            out.push(format!("{}  {what}", n.label));
        } else {
            out.push(format!("{} <- {}  {what}", n.label, ins.join(", ")));
        }
    }
    Ok(out.join("\n"))
}

/// What `render_edit` changes in one node.
pub struct NodeEdit {
    pub node: String,
    pub text: Option<String>,
    pub file: Option<String>,
    pub inputs: Option<String>,
    pub remove: bool,
    /// E583: replace hand edits whatever the mode.
    pub overwrite: bool,
}

/// `render_edit`: change, add or remove one node of the chain graph at
/// `graph`, and redraw.
pub fn edit(l: &mut Live, graph: &str, e: NodeEdit) -> Result<String, String> {
    let graph = graph_path(graph)?;
    let Some(old_root) = graph_at(l, &graph)? else {
        return Err(format!("{graph}: no chain graph there"));
    };
    let label = e.node.trim().to_string();
    if role(&label) == "?" || label.len() == role(&label).len() {
        return Err(format!(
            "{label}: a node's label starts with src/, op/, wasm/, join/ or out/"
        ));
    }
    let current = l
        .repo
        .graph_node(&old_root, &label)
        .map_err(|x| x.to_string())?;
    let mut edits = BTreeMap::new();
    if e.remove {
        if current.is_none() {
            return Err(format!("{label}: no such node in {graph}"));
        }
        if e.text.is_some() || e.file.is_some() || e.inputs.is_some() {
            return Err("remove takes no text, file or inputs".into());
        }
        edits.insert(label.clone(), None);
    } else {
        let target = match (e.text, e.file) {
            (Some(_), Some(_)) => return Err("give text or file, not both".into()),
            (Some(t), None) => {
                let t = if is_run(&label) {
                    one_line(&label, &t)?
                } else {
                    t
                };
                if !l.has_room(t.len()) {
                    return Err("the store is full (--max-store)".into());
                }
                let id = l
                    .repo
                    .put_content(t.as_bytes())
                    .map_err(|x| x.to_string())?
                    .id;
                Target::Content(Arg::Whole(id))
            }
            (None, Some(f)) => {
                let f = live::norm(&f);
                let Some((Kind::File, id)) = l.stat(&f)? else {
                    return Err(format!("{f}: no such file"));
                };
                Target::Content(Arg::Whole(id))
            }
            (None, None) => match &current {
                Some(n) => n.target.clone(),
                None => Target::None,
            },
        };
        let edges = match e.inputs {
            Some(s) => s
                .split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .enumerate()
                .map(|(i, to)| Edge {
                    to: node_key(to),
                    label: format!("in/{i:03}"),
                })
                .collect(),
            None => current
                .as_ref()
                .map(|n| n.edges.clone())
                .unwrap_or_default(),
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
    let root = l
        .repo
        .graph_edit(&old_root, edits)
        .map_err(|x| x.to_string())?;
    draw_and_place(
        l,
        &graph,
        Some(old_root),
        root,
        Place {
            guard: &[],
            what: format!("edited {label} in"),
            overwrite: e.overwrite,
            graph_edit: true,
        },
    )
}

/// E616: place the chain graph `root`, edited from `old_root` (the graph
/// at `graph` now) outside `render_edit` (the studio's batch edits): it is
/// drawn and its artifacts placed as `render_edit` places them, and
/// nothing changes if it does not draw.
pub fn place_edited(
    l: &mut Live,
    graph: &str,
    old_root: Id,
    root: Id,
    what: &str,
) -> Result<String, String> {
    let graph = graph_path(graph)?;
    draw_and_place(
        l,
        &graph,
        Some(old_root),
        root,
        Place {
            guard: &[],
            what: what.to_string(),
            overwrite: false,
            graph_edit: true,
        },
    )
}

/// E620: place the chain parts of a graph after an edit. Each part
/// (named by its folder, with the part as a graph of its own before and
/// after) is drawn and its pages planned as `place_edited` plans a whole
/// chain's, with no hand edits taken back into it; then the pages and the
/// whole graph `root` go in at `graph` in one change. Nothing changes if a
/// part does not draw, or two parts would write one file.
pub fn place_parts(
    l: &mut Live,
    graph: &str,
    root: Id,
    parts: Vec<(String, Option<Id>, Id)>,
    what: &str,
) -> Result<String, String> {
    let graph = graph_path(graph)?;
    let keep = l.render_hand_edits != HandEdits::Replace;
    let mut edits = Vec::new();
    let mut said = Vec::new();
    let mut replaced = Vec::new();
    let mut by: BTreeMap<String, String> = BTreeMap::new();
    for (part, old_root, new_root) in parts {
        let old = old_root.and_then(|r| artifacts::draw(&mut l.repo, r).ok().map(|(d, _)| d));
        let drawn = match &old {
            Some(o) => artifacts::redraw(&mut l.repo, o, new_root),
            None => artifacts::draw(&mut l.repo, new_root),
        };
        let (new, work) = drawn.map_err(|e| format!("{graph}, {part}: {e}; nothing changed"))?;
        let mut p = plan(l, &graph, old.as_ref(), &new, &[], &BTreeSet::new(), keep)?;
        let mut n = 0;
        for e in std::mem::take(&mut p.edits) {
            let path = match &e {
                Edit::PutGraph { .. } => continue,
                Edit::Put { path, .. } | Edit::Remove { path } => path.clone(),
                _ => String::new(),
            };
            if let Some(other) = by.insert(path.clone(), part.clone())
                && other != part
            {
                return Err(format!(
                    "{path} would be written by both {other} and {part}; nothing changed"
                ));
            }
            edits.push(e);
            n += 1;
        }
        replaced.extend(p.replaced.iter().cloned());
        said.push(answer(
            &format!("{graph}, {part}"),
            &work,
            &p,
            n,
            old.is_some(),
        ));
    }
    if keep && !replaced.is_empty() {
        return Err(format!(
            "changed since the last draw, and this draw would replace: {}; nothing changed",
            replaced.join("; ")
        ));
    }
    if !l.has_room(0) {
        return Err("the store is full (--max-store); nothing changed".into());
    }
    edits.push(Edit::PutGraph {
        path: graph.clone(),
        id: root,
    });
    l.apply_edits(edits, &format!("{what} {graph}"))?;
    Ok(said.join("\n"))
}

/// The text a chain node `label` keeps for `text`: a decomposed page's
/// line of words stays one line (see `one_line`), anything else as given.
pub fn fragment_text(label: &str, text: String) -> Result<String, String> {
    if is_run(label) {
        one_line(label, &text)
    } else {
        Ok(text)
    }
}

/// A decomposed artifact's line of words (`src/NAME_tNNNN`, E567): one
/// line, ending in a newline, so the skeleton's runs still line up.
fn is_run(label: &str) -> bool {
    label.strip_prefix(SRC).is_some_and(|rest| {
        rest.rsplit_once("_t")
            .is_some_and(|(_, n)| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// `text` as a line of words for the run `label`: its newline kept, one
/// line only.
fn one_line(label: &str, text: &str) -> Result<String, String> {
    let t = text.strip_suffix('\n').unwrap_or(text);
    if t.contains('\n') {
        return Err(format!(
            "{label}: a decomposed page's line of words is one line; edit each line's node, or the skeleton for its layout"
        ));
    }
    Ok(format!("{t}\n"))
}

/// `render_decompose`: the file at `path` as chain nodes named `name`,
/// added to the graph at `graph` (made if missing), its artifact at `to`
/// (default `path`).
pub fn decompose(
    l: &mut Live,
    path: &str,
    name: &str,
    graph: &str,
    to: Option<&str>,
    design: bool,
    overwrite: bool,
) -> Result<String, String> {
    let graph = graph_path(graph)?;
    let path = live::norm(path);
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(format!("{name}: a name is letters, digits, _ and -"));
    }
    let Some((Kind::File, id)) = l.stat(&path)? else {
        return Err(format!("{path}: no such file"));
    };
    let bytes = l.read(&id)?;
    let to = to.map(live::norm).unwrap_or_else(|| path.clone());
    let old_root = graph_at(l, &graph)?;
    let nodes = if design {
        // E568: the page's `<style>` blocks shared with the pages already in
        // the graph.
        let mut d = match old_root {
            Some(r) => artifacts::Design::of(&l.repo.graph_nodes(&r).map_err(|e| e.to_string())?),
            None => artifacts::Design::default(),
        };
        artifacts::decompose_shared(&mut l.repo, name, &to, &bytes, &mut d)
    } else {
        artifacts::decompose(&mut l.repo, name, &to, &bytes)
    }
    .map_err(|e| e.to_string())?;
    let root = match old_root {
        None => l.repo.put_graph(nodes).map_err(|e| e.to_string())?,
        Some(r) => {
            let mut edits = BTreeMap::new();
            for n in nodes {
                if l.repo
                    .graph_node(&r, &n.label)
                    .map_err(|e| e.to_string())?
                    .is_some()
                {
                    return Err(format!(
                        "{}: in {graph} already; decompose under another name",
                        n.label
                    ));
                }
                edits.insert(n.label.clone(), Some(n));
            }
            l.repo.graph_edit(&r, edits).map_err(|e| e.to_string())?
        }
    };
    draw_and_place(
        l,
        &graph,
        old_root,
        root,
        Place {
            guard: &[],
            what: format!("decomposed {path} into"),
            overwrite,
            graph_edit: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use crate::json::Json;
    use crate::mcp::Session;
    use ikam_kernel::Kind;

    const SALES: &str = "region,q1,q2\nnorth,4,5\nsouth,6,7\neast,3,2\n";
    const SUMMARY: &str = "# Quarter\n\nSales rose in the north.\n\nNotes for the team.\n";
    const PAGE: &str = "<main><h1>Report</h1>\n{{intro}}{{table}}<p>Total: {{total}}</p></main>\n";
    const CARD: &str = "<section><h2>{{name}}</h2><p>Q2: {{q2}}</p></section>\n";
    const SPEC: &str = r#"apiVersion: ikam/v1
kind: Render
metadata:
  name: quarter
spec:
  node:
    sales: {from: file:data/sales.csv}
    header: {from: file:data/sales.csv, select: header}
    north: {from: file:data/sales.csv, select: "row:north"}
    intro_md: {from: file:notes/summary.md, select: "block:2"}
    page_design: {from: file:design/page.html}
    card_design: {from: file:design/card.html}
    intro: {op: md-html, in: [intro_md]}
    table: {op: table-html, in: [sales]}
    total: {op: sum, with: {col: q2}, in: [sales]}
    north_q2: {op: field, with: {name: q2}, in: [header, north]}
    north_name: {op: field, with: {name: region}, in: [header, north]}
    page: {op: slots, in: [template=page_design, intro, table, total]}
    card: {op: slots, in: [template=card_design, name=north_name, q2=north_q2]}
  artifact:
    report: {node: page, to: out/report.html}
    north_card: {node: card, to: out/north.html}
"#;

    fn session(name: &str) -> (std::path::PathBuf, Session) {
        let dir = std::env::temp_dir().join(format!("ikam-render-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Session::open(dir.to_str().unwrap(), "main").unwrap();
        (dir, s)
    }

    fn call(s: &mut Session, name: &str, args: &[(&str, &str)]) -> Result<String, String> {
        let a = Json::Obj(
            args.iter()
                .map(|(k, v)| {
                    let v = match *v {
                        "true" => Json::Bool(true),
                        v => Json::Str(v.into()),
                    };
                    (k.to_string(), v)
                })
                .collect(),
        );
        s.call(name, &a)
    }

    fn file(s: &mut Session, path: &str) -> String {
        let (_, id) = s.live.stat(path).unwrap().unwrap();
        String::from_utf8(s.live.read(&id).unwrap().to_vec()).unwrap()
    }

    fn project(s: &mut Session) {
        for (p, c) in [
            ("data/sales.csv", SALES),
            ("notes/summary.md", SUMMARY),
            ("design/page.html", PAGE),
            ("design/card.html", CARD),
            ("render/quarter.yaml", SPEC),
        ] {
            call(s, "write", &[("path", p), ("content", c)]).unwrap();
        }
    }

    const G: (&str, &str) = ("graph", "render/quarter.graph");

    #[test]
    fn render_tools_are_off_until_asked_for() {
        let (dir, mut s) = session("off");
        project(&mut s);
        let e = call(&mut s, "render", &[("spec", "render/quarter.yaml"), G]).unwrap_err();
        assert!(e.contains("off"), "{e}");
        let listed = |s: &Session| {
            crate::mcp::tool_list_for(s.live.render_tools)
                .as_arr()
                .iter()
                .filter(|t| {
                    super::RENDER_TOOLS.contains(&t.get("name").and_then(Json::as_str).unwrap())
                })
                .count()
        };
        assert_eq!(listed(&s), 0);
        s.live.render_tools = true;
        assert_eq!(listed(&s), 4);
        assert!(s.live.stat("out/report.html").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_spec_renders_and_a_source_edit_redraws_only_what_reads_it() {
        let (dir, mut s) = session("spec");
        s.live.render_tools = true;
        project(&mut s);
        let a = call(&mut s, "render", &[("spec", "render/quarter.yaml"), G]).unwrap();
        assert!(a.contains("drew render/quarter.graph"), "{a}");
        assert!(a.contains("wrote out/report.html (report)"), "{a}");
        assert!(a.contains("wrote out/north.html (north_card)"), "{a}");
        assert!(a.contains("change(s) pending"), "{a}");
        let report = file(&mut s, "out/report.html");
        assert!(report.contains("Total: 14"), "{report}");
        assert!(report.contains("Sales rose in the north."), "{report}");
        assert_eq!(
            file(&mut s, "out/north.html"),
            "<section><h2>north</h2><p>Q2: 5</p></section>\n"
        );
        assert!(matches!(
            s.live.stat("render/quarter.graph").unwrap(),
            Some((Kind::Graph, _))
        ));
        // The same spec again: nothing to do.
        let a = call(&mut s, "render", &[("spec", "render/quarter.yaml"), G]).unwrap();
        assert!(
            a.contains("2 artifact(s) unchanged") && a.contains("nothing changed"),
            "{a}"
        );
        // South's q2 changes: the report's table and total move, the north
        // card does not.
        let sales = SALES.replace("south,6,7", "south,6,9");
        call(
            &mut s,
            "write",
            &[("path", "data/sales.csv"), ("content", &sales)],
        )
        .unwrap();
        let a = call(&mut s, "render", &[("spec", "render/quarter.yaml"), G]).unwrap();
        assert!(a.starts_with("redrew"), "{a}");
        assert!(
            a.contains("wrote out/report.html") && !a.contains("out/north.html"),
            "{a}"
        );
        assert!(a.contains("1 artifact(s) unchanged"), "{a}");
        assert!(file(&mut s, "out/report.html").contains("Total: 16"));
        // Drawn from the graph alone, it is as it was.
        let a = call(&mut s, "render", &[G]).unwrap();
        assert!(a.contains("nothing changed"), "{a}");
        // It commits like any edit.
        let c = call(&mut s, "commit", &[("message", "quarter drawn")]).unwrap();
        assert!(c.starts_with("committed"), "{c}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_chain_graph_is_edited_node_by_node_and_bad_edits_change_nothing() {
        let (dir, mut s) = session("edit");
        s.live.render_tools = true;
        project(&mut s);
        call(&mut s, "render", &[("spec", "render/quarter.yaml"), G]).unwrap();
        let listed = call(&mut s, "render_nodes", &[G]).unwrap();
        assert!(
            listed.starts_with("render/quarter.graph: 15 nodes"),
            "{listed}"
        );
        assert!(
            listed.contains("op/page <- src/page_design, op/intro, op/table, op/total"),
            "{listed}"
        );
        assert!(
            listed.contains("out/report <- op/page  to out/report.html"),
            "{listed}"
        );
        let one = call(&mut s, "render_nodes", &[G, ("node", "src/intro_md")]).unwrap();
        assert!(
            one.trim_end().ends_with("Sales rose in the north."),
            "{one}"
        );
        let srcs = call(&mut s, "render_nodes", &[G, ("prefix", "src/")]).unwrap();
        assert_eq!(srcs.lines().count(), 1 + 6, "{srcs}");
        // A fragment's words: the report changes, the card does not.
        let a = call(
            &mut s,
            "render_edit",
            &[
                G,
                ("node", "src/intro_md"),
                ("text", "Sales held in the south."),
            ],
        )
        .unwrap();
        assert!(
            a.contains("wrote out/report.html") && !a.contains("north.html"),
            "{a}"
        );
        assert!(file(&mut s, "out/report.html").contains("Sales held in the south."));
        // Rewired to a node that is not there, or into a cycle: refused,
        // and the tree is as it was.
        let before = s.live.work;
        let e = call(
            &mut s,
            "render_edit",
            &[
                G,
                ("node", "op/page"),
                ("inputs", "src/page_design, op/nope"),
            ],
        )
        .unwrap_err();
        assert!(e.contains("nothing changed"), "{e}");
        let e = call(
            &mut s,
            "render_edit",
            &[G, ("node", "op/intro"), ("inputs", "op/page")],
        )
        .unwrap_err();
        assert!(e.contains("nothing changed"), "{e}");
        assert!(call(&mut s, "render_edit", &[G, ("node", "page")]).is_err());
        assert_eq!(s.live.work, before);
        // A new node: a footer joined onto the card's design.
        call(
            &mut s,
            "render_edit",
            &[
                G,
                ("node", "src/footer"),
                ("text", "<footer>team</footer>\n"),
            ],
        )
        .unwrap();
        let a = call(
            &mut s,
            "render_edit",
            &[
                G,
                ("node", "join/card_page"),
                ("inputs", "op/card, src/footer"),
            ],
        )
        .unwrap();
        assert!(!a.contains("wrote"), "{a}");
        let a = call(
            &mut s,
            "render_edit",
            &[G, ("node", "out/north_card"), ("inputs", "join/card_page")],
        )
        .unwrap();
        assert!(a.contains("wrote out/north.html"), "{a}");
        assert!(file(&mut s, "out/north.html").ends_with("<footer>team</footer>\n"));
        // An artifact moved to a new path: the old file goes with it.
        let a = call(
            &mut s,
            "render_edit",
            &[
                G,
                ("node", "out/north_card"),
                ("text", "out/cards/north.html"),
            ],
        )
        .unwrap();
        assert!(a.contains("wrote out/cards/north.html"), "{a}");
        assert!(a.contains("removed out/north.html"), "{a}");
        // A hand edit is named when the next draw replaces it; a file
        // changed by hand after its artifact is gone is left.
        call(
            &mut s,
            "write",
            &[("path", "out/report.html"), ("content", "mine")],
        )
        .unwrap();
        let a = call(
            &mut s,
            "render_edit",
            &[G, ("node", "src/intro_md"), ("text", "Sales rose again.")],
        )
        .unwrap();
        assert!(
            a.contains("replaced changes made by hand since the last draw: out/report.html"),
            "{a}"
        );
        call(
            &mut s,
            "write",
            &[("path", "out/cards/north.html"), ("content", "kept")],
        )
        .unwrap();
        let a = call(
            &mut s,
            "render_edit",
            &[G, ("node", "out/north_card"), ("remove", "true")],
        )
        .unwrap();
        assert!(a.contains("left as they are"), "{a}");
        assert_eq!(file(&mut s, "out/cards/north.html"), "kept");
        // Removing a node another reads is refused.
        let e = call(
            &mut s,
            "render_edit",
            &[G, ("node", "op/total"), ("remove", "true")],
        )
        .unwrap_err();
        assert!(e.contains("gone") && e.contains("nothing changed"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn specs_cannot_overwrite_themselves_or_reach_outside_the_project() {
        let (dir, mut s) = session("guard");
        s.live.render_tools = true;
        project(&mut s);
        let onto_self = SPEC.replace("to: out/north.html", "to: render/bad.yaml");
        call(
            &mut s,
            "write",
            &[("path", "render/bad.yaml"), ("content", &onto_self)],
        )
        .unwrap();
        let e = call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).unwrap_err();
        assert!(e.contains("would overwrite"), "{e}");
        let onto_graph = SPEC.replace("to: out/north.html", "to: render/quarter.graph");
        call(
            &mut s,
            "write",
            &[("path", "render/bad.yaml"), ("content", &onto_graph)],
        )
        .unwrap();
        let e = call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).unwrap_err();
        assert!(e.contains("would overwrite"), "{e}");
        let into_folder = SPEC.replace("to: out/north.html", "to: data");
        call(
            &mut s,
            "write",
            &[("path", "render/bad.yaml"), ("content", &into_folder)],
        )
        .unwrap();
        let e = call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).unwrap_err();
        assert!(e.contains("is a folder"), "{e}");
        for r in [
            "local:/etc/hostname",
            "share:a/s/x",
            "url:https://example.com/x",
        ] {
            let spec = SPEC.replace("file:notes/summary.md", r);
            call(
                &mut s,
                "write",
                &[("path", "render/bad.yaml"), ("content", &spec)],
            )
            .unwrap();
            assert!(
                call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).is_err(),
                "{r}"
            );
        }
        let up = SPEC.replace("to: out/north.html", "to: ../north.html");
        call(
            &mut s,
            "write",
            &[("path", "render/bad.yaml"), ("content", &up)],
        )
        .unwrap();
        assert!(call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).is_err());
        assert!(s.live.stat("render/quarter.graph").unwrap().is_none());
        assert!(s.live.stat("out").unwrap().is_none());
        // Another file of the project at an artifact's path is replaced,
        // and the answer names it.
        let onto_notes = SPEC.replace("to: out/north.html", "to: notes/summary.md");
        call(
            &mut s,
            "write",
            &[("path", "render/bad.yaml"), ("content", &onto_notes)],
        )
        .unwrap();
        let a = call(&mut s, "render", &[("spec", "render/bad.yaml"), G]).unwrap();
        assert!(
            a.contains("replaced changes made by hand since the last draw: notes/summary.md"),
            "{a}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_decomposed_page_is_edited_by_its_words() {
        let (dir, mut s) = session("decompose");
        s.live.render_tools = true;
        let html = "<!doctype html>\n<html><body><h1>About us</h1>\n<p class=\"lead\">We make tables.</p>\n<p>Since 1990.</p></body></html>\n";
        call(
            &mut s,
            "write",
            &[("path", "site/about.html"), ("content", html)],
        )
        .unwrap();
        let sg = ("graph", "render/site.graph");
        let a = call(
            &mut s,
            "render_decompose",
            &[("path", "site/about.html"), ("name", "about"), sg],
        )
        .unwrap();
        assert!(a.contains("1 artifact(s) unchanged"), "{a}");
        assert_eq!(file(&mut s, "site/about.html"), html);
        let words = call(&mut s, "render_nodes", &[sg, ("prefix", "src/about_t")]).unwrap();
        let line = words
            .lines()
            .find(|l| l.contains("We make tables."))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        let a = call(
            &mut s,
            "render_edit",
            &[sg, ("node", &line), ("text", "We make tables and chairs.")],
        )
        .unwrap();
        assert!(a.contains("wrote site/about.html"), "{a}");
        assert_eq!(
            file(&mut s, "site/about.html"),
            html.replace("We make tables.", "We make tables and chairs.")
        );
        let e = call(
            &mut s,
            "render_edit",
            &[sg, ("node", &line), ("text", "two\nlines")],
        )
        .unwrap_err();
        assert!(e.contains("one line"), "{e}");
        // A second page goes into the same graph; a name taken is refused.
        call(
            &mut s,
            "write",
            &[
                ("path", "site/contact.html"),
                ("content", "<p>Write to us.</p>\n"),
            ],
        )
        .unwrap();
        assert!(
            call(
                &mut s,
                "render_decompose",
                &[("path", "site/contact.html"), ("name", "about"), sg],
            )
            .is_err()
        );
        assert!(
            call(
                &mut s,
                "render_decompose",
                &[("path", "site/contact.html"), ("name", "../x"), sg],
            )
            .is_err()
        );
        call(
            &mut s,
            "render_decompose",
            &[("path", "site/contact.html"), ("name", "contact"), sg],
        )
        .unwrap();
        let all = call(&mut s, "render_nodes", &[sg, ("prefix", "out/")]).unwrap();
        assert!(
            all.contains("out/about") && all.contains("out/contact"),
            "{all}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pages_share_their_design_and_a_check_node_lists_defects() {
        let (dir, mut s) = session("design");
        s.live.render_tools = true;
        let style = "<style>\nbody { color: #1a1a1a; background-color: #fdfdfd; }\n</style>";
        let page = |words: &str, extra: &str| {
            format!("<html><head>{style}</head><body><h1>{words}</h1>{extra}</body></html>\n")
        };
        let pages = [
            ("a", page("Alpha", "")),
            ("b", page("Beta", "<p style=\"color: #aaaaaa\">fine print</p>")),
            ("c", "<html><head><style>\nh1 { color: #333; }\n</style></head><body><h1>Gamma</h1></body></html>\n".to_string()),
        ];
        let sg = ("graph", "render/site.graph");
        for (name, html) in &pages {
            let path = format!("site/{name}.html");
            call(&mut s, "write", &[("path", &path), ("content", html)]).unwrap();
            let a = call(
                &mut s,
                "render_decompose",
                &[("path", &path), ("name", name), sg, ("design", "true")],
            )
            .unwrap();
            assert!(
                a.contains("artifact(s) unchanged") && !a.contains("wrote"),
                "{a}"
            );
            assert_eq!(file(&mut s, &path), *html);
        }
        let d = call(&mut s, "render_nodes", &[sg, ("prefix", "src/design_")]).unwrap();
        assert_eq!(d.lines().skip(1).count(), 2, "{d}");
        // One edit to the shared design: the two pages that use it.
        let a = call(
            &mut s,
            "render_edit",
            &[
                sg,
                ("node", "src/design_0"),
                ("text", &style.replace("#1a1a1a", "#202830")),
            ],
        )
        .unwrap();
        assert!(
            a.contains("wrote site/a.html")
                && a.contains("wrote site/b.html")
                && !a.contains("site/c.html"),
            "{a}"
        );
        assert_eq!(
            file(&mut s, "site/b.html"),
            pages[1].1.replace("#1a1a1a", "#202830")
        );
        // A palette and a check node for page b, drawn to checks/b.txt.
        for (node, text, inputs) in [
            ("src/palette", "ink #1a1a1a\npaper #fdfdfd\n", ""),
            ("op/b_check", "design-check\n", "src/palette,op/b_compose"),
            ("out/b_check", "checks/b.txt", "op/b_check"),
        ] {
            let mut args = vec![sg, ("node", node), ("text", text)];
            if !inputs.is_empty() {
                args.push(("inputs", inputs));
            }
            call(&mut s, "render_edit", &args).unwrap();
        }
        assert_eq!(
            file(&mut s, "checks/b.txt"),
            "3 defects\noff-system #202830 (1 use)\noff-system #aaaaaa (1 use)\ncontrast 2.28 < 4.50: [style] (#aaaaaa on #fdfdfd)\n"
        );
        // The palette takes the new ink: only the check is redrawn.
        let a = call(
            &mut s,
            "render_edit",
            &[
                sg,
                ("node", "src/palette"),
                ("text", "ink #202830\npaper #fdfdfd\nquiet #aaaaaa\n"),
            ],
        )
        .unwrap();
        assert!(
            a.contains("wrote checks/b.txt") && !a.contains("site/"),
            "{a}"
        );
        assert!(file(&mut s, "checks/b.txt").starts_with("1 defect\ncontrast 2.28"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hand_edits_are_replaced_kept_or_taken_into_the_chain() {
        use crate::render::HandEdits;
        let (dir, mut s) = session("hand");
        s.live.render_tools = true;
        let style = "<style>\nbody { color: #1a1a1a; }\n</style>";
        let page = |words: &str| {
            format!(
                "<html><head>{style}</head><body>\n<h1>{words}</h1>\n<p>More words.</p>\n</body></html>\n"
            )
        };
        let sg = ("graph", "render/site.graph");
        for name in ["a", "b"] {
            let path = format!("site/{name}.html");
            let html = page(&name.to_uppercase());
            call(&mut s, "write", &[("path", &path), ("content", &html)]).unwrap();
            call(
                &mut s,
                "render_decompose",
                &[("path", &path), ("name", name), sg, ("design", "true")],
            )
            .unwrap();
        }
        let runs = call(&mut s, "render_nodes", &[sg, ("prefix", "src/b_t")]).unwrap();
        let b_run = runs
            .lines()
            .nth(1)
            .unwrap()
            .split("  ")
            .next()
            .unwrap()
            .to_string();
        let ink = |s: &mut Session, from: &str, to: &str| {
            let css = style.replace("#1a1a1a", from);
            call(
                s,
                "render_edit",
                &[
                    sg,
                    ("node", "src/design_0"),
                    ("text", &css.replace(from, to)),
                ],
            )
        };
        let hand = |s: &mut Session, from: &str, to: &str| {
            let now = file(s, "site/a.html");
            assert!(now.contains(from), "{now}");
            call(
                s,
                "write",
                &[("path", "site/a.html"), ("content", &now.replace(from, to))],
            )
            .unwrap();
        };
        // Replace (the default, E569): the hand edit is replaced and named.
        hand(&mut s, "<h1>A</h1>", "<h1>A, by hand</h1>");
        let a = ink(&mut s, "#1a1a1a", "#202020").unwrap();
        assert!(
            a.contains("replaced changes made by hand since the last draw: site/a.html"),
            "{a}"
        );
        assert!(!file(&mut s, "site/a.html").contains("by hand"));
        // Keep: an edit that does not change page a leaves its hand edit;
        // one that does is refused and nothing changes, unless it says
        // overwrite.
        s.live.render_hand_edits = HandEdits::Keep;
        hand(&mut s, "<h1>A</h1>", "<h1>A, by hand</h1>");
        let a = call(
            &mut s,
            "render_edit",
            &[sg, ("node", &b_run), ("text", "B, edited")],
        )
        .unwrap();
        assert!(
            a.contains("wrote site/b.html")
                && a.contains(
                    "kept changes made by hand (this draw does not change them): site/a.html"
                ),
            "{a}"
        );
        assert!(file(&mut s, "site/a.html").contains("A, by hand"));
        let b_before = file(&mut s, "site/b.html");
        let e = ink(&mut s, "#202020", "#303030").unwrap_err();
        assert!(
            e.contains("this draw would replace: site/a.html") && e.contains("nothing changed"),
            "{e}"
        );
        assert_eq!(file(&mut s, "site/b.html"), b_before);
        assert!(file(&mut s, "site/a.html").contains("A, by hand"));
        let css = style.replace("#1a1a1a", "#303030");
        let a = call(
            &mut s,
            "render_edit",
            &[
                sg,
                ("node", "src/design_0"),
                ("text", &css),
                ("overwrite", "true"),
            ],
        )
        .unwrap();
        assert!(a.contains("replaced changes made by hand"), "{a}");
        assert!(!file(&mut s, "site/a.html").contains("by hand"));
        // Absorb: the hand edit goes into page a's fragments first, so the
        // design edit draws over it.
        s.live.render_hand_edits = HandEdits::Absorb;
        hand(
            &mut s,
            "<p>More words.</p>",
            "<p class=\"lede\">More words, by hand.</p>",
        );
        let a = ink(&mut s, "#303030", "#404040").unwrap();
        assert!(
            a.contains("took changes made by hand into the chain: site/a.html")
                && !a.contains("replaced"),
            "{a}"
        );
        let now = file(&mut s, "site/a.html");
        assert_eq!(
            now,
            page("A").replace("#1a1a1a", "#404040").replace(
                "<p>More words.</p>",
                "<p class=\"lede\">More words, by hand.</p>"
            )
        );
        let words = call(&mut s, "render_nodes", &[sg, ("prefix", "src/a_t")]).unwrap();
        assert!(words.contains("More words, by hand."), "{words}");
        // The same fragment changed by hand and by the call: refused.
        hand(&mut s, "<h1>A</h1>", "<h1>A, by hand</h1>");
        let runs = call(&mut s, "render_nodes", &[sg, ("prefix", "src/a_t")]).unwrap();
        let a_run = runs
            .lines()
            .nth(1)
            .unwrap()
            .split("  ")
            .next()
            .unwrap()
            .to_string();
        let e = call(
            &mut s,
            "render_edit",
            &[sg, ("node", &a_run), ("text", "A, by call")],
        )
        .unwrap_err();
        assert!(
            e.contains("site/a.html was changed by hand and this call changes")
                && e.contains("nothing changed"),
            "{e}"
        );
        assert!(file(&mut s, "site/a.html").contains("A, by hand"));
        call(
            &mut s,
            "render_edit",
            &[sg, ("node", &b_run), ("text", "B, again")],
        )
        .unwrap();
        // A change to the shared stylesheet by hand cannot go back into one
        // page: kept while no edit draws page a, refused when one does.
        hand(&mut s, "#404040", "#505050");
        let a = call(
            &mut s,
            "render_edit",
            &[sg, ("node", &b_run), ("text", "B, third")],
        )
        .unwrap();
        assert!(a.contains("kept changes made by hand"), "{a}");
        let e = ink(&mut s, "#404040", "#606060").unwrap_err();
        assert!(
            e.contains(
                "site/a.html (a: its stylesheet was changed, and src/design_0 may be shared"
            ),
            "{e}"
        );
        assert!(file(&mut s, "site/a.html").contains("#505050"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_spec_drawn_chain_keeps_hand_edits_but_does_not_take_them_in() {
        use crate::render::HandEdits;
        let (dir, mut s) = session("hand-spec");
        s.live.render_tools = true;
        s.live.render_hand_edits = HandEdits::Absorb;
        project(&mut s);
        let spec = [
            ("spec", "render/quarter.yaml"),
            ("graph", "render/quarter.graph"),
        ];
        call(&mut s, "render", &spec).unwrap();
        let report = file(&mut s, "out/report.html");
        call(
            &mut s,
            "write",
            &[
                ("path", "out/report.html"),
                ("content", &report.replace("Report", "Report, by hand")),
            ],
        )
        .unwrap();
        call(
            &mut s,
            "write",
            &[
                ("path", "data/sales.csv"),
                ("content", &SALES.replace("east,3,2", "east,3,9")),
            ],
        )
        .unwrap();
        let e = call(&mut s, "render", &spec).unwrap_err();
        assert!(
            e.contains("out/report.html (the chain is drawn from a spec; edit its sources)"),
            "{e}"
        );
        assert!(file(&mut s, "out/report.html").contains("by hand"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
