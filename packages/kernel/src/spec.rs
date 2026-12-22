//! Build specs: the parameters and methods a build uses, given at run time
//! as text that is stored, versioned and shared like any other content
//! (E510, E511; design in `docs/plans/2026-11-29-build-specs.md`).
//!
//! A spec is a YAML file, stored in ikam like any other file, laid out the
//! way Kubernetes lays out a resource: `apiVersion` (the format, so that a
//! later reader still reads older specs), `kind` (what the spec is for),
//! `metadata` (a name and labels to find it by; not part of a build's
//! identity) and `spec` (the body). Under `spec`, nested keys and dotted
//! keys name the same key, and `use` names specs to start from:
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: search-live
//!   labels:
//!     corpus: officeqa
//! spec:
//!   use: template:templates/search.yaml@main
//!   search:
//!     bm25:
//!       k1: 1.2
//!       b: 0.75
//!     terms.stem: porter
//!     query.drop: file:local:stopwords.txt
//! ```
//!
//! Kinds: a `Build` sets a build's parameters and names its inputs as
//! references; a `Load` says what to load and how and names at least one
//! source; a `Template` is a spec to start from, with holes, and is only
//! used, never locked; a `Case` is the spec at a case tree's root
//! (`case.yaml`) and may do both; a `Lock` is what locking writes.
//!
//! A value is a number, `true`/`false`, a word naming a variant, text
//! (quoted, or plain text that is none of the others), a list `[a, b]`, a
//! reference `<kind>:<locator>`, `none` (no reference), or `~` (to be
//! filled in: a template's holes). Reference kinds are `file`, `corpus` (a
//! tree), `case` (a tree with `case.yaml` at its root), `template` (a
//! spec to start from) and `graph` (a stored graph). Locators are `id:<hex>`, a store path with an
//! optional `@rev` (default `main`), `local:<path>` (read from disk next to
//! the spec and ingested; only in a spec read from disk),
//! `share:<alias>/<share>/<path>` (resolved by a host), or
//! `url:<https url>`, optionally pinned by content id with `#id=<hex>` (it
//! resolves here once those bytes are stored; [`Fetch`] downloads it).
//!
//! Only plain YAML is read: one document, no anchors, aliases or tags, so
//! a spec means the same in any YAML reader and no part of it stands for
//! another. Plain scalars follow YAML 1.2's core schema (`no` is a word,
//! not false); a key that takes text refuses a number or a bool, so a value
//! that must be text is quoted.
//!
//! Sources say "load from here like this". `source.<name>.from` is a
//! reference of any kind, `source.<name>.as` names a loader, and that
//! loader's own keys follow under the same prefix:
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: Load
//! spec:
//!   source:
//!     invoices:
//!       from: file:local:invoices.csv
//!       as: csv
//!       delimiter: ";"
//! ```
//!
//! Loaders are a run-time list given to [`lock_with`]; a template can say
//! how (`as` and its keys) and leave `from` as a hole. [`Lock::load`] runs
//! the loaders and commits what they make with a `spec: <lock id>` trailer,
//! so loaded data names the lock that loaded it ([`built_with`]).
//!
//! A source can link to a corpus, feature or behavior anywhere a reference
//! reaches and say where its lowered form sits (E516): `at` (a path in the
//! tree; by default its name), `graph` and `label` (a node of the graph at
//! that path), `edges.<edge label>` (labels of other nodes of that graph)
//! and `needs` (sources lowered first, whose output its loader reads).
//! [`Lock::lower`] runs the loaders in that order and puts what they make
//! where the lock says, on top of what the target ref already holds, and
//! adds edges only from the nodes it places. The lock names a fetched link
//! by content id, so a lock never needs the network, and only a spec read
//! from disk downloads.
//!
//! `use` specs apply in order and the spec's own entries last; a later value
//! replaces an earlier one. Locking checks every key against the
//! component's registry ([`Key`]), fills the defaults (today's behaviour),
//! fails on any hole left, stores every reference's content in the
//! repository and writes the canonical text, itself a spec of kind `Lock`
//! with one sorted `key: value` line per registry key under `spec`,
//! references as `kind:id:<hex>`. That text's content id is the build's
//! identity: the same parameters and the same input bytes give the same id
//! wherever the inputs were read from, however the spec was laid out or
//! commented, and whatever its metadata says. The kind and metadata are
//! kept beside the lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::TScalarStyle;

use crate::worktree::split_path;
use crate::{
    Arg, Edge, Error, Id, Kind, Node as GraphNode, Object, Repo, Store, Target, TreeEntry, node_key,
};

/// How a lock's canonical text starts; its keys follow, indented.
pub const HEADER: &str = "apiVersion: ikam/v1\nkind: Lock\nspec:\n";
/// Refs that hold locked specs, one per name: `specs/<name>`.
pub const SPECS_REF: &str = "specs";
/// The spec at the root of a `case:` tree.
pub const CASE_SPEC: &str = "case.yaml";
/// Deepest chain of `use` lines followed.
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefKind {
    File,
    Corpus,
    Case,
    Template,
    /// A stored graph (E516): a lowering step's own output, or one to place
    /// nodes into.
    Graph,
}

impl RefKind {
    const ALL: [(RefKind, &'static str); 5] = [
        (RefKind::File, "file"),
        (RefKind::Corpus, "corpus"),
        (RefKind::Case, "case"),
        (RefKind::Template, "template"),
        (RefKind::Graph, "graph"),
    ];

    pub const fn name(self) -> &'static str {
        // A loop, not `find`, so that a schema is hashed when the program
        // is built ([`crate::config::Kind::new`], E714).
        let mut i = 0;
        while Self::ALL[i].0 as u8 != self as u8 {
            i += 1;
        }
        Self::ALL[i].1
    }

    fn parse(s: &str) -> Option<RefKind> {
        Self::ALL.iter().find(|(_, n)| *n == s).map(|(k, _)| *k)
    }

    /// The stored kind a reference of this kind must resolve to.
    fn stored(self) -> Kind {
        match self {
            RefKind::File | RefKind::Template => Kind::File,
            RefKind::Corpus | RefKind::Case => Kind::Tree,
            RefKind::Graph => Kind::Graph,
        }
    }
}

/// Where a reference's content is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loc {
    Id(Id),
    Path {
        path: String,
        rev: Option<String>,
    },
    Local(String),
    Share {
        alias: String,
        share: String,
        path: String,
    },
    /// A web address, with the content id it must have (`#id=<hex>`), if
    /// pinned.
    Url {
        url: String,
        pin: Option<Id>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ref {
    pub kind: RefKind,
    pub loc: Loc,
}

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:", self.kind.name())?;
        match &self.loc {
            Loc::Id(id) => write!(f, "id:{id}"),
            Loc::Path { path, rev: None } => f.write_str(path),
            Loc::Path { path, rev: Some(r) } => write!(f, "{path}@{r}"),
            Loc::Local(p) => write!(f, "local:{p}"),
            Loc::Share { alias, share, path } => write!(f, "share:{alias}/{share}/{path}"),
            Loc::Url { url, pin: None } => write!(f, "url:{url}"),
            Loc::Url { url, pin: Some(id) } => write!(f, "url:{url}#id={id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Num(f64),
    Bool(bool),
    Word(String),
    Str(String),
    List(Vec<Value>),
    Ref(Ref),
    Unset,
}

impl std::fmt::Display for Value {
    /// The value as YAML that reads back as the same value: words YAML
    /// would read as another type, and references with characters plain
    /// YAML cannot hold, are quoted.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Num(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Word(w) if RESERVED.contains(&w.as_str()) => quoted(f, w),
            Value::Word(w) => f.write_str(w),
            Value::Str(s) => quoted(f, s),
            Value::List(vs) => {
                f.write_char('[')?;
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_char(']')
            }
            Value::Ref(r) => {
                let s = r.to_string();
                if plain_safe(&s) {
                    f.write_str(&s)
                } else {
                    quoted(f, &s)
                }
            }
            Value::Unset => f.write_char('~'),
        }
    }
}

/// Words a YAML reader takes as a bool or a null (YAML 1.2's core schema,
/// and YAML 1.1's yes/no/on/off), written quoted.
const RESERVED: &[&str] = &[
    "null", "Null", "NULL", "true", "True", "TRUE", "false", "False", "FALSE", "y", "Y", "yes",
    "Yes", "YES", "n", "N", "no", "No", "NO", "on", "On", "ON", "off", "Off", "OFF",
];

