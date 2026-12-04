//! Config kept in the graph it configures (E711).
//!
//! Settings that ikam reads (a search build, a backup, a server's limits)
//! can live as nodes of a graph instead of as files beside it, the way a
//! Kubernetes object lives in the cluster's own store and `/etc` lives in
//! the file system it configures. Each object is a node labelled
//! `config/<kind>/<name>` whose payload is the object's text, a build spec
//! (`spec.rs`), so a change to the config is a change to the graph: it is
//! versioned, branched, diffed and merged like any other change.
//!
//! - **Kinds.** A [`Kind`] names the spec kind its objects are and the
//!   keys they may set. [`check`] parses an object and locks it against
//!   those keys, reading from the store. [`put`] checks before it writes,
//!   and [`get`] checks again when it reads, so a node written some other
//!   way configures nothing until it passes.
//! - **Layers.** A reader reads through a list of graph roots, the shipped
//!   defaults first and the project's own last. The last layer that holds
//!   a label decides: an object there replaces the one below (as a file in
//!   `/etc` replaces one in `/usr/lib`), a node there with no payload
//!   ([`off`]) turns it off, and a layer without the label lets the layer
//!   below show through.
//! - **Uses.** An object may start from a Template object read through the
//!   same layers: `use: template:config/template/<name>`. Its node keeps a
//!   `use` edge to the template's label, and its lock names the template's
//!   content as any `use` does.
//! - **Identity.** An object's lock is the lock of its text read from the
//!   store. It has the same id as the same settings locked from a file
//!   once the file's `local:` references name stored content, which
//!   [`import`] does when it reads a file into a node.
//! - **History.** [`commit`] keeps a config graph on a branch (`config` by
//!   default) as a commit whose tree holds it. [`diff`] lists the objects
//!   two graphs differ in, and [`merge`] merges one branch into another by
//!   object, refusing an object changed differently on both sides.
//! - **Locks (E712).** A commit also keeps every object of its graph
//!   checked and locked, as one text ([`compile`]), so a reader reads its
//!   settings with [`locks`]: the ref, the commit, its tree and that text,
//!   each stored as it is and checked against its id. It reads no graph,
//!   so it does not scan the store as a first read of a graph does. The
//!   text names the kinds and keys it was locked under; a commit written
//!   under others, or without it, is read from the graph as before.
//!
//! Nothing here runs unless a caller asks, and a graph with no `config/`
//! part reads as before. The `ikam` binary asks by default: its readers
//! read a shipped `default` object of their kind with the store's `config`
//! branch over it (see its `configcmd`).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use crate::spec::{self, Key, Loc, Lock, Origin, Ref, RefKind, Resolve, Spec, SpecKind, Value};
use crate::{
    Arg, Commit, Edge, Error, Id, Kind as Stored, Node, Object, Repo, Store, Target, TreeEntry,
    node_key,
};

/// Every config label starts with this.
pub const PREFIX: &str = "config/";
/// The branch a store keeps its own config graph on.
pub const BRANCH: &str = "config";
/// The entry of a config commit's tree that holds the graph.
pub const ENTRY: &str = "graph";
/// The entry of a config commit's tree that holds its objects' locks.
pub const LOCKS: &str = "locks";
/// How a commit's locks start; the id of the kinds they were locked
/// under follows.
const LOCKS_HEADER: &str = "ikam config locks v1";
/// Objects up to this many bytes are kept in their node, compressed with
/// their neighbours; longer ones are contents of their own.
pub const INLINE_MAX: usize = 4096;
/// The edge from an object to a template it uses.
pub const USE_EDGE: &str = "use";

/// What a kind of config object is: the label part that names it, the
/// spec kind its objects are and the keys they may set.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub name: &'static str,
    pub spec: SpecKind,
    pub keys: &'static [Key],
}

/// Templates other objects start from (`use:`). A template is checked as
/// a template only; the object that uses it is locked with its own keys.
pub const TEMPLATE: Kind = Kind {
    name: "template",
    spec: SpecKind::Template,
    keys: &[],
};

/// One object as read through the layers.
#[derive(Clone, Debug)]
pub struct Config {
    pub label: String,
    /// The object's text as kept in its node.
    pub text: String,
    /// Its lock; none for a template, which is only used.
    pub lock: Option<Lock>,
    /// The labels of the templates it uses.
    pub uses: Vec<String>,
    /// The layer it was read from (an index into the layers given).
    pub layer: usize,
}

