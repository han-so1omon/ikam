//! Build specs: the parameters and methods a build uses, given at run time
//! as text that is stored, versioned and shared like any other content
//! (E510, E511; design in `docs/plans/2026-11-29-build-specs.md`).
//!
//! A spec is lines of `key = value`, `use <ref>` and `#` comments:
//!
//! ```text
//! use template:templates/search.spec@main
//! search.bm25.k1 = 1.2
//! search.bm25.b = 0.75
//! search.terms.stem = porter
//! search.query.drop = file:local:stopwords.txt
//! ```
//!
//! A value is a number, `true`/`false`, a word naming a variant, a quoted
//! string, a list `[a, b]`, a reference `<kind>:<locator>`, `none` (no
//! reference), or `?` (to be filled in: a template's holes). Reference kinds
//! are `file`, `corpus` (a tree), `case` (a tree with `case.spec` at its
//! root) and `template` (a spec to start from). Locators are `id:<hex>`, a
//! store path with an optional `@rev` (default `main`), `local:<path>`
//! (read from disk next to the spec and ingested; only in a spec read from
//! disk), `share:<alias>/<share>/<path>` (resolved by a host), or
//! `url:<https url>#id=<hex>` (a download pinned by content id; it resolves
//! here once those bytes are stored, and a fetching resolver gets them).
//!
//! Sources say "load from here like this". `source.<name>.from` is a
//! reference of any kind, `source.<name>.as` names a loader, and that
//! loader's own keys follow under the same prefix:
//!
//! ```text
//! source.invoices.from = file:local:invoices.csv
//! source.invoices.as = csv
//! source.invoices.delimiter = ";"
//! ```
//!
//! Loaders are a run-time list given to [`lock_with`]; a template can say
//! how (`as` and its keys) and leave `from` as a hole. [`Lock::load`] runs
//! the loaders and commits what they make with a `spec: <lock id>` trailer,
//! so loaded data names the lock that loaded it ([`built_with`]).
//!
//! `use` lines apply in order and the spec's own entries last; a later value
//! replaces an earlier one. Locking checks every key against the
//! component's registry ([`Key`]), fills the defaults (today's behaviour),
//! fails on any `?` left, stores every reference's content in the repository
//! and writes the canonical text: a header and one sorted `key=value` line
//! per registry key, references as `kind:id:<hex>`. That text's content id
//! is the build's identity: the same parameters and the same input bytes
//! give the same id wherever the inputs were read from.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::worktree::split_path;
use crate::{Error, Id, Kind, Object, Repo, Store, TreeEntry};

/// First line of a lock's canonical text.
pub const HEADER: &str = "ikam-spec/1";
/// Refs that hold locked specs, one per name: `specs/<name>`.
pub const SPECS_REF: &str = "specs";
/// The spec at the root of a `case:` tree.
pub const CASE_SPEC: &str = "case.spec";
/// Deepest chain of `use` lines followed.
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefKind {
    File,
    Corpus,
    Case,
    Template,
}

impl RefKind {
    const ALL: [(RefKind, &'static str); 4] = [
        (RefKind::File, "file"),
        (RefKind::Corpus, "corpus"),
        (RefKind::Case, "case"),
        (RefKind::Template, "template"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(k, _)| *k == self).unwrap().1
    }

    fn parse(s: &str) -> Option<RefKind> {
        Self::ALL.iter().find(|(_, n)| *n == s).map(|(k, _)| *k)
    }

    /// The stored kind a reference of this kind must resolve to.
    fn stored(self) -> Kind {
        match self {
            RefKind::File | RefKind::Template => Kind::File,
            RefKind::Corpus | RefKind::Case => Kind::Tree,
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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Num(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Word(w) => f.write_str(w),
            Value::Str(s) => {
                f.write_char('"')?;
                for c in s.chars() {
                    match c {
                        '"' => f.write_str("\\\"")?,
                        '\\' => f.write_str("\\\\")?,
                        '\n' => f.write_str("\\n")?,
                        c => f.write_char(c)?,
                    }
                }
                f.write_char('"')
            }
            Value::List(vs) => {
                f.write_char('[')?;
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_char(']')
            }
            Value::Ref(r) => write!(f, "{r}"),
            Value::Unset => f.write_char('?'),
        }
    }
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

/// A parsed spec: its `use` lines in order and its own entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec {
    pub uses: Vec<Ref>,
    pub entries: BTreeMap<String, Value>,
}

fn bad(line: usize, what: impl std::fmt::Display) -> Error {
    Error::Spec(format!("line {line}: {what}"))
}

impl Spec {
    pub fn parse(text: &str) -> Result<Spec, Error> {
        let mut spec = Spec::default();
        for (i, raw) in text.lines().enumerate() {
            let n = i + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(r) = line.strip_prefix("use ") {
                match parse_value(r.trim()).map_err(|e| bad(n, e))? {
                    Value::Ref(r) => spec.uses.push(r),
                    _ => return Err(bad(n, "`use` takes a reference")),
                }
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| bad(n, "expected key = value"))?;
            let key = key.trim();
            if !valid_key(key) {
                return Err(bad(n, format!("bad key {key:?}")));
            }
            let value = parse_value(value.trim()).map_err(|e| bad(n, e))?;
            if spec.entries.insert(key.into(), value).is_some() {
                return Err(bad(n, format!("{key} is set twice")));
            }
        }
        Ok(spec)
    }

    /// The spec as text: `use` lines, then entries sorted by key.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for r in &self.uses {
            writeln!(out, "use {r}").unwrap();
        }
        for (k, v) in &self.entries {
            writeln!(out, "{k} = {v}").unwrap();
        }
        out
    }
}