/// A double-quoted YAML string, with JSON's escapes.
fn quoted(f: &mut std::fmt::Formatter<'_>, s: &str) -> std::fmt::Result {
    f.write_char('"')?;
    for c in s.chars() {
        match c {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\t' => f.write_str("\\t")?,
            '\r' => f.write_str("\\r")?,
            c if c.is_control() => write!(f, "\\u{:04x}", c as u32)?,
            c => f.write_char(c)?,
        }
    }
    f.write_char('"')
}

/// Whether `s` reads back unchanged as a plain YAML scalar, also inside a
/// `[...]` list.
fn plain_safe(s: &str) -> bool {
    !s.is_empty()
        && !s.ends_with(':')
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.:/@#=+-~%".contains(c))
}

/// The type a registry key takes.
#[derive(Clone, Copy, Debug)]
pub enum Ty {
    Bool,
    Int,
    Float,
    /// One of these words (the variants of a method choice).
    Word(&'static [&'static str]),
    Str,
    /// A reference of this kind, or `none`.
    Ref(RefKind),
    List(&'static Ty),
    /// A reference of any kind (a source's `from`).
    AnyRef,
    /// The name of a loader (a source's `as`), checked against the loaders
    /// given to [`lock_with`].
    Loader,
}

/// How one kind of source becomes ikam content: the word a source's `as`
/// names, and the keys it reads, named relative to the source (`header`,
/// read from `source.<name>.header`). Loaders are a run-time list, so a
/// component adds one without changing the spec format.
#[derive(Clone, Copy, Debug)]
pub struct Loader {
    pub name: &'static str,
    pub doc: &'static str,
    pub keys: &'static [Key],
}

/// Keys under `source.<name>.` describe one input: `from` (where it is),
/// `as` (the loader that reads it) and that loader's own keys.
pub const SOURCE: &str = "source";

/// One parameter a component reads. `default` is a value in spec syntax and
/// must give today's behaviour, so an empty spec builds what the code built
/// before the key existed.
#[derive(Clone, Copy, Debug)]
pub struct Key {
    pub name: &'static str,
    pub ty: Ty,
    pub default: &'static str,
    pub doc: &'static str,
    /// The experiment that measured the choice (`E###`), if any.
    pub since: &'static str,
}

/// What a spec is for: its `kind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpecKind {
    /// Parameters for a build; inputs are references, no sources.
    #[default]
    Build,
    /// "Load from here like this": names at least one source.
    Load,
    /// A spec to start from, with `~` holes; used, never locked itself.
    Template,
    /// The spec at a case tree's root (`case.yaml`): how to build the case.
    Case,
    /// A resolved spec: what locking writes.
    Lock,
    /// A chart or a table drawn from sources (E560, `ikam live
    /// --view-specs`): drawn, not locked.
    View,
    /// Design tokens (colors, type, spacing) that views are drawn with
    /// (E560).
    Design,
    /// A data output: an append-only log and the projections kept over it,
    /// which views draw (E560, E564).
    Output,
    /// A render chain (E566, `artifacts.rs`): artifacts drawn from
    /// fragments by steps; lowered to a graph and drawn, not locked.
    Render,
    /// How the explorer shows a project (E900, `project.yaml`): its runs
    /// as a gallery and its source; read where it is shown, not locked.
    Project,
}

impl SpecKind {
    const ALL: [(SpecKind, &'static str); 10] = [
        (SpecKind::Build, "Build"),
        (SpecKind::Load, "Load"),
        (SpecKind::Template, "Template"),
        (SpecKind::Case, "Case"),
        (SpecKind::Lock, "Lock"),
        (SpecKind::View, "View"),
        (SpecKind::Design, "Design"),
        (SpecKind::Output, "Output"),
        (SpecKind::Render, "Render"),
        (SpecKind::Project, "Project"),
    ];

    pub const fn name(self) -> &'static str {
        // A loop, not `find`, so that a schema is hashed when the program
        // is built ([`crate::config::Kind::new`], E714).
        let mut i = 0;
        while Self::ALL[i].0 as u8 != self as u8 {
            i += 1;
        }
        Self::ALL[i].1
    }

    fn parse(s: &str) -> Option<SpecKind> {
        Self::ALL.iter().find(|(_, n)| *n == s).map(|(k, _)| *k)
    }
}

/// A spec's `metadata`: a name and labels to find it by, and free-text
/// annotations. None of it is part of a build's identity.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
}

impl Meta {
    fn is_empty(&self) -> bool {
        self.name.is_none() && self.labels.is_empty() && self.annotations.is_empty()
    }
}

/// A parsed spec: its kind and metadata, its `use` references in order and
/// its own entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec {
    pub kind: SpecKind,
    pub meta: Meta,
    pub uses: Vec<Ref>,
    pub entries: BTreeMap<String, Value>,
}

fn bad(line: usize, what: impl std::fmt::Display) -> Error {
    Error::Spec(format!("line {line}: {what}"))
}

/// The `apiVersion` this reader reads and writes.
pub const API_VERSION: &str = "ikam/v1";
/// Deepest nesting of mappings and lists read.
const MAX_NEST: usize = 64;

fn envelope_hint() -> Error {
    Error::Spec(format!(
        "a spec starts with apiVersion: {API_VERSION} and a kind (Build, Load, \
         Template, Case, View, Design, Output, Render or Project), then its keys under spec:"
    ))
}

impl Spec {
    /// Read a spec: a YAML mapping laid out as Kubernetes lays out a
    /// resource, `apiVersion`, `kind`, `metadata` (optional) and `spec`.
    /// Under `spec`, nested keys and dotted keys name the same key
    /// (`search: {bm25: {k1: 1.2}}` is `search.bm25.k1: 1.2`) and `use`
    /// takes a reference or a list of them. Only plain YAML is read: one
    /// document, no anchors, aliases or tags.
    pub fn parse(text: &str) -> Result<Spec, Error> {
        if let Some(spec) = canonical(text) {
            return Ok(spec);
        }
        let root = yaml(text)?.ok_or_else(envelope_hint)?;
        let Node::Map(entries, _) = root else {
            return Err(envelope_hint());
        };
        let (mut version, mut kind, mut meta, mut body) = (None, None, None, None);
        for (key, line, node) in entries {
            let slot = match key.as_str() {
                "apiVersion" => &mut version,
                "kind" => &mut kind,
                "metadata" => &mut meta,
                "spec" => &mut body,
                _ => {
                    return Err(bad(
                        line,
                        format!("unknown top-level key {key:?} (apiVersion, kind, metadata, spec)"),
                    ));
                }
            };
            if slot.replace(node).is_some() {
                return Err(bad(line, format!("{key} is set twice")));
            }
        }
        match version {
            Some(Node::Scalar(v, _, _)) if v == API_VERSION => {}
            Some(n) => {
                return Err(bad(
                    n.line(),
                    format!("this reader reads apiVersion: {API_VERSION}"),
                ));
            }
            None => return Err(envelope_hint()),
        }
        let kind = match kind {
            Some(Node::Scalar(k, _, line)) => SpecKind::parse(&k).ok_or_else(|| {
                bad(
                    line,
                    format!(
                        "kind {k} is not one of Build, Load, Template, Case, Lock, View, \
                         Design, Output, Render"
                    ),
                )
            })?,
            Some(n) => return Err(bad(n.line(), "kind is a word such as Build")),
            None => return Err(envelope_hint()),
        };
        let mut spec = Spec {
            kind,
            meta: meta.map(metadata).transpose()?.unwrap_or_default(),
            ..Spec::default()
        };
        let entries = match body {
            None => Vec::new(),
            Some(Node::Scalar(s, false, _)) if matches!(s.as_str(), "" | "~" | "null") => {
                Vec::new()
            }
            Some(Node::Map(entries, _)) => entries,
            Some(n) => return Err(bad(n.line(), "spec is a mapping of keys to values")),
        };
        let mut seen_use = false;
        for (key, line, node) in entries {
            if key != "use" {
                flatten(&mut spec.entries, "", key, line, node)?;
                continue;
            }
            if std::mem::replace(&mut seen_use, true) {
                return Err(bad(line, "use is set twice"));
            }
            let items = match node {
                Node::Seq(items, _) => items,
                n => vec![n],
            };
            for n in items {
                let line = n.line();
                match n.value().map(|v| fit(Ty::AnyRef, v)) {
                    Ok(Ok(Value::Ref(r))) => spec.uses.push(r),
                    Ok(Err(e)) | Err(e) => return Err(bad(line, format!("use: {e}"))),
                    Ok(Ok(_)) => return Err(bad(line, "use takes references")),
                }
            }
        }
        Ok(spec)
    }