/// `config/<kind>/<name>`. Kind and name are letters, digits, `.`, `_`
/// and `-`, and start with neither `.` nor `-`.
pub fn label(kind: &str, name: &str) -> Result<String, Error> {
    for part in [kind, name] {
        let ok = !part.is_empty()
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !ok {
            return Err(Error::InvalidName(format!(
                "config name {part:?}: letters, digits, '.', '_' and '-' only"
            )));
        }
    }
    Ok(format!("{PREFIX}{kind}/{name}"))
}

/// A label's kind and name, if it is a config label.
pub fn parts(label: &str) -> Option<(&str, &str)> {
    label.strip_prefix(PREFIX)?.split_once('/')
}

/// An empty graph, to start a layer from.
pub fn empty<S: Store>(repo: &mut Repo<S>) -> Result<Id, Error> {
    repo.put_graph(Vec::new())
}

/// Resolves `template:config/...` uses through the layers, and every
/// other reference as [`spec::Local`] does.
struct Layered<'a> {
    layers: &'a [Id],
    uses: Vec<String>,
}

impl<S: Store> Resolve<S> for Layered<'_> {
    fn resolve(
        &mut self,
        repo: &mut Repo<S>,
        r: &Ref,
        from: &Origin,
    ) -> Result<(Stored, Id), Error> {
        if let (RefKind::Template, Loc::Path { path, rev: None }) = (&r.kind, &r.loc)
            && path.starts_with(PREFIX)
        {
            return match find(repo, self.layers, path)? {
                Some((_, Some(text))) => {
                    self.uses.push(path.clone());
                    Ok((Stored::File, repo.put_content(text.as_bytes())?.id))
                }
                _ => Err(Error::Spec(format!("use {r}: no such config object"))),
            };
        }
        spec::Local.resolve(repo, r, from)
    }
}

/// The text kept at `label` in the last layer that holds it, with that
/// layer's index; `Some((i, None))` when that layer turned it off.
pub fn find<S: Store>(
    repo: &Repo<S>,
    layers: &[Id],
    label: &str,
) -> Result<Option<(usize, Option<String>)>, Error> {
    for (i, root) in layers.iter().enumerate().rev() {
        if let Some(node) = repo.graph_node(root, label)? {
            return Ok(Some((i, payload(repo, &node)?)));
        }
    }
    Ok(None)
}

fn payload<S: Store>(repo: &Repo<S>, node: &Node) -> Result<Option<String>, Error> {
    let bytes = match &node.target {
        Target::None => return Ok(None),
        Target::Inline(b) => b.clone(),
        Target::Content(Arg::Whole(id)) => repo.read_content(id)?,
        _ => {
            return Err(Error::Spec(format!(
                "{}: a config node holds its text",
                node.label
            )));
        }
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| Error::Spec(format!("{}: not text", node.label)))
}

/// Check `text` as an object of `kind` read through `layers`: its spec
/// kind, and for any kind but a template its lock against the kind's keys
/// (unknown keys and values of the wrong type are refused). Returns the
/// lock and the labels of the templates it uses.
pub fn check<S: Store>(
    repo: &mut Repo<S>,
    layers: &[Id],
    kind: &Kind,
    text: &str,
) -> Result<(Option<Lock>, Vec<String>), Error> {
    let parsed = Spec::parse(text)?;
    if parsed.kind != kind.spec {
        return Err(Error::Spec(format!(
            "a {} object is kind: {}, not {}",
            kind.name,
            kind.spec.name(),
            parsed.kind.name()
        )));
    }
    if kind.spec == SpecKind::Template {
        let uses = parsed
            .uses
            .iter()
            .filter_map(|u| match &u.loc {
                Loc::Path { path, rev: None } if path.starts_with(PREFIX) => Some(path.clone()),
                _ => None,
            })
            .collect();
        return Ok((None, uses));
    }
    let mut r = Layered {
        layers,
        uses: Vec::new(),
    };
    let lock = spec::lock(repo, text, Origin::Store, kind.keys, &mut r)?;
    Ok((Some(lock), r.uses))
}