/// Drop a `#` comment: at the start of a line or after whitespace, outside
/// quotes.
fn strip_comment(line: &str) -> &str {
    let (mut quoted, mut escaped, mut prev_space) = (false, false, true);
    for (i, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted && prev_space => return &line[..i],
            _ => {}
        }
        prev_space = c.is_whitespace();
    }
    line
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

fn parse_value(s: &str) -> Result<Value, String> {
    let (v, rest) = value(s)?;
    if !rest.trim().is_empty() {
        return Err(format!("unexpected {:?} after the value", rest.trim()));
    }
    Ok(v)
}

/// One value from the start of `s`, and what follows it.
fn value(s: &str) -> Result<(Value, &str), String> {
    let s = s.trim_start();
    if let Some(mut rest) = s.strip_prefix('[') {
        let mut items = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix(']') {
                return Ok((Value::List(items), after));
            }
            if !items.is_empty() {
                rest = rest.strip_prefix(',').ok_or("expected , or ] in a list")?;
            }
            let (v, after) = value(rest)?;
            if matches!(v, Value::List(_) | Value::Unset) {
                return Err("a list holds plain values".into());
            }
            items.push(v);
            rest = after;
        }
    }
    if let Some(body) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = body.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return Ok((Value::Str(out), &body[i + 1..])),
                '\\' => match chars.next() {
                    Some((_, '"')) => out.push('"'),
                    Some((_, '\\')) => out.push('\\'),
                    Some((_, 'n')) => out.push('\n'),
                    _ => return Err("bad escape in a string".into()),
                },
                c => out.push(c),
            }
        }
        return Err("unterminated string".into());
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == ',' || c == ']')
        .unwrap_or(s.len());
    let (tok, rest) = s.split_at(end);
    Ok((token(tok)?, rest))
}

fn token(t: &str) -> Result<Value, String> {
    match t {
        "" => return Err("missing value".into()),
        "?" => return Ok(Value::Unset),
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if t.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.') {
        return match t.parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(Value::Num(n)),
            _ => Err(format!("bad number {t:?}")),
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
    if word {
        Ok(Value::Word(t.into()))
    } else {
        Err(format!("bad value {t:?}"))
    }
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

/// Check `v` against `ty`.
fn check(ty: Ty, v: &Value) -> Result<(), String> {
    let ok = match (ty, v) {
        (_, Value::Unset) => true,
        (Ty::Bool, Value::Bool(_)) | (Ty::Str, Value::Str(_)) | (Ty::Float, Value::Num(_)) => true,
        (Ty::Int, Value::Num(n)) => n.fract() == 0.0 && n.abs() < 2f64.powi(53),
        (Ty::Word(ws), Value::Word(w)) => {
            if !ws.contains(&w.as_str()) {
                return Err(format!("{w} is not one of {}", ws.join(", ")));
            }
            true
        }
        (Ty::Ref(_), Value::Word(w)) => w == "none",
        (Ty::Ref(k), Value::Ref(r)) => {
            if r.kind != k {
                return Err(format!(
                    "takes a {} reference, not {}",
                    k.name(),
                    r.kind.name()
                ));
            }
            true
        }
        (Ty::List(t), Value::List(vs)) => {
            for v in vs {
                check(*t, v)?;
            }
            true
        }
        (Ty::AnyRef, Value::Ref(_)) | (Ty::Loader, Value::Word(_)) => true,
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("{v} is not a {ty:?}"))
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
                ingest(repo, &dir.join(p))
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
    /// Canonical text: [`HEADER`], then one sorted `key=value` line per key.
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
}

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
    let merged = compose(repo, text, &from, resolver, &mut seen, &mut origins, 0)?;

    let mut registry: BTreeMap<String, Key> =
        keys.iter().map(|k| (k.name.to_string(), *k)).collect();
    let source_key = |doc, ty| Key {
        name: "",
        ty,
        default: "?",
        doc,
        since: "",
    };
    let names: BTreeSet<&str> = merged
        .keys()
        .filter_map(|k| k.strip_prefix(SOURCE)?.strip_prefix('.')?.split_once('.'))
        .map(|(name, _)| name)
        .collect();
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
        if let Some((Value::Word(w), _)) = merged.get(&format!("{base}.as")) {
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
    let mut out = format!("{HEADER}\n");
    let (mut inputs, mut unset) = (BTreeMap::new(), Vec::new());
    let mut values = BTreeMap::new();
    for (name, key) in &registry {
        let name = name.as_str();
        let (mut value, src) = match merged.get(name) {
            Some((v, src)) => (v.clone(), src.clone()),
            None => {
                let v = parse_value(key.default)
                    .map_err(|e| Error::Spec(format!("{name}: bad default: {e}")))?;
                (v, Origin::Store)
            }
        };
        check(key.ty, &value).map_err(|e| Error::Spec(format!("{name}: {e}")))?;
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
        writeln!(out, "{name}={value}").unwrap();
        values.insert(name, value);
    }
    if !unset.is_empty() {
        return Err(Error::Spec(format!("not filled in: {}", unset.join(", "))));
    }
    let mut sources = BTreeMap::new();
    for (name, loader) in chosen {
        let base = format!("{SOURCE}.{name}.");
        let params = values
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(&base)?, v)))
            .filter(|(k, _)| *k != "from" && *k != "as")
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let input = inputs[&format!("{base}from")];
        sources.insert(
            name,
            Source {
                loader: loader.into(),
                input,
                params,
            },
        );
    }
    let id = Id::of_content(out.as_bytes());
    Ok(Lock {
        text: out,
        id,
        inputs,
        origins,
        sources,
    })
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