    /// The spec as YAML: the envelope, then under `spec` its `use` and its
    /// entries sorted by key, one dotted key per line.
    pub fn text(&self) -> String {
        let mut out = head_text(self.kind, &self.meta);
        if self.uses.is_empty() && self.entries.is_empty() {
            out.push_str("spec: {}\n");
            return out;
        }
        out.push_str("spec:\n");
        if !self.uses.is_empty() {
            out.push_str("  use:\n");
            for r in &self.uses {
                writeln!(out, "    - {}", Value::Ref(r.clone())).unwrap();
            }
        }
        for (k, v) in &self.entries {
            writeln!(out, "  {k}: {v}").unwrap();
        }
        out
    }
}

/// A spec laid out as [`Spec::text`] lays it out, with no metadata and no
/// `use`: `apiVersion`, `kind`, then `spec:` and one `  key: value` line
/// per key, each value a word or number YAML reads as plain text, or a
/// flow list of them. Read line by line to what the YAML reader reads
/// (E713): ikam writes every lock this way and reads one each time a
/// command starts, where the YAML reader's first use was most of the read.
/// None for any other text, refused ones included: the YAML reader reads
/// those.
fn canonical(text: &str) -> Option<Spec> {
    let (version, rest) = text.strip_prefix("apiVersion: ")?.split_once('\n')?;
    let (kind, rest) = rest.strip_prefix("kind: ")?.split_once('\n')?;
    if version != API_VERSION {
        return None;
    }
    let mut spec = Spec {
        kind: SpecKind::parse(kind)?,
        ..Spec::default()
    };
    if rest == "spec: {}\n" {
        return Some(spec);
    }
    let mut rest = rest.strip_prefix("spec:\n")?;
    // In the order `Spec::text` writes them, so the map is built at once.
    let mut entries: Vec<(String, Value)> = Vec::new();
    while let Some((line, after)) = rest.split_once('\n') {
        rest = after;
        let (key, text) = line.strip_prefix("  ")?.split_once(": ")?;
        let after_last = entries.last().is_none_or(|(k, _)| k.as_str() < key);
        if key == "use" || !valid_key(key) || !after_last {
            return None;
        }
        let value = match text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            Some("") => Value::List(Vec::new()),
            Some(items) => Value::List(
                items
                    .split(", ")
                    .map(|w| plain(w, true))
                    .collect::<Option<_>>()?,
            ),
            None => plain(text, false)?,
        };
        entries.push((key.to_string(), value));
    }
    spec.entries = entries.into_iter().collect();
    rest.is_empty().then_some(spec)
}

/// `w` read as YAML reads it plain, where it plainly is plain: letters,
/// digits and `._-+/~`, and `:` (not last) outside a list, starting with
/// none of YAML's indicators. None for anything else, and for what the
/// spec reader refuses: a bad number, or a hole in a list.
fn plain(w: &str, in_list: bool) -> Option<Value> {
    let b = w.as_bytes();
    let first = *b.first()?;
    let lead = first.is_ascii_alphanumeric()
        || b"._/~".contains(&first)
        || (b"-+".contains(&first) && b.len() > 1);
    let body = b
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || b"._-+/~".contains(&c) || (c == b':' && !in_list));
    if !lead || !body || b.last() == Some(&b':') {
        return None;
    }
    match scalar(w, false).ok()? {
        Value::Unset if in_list => None,
        v => Some(v),
    }
}

/// `apiVersion`, `kind` and `metadata` as YAML.
fn head_text(kind: SpecKind, meta: &Meta) -> String {
    let mut out = format!("apiVersion: {API_VERSION}\nkind: {}\n", kind.name());
    if !meta.is_empty() {
        out.push_str("metadata:\n");
        if let Some(n) = &meta.name {
            writeln!(out, "  name: {}", yaml_text(n)).unwrap();
        }
        for (field, map) in [("labels", &meta.labels), ("annotations", &meta.annotations)] {
            if !map.is_empty() {
                writeln!(out, "  {field}:").unwrap();
                for (k, v) in map {
                    writeln!(out, "    {}: {}", yaml_text(k), yaml_text(v)).unwrap();
                }
            }
        }
    }
    out
}

/// E911: text as the value a spec holds for it: a reference or a word
/// where plain YAML reads the text back as that, a string otherwise (so
/// `file:data.csv` is a reference, `line` a word, `true` and `3` text).
pub fn text_value(s: &str) -> Value {
    match scalar(s, false) {
        Ok(Value::Word(w)) if w == s => Value::Word(w),
        Ok(Value::Ref(r)) if r.to_string() == s => Value::Ref(r),
        _ => Value::Str(s.into()),
    }
}

/// E911: whether `k` is a key a spec may hold: dotted segments of
/// lowercase letters, digits and `_`, starting with a letter.
pub fn is_key(k: &str) -> bool {
    valid_key(k)
}

/// Text as YAML: plain where it is a word that reads back as itself,
/// quoted otherwise.
pub(crate) fn yaml_text(s: &str) -> String {
    match scalar(s, false) {
        Ok(Value::Word(w)) if w == s => Value::Word(w).to_string(),
        _ => Value::Str(s.into()).to_string(),
    }
}

/// `metadata`: `name` (a Kubernetes-style name: lowercase letters, digits,
/// `-` and `.`), `labels` and `annotations` (text by key).
fn metadata(node: Node) -> Result<Meta, Error> {
    let Node::Map(entries, _) = node else {
        return Err(bad(
            node.line(),
            "metadata is a mapping (name, labels, annotations)",
        ));
    };
    let mut meta = Meta::default();
    for (key, line, node) in entries {
        match key.as_str() {
            "name" => {
                let Node::Scalar(n, _, _) = node else {
                    return Err(bad(line, "metadata.name is a name"));
                };
                if !valid_name(&n) {
                    return Err(bad(
                        line,
                        format!(
                            "metadata.name {n:?}: lowercase letters, digits, - and ., up to 253"
                        ),
                    ));
                }
                if meta.name.replace(n).is_some() {
                    return Err(bad(line, "metadata.name is set twice"));
                }
            }
            "labels" | "annotations" => {
                let Node::Map(items, _) = node else {
                    return Err(bad(line, format!("metadata.{key} is a mapping of text")));
                };
                let map = if key == "labels" {
                    &mut meta.labels
                } else {
                    &mut meta.annotations
                };
                for (k, l, n) in items {
                    if !valid_label(&k) {
                        return Err(bad(l, format!("metadata.{key}: bad key {k:?}")));
                    }
                    let v = n
                        .value()
                        .and_then(|v| fit(Ty::Str, v))
                        .map_err(|e| bad(l, format!("metadata.{key}.{k}: {e}")))?;
                    let Value::Str(v) = v else {
                        return Err(bad(l, format!("metadata.{key}.{k}: takes text")));
                    };
                    if map.insert(k.clone(), v).is_some() {
                        return Err(bad(l, format!("metadata.{key}.{k} is set twice")));
                    }
                }
            }
            _ => {
                return Err(bad(
                    line,
                    format!("unknown metadata key {key:?} (name, labels, annotations)"),
                ));
            }
        }
    }
    Ok(meta)
}

fn valid_name(n: &str) -> bool {
    (1..=253).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && n.as_bytes()[0].is_ascii_alphanumeric()
        && n.as_bytes()[n.len() - 1].is_ascii_alphanumeric()
}

fn valid_label(k: &str) -> bool {
    (1..=253).contains(&k.len())
        && k.as_bytes()[0].is_ascii_alphanumeric()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
}

/// The YAML a spec is read as: scalars (with whether they were quoted),
/// lists and mappings, each with its line.
pub(crate) enum Node {
    Scalar(String, bool, usize),
    Seq(Vec<Node>, usize),
    Map(Vec<(String, usize, Node)>, usize),
}

impl Node {
    pub(crate) fn line(&self) -> usize {
        match self {
            Node::Scalar(_, _, l) | Node::Seq(_, l) | Node::Map(_, l) => *l,
        }
    }

    /// A scalar or a list of scalars as a value.
    fn value(self) -> Result<Value, String> {
        match self {
            Node::Scalar(s, quoted, _) => scalar(&s, quoted),
            Node::Seq(items, _) => items
                .into_iter()
                .map(|n| match n {
                    Node::Scalar(s, q, _) => match scalar(&s, q)? {
                        Value::Unset => Err("a list holds values, not ~".into()),
                        v => Ok(v),
                    },
                    _ => Err("a list holds plain values".into()),
                })
                .collect::<Result<_, _>>()
                .map(Value::List),
            Node::Map(..) => Err("expected a value, not a mapping".into()),
        }
    }
}