/// The object `config/<kind>/<name>` read through `layers` and checked;
/// none when no layer holds it or the last that does turned it off.
pub fn get<S: Store>(
    repo: &mut Repo<S>,
    layers: &[Id],
    kind: &Kind,
    name: &str,
) -> Result<Option<Config>, Error> {
    let label = label(kind.name, name)?;
    let Some((layer, Some(text))) = find(repo, layers, &label)? else {
        return Ok(None);
    };
    let (lock, uses) =
        check(repo, layers, kind, &text).map_err(|e| Error::Spec(format!("{label}: {e}")))?;
    Ok(Some(Config {
        label,
        text,
        lock,
        uses,
        layer,
    }))
}

/// Check `text` as `config/<kind>/<name>` read through `layers`, then
/// write it into the last layer; returns that layer's new root. The node
/// keeps a `use` edge to each template it uses.
pub fn put<S: Store>(
    repo: &mut Repo<S>,
    layers: &[Id],
    kind: &Kind,
    name: &str,
    text: &str,
) -> Result<Id, Error> {
    let label = label(kind.name, name)?;
    let top = *layers
        .last()
        .ok_or_else(|| Error::Spec("put: no layer to write".into()))?;
    let (_, uses) =
        check(repo, layers, kind, text).map_err(|e| Error::Spec(format!("{label}: {e}")))?;
    let target = repo.put_payload(text.as_bytes(), INLINE_MAX)?;
    let edges = uses
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|u| Edge {
            to: node_key(u),
            label: USE_EDGE.into(),
        })
        .collect();
    let node = Node {
        label: label.clone(),
        target,
        edges,
    };
    repo.graph_edit(&top, BTreeMap::from([(label, Some(node))]))
}

/// Turn `config/<kind>/<name>` off in the graph at `root`: a node with no
/// payload, so the layers under it are not read for it.
pub fn off<S: Store>(repo: &mut Repo<S>, root: &Id, kind: &str, name: &str) -> Result<Id, Error> {
    let label = label(kind, name)?;
    let node = Node {
        label: label.clone(),
        target: Target::None,
        edges: Vec::new(),
    };
    repo.graph_edit(root, BTreeMap::from([(label, Some(node))]))
}

/// Remove `config/<kind>/<name>` from the graph at `root`, so the layers
/// under it show through again.
pub fn remove<S: Store>(
    repo: &mut Repo<S>,
    root: &Id,
    kind: &str,
    name: &str,
) -> Result<Id, Error> {
    let label = label(kind, name)?;
    repo.graph_edit(root, BTreeMap::from([(label, None)]))
}

/// The names of `kind`'s objects read through `layers`, each with the
/// layer that decides it; objects turned off are left out.
pub fn names<S: Store>(
    repo: &Repo<S>,
    layers: &[Id],
    kind: &str,
) -> Result<BTreeMap<String, usize>, Error> {
    let prefix = format!("{PREFIX}{kind}/");
    let mut seen: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    for (i, root) in layers.iter().enumerate() {
        for n in repo.graph_prefix(root, &prefix)? {
            let name = n.label[prefix.len()..].to_string();
            seen.insert(name, (i, n.target != Target::None));
        }
    }
    Ok(seen
        .into_iter()
        .filter(|(_, (_, on))| *on)
        .map(|(name, (i, _))| (name, i))
        .collect())
}

/// Every config label read through `layers` that fails its check, with
/// why: a kind not in `kinds`, a node that holds no text, or an object
/// its kind refuses.
pub fn verify<S: Store>(
    repo: &mut Repo<S>,
    layers: &[Id],
    kinds: &[Kind],
) -> Result<Vec<(String, String)>, Error> {
    let mut labels = BTreeSet::new();
    for root in layers {
        for n in repo.graph_prefix(root, PREFIX)? {
            labels.insert(n.label);
        }
    }
    let mut bad = Vec::new();
    for label in labels {
        let Some((kind, name)) = parts(&label) else {
            bad.push((label, "not config/<kind>/<name>".into()));
            continue;
        };
        let Some(k) = kinds.iter().find(|k| k.name == kind) else {
            bad.push((label.clone(), format!("no config kind {kind}")));
            continue;
        };
        let name = name.to_string();
        if let Err(e) = get(repo, layers, k, &name) {
            bad.push((label, e.to_string()));
        }
    }
    Ok(bad)
}