/// Entries of `text` after its `use` lines, each with the origin of the spec
/// that set it.
fn compose<S: Store>(
    repo: &mut Repo<S>,
    text: &str,
    from: &Origin,
    resolver: &mut impl Resolve<S>,
    seen: &mut BTreeSet<Id>,
    origins: &mut String,
    depth: usize,
) -> Result<BTreeMap<String, (Value, Origin)>, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Spec(format!("`use` deeper than {MAX_DEPTH}")));
    }
    let spec = Spec::parse(text)?;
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
        merged.extend(compose(
            repo,
            &base,
            &Origin::Store,
            resolver,
            seen,
            origins,
            depth + 1,
        )?);
    }
    for (k, v) in spec.entries {
        merged.insert(k, (v, from.clone()));
    }
    Ok(merged)
}

impl Lock {
    /// Store the lock with its inputs as one tree (`lock`, `origins`,
    /// `inputs/<key>`) and commit it on `specs/<name>`, so the inputs live
    /// as long as the ref. Committing the same lock again changes nothing.
    pub fn commit<S: Store>(&self, repo: &mut Repo<S>, name: &str) -> Result<Id, Error> {
        let lock = repo.put_content(self.text.as_bytes())?.id;
        debug_assert_eq!(lock, self.id);
        let origins = repo.put_content(self.origins.as_bytes())?.id;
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
    /// make onto `into`, one entry per source name, with a `spec: <lock id>`
    /// trailer in the message; the lock and its inputs are kept on
    /// `specs/<into>`. `run` reads one source with its loader and stores
    /// what it makes. Each commit a load makes names the lock that made it
    /// ([`built_with`]), so loaded data says how it was loaded.
    pub fn load<S: Store>(
        &self,
        repo: &mut Repo<S>,
        into: &str,
        message: &str,
        mut run: impl FnMut(&mut Repo<S>, &str, &Source) -> Result<(Kind, Id), Error>,
    ) -> Result<Id, Error> {
        if self.sources.is_empty() {
            return Err(Error::Spec(
                "nothing to load: the spec has no sources".into(),
            ));
        }
        let mut entries = Vec::new();
        for (name, src) in &self.sources {
            let (kind, id) = run(repo, name, src)?;
            entries.push(TreeEntry {
                name: name.clone(),
                kind,
                id,
            });
        }
        let tree = repo.put(&Object::tree(entries)?)?;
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

/// Every key with its type, default and doc, as a spec with no values set:
/// what `ikam spec defaults` would print.
pub fn defaults(keys: &[Key]) -> String {
    let mut keys = keys.to_vec();
    keys.sort_by_key(|k| k.name);
    let mut out = String::new();
    for k in keys {
        let since = if k.since.is_empty() {
            String::new()
        } else {
            format!(" ({})", k.since)
        };
        writeln!(
            out,
            "# {}{since}; {:?}\n{} = {}",
            k.doc, k.ty, k.name, k.default
        )
        .unwrap();
    }
    out
}