/// Read the one YAML document in `text` (none if it is empty or only
/// comments).
pub(crate) fn yaml(text: &str) -> Result<Option<Node>, Error> {
    let mut p = Parser::new_from_str(text);
    let mut next = move || -> Result<(Event, usize), Error> {
        p.next_token()
            .map(|(e, m)| (e, m.line()))
            .map_err(|e| bad(e.marker().line(), e.info()))
    };
    let mut root = None;
    loop {
        match next()? {
            (Event::StreamStart | Event::DocumentEnd, _) => {}
            (Event::StreamEnd, _) => return Ok(root),
            (Event::DocumentStart, line) if root.is_some() => {
                return Err(bad(line, "a spec is one YAML document"));
            }
            (Event::DocumentStart, _) => {
                let (e, line) = next()?;
                root = Some(node(&mut next, e, line, 0)?);
            }
            (_, line) => return Err(bad(line, "unexpected YAML")),
        }
    }
}

fn node(
    next: &mut impl FnMut() -> Result<(Event, usize), Error>,
    event: Event,
    line: usize,
    depth: usize,
) -> Result<Node, Error> {
    if depth > MAX_NEST {
        return Err(bad(line, format!("nested deeper than {MAX_NEST}")));
    }
    match event {
        Event::Scalar(s, style, anchor, tag) => {
            plain_node(anchor, &tag, line)?;
            Ok(Node::Scalar(s, style != TScalarStyle::Plain, line))
        }
        Event::SequenceStart(anchor, tag) => {
            plain_node(anchor, &tag, line)?;
            let mut items = Vec::new();
            loop {
                match next()? {
                    (Event::SequenceEnd, _) => return Ok(Node::Seq(items, line)),
                    (e, l) => items.push(node(next, e, l, depth + 1)?),
                }
            }
        }
        Event::MappingStart(anchor, tag) => {
            plain_node(anchor, &tag, line)?;
            let mut entries = Vec::new();
            loop {
                match next()? {
                    (Event::MappingEnd, _) => return Ok(Node::Map(entries, line)),
                    (Event::Scalar(k, _, anchor, tag), l) => {
                        plain_node(anchor, &tag, l)?;
                        let (e, vl) = next()?;
                        entries.push((k, l, node(next, e, vl, depth + 1)?));
                    }
                    (Event::Alias(_), l) => {
                        return Err(bad(l, "specs do not use YAML aliases (*name)"));
                    }
                    (_, l) => return Err(bad(l, "a key is a name, not a list or mapping")),
                }
            }
        }
        Event::Alias(_) => Err(bad(line, "specs do not use YAML aliases (*name)")),
        _ => Err(bad(line, "unexpected YAML")),
    }
}

/// Refuse an anchor or a tag: a spec reads the same in any YAML reader, and
/// no part of it stands for another.
fn plain_node(anchor: usize, tag: &Option<Tag>, line: usize) -> Result<(), Error> {
    match (anchor, tag) {
        (0, None) => Ok(()),
        (0, Some(_)) => Err(bad(line, "specs do not use YAML tags (!!type)")),
        _ => Err(bad(line, "specs do not use YAML anchors (&name)")),
    }
}

/// Add a mapping entry to `out` under `prefix`, nested mappings as dotted
/// keys.
fn flatten(
    out: &mut BTreeMap<String, Value>,
    prefix: &str,
    key: String,
    line: usize,
    node: Node,
) -> Result<(), Error> {
    if !valid_key(&key) {
        return Err(bad(line, format!("bad key {key:?}")));
    }
    let full = if prefix.is_empty() {
        key
    } else {
        format!("{prefix}.{key}")
    };
    match node {
        Node::Map(entries, _) if entries.is_empty() => {
            Err(bad(line, format!("{full}: an empty mapping sets nothing")))
        }
        Node::Map(entries, _) => {
            for (k, l, n) in entries {
                flatten(out, &full, k, l, n)?;
            }
            Ok(())
        }
        n => {
            let value = n.value().map_err(|e| bad(line, format!("{full}: {e}")))?;
            if out.contains_key(&full) {
                return Err(bad(line, format!("{full} is set twice")));
            }
            out.insert(full, value);
            Ok(())
        }
    }
}

fn valid_key(k: &str) -> bool {
    !k.is_empty()
        && k.split('.').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        && k.as_bytes()[0].is_ascii_lowercase()
}

/// One value in YAML (a registry default): a scalar or a list.
fn parse_value(s: &str) -> Result<Value, String> {
    match yaml(s).map_err(|e| e.to_string())? {
        Some(n) => n.value(),
        None => Ok(Value::Unset),
    }
}

/// A scalar's value. Quoted text is a string; plain text is read by YAML
/// 1.2's core schema (`~`, `null` or nothing is a hole, `true`/`false`, a
/// decimal number), then as a reference `<kind>:<locator>`, then as a word;
/// other plain text is a string.
fn scalar(t: &str, quoted: bool) -> Result<Value, String> {
    if quoted {
        return Ok(Value::Str(t.into()));
    }
    match t {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Unset),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if t.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.') {
        return match t.parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(Value::Num(n)),
            _ => Err(format!(
                "bad number {t:?} (quote text that starts like a number)"
            )),
        };
    }
    if let Some((kind, loc)) = t.split_once(':')
        && let Some(kind) = RefKind::parse(kind)
    {
        return Ok(Value::Ref(Ref {
            kind,
            loc: locator(loc)?,
        }));
    }
    let word = t.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b));
    Ok(if word {
        Value::Word(t.into())
    } else {
        Value::Str(t.into())
    })
}

fn locator(s: &str) -> Result<Loc, String> {
    if let Some(hex) = s.strip_prefix("id:") {
        return hex
            .parse()
            .map(Loc::Id)
            .map_err(|_| format!("bad id {hex:?}"));
    }
    if let Some(p) = s.strip_prefix("local:") {
        if p.is_empty() {
            return Err("empty local path".into());
        }
        return Ok(Loc::Local(p.into()));
    }
    if let Some(rest) = s.strip_prefix("url:") {
        let (url, pin) = match rest.rsplit_once("#id=") {
            Some((u, hex)) => (u, Some(hex.parse().map_err(|_| format!("bad id {hex:?}"))?)),
            None => (rest, None),
        };
        let host = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .ok_or("a url starts with https:// or http://")?;
        if host.is_empty() || host.starts_with('/') {
            return Err("a url names a host".into());
        }
        return Ok(Loc::Url {
            url: url.into(),
            pin,
        });
    }
    if let Some(rest) = s.strip_prefix("share:") {
        let mut parts = rest.splitn(3, '/');
        let (a, sh, p) = (parts.next(), parts.next(), parts.next());
        return match (a, sh, p) {
            (Some(a), Some(sh), Some(p)) if !a.is_empty() && !sh.is_empty() => {
                split_path(p).map_err(|e| e.to_string())?;
                Ok(Loc::Share {
                    alias: a.into(),
                    share: sh.into(),
                    path: p.into(),
                })
            }
            _ => Err("share refs are share:<alias>/<share>/<path>".into()),
        };
    }
    let (path, rev) = match s.rsplit_once('@') {
        Some((p, r)) if !r.is_empty() => (p, Some(r.to_string())),
        _ => (s, None),
    };
    split_path(path).map_err(|e| e.to_string())?;
    Ok(Loc::Path {
        path: path.into(),
        rev,
    })
}

/// E911: whether `v` fits a key of type `ty`, as a lock checks it, so an
/// edit to a spec can be checked before it is written.
pub fn fits(ty: Ty, v: &Value) -> Result<(), String> {
    fit(ty, v.clone()).map(|_| ())
}

/// Check `v` against `ty` and give it the form the lock writes: a word or
/// a quoted string for a text key is a string, a quoted word or reference
/// is read as one where the key takes one.
fn fit(ty: Ty, v: Value) -> Result<Value, String> {
    match (ty, v) {
        (_, Value::Unset) => Ok(Value::Unset),
        (Ty::Bool, v @ Value::Bool(_)) | (Ty::Float, v @ Value::Num(_)) => Ok(v),
        (Ty::Bool, v) => Err(format!("takes true or false, not {v}")),
        (Ty::Int, Value::Num(n)) if n.fract() == 0.0 && n.abs() < 2f64.powi(53) => {
            Ok(Value::Num(n))
        }
        (Ty::Str, Value::Str(s) | Value::Word(s)) => Ok(Value::Str(s)),
        (Ty::Str, v @ (Value::Num(_) | Value::Bool(_) | Value::Ref(_))) => {
            Err(format!("{v} is not text; quote it to make it text"))
        }
        (Ty::Word(ws), Value::Word(w) | Value::Str(w)) => {
            if ws.contains(&w.as_str()) {
                Ok(Value::Word(w))
            } else {
                Err(format!("{w} is not one of {}", ws.join(", ")))
            }
        }
        (Ty::Loader, Value::Word(w) | Value::Str(w)) => Ok(Value::Word(w)),
        (Ty::Ref(_) | Ty::AnyRef, Value::Str(s)) => match scalar(&s, false) {
            Ok(v @ (Value::Ref(_) | Value::Word(_))) => fit(ty, v),
            _ => Err(format!("{s:?} is not a reference")),
        },
        (Ty::Ref(_), Value::Word(w)) if w == "none" => Ok(Value::Word(w)),
        (Ty::Ref(k), Value::Ref(r)) => {
            if r.kind != k {
                return Err(format!(
                    "takes a {} reference, not {}",
                    k.name(),
                    r.kind.name()
                ));
            }
            Ok(Value::Ref(r))
        }
        (Ty::AnyRef, v @ Value::Ref(_)) => Ok(v),
        (Ty::List(t), Value::List(vs)) => vs
            .into_iter()
            .map(|v| fit(*t, v))
            .collect::<Result<_, _>>()
            .map(Value::List),
        (ty, v) => Err(format!("{v} is not a {ty:?}")),
    }
}