/// Read the spec file at `path` into `config/<kind>/<name>` of the last
/// layer, its `local:` references first stored and named by content id
/// (`id:<hex>`), so the node needs no file beside it. The file is left as
/// it is. Returns the layer's new root.
pub fn import<S: Store>(
    repo: &mut Repo<S>,
    layers: &[Id],
    kind: &Kind,
    name: &str,
    path: &Path,
) -> Result<Id, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Spec(format!("{}: {e}", path.display())))?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let text = store_locals(repo, &text, &Origin::Disk(dir))?;
    put(repo, layers, kind, name, &text)
}

/// `text` with each `local:<path>` reference stored from `from` and named
/// `id:<hex>` instead.
pub fn store_locals<S: Store>(
    repo: &mut Repo<S>,
    text: &str,
    from: &Origin,
) -> Result<String, Error> {
    let parsed = Spec::parse(text)?;
    let mut refs: Vec<&Ref> = parsed.uses.iter().collect();
    for v in parsed.entries.values() {
        match v {
            Value::Ref(r) => refs.push(r),
            Value::List(vs) => refs.extend(vs.iter().filter_map(|v| match v {
                Value::Ref(r) => Some(r),
                _ => None,
            })),
            _ => {}
        }
    }
    let mut ids: BTreeMap<String, Id> = BTreeMap::new();
    for r in refs {
        if let Loc::Local(p) = &r.loc
            && !ids.contains_key(p)
        {
            let (_, id) = spec::Local.resolve(repo, r, from)?;
            ids.insert(p.clone(), id);
        }
    }
    // Longest paths first, and only whole references: `local:a` never
    // rewrites part of `local:a.txt`.
    let mut ids: Vec<(String, Id)> = ids.into_iter().collect();
    ids.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    let mut out = text.to_string();
    for (p, id) in ids {
        let from = format!("local:{p}");
        let to = format!("id:{id}");
        let mut next = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(i) = rest.find(&from) {
            let after = &rest[i + from.len()..];
            let whole = after
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || ",]}\"'#".contains(c));
            next.push_str(&rest[..i]);
            next.push_str(if whole { &to } else { &from });
            rest = after;
        }
        next.push_str(rest);
        out = next;
    }
    Ok(out)
}

/// A layer of shipped objects, each checked through the layers below it
/// (`below`) and the layer as built so far.
pub fn layer<S: Store>(
    repo: &mut Repo<S>,
    below: &[Id],
    objects: &[(Kind, &str, &str)],
) -> Result<Id, Error> {
    let mut layers = below.to_vec();
    layers.push(empty(repo)?);
    for (kind, name, text) in objects {
        let root = put(repo, &layers, kind, name, text)?;
        *layers.last_mut().unwrap() = root;
    }
    Ok(*layers.last().unwrap())
}

/// The config graph at the head of `branch`; none without the branch.
pub fn head<S: Store>(repo: &Repo<S>, branch: &str) -> Result<Option<Id>, Error> {
    let Some(commit) = repo.store.get_ref(branch)? else {
        return Ok(None);
    };
    graph_of(repo, &commit).map(Some)
}

fn graph_of<S: Store>(repo: &Repo<S>, commit: &Id) -> Result<Id, Error> {
    let Object::Commit(c) = repo.get(commit)? else {
        return Err(Error::WrongKind(*commit));
    };
    let Object::Tree(entries) = repo.get(&c.tree)? else {
        return Err(Error::WrongKind(c.tree));
    };
    entries
        .into_iter()
        .find(|e| e.name == ENTRY && e.kind == Stored::Graph)
        .map(|e| e.id)
        .ok_or_else(|| Error::Spec(format!("{commit}: no config graph in its tree")))
}

/// The tree of a config commit: the graph, and its objects' locks when
/// every one passes. Written as it is (`put_plain`), as is the commit,
/// so [`locks`] reads them from the store alone.
fn tree_of<S: Store>(repo: &mut Repo<S>, root: Id, kinds: &[Kind]) -> Result<Id, Error> {
    let mut entries = vec![TreeEntry {
        name: ENTRY.into(),
        kind: Stored::Graph,
        id: root,
    }];
    if let Some(text) = compile(repo, &root, kinds)? {
        entries.push(TreeEntry {
            name: LOCKS.into(),
            kind: Stored::File,
            id: repo.put_plain(&Object::Blob(text.into_bytes()))?,
        });
    }
    repo.put_plain(&Object::tree(entries)?)
}