/// Where a spec's text came from. Only a spec read from disk may name
/// `local:` files, so a spec that arrives in a share or from a store cannot
/// make the reader ingest its own files.
#[derive(Clone, Debug)]
pub enum Origin {
    Disk(PathBuf),
    Store,
}

/// Finds a reference's content and stores it in the repository, returning
/// its stored kind and id. Hosts implement this to resolve `share:` refs
/// within the reader's own grants.
pub trait Resolve<S: Store> {
    fn resolve(&mut self, repo: &mut Repo<S>, r: &Ref, from: &Origin) -> Result<(Kind, Id), Error>;
}

/// Resolves `id:`, store paths and (from disk only) `local:` paths; refuses
/// `share:`, which needs a host.
pub struct Local;

impl<S: Store> Resolve<S> for Local {
    fn resolve(&mut self, repo: &mut Repo<S>, r: &Ref, from: &Origin) -> Result<(Kind, Id), Error> {
        match &r.loc {
            Loc::Id(id) => match repo.get(id) {
                Ok(Object::Tree(_)) => Ok((Kind::Tree, *id)),
                Ok(Object::Graph(_)) => Ok((Kind::Graph, *id)),
                _ => repo.read_content(id).map(|_| (Kind::File, *id)),
            },
            Loc::Path { path, rev } => {
                let rev = rev.as_deref().unwrap_or("main");
                let commit = repo.resolve(rev)?;
                let Object::Commit(c) = repo.get(&commit)? else {
                    return Err(Error::WrongKind(commit));
                };
                at_path(repo, c.tree, path)
            }
            Loc::Local(p) => {
                let Origin::Disk(dir) = from else {
                    return Err(Error::Spec(format!(
                        "{r}: local files only in a spec read from disk"
                    )));
                };
                ingest(repo, &dir.join(p)).map_err(|e| match e {
                    Error::Io(io) => Error::Spec(format!("{r}: {io}")),
                    e => e,
                })
            }
            Loc::Share { .. } => Err(Error::Spec(format!("{r}: share refs resolve on a host"))),
            // No network here: a pinned url whose content is already stored
            // resolves to it; anything else needs a resolver that fetches.
            Loc::Url { pin: Some(id), .. } if repo.read_content(id).is_ok() => {
                Ok((Kind::File, *id))
            }
            Loc::Url { .. } => Err(Error::Spec(format!(
                "{r}: urls are fetched by a resolver that fetches; \
                 a pinned url resolves here once its content is stored"
            ))),
        }
    }
}

/// Resolves `url:` references by fetching them (E516) and every other
/// reference as [`Local`] does. `fetch` is the host's downloader, which
/// decides which hosts it may reach. Only a spec read from disk fetches:
/// like `local:` files, a spec that arrives in a share or from the store
/// never makes its reader download, and its links resolve only once their
/// bytes are stored, pinned (a shared lock carries them in its inputs).
/// A pinned url whose bytes are already stored is not fetched again;
/// fetched bytes that differ from the pin are refused. The lock names
/// what was fetched by content id (`file:id:<hex>`) and the origins keep
/// the link, so locking a lock again needs no network and a link whose
/// content changes gives a new lock id.
pub struct Fetch<F>(pub F);

impl<S: Store, F> Resolve<S> for Fetch<F>
where
    F: FnMut(&str) -> Result<Vec<u8>, Error>,
{
    fn resolve(&mut self, repo: &mut Repo<S>, r: &Ref, from: &Origin) -> Result<(Kind, Id), Error> {
        let Loc::Url { url, pin } = &r.loc else {
            return Local.resolve(repo, r, from);
        };
        if let Some(id) = pin
            && repo.read_content(id).is_ok()
        {
            return Ok((Kind::File, *id));
        }
        if !matches!(from, Origin::Disk(_)) {
            return Err(Error::Spec(format!(
                "{r}: a spec from a share or the store downloads nothing; \
                 its link resolves once its bytes are stored, pinned"
            )));
        }
        let bytes = (self.0)(url).map_err(|e| Error::Spec(format!("{r}: {e}")))?;
        let id = Id::of_content(&bytes);
        if let Some(p) = pin
            && *p != id
        {
            return Err(Error::Spec(format!(
                "{r}: fetched content is id:{id}, not the pinned id:{p}"
            )));
        }
        Ok((Kind::File, repo.put_content(&bytes)?.id))
    }
}

/// The entry at `path` under tree `root`.
pub fn at_path<S: Store>(repo: &Repo<S>, root: Id, path: &str) -> Result<(Kind, Id), Error> {
    let (mut kind, mut id) = (Kind::Tree, root);
    for name in split_path(path)? {
        let Object::Tree(entries) = repo.get(&id)? else {
            return Err(Error::Spec(format!("{path}: not found")));
        };
        let e = entries
            .into_iter()
            .find(|e| e.name == name)
            .ok_or_else(|| Error::Spec(format!("{path}: not found")))?;
        (kind, id) = (e.kind, e.id);
    }
    Ok((kind, id))
}

/// Store a file, or a folder as nested trees (`.git` skipped, symlinks
/// refused).
fn ingest<S: Store>(repo: &mut Repo<S>, path: &Path) -> Result<(Kind, Id), Error> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(Error::Spec(format!(
            "{}: symlinks are not ingested",
            path.display()
        )));
    }
    if meta.is_file() {
        return Ok((Kind::File, repo.put_content(&std::fs::read(path)?)?.id));
    }
    let mut entries = Vec::new();
    for e in std::fs::read_dir(path)? {
        let e = e?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|n| Error::InvalidName(format!("{n:?}")))?;
        if name == ".git" {
            continue;
        }
        let (kind, id) = ingest(repo, &e.path())?;
        entries.push(TreeEntry { name, kind, id });
    }
    Ok((Kind::Tree, repo.put(&Object::tree(entries)?)?))
}

/// A resolved, checked spec.
#[derive(Clone, Debug)]
pub struct Lock {
    /// Canonical text, itself a spec: [`HEADER`], then one sorted
    /// `key: value` line per key, indented under `spec`.
    pub text: String,
    /// The build's identity: the content id of `text`.
    pub id: Id,
    /// Every reference's content, by key (`key.N` for list items).
    pub inputs: BTreeMap<String, (Kind, Id)>,
    /// Where each reference and `use` line pointed before resolving, one
    /// `key=ref` line each. Kept beside the lock; not part of its identity.
    pub origins: String,
    /// The spec's sources by name: what to load and how.
    pub sources: BTreeMap<String, Source>,
    /// The kind of the spec that was locked. Kept beside the lock; not part
    /// of its identity.
    pub kind: SpecKind,
    /// The metadata of the spec that was locked. Kept beside the lock; not
    /// part of its identity.
    pub meta: Meta,
}

/// One input a lock loads: "load from here like this".
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The loader that reads it (its `as`).
    pub loader: String,
    /// Its content, stored (its `from`, resolved).
    pub input: (Kind, Id),
    /// The loader's keys with their values, defaults filled, by the key's
    /// name relative to the source.
    pub params: BTreeMap<String, Value>,
    /// Where lowering puts what the loader makes in the tree it loads
    /// into (its `at`), if anywhere.
    pub at: Option<String>,
    /// The graph node lowering makes for it (its `graph`, `label` and
    /// `edges`), if any.
    pub node: Option<Place>,
    /// The sources whose lowered output its loader reads (its `needs`),
    /// lowered first.
    pub needs: Vec<String>,
}

/// A source's place in a graph of the tree it loads into: the node
/// labelled `label` in the graph at path `graph`, standing for what the
/// loader makes, with edges, by edge label, to other nodes of that graph.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub graph: String,
    pub label: String,
    pub edges: BTreeMap<String, Vec<String>>,
}

/// The keys under `source.<name>.` that say where a source goes and what
/// it needs rather than how its loader reads it; no loader may declare one.
const PLACEMENT: [&str; 7] = ["from", "as", "at", "graph", "label", "edges", "needs"];

/// Resolve and check the spec in `text` against `keys` (see the module doc),
/// with no loaders: a spec with sources is refused.
pub fn lock<S: Store>(
    repo: &mut Repo<S>,
    text: &str,
    from: Origin,
    keys: &[Key],
    resolver: &mut impl Resolve<S>,
) -> Result<Lock, Error> {
    lock_with(repo, text, from, keys, &[], resolver)
}

/// [`lock`], with `loaders` for the spec's `source.<name>.` entries: each
/// source's `as` must name one of them, and the keys it may set are that
/// loader's.
pub fn lock_with<S: Store>(
    repo: &mut Repo<S>,
    text: &str,
    from: Origin,
    keys: &[Key],
    loaders: &[Loader],
    resolver: &mut impl Resolve<S>,
) -> Result<Lock, Error> {
    let mut origins = String::new();
    let mut seen = BTreeSet::new();
    let (head, mut merged) = compose(repo, text, &from, resolver, &mut seen, &mut origins, 0)?;
    if head.kind == SpecKind::Template {
        return Err(Error::Spec(
            "a Template is filled in by a spec that uses it, not locked itself".into(),
        ));
    }
    if matches!(
        head.kind,
        SpecKind::View | SpecKind::Design | SpecKind::Output | SpecKind::Project
    ) {
        return Err(Error::Spec(format!(
            "a {} is read where it is drawn (E560), not locked",
            head.kind.name()
        )));
    }
    if head.kind == SpecKind::Render {
        return Err(Error::Spec(
            "a Render spec is lowered to a chain graph and drawn (artifacts.rs), not locked".into(),
        ));
    }

    let mut registry: BTreeMap<String, Key> =
        keys.iter().map(|k| (k.name.to_string(), *k)).collect();
    // Defaults that depend on the source (a source sits at its own name).
    let mut source_defaults: BTreeMap<String, String> = BTreeMap::new();
    let source_key = |doc, ty| Key {
        name: "",
        ty,
        default: "~",
        doc,
        since: "",
    };
    let names: BTreeSet<String> = merged
        .keys()
        .filter_map(|k| k.strip_prefix(SOURCE)?.strip_prefix('.')?.split_once('.'))
        .map(|(name, _)| name.to_string())
        .collect();
    match head.kind {
        SpecKind::Build if !names.is_empty() => {
            return Err(Error::Spec(format!(
                "a Build names its inputs as references; sources ({}) go in a Load or a Case",
                names.iter().cloned().collect::<Vec<_>>().join(", ")
            )));
        }
        SpecKind::Load if names.is_empty() => {
            return Err(Error::Spec(format!(
                "a Load names at least one source ({SOURCE}.<name>.from and .as)"
            )));
        }
        _ => {}
    }
    let mut chosen = BTreeMap::new();
    for name in &names {
        let base = format!("{SOURCE}.{name}");
        registry.insert(
            format!("{base}.from"),
            source_key("where the source is", Ty::AnyRef),
        );
        registry.insert(
            format!("{base}.as"),
            source_key("the loader that reads it", Ty::Loader),
        );
        // Where lowering puts it (E516): in the tree at `at`, which is its
        // name unless it is a graph node, and as the node `label` of the
        // graph at `graph`, with `edges` to other nodes.
        let in_graph = matches!(
            merged.get(&format!("{base}.graph")),
            Some((Value::Str(g) | Value::Word(g), _)) if !g.is_empty()
        );
        let (named, empty) = (format!("\"{name}\""), "\"\"".to_string());
        for (k, doc, ty, default) in [
            (
                "at",
                "where in the tree lowering puts it (\"\": nowhere)",
                Ty::Str,
                if in_graph {
                    empty.clone()
                } else {
                    named.clone()
                },
            ),
            (
                "graph",
                "the graph lowering makes it a node of (\"\": none)",
                Ty::Str,
                empty.clone(),
            ),
            (
                "label",
                "its node's label in that graph",
                Ty::Str,
                if in_graph { named } else { empty },
            ),
            (
                "needs",
                "the sources lowered before it, whose output its loader reads",
                Ty::List(&Ty::Str),
                "[]".to_string(),
            ),
        ] {
            registry.insert(format!("{base}.{k}"), source_key(doc, ty));
            source_defaults.insert(format!("{base}.{k}"), default);
        }
        let edges = format!("{base}.edges.");
        let edge_keys: Vec<String> = merged
            .keys()
            .filter(|k| k.starts_with(&edges))
            .cloned()
            .collect();
        for k in edge_keys {
            // One node is a list of one, so both spellings lock the same.
            if let Some((v, _)) = merged.get_mut(&k)
                && !matches!(v, Value::List(_) | Value::Unset)
            {
                *v = Value::List(vec![v.clone()]);
            }
            registry.insert(
                k,
                source_key("the nodes its node has edges to", Ty::List(&Ty::Str)),
            );
        }
        if let Some((Value::Word(w) | Value::Str(w), _)) = merged.get(&format!("{base}.as")) {
            let Some(l) = loaders.iter().find(|l| l.name == w) else {
                let known: Vec<&str> = loaders.iter().map(|l| l.name).collect();
                return Err(Error::Spec(format!(
                    "{base}.as: no loader {w} (loaders: {})",
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                )));
            };
            for k in l.keys {
                if PLACEMENT.contains(&k.name.split('.').next().unwrap_or("")) {
                    return Err(Error::Spec(format!(
                        "loader {}: {} names where a source goes, not how it is read",
                        l.name, k.name
                    )));
                }
                registry.insert(format!("{base}.{}", k.name), *k);
            }
            chosen.insert(name.to_string(), l.name);
        }
    }
    let unknown: Vec<&str> = merged
        .keys()
        .filter(|k| !registry.contains_key(k.as_str()))
        .map(|k| k.as_str())
        .collect();
    if !unknown.is_empty() {
        return Err(Error::Spec(format!("unknown keys: {}", unknown.join(", "))));
    }
    let mut out = String::from(HEADER);
    let (mut inputs, mut unset) = (BTreeMap::new(), Vec::new());
    let mut values = BTreeMap::new();
    for (name, key) in &registry {
        let name = name.as_str();
        let (mut value, src) = match merged.get(name) {
            Some((v, src)) => (v.clone(), src.clone()),
            None => {
                let default = source_defaults
                    .get(name)
                    .map_or(key.default, String::as_str);
                let v = parse_value(default)
                    .map_err(|e| Error::Spec(format!("{name}: bad default: {e}")))?;
                (v, Origin::Store)
            }
        };
        value = fit(key.ty, value).map_err(|e| Error::Spec(format!("{name}: {e}")))?;
        if value == Value::Unset {
            unset.push(name);
            continue;
        }
        let refs: Vec<(String, &mut Value)> = match &mut value {
            Value::List(vs) => vs
                .iter_mut()
                .enumerate()
                .map(|(i, v)| (format!("{name}.{i}"), v))
                .collect(),
            v => vec![(name.to_string(), v)],
        };
        for (slot, v) in refs {
            if let Value::Ref(r) = v {
                let (kind, id) = resolve_kind(repo, resolver, r, &src)?;
                writeln!(origins, "{slot}={r}").unwrap();
                inputs.insert(slot, (kind, id));
                r.loc = Loc::Id(id);
            }
        }
        writeln!(out, "  {name}: {value}").unwrap();
        values.insert(name, value);
    }
    if !unset.is_empty() {
        return Err(Error::Spec(format!("not filled in: {}", unset.join(", "))));
    }
    let mut sources = BTreeMap::new();
    for (name, loader) in chosen {
        let base = format!("{SOURCE}.{name}.");
        let own: BTreeMap<&str, &Value> = values
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(&base)?, v)))
            .collect();
        let params = own
            .iter()
            .filter(|(k, _)| !PLACEMENT.contains(&k.split('.').next().unwrap_or("")))
            .map(|(k, v)| (k.to_string(), (*v).clone()))
            .collect();
        let text = |k: &str| match own.get(k) {
            Some(Value::Str(s)) => s.clone(),
            _ => String::new(),
        };
        let words = |v: &Value| match v {
            Value::List(vs) => vs
                .iter()
                .filter_map(|v| match v {
                    Value::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let edges: BTreeMap<String, Vec<String>> = own
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix("edges.")?.to_string(), words(v))))
            .collect();
        let (at, graph, label) = (text("at"), text("graph"), text("label"));
        for (k, path) in [("at", &at), ("graph", &graph)] {
            if !path.is_empty() {
                split_path(path)
                    .map_err(|_| Error::Spec(format!("{base}{k}: bad path {path:?}")))?;
            }
        }
        let node = if graph.is_empty() {
            if !label.is_empty() || !edges.is_empty() {
                return Err(Error::Spec(format!(
                    "{base}label and {base}edges place a node in a graph; name it in {base}graph"
                )));
            }
            None
        } else {
            if label.is_empty() || edges.values().flatten().any(String::is_empty) {
                return Err(Error::Spec(format!("{base}: a node's label is not empty")));
            }
            Some(Place {
                graph,
                label,
                edges,
            })
        };
        let source = Source {
            loader: loader.into(),
            input: inputs[&format!("{base}from")],
            params,
            at: (!at.is_empty()).then_some(at),
            node,
            needs: own.get("needs").map(|v| words(v)).unwrap_or_default(),
        };
        sources.insert(name, source);
    }
    check_places(&sources)?;
    lower_order(&sources)?;
    let id = Id::of_content(out.as_bytes());
    Ok(Lock {
        text: out,
        id,
        inputs,
        origins,
        sources,
        kind: head.kind,
        meta: head.meta,
    })
}