/// Commit the config graph `root` on `branch`, with its objects locked
/// under `kinds`.
pub fn commit<S: Store>(
    repo: &mut Repo<S>,
    branch: &str,
    root: Id,
    kinds: &[Kind],
    message: &str,
) -> Result<Id, Error> {
    let tree = tree_of(repo, root, kinds)?;
    let parent = repo.store.get_ref(branch)?;
    let id = repo.put_plain(&Object::Commit(Commit {
        tree,
        parents: parent.into_iter().collect(),
        message: message.into(),
    }))?;
    repo.store.set_ref(branch, parent, id)?;
    Ok(id)
}

/// What `kinds` lock against: their names, spec kinds and keys, and how a
/// lock starts. Locks compiled under other kinds are not read.
fn schema(kinds: &[Kind]) -> Id {
    // Written piece by piece, not through `format!` and `Debug`: a reader
    // computes it on every start, and formatting was most of a read (E713).
    fn ty(t: &spec::Ty, s: &mut String) {
        use spec::Ty;
        match t {
            Ty::Bool => s.push_str("bool"),
            Ty::Int => s.push_str("int"),
            Ty::Float => s.push_str("float"),
            Ty::Str => s.push_str("str"),
            Ty::AnyRef => s.push_str("ref"),
            Ty::Loader => s.push_str("loader"),
            Ty::Ref(k) => {
                s.push_str("ref:");
                s.push_str(k.name());
            }
            Ty::Word(words) => {
                s.push_str("word");
                for w in *words {
                    s.push(':');
                    s.push_str(w);
                }
            }
            Ty::List(t) => {
                s.push_str("list:");
                ty(t, s);
            }
        }
    }
    let mut s = String::with_capacity(4096);
    s.push_str(spec::HEADER);
    for k in kinds {
        for part in [k.name, " ", k.spec.name(), "\n"] {
            s.push_str(part);
        }
        for key in k.keys {
            s.push_str("  ");
            s.push_str(key.name);
            s.push(' ');
            ty(&key.ty, &mut s);
            s.push(' ');
            s.push_str(key.default);
            s.push('\n');
        }
    }
    Id::of_content(s.as_bytes())
}

/// Every object of the config graph at `root` checked through it alone
/// and locked under `kinds`, as the text a commit keeps beside it: a
/// header naming `kinds`, then `<label> <length>`, a line, and the lock's
/// text for each object, or `<label> off`. Templates are used, not read,
/// so they are left out. None if any label is refused (not
/// `config/<kind>/<name>`, a kind not in `kinds`, or an object its kind
/// refuses): readers then read the graph, and see why.
pub fn compile<S: Store>(
    repo: &mut Repo<S>,
    root: &Id,
    kinds: &[Kind],
) -> Result<Option<String>, Error> {
    let mut out = format!("{LOCKS_HEADER} {}\n", schema(kinds));
    for n in repo.graph_prefix(root, PREFIX)? {
        let Some((kind, name)) = parts(&n.label) else {
            return Ok(None);
        };
        let Some(k) = kinds.iter().find(|k| k.name == kind) else {
            return Ok(None);
        };
        if k.spec == SpecKind::Template {
            continue;
        }
        if n.target == Target::None {
            out.push_str(&format!("{} off\n", n.label));
            continue;
        }
        let Ok(Some(Config {
            lock: Some(lock), ..
        })) = get(repo, &[*root], k, name)
        else {
            return Ok(None);
        };
        out.push_str(&format!("{} {}\n{}\n", n.label, lock.text.len(), lock.text));
    }
    Ok(Some(out))
}

/// A config commit's locks, by label ([`compile`]): their text as read,
/// and where each object's label and lock are in it. Nothing is copied or
/// sorted, since a reader takes one or two of them (E713). Equal when
/// they hold the same locks in the same order, wherever their text was
/// read from.
#[derive(Clone, Debug)]
pub struct Locks {
    text: String,
    at: Vec<(Range<usize>, Option<Range<usize>>)>,
}