/// Refuse sources that would land on each other: two at one path, one
/// inside another, a source where a graph is, or two nodes with one label.
fn check_places(sources: &BTreeMap<String, Source>) -> Result<(), Error> {
    let mut paths: Vec<(&str, String)> = Vec::new();
    let mut graphs: BTreeMap<&str, &str> = BTreeMap::new();
    let mut labels = BTreeMap::new();
    for (name, s) in sources {
        if let Some(at) = &s.at {
            paths.push((at, format!("{SOURCE}.{name}.at")));
        }
        if let Some(p) = &s.node {
            if graphs.insert(&p.graph, name).is_none() {
                paths.push((&p.graph, format!("the graph {}", p.graph)));
            }
            if let Some(other) = labels.insert((&p.graph, &p.label), name) {
                return Err(Error::Spec(format!(
                    "{SOURCE}.{other} and {SOURCE}.{name} both make node {:?} of {}",
                    p.label, p.graph
                )));
            }
        }
    }
    let parts = |p: &str| {
        p.split('/')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect::<Vec<_>>()
    };
    for (i, (a, wa)) in paths.iter().enumerate() {
        for (b, wb) in &paths[i + 1..] {
            let (pa, pb) = (parts(a), parts(b));
            if pa.starts_with(&pb) || pb.starts_with(&pa) {
                return Err(Error::Spec(format!("{wa} ({a}) and {wb} ({b}) overlap")));
            }
        }
    }
    Ok(())
}

/// The order lowering runs sources in: each after the sources it needs,
/// otherwise by name. Refuses a need that is not a source, a source that
/// needs itself and a cycle.
fn lower_order(sources: &BTreeMap<String, Source>) -> Result<Vec<String>, Error> {
    for (name, s) in sources {
        for n in &s.needs {
            if n == name || !sources.contains_key(n) {
                return Err(Error::Spec(format!(
                    "{SOURCE}.{name}.needs: {n} is not another source"
                )));
            }
        }
    }
    let mut order = Vec::new();
    let mut done = BTreeSet::new();
    while done.len() < sources.len() {
        let ready: Vec<&String> = sources
            .iter()
            .filter(|(n, s)| !done.contains(*n) && s.needs.iter().all(|d| done.contains(d)))
            .map(|(n, _)| n)
            .collect();
        if ready.is_empty() {
            let left: Vec<&str> = sources
                .keys()
                .filter(|n| !done.contains(*n))
                .map(String::as_str)
                .collect();
            return Err(Error::Spec(format!(
                "sources need each other in a cycle: {}",
                left.join(", ")
            )));
        }
        for n in ready {
            done.insert(n.clone());
            order.push(n.clone());
        }
    }
    Ok(order)
}

/// Resolve `r` and check it is the kind of content its kind names.
fn resolve_kind<S: Store>(
    repo: &mut Repo<S>,
    resolver: &mut impl Resolve<S>,
    r: &Ref,
    from: &Origin,
) -> Result<(Kind, Id), Error> {
    let (kind, id) = resolver.resolve(repo, r, from)?;
    if kind != r.kind.stored() {
        return Err(Error::Spec(format!(
            "{r}: is a {kind:?}, not a {}",
            r.kind.name()
        )));
    }
    if r.kind == RefKind::Case {
        at_path(repo, id, CASE_SPEC)
            .map_err(|_| Error::Spec(format!("{r}: no {CASE_SPEC} at its root")))?;
    }
    Ok((kind, id))
}

/// Entries by key, each with the origin of the spec that set it.
type Entries = BTreeMap<String, (Value, Origin)>;

/// The spec in `text` (its entries left empty) and its entries after its
/// `use` lines, each with the origin of the spec that set it.
fn compose<S: Store>(
    repo: &mut Repo<S>,
    text: &str,
    from: &Origin,
    resolver: &mut impl Resolve<S>,
    seen: &mut BTreeSet<Id>,
    origins: &mut String,
    depth: usize,
) -> Result<(Spec, Entries), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Spec(format!("`use` deeper than {MAX_DEPTH}")));
    }
    let mut spec = Spec::parse(text)?;
    let mut merged = BTreeMap::new();
    for u in &spec.uses {
        if !matches!(u.kind, RefKind::Template | RefKind::Case) {
            return Err(Error::Spec(format!("use {u}: takes a template or a case")));
        }
        let (_, id) = resolve_kind(repo, resolver, u, from)?;
        let spec_id = match u.kind {
            RefKind::Case => at_path(repo, id, CASE_SPEC)?.1,
            _ => id,
        };
        if !seen.insert(spec_id) {
            return Err(Error::Spec(format!("use {u}: used twice or in a cycle")));
        }
        writeln!(origins, "use={u} id:{spec_id}").unwrap();
        let base = String::from_utf8(repo.read_content(&spec_id)?)
            .map_err(|_| Error::Spec(format!("use {u}: not text")))?;
        let (used, entries) = compose(
            repo,
            &base,
            &Origin::Store,
            resolver,
            seen,
            origins,
            depth + 1,
        )?;
        let wanted = match u.kind {
            RefKind::Case => SpecKind::Case,
            _ => SpecKind::Template,
        };
        if used.kind != wanted {
            return Err(Error::Spec(format!(
                "use {u}: is a {}, not a {}",
                used.kind.name(),
                wanted.name()
            )));
        }
        merged.extend(entries);
    }
    for (k, v) in std::mem::take(&mut spec.entries) {
        merged.insert(k, (v, from.clone()));
    }
    Ok((spec, merged))
}

impl Lock {
    /// Store the lock with its inputs as one tree (`lock`, `metadata`: the
    /// locked spec's kind and metadata, `origins`, `inputs/<key>`) and commit it on `specs/<name>`, so the inputs live
    /// as long as the ref. Committing the same lock again changes nothing.
    pub fn commit<S: Store>(&self, repo: &mut Repo<S>, name: &str) -> Result<Id, Error> {
        let lock = repo.put_content(self.text.as_bytes())?.id;
        debug_assert_eq!(lock, self.id);
        let origins = repo.put_content(self.origins.as_bytes())?.id;
        let metadata = repo
            .put_content(head_text(self.kind, &self.meta).as_bytes())?
            .id;
        let inputs: Vec<TreeEntry> = self
            .inputs
            .iter()
            .map(|(k, (kind, id))| TreeEntry {
                name: k.clone(),
                kind: *kind,
                id: *id,
            })
            .collect();
        let mut entries = vec![
            TreeEntry {
                name: "lock".into(),
                kind: Kind::File,
                id: lock,
            },
            TreeEntry {
                name: "metadata".into(),
                kind: Kind::File,
                id: metadata,
            },
            TreeEntry {
                name: "origins".into(),
                kind: Kind::File,
                id: origins,
            },
        ];
        if !inputs.is_empty() {
            let id = repo.put(&Object::tree(inputs)?)?;
            entries.push(TreeEntry {
                name: "inputs".into(),
                kind: Kind::Tree,
                id,
            });
        }
        let tree = repo.put(&Object::tree(entries)?)?;
        let rf = format!("{SPECS_REF}/{name}");
        if let Ok(head) = repo.resolve(&rf)
            && let Object::Commit(c) = repo.get(&head)?
            && c.tree == tree
        {
            return Ok(head);
        }
        repo.commit(&rf, tree, &format!("lock {}", self.id))
    }