impl Locks {
    /// Locks from their text ([`compile`]); none unless compiled under
    /// `kinds`.
    pub fn parse(text: &str, kinds: &[Kind]) -> Option<Locks> {
        Locks::from_text(text.to_string(), 0, kinds)
    }

    /// As [`Locks::parse`], of `text` from `start` on, kept as it is.
    fn from_text(text: String, start: usize, kinds: &[Kind]) -> Option<Locks> {
        let body = text.get(start..)?;
        let (head, mut rest) = body.split_once('\n')?;
        let named: Id = head
            .strip_prefix(LOCKS_HEADER)?
            .strip_prefix(' ')?
            .parse()
            .ok()?;
        if named != schema(kinds) {
            return None;
        }
        let mut at = Vec::new();
        while !rest.is_empty() {
            let from = text.len() - rest.len();
            let (line, after) = rest.split_once('\n')?;
            let (label, n) = line.rsplit_once(' ')?;
            let label = from..from + label.len();
            if n == "off" {
                at.push((label, None));
                rest = after;
                continue;
            }
            let n: usize = n.parse().ok()?;
            let lock = text.len() - after.len();
            after.get(..n)?;
            at.push((label, Some(lock..lock + n)));
            rest = after.get(n..)?.strip_prefix('\n')?;
        }
        Some(Locks { text, at })
    }

    /// Each object's label and lock text, or none where it is off.
    fn entries(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.at
            .iter()
            .map(|(l, t)| (&self.text[l.clone()], t.clone().map(|t| &self.text[t])))
    }

    /// The lock text of the object at `label`: `Some(None)` when the
    /// graph turned it off, none when the graph does not hold it.
    pub fn get(&self, label: &str) -> Option<Option<&str>> {
        self.entries().find(|(l, _)| *l == label).map(|(_, t)| t)
    }

    /// The objects of `kind` that are on, by name, with their lock texts.
    pub fn of_kind<'a>(&'a self, kind: &str) -> Vec<(&'a str, &'a str)> {
        self.entries()
            .filter_map(|(label, t)| match (parts(label), t) {
                (Some((k, name)), Some(t)) if k == kind => Some((name, t)),
                _ => None,
            })
            .collect()
    }
}

impl PartialEq for Locks {
    fn eq(&self, other: &Locks) -> bool {
        self.entries().eq(other.entries())
    }
}

impl Eq for Locks {}

/// The locks of the commit at the head of `branch`, read from `store` as
/// stored: the ref, the commit, its tree and their text, each checked
/// against its id. No graph is read and no derivation looked up. None
/// when the branch is missing, or its head is stored another way, holds
/// no locks or was locked under kinds other than `kinds`: read the graph
/// then ([`head`], [`get`]).
pub fn locks<S: Store>(store: &S, branch: &str, kinds: &[Kind]) -> Result<Option<Locks>, Error> {
    let Some(commit) = store.get_ref(branch)? else {
        return Ok(None);
    };
    let Some(Object::Commit(c)) = plain(store, &commit, b'C')? else {
        return Ok(None);
    };
    let Some(Object::Tree(entries)) = plain(store, &c.tree, b'T')? else {
        return Ok(None);
    };
    let Some(e) = entries
        .iter()
        .find(|e| e.name == LOCKS && e.kind == Stored::File)
    else {
        return Ok(None);
    };
    // The blob's text as read, after its tag: not decoded into a copy.
    let Some(bytes) = checked(store, &e.id, b'B')? else {
        return Ok(None);
    };
    Ok(String::from_utf8(bytes)
        .ok()
        .and_then(|t| Locks::from_text(t, 1, kinds)))
}

/// The object stored under `id` if it is stored as it is, with `tag`.
fn plain<S: Store>(store: &S, id: &Id, tag: u8) -> Result<Option<Object>, Error> {
    Ok(checked(store, id, tag)?.and_then(|b| Object::decode(&b).ok()))
}