    /// Load every source the way the lock says and commit what the loaders
    /// make onto `into`, with a `spec: <lock id>` trailer in the message;
    /// the lock and its inputs are kept on `specs/<into>`. `run` reads one
    /// source with its loader and stores what it makes. Each commit a load
    /// makes names the lock that made it ([`built_with`]), so loaded data
    /// says how it was loaded. [`Lock::lower`], for loaders that read no
    /// other source's output.
    pub fn load<S: Store>(
        &self,
        repo: &mut Repo<S>,
        into: &str,
        message: &str,
        mut run: impl FnMut(&mut Repo<S>, &str, &Source) -> Result<(Kind, Id), Error>,
    ) -> Result<Id, Error> {
        self.lower(repo, into, message, |repo, name, src, _| {
            run(repo, name, src)
        })
    }

    /// Lower every source into the tree on `into` (E516): run each source's
    /// loader, after the sources it `needs`, with their outputs, then put
    /// what it makes where the lock places it, in the tree at its `at` and
    /// as its node of its `graph` (made if missing), and commit the result
    /// on top of what `into` holds, so lowered sources join the content
    /// and graphs already there rather than replace them. A node stands for
    /// a file's content or for a tree or graph object; its edges go to
    /// labels of the same graph, and an edge to a label the graph does not
    /// have refuses the whole lowering before anything is committed.
    /// Lowering adds edges only from the nodes it places; it plugs into a
    /// graph by placing a node at a label other nodes already point at.
    pub fn lower<S: Store>(
        &self,
        repo: &mut Repo<S>,
        into: &str,
        message: &str,
        mut run: impl FnMut(
            &mut Repo<S>,
            &str,
            &Source,
            &BTreeMap<String, (Kind, Id)>,
        ) -> Result<(Kind, Id), Error>,
    ) -> Result<Id, Error> {
        if self.sources.is_empty() {
            return Err(Error::Spec(
                "nothing to load: the spec has no sources".into(),
            ));
        }
        let mut made: BTreeMap<String, (Kind, Id)> = BTreeMap::new();
        for name in lower_order(&self.sources)? {
            let src = &self.sources[&name];
            let needs = src.needs.iter().map(|n| (n.clone(), made[n])).collect();
            let out = run(repo, &name, src, &needs)?;
            made.insert(name, out);
        }
        let mut root = match repo.resolve(into) {
            Ok(head) => match repo.get(&head)? {
                Object::Commit(c) => Some(c.tree),
                _ => return Err(Error::WrongKind(head)),
            },
            Err(Error::InvalidName(_)) => None,
            Err(e) => return Err(e),
        };
        type Edits = BTreeMap<String, Option<GraphNode>>;
        let mut nodes: BTreeMap<&str, (Edits, Vec<&Place>)> = BTreeMap::new();
        for (name, src) in &self.sources {
            let (kind, id) = made[name];
            if let Some(at) = &src.at {
                root = Some(put_at(repo, root, at, kind, id)?);
            }
            if let Some(p) = &src.node {
                let target = match kind {
                    Kind::File => Target::Content(Arg::Whole(id)),
                    _ => Target::Object(id),
                };
                let edges = p
                    .edges
                    .iter()
                    .flat_map(|(label, tos)| {
                        tos.iter().map(|to| Edge {
                            to: node_key(to),
                            label: label.clone(),
                        })
                    })
                    .collect();
                let node = GraphNode {
                    label: p.label.clone(),
                    target,
                    edges,
                };
                let (edits, places) = nodes.entry(&p.graph).or_default();
                edits.insert(p.label.clone(), Some(node));
                places.push(p);
            }
        }
        let mut dangling = Vec::new();
        for (path, (edits, places)) in nodes {
            let graph = match root.map(|r| at_path(repo, r, path)) {
                Some(Ok((Kind::Graph, g))) => g,
                Some(Ok((kind, _))) => {
                    return Err(Error::Spec(format!("{path}: is a {kind:?}, not a graph")));
                }
                _ => repo.put_graph(Vec::new())?,
            };
            let graph = repo.graph_edit(&graph, edits)?;
            for p in places {
                for (label, tos) in &p.edges {
                    for to in tos {
                        if repo.graph_node(&graph, to)?.is_none() {
                            dangling.push(format!("{path}: {} -{label}-> {to}", p.label));
                        }
                    }
                }
            }
            root = Some(put_at(repo, root, path, Kind::Graph, graph)?);
        }
        if !dangling.is_empty() {
            return Err(Error::Spec(format!(
                "edges to nodes the graph does not have: {}",
                dangling.join("; ")
            )));
        }
        let tree = match root {
            Some(r) => r,
            None => repo.put(&Object::tree(Vec::new())?)?,
        };
        self.commit(repo, into)?;
        let trailer = format!("{SPEC_TRAILER}{}", self.id);
        let message = if message.is_empty() {
            trailer
        } else {
            format!("{message}\n\n{trailer}")
        };
        repo.commit(into, tree, &message)
    }
}

/// Tree `root` (`None`: empty) with `kind`/`id` at `path`, making the
/// folders on the way; a file on the way is refused, not replaced.
fn put_at<S: Store>(
    repo: &mut Repo<S>,
    root: Option<Id>,
    path: &str,
    kind: Kind,
    id: Id,
) -> Result<Id, Error> {
    fn go<S: Store>(
        repo: &mut Repo<S>,
        root: Option<Id>,
        parts: &[&str],
        path: &str,
        kind: Kind,
        id: Id,
    ) -> Result<Id, Error> {
        let mut entries = match root {
            Some(r) => match repo.get(&r)? {
                Object::Tree(es) => es,
                _ => return Err(Error::WrongKind(r)),
            },
            None => Vec::new(),
        };
        let (name, rest) = (parts[0], &parts[1..]);
        let (kind, id) = if rest.is_empty() {
            (kind, id)
        } else {
            let sub = match entries.iter().find(|e| e.name == name) {
                Some(e) if e.kind == Kind::Tree => Some(e.id),
                Some(e) => {
                    return Err(Error::Spec(format!(
                        "{path}: {name} is a {:?}, not a folder",
                        e.kind
                    )));
                }
                None => None,
            };
            (Kind::Tree, go(repo, sub, rest, path, kind, id)?)
        };
        entries.retain(|e| e.name != name);
        entries.push(TreeEntry {
            name: name.to_string(),
            kind,
            id,
        });
        repo.put(&Object::tree(entries)?)
    }
    go(repo, root, &split_path(path)?, path, kind, id)
}

/// The trailer a load writes as the last line of each commit's message.
pub const SPEC_TRAILER: &str = "spec: ";

/// The lock a load commit was made with: the id in its `spec:` trailer, if
/// it has one.
pub fn built_with<S: Store>(repo: &Repo<S>, commit: &Id) -> Result<Option<Id>, Error> {
    let Object::Commit(c) = repo.get(commit)? else {
        return Err(Error::WrongKind(*commit));
    };
    Ok(c.message
        .lines()
        .next_back()
        .and_then(|l| l.strip_prefix(SPEC_TRAILER))
        .and_then(|h| h.trim().parse().ok()))
}

/// `lock`'s text with every key of `keys` at its default left out, laid
/// out as [`Spec::text`] lays it out (E714). Locking it again under the
/// same keys gives `lock` back, since a lock takes each key it is not
/// given at its default; a reader that takes a missing key at its default
/// reads the same settings from either. Keys not in `keys` stay.
pub fn sparse(lock: &str, keys: &[Key]) -> Result<String, Error> {
    let mut spec = Spec::parse(lock)?;
    spec.entries.retain(|name, v| {
        let Some(key) = keys.iter().find(|k| k.name == name) else {
            return true;
        };
        // Both fitted to the key's type, as a lock fits them: a lock
        // writes `off` quoted, which reads back as text.
        match (
            parse_value(key.default).and_then(|d| fit(key.ty, d)),
            fit(key.ty, v.clone()),
        ) {
            (Ok(d), Ok(v)) => d != v,
            _ => true,
        }
    });
    Ok(spec.text())
}

/// Every key with its type, default and doc, as a `Build` spec with no
/// values set: what `ikam spec defaults` would print.
pub fn defaults(keys: &[Key]) -> String {
    let mut keys = keys.to_vec();
    keys.sort_by_key(|k| k.name);
    let mut out = format!("apiVersion: {API_VERSION}\nkind: Build\nspec:\n");
    for k in keys {
        let since = if k.since.is_empty() {
            String::new()
        } else {
            format!(" ({})", k.since)
        };
        writeln!(
            out,
            "  # {}{since}; {:?}\n  {}: {}",
            k.doc, k.ty, k.name, k.default
        )
        .unwrap();
    }
    out
}