/// The bytes stored under `id`, if they start with `tag` and hash to it.
fn checked<S: Store>(store: &S, id: &Id, tag: u8) -> Result<Option<Vec<u8>>, Error> {
    let bytes = match store.read(id) {
        Ok(b) => b,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    if bytes.first() != Some(&tag) || Id::of(&bytes) != *id {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// Start the config branch `name` at the head of `from`; refused if
/// `name` exists.
pub fn branch<S: Store>(repo: &mut Repo<S>, name: &str, from: &str) -> Result<Id, Error> {
    let head = repo.resolve(from)?;
    if repo.store.get_ref(name)?.is_some() {
        return Err(Error::InvalidName(format!("{name}: the branch exists")));
    }
    repo.store.set_ref(name, None, head)?;
    Ok(head)
}

/// How one object differs between two config graphs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Removed,
    Changed,
    TurnedOff,
    TurnedOn,
}

/// The config objects that differ between the graphs `a` and `b`, by
/// label; nodes outside `config/` are left out. Shared chunks are not
/// read (`graph_diff`).
pub fn diff<S: Store>(repo: &Repo<S>, a: &Id, b: &Id) -> Result<Vec<(String, Change)>, Error> {
    Ok(repo
        .graph_diff(a, b)?
        .into_iter()
        .filter(|(l, _, _)| l.starts_with(PREFIX))
        .map(|(l, before, after)| {
            let on = |n: &Node| n.target != Target::None;
            let change = match (before, after) {
                (None, _) => Change::Added,
                (_, None) => Change::Removed,
                (Some(x), Some(y)) if on(&x) && !on(&y) => Change::TurnedOff,
                (Some(x), Some(y)) if !on(&x) && on(&y) => Change::TurnedOn,
                _ => Change::Changed,
            };
            (l, change)
        })
        .collect())
}

/// What [`merge`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merged {
    UpToDate,
    FastForward(Id),
    Commit(Id),
    /// Labels changed on both sides to different nodes; nothing written.
    Conflicts(Vec<String>),
}

/// Merge the config graphs `ours` and `theirs`, both changed from `base`,
/// by object: an object changed on one side takes that change, and one
/// changed on both sides to the same node is kept once. Returns the merged
/// graph, or the labels changed differently on both sides.
pub fn merge3<S: Store>(
    repo: &mut Repo<S>,
    base: &Id,
    ours: &Id,
    theirs: &Id,
) -> Result<Result<Id, Vec<String>>, Error> {
    let mine: BTreeMap<String, Option<Node>> = repo
        .graph_diff(base, ours)?
        .into_iter()
        .map(|(l, _, after)| (l, after))
        .collect();
    let mut edits = BTreeMap::new();
    let mut conflicts = Vec::new();
    for (l, _, after) in repo.graph_diff(base, theirs)? {
        match mine.get(&l) {
            Some(m) if *m == after => {}
            Some(_) => conflicts.push(l),
            None => {
                edits.insert(l, after);
            }
        }
    }
    if !conflicts.is_empty() {
        return Ok(Err(conflicts));
    }
    Ok(Ok(repo.graph_edit(ours, edits)?))
}

/// Merge the config branch `from` into the branch `into`: a fast-forward
/// when `into` is behind, else [`merge3`] from their common commit and a
/// commit with both heads as parents, locked under `kinds`. Conflicts
/// write nothing.
pub fn merge<S: Store>(
    repo: &mut Repo<S>,
    into: &str,
    from: &str,
    kinds: &[Kind],
    message: &str,
) -> Result<Merged, Error> {
    let ours = repo.resolve(into)?;
    let theirs = repo.resolve(from)?;
    let base = repo.merge_base(ours, theirs)?;
    if base == Some(theirs) {
        return Ok(Merged::UpToDate);
    }
    if base == Some(ours) {
        repo.store.set_ref(into, Some(ours), theirs)?;
        return Ok(Merged::FastForward(theirs));
    }
    let base_graph = match base {
        Some(b) => graph_of(repo, &b)?,
        None => empty(repo)?,
    };
    let (og, tg) = (graph_of(repo, &ours)?, graph_of(repo, &theirs)?);
    let root = match merge3(repo, &base_graph, &og, &tg)? {
        Ok(root) => root,
        Err(labels) => return Ok(Merged::Conflicts(labels)),
    };
    let tree = tree_of(repo, root, kinds)?;
    let id = repo.put_plain(&Object::Commit(Commit {
        tree,
        parents: vec![ours, theirs],
        message: message.into(),
    }))?;
    repo.store.set_ref(into, Some(ours), id)?;
    Ok(Merged::Commit(id))
}
