//! Access scopes as data (E991, library only, opt-in): who may do what to
//! which part of a project, written so that a person can read it back.
//!
//! A policy is a YAML document (`kind: Access`) or the same objects kept as
//! nodes of a graph (`access/...`, see [`Policy::to_nodes`]), so a change of
//! access is a change of the graph: versioned, diffed and merged like the
//! rest of a project's config (E711).
//!
//! - **Grants.** One grant is who (`allow:` or `deny:` subjects), what they
//!   can do (`can:` verbs or roles), on what (`on:` one selector), until
//!   when, and why. Subjects are `kind:name` words (`user:ana`,
//!   `group:reviewers`, `project:wood`, `token:ci`, `workload:db`), with
//!   `kind:*` and `*` for any; only `group:` has a meaning here (its
//!   members, from `groups:`).
//! - **Verbs and roles are data.** A verb implies others (`write` implies
//!   `propose`), a role is a named bundle; both ship as defaults that a
//!   policy may replace by name. `open` (a secret's value) and `run` (a
//!   workload) are implied by nothing, so even an owner needs a grant for
//!   them, as a key vault keeps its data plane apart from its management.
//! - **Selectors** use the share scope words (E315) where they exist:
//!   `project`, `path:GLOB`, `graph:PATH:PREFIX`, `records:START..END`,
//!   `fragments:ID,..`, plus `config:GLOB`, `secret:GLOB` and
//!   `semantic:NAME`. A glob's `*` stays within one `/` segment and `**`
//!   crosses them; a trailing `/` means everything under it (AppArmor's
//!   reading).
//! - **Semantic scopes** (`scopes:`) are a walk over a graph's links: start
//!   labels, the edge labels to follow (`~label` walks an edge backwards),
//!   a depth and a size cap. [`Policy::resolve`] turns one into a set of
//!   node labels and the content they name. A `pinned` scope keeps the set
//!   it was first resolved to, so the graph growing never widens a grant
//!   that nobody re-granted; a `follow` scope takes each new resolution,
//!   and covers nothing once it passes `max`. An unresolved scope covers
//!   nothing.
//! - **Deciding.** Nothing is allowed unless a grant allows it, and a
//!   matching `deny` wins over any allow. [`Policy::check`] names the grant
//!   that decided. Callers serving other people answer a refusal as if the
//!   thing did not exist.
//! - **Reading it back.** [`Policy::explain`] renders a grant as one
//!   sentence, [`Policy::who_can`] lists who may do something to a
//!   resource, [`Policy::what`] lists what a subject may do, and
//!   [`Policy::within`] says whether one grant only narrows another, the
//!   rule a delegated grant (`share`) must follow.
//!
//! Nothing here runs unless a caller asks; no server reads it yet.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::spec::{Node as Y, yaml, yaml_text};
use crate::{Arg, Edge, Error, Node, Target, node_key};

/// The shipped verbs and roles, read under every policy (a policy entry of
/// the same name replaces one).
pub const DEFAULTS: &str = "\
apiVersion: ikam/v1
kind: Access
spec:
  verbs:
    see: []
    read: [see]
    propose: [read]
    write: [propose]
    merge: [read]
    share: [read]
    own: [write, merge, share]
    open: []
    run: []
  roles:
    viewer: [read]
    editor: [write]
    owner: [own]
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    Project,
    Path(String),
    Graph { path: String, prefix: String },
    Records { start: String, end: Option<String> },
    Fragments(BTreeSet<String>),
    Config(String),
    Secret(String),
    Semantic(String),
}

/// One thing a request touches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resource {
    File(String),
    Node {
        graph: String,
        label: String,
    },
    Record(String),
    /// A content id, as hex.
    Fragment(String),
    Config(String),
    Secret(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub name: String,
    pub deny: bool,
    pub who: Vec<String>,
    pub can: Vec<String>,
    pub on: Selector,
    /// Seconds since the Unix epoch from which the grant no longer applies.
    pub until: Option<u64>,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Semantic {
    pub graph: String,
    pub from: Vec<String>,
    pub follow: Vec<String>,
    pub depth: u32,
    pub pinned: bool,
    pub max: usize,
}

/// A semantic scope as resolved: node labels, the content ids they name,
/// and an id over the labels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    pub labels: BTreeSet<String>,
    pub fragments: BTreeSet<String>,
    pub id: String,
}

/// What a resolution found against what the scope held before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drift {
    pub size: usize,
    pub added: usize,
    pub removed: usize,
    /// Whether the new set now applies (false for a pinned scope already
    /// resolved, and for a follow scope past its cap).
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    /// The grant that decided, if any did.
    pub by: Option<String>,
}

/// A graph's links as a semantic scope walks them.
pub trait Links {
    fn labels(&self, prefix: &str) -> Vec<String>;
    fn out(&self, label: &str) -> Vec<(String, String)>;
    fn inn(&self, label: &str) -> Vec<(String, String)>;
    /// The content id (hex) the node names, if any.
    fn content(&self, label: &str) -> Option<String>;
}

/// Links held in memory, from a graph's nodes or built by hand.
#[derive(Default)]
pub struct MemLinks {
    nodes: BTreeMap<String, Option<String>>,
    out: HashMap<String, Vec<(String, String)>>,
    inn: HashMap<String, Vec<(String, String)>>,
}

impl MemLinks {
    pub fn node(&mut self, label: &str, content: Option<String>) {
        self.nodes.insert(label.into(), content);
    }

    pub fn edge(&mut self, from: &str, label: &str, to: &str) {
        let e = |a: &str| (label.to_string(), a.to_string());
        self.out.entry(from.into()).or_default().push(e(to));
        self.inn.entry(to.into()).or_default().push(e(from));
    }

    /// A graph's nodes as links (an edge to a label not in the graph is
    /// dropped, as the graph cannot name it).
    pub fn from_graph(nodes: &[Node]) -> MemLinks {
        let keys: HashMap<[u8; 8], &str> = nodes
            .iter()
            .map(|n| (node_key(&n.label), n.label.as_str()))
            .collect();
        let mut m = MemLinks::default();
        for n in nodes {
            let c = match &n.target {
                Target::Content(Arg::Whole(id) | Arg::Range { id, .. }) => Some(id.to_hex()),
                _ => None,
            };
            m.node(&n.label, c);
            for e in &n.edges {
                if let Some(to) = keys.get(&e.to) {
                    m.edge(&n.label, &e.label, to);
                }
            }
        }
        m
    }
}

impl Links for MemLinks {
    fn labels(&self, prefix: &str) -> Vec<String> {
        self.nodes
            .range(prefix.to_string()..)
            .take_while(|(l, _)| l.starts_with(prefix))
            .map(|(l, _)| l.clone())
            .collect()
    }
    fn out(&self, label: &str) -> Vec<(String, String)> {
        self.out.get(label).cloned().unwrap_or_default()
    }
    fn inn(&self, label: &str) -> Vec<(String, String)> {
        self.inn.get(label).cloned().unwrap_or_default()
    }
    fn content(&self, label: &str) -> Option<String> {
        self.nodes.get(label).cloned().flatten()
    }
}

/// A policy: its own entries, read over [`DEFAULTS`].
#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub verbs: BTreeMap<String, Vec<String>>,
    pub roles: BTreeMap<String, Vec<String>>,
    pub groups: BTreeMap<String, Vec<String>>,
    pub scopes: BTreeMap<String, Semantic>,
    pub grants: Vec<Grant>,
    pub resolved: BTreeMap<String, Resolved>,
    /// Derived: each verb or role word and every verb it grants.
    implied: HashMap<String, BTreeSet<String>>,
    /// Derived: each subject and the groups it is in, transitively.
    member_of: HashMap<String, BTreeSet<String>>,
    /// Derived: grants by the subjects they name.
    by_subject: HashMap<String, Vec<usize>>,
    /// Derived: each verb's bit, and each grant's verbs as bits (a policy
    /// holds at most 64 verbs).
    bits: HashMap<String, u64>,
    masks: Vec<u64>,
}

fn bad(line: usize, what: impl std::fmt::Display) -> Error {
    Error::Spec(format!("access, line {line}: {what}"))
}

fn text(n: &Y) -> Result<String, Error> {
    match n {
        Y::Scalar(s, _, _) => Ok(s.clone()),
        _ => Err(bad(n.line(), "expected one value")),
    }
}

fn words(n: &Y) -> Result<Vec<String>, Error> {
    match n {
        Y::Seq(items, _) => items.iter().map(text).collect(),
        _ => Ok(vec![text(n)?]),
    }
}

fn map(n: &Y) -> Result<&[(String, usize, Y)], Error> {
    match n {
        Y::Map(e, _) => Ok(e),
        _ => Err(bad(n.line(), "expected a mapping")),
    }
}

fn word_map(n: &Y) -> Result<BTreeMap<String, Vec<String>>, Error> {
    map(n)?
        .iter()
        .map(|(k, _, v)| Ok((k.clone(), words(v)?)))
        .collect()
}

/// Days since 1970-01-01 of a civil date (Hinnant's algorithm).
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn month_days(y: i64, m: i64) -> i64 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days(ny, nm, 1) - days(y, m, 1)
}

/// `until`: a date (the grant holds through that day, UTC) or seconds.
fn parse_until(s: &str) -> Option<u64> {
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    let p: Vec<i64> = s
        .split('-')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    match p[..] {
        // A day the month holds: 2027-02-31 is refused, not read as March.
        [y, m, d] if (1..=12).contains(&m) && d >= 1 && d <= month_days(y, m) => {
            u64::try_from((days(y, m, d) + 1) * 86_400).ok()
        }
        _ => None,
    }
}

fn show_until(t: u64) -> String {
    if !t.is_multiple_of(86_400) {
        return t.to_string();
    }
    let target = t as i64 / 86_400 - 1;
    // Find the civil date by stepping from a year estimate.
    let mut y = 1970 + target.div_euclid(366);
    while days(y + 1, 1, 1) <= target {
        y += 1;
    }
    let mut m = 1;
    while m < 12 && days(y, m + 1, 1) <= target {
        m += 1;
    }
    format!("{y:04}-{m:02}-{:02}", target - days(y, m, 1) + 1)
}

impl Selector {
    pub fn parse(s: &str) -> Result<Selector, String> {
        if s == "project" {
            return Ok(Selector::Project);
        }
        let (kind, rest) = s
            .split_once(':')
            .ok_or("a selector is project or KIND:VALUE")?;
        let glob = |r: &str| {
            if r.is_empty() || r.split('/').any(|p| p == "." || p == "..") {
                Err(format!("not a pattern: {r:?}"))
            } else {
                Ok(r.to_string())
            }
        };
        Ok(match kind {
            "path" => Selector::Path(glob(rest)?),
            "config" => Selector::Config(glob(rest)?),
            "secret" => Selector::Secret(glob(rest)?),
            "semantic" => Selector::Semantic(rest.to_string()),
            "fragments" => Selector::Fragments(rest.split(',').map(String::from).collect()),
            "records" => {
                let (a, b) = rest.split_once("..").ok_or("records:START..END")?;
                Selector::Records {
                    start: a.into(),
                    end: (!b.is_empty()).then(|| b.into()),
                }
            }
            "graph" => {
                let (path, prefix) = rest.split_once(':').ok_or("graph:PATH:PREFIX")?;
                Selector::Graph {
                    path: path.into(),
                    prefix: prefix.into(),
                }
            }
            _ => {
                return Err("selector kinds: project, path, graph, records, fragments, \
                            config, secret, semantic"
                    .into());
            }
        })
    }

    fn word(&self) -> String {
        match self {
            Selector::Project => "project".into(),
            Selector::Path(g) => format!("path:{g}"),
            Selector::Config(g) => format!("config:{g}"),
            Selector::Secret(g) => format!("secret:{g}"),
            Selector::Semantic(n) => format!("semantic:{n}"),
            Selector::Fragments(f) => format!(
                "fragments:{}",
                f.iter().cloned().collect::<Vec<_>>().join(",")
            ),
            Selector::Records { start, end } => {
                format!("records:{start}..{}", end.as_deref().unwrap_or(""))
            }
            Selector::Graph { path, prefix } => format!("graph:{path}:{prefix}"),
        }
    }
}

/// Whether `s` matches glob `g`: `**` any run, `*` any run without `/`,
/// a trailing `/` everything under it.
pub fn glob(g: &str, s: &str) -> bool {
    if g.ends_with('/') {
        // Everything under it: some start of `s` matches `g` itself.
        return if g.contains('*') {
            (0..=s.len())
                .filter(|&i| s.is_char_boundary(i))
                .any(|i| glob(g.trim_end_matches('/'), &s[..i]) && s[i..].starts_with('/'))
        } else {
            s.starts_with(g)
        };
    }
    fn go(g: &[u8], s: &[u8]) -> bool {
        match g {
            [] => s.is_empty(),
            [b'*', b'*', rest @ ..] => (0..=s.len()).any(|i| go(rest, &s[i..])),
            [b'*', rest @ ..] => (0..=s.len())
                .take_while(|&i| i == 0 || s[i - 1] != b'/')
                .any(|i| go(rest, &s[i..])),
            [c, rest @ ..] => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    go(g.as_bytes(), s.as_bytes())
}

/// The literal start of a glob, before any `*`.
fn literal(g: &str) -> &str {
    &g[..g.find('*').unwrap_or(g.len())]
}

/// Whether every string glob `c` matches, `p` matches too (conservative:
/// equal, or `p` is everything under a prefix of `c`'s literal start).
fn glob_within(c: &str, p: &str) -> bool {
    if c == p || p == "**" {
        return true;
    }
    let under = p
        .strip_suffix("/**")
        .or_else(|| p.strip_suffix('/'))
        .filter(|d| !d.contains('*'));
    match under {
        Some(d) => literal(c).starts_with(&format!("{d}/")),
        // A `c` ending in `/` covers everything under it, which matching
        // `c` itself does not show (`notes/a/*` matches `notes/a/` but not
        // `notes/a/b/c`), so only the prefix rule above may accept it.
        None => !c.contains('*') && !c.ends_with('/') && glob(p, c),
    }
}

fn parse_semantic(n: &Y) -> Result<Semantic, Error> {
    let mut s = Semantic {
        graph: String::new(),
        from: vec![],
        follow: vec![],
        depth: 1,
        pinned: true,
        max: 10_000,
    };
    for (k, line, v) in map(n)? {
        let num = |v: &Y| {
            text(v)?
                .parse::<u64>()
                .map_err(|_| bad(*line, "expected a number"))
        };
        match k.as_str() {
            "graph" => s.graph = text(v)?,
            "from" => s.from = words(v)?,
            "follow" => s.follow = words(v)?,
            "depth" => s.depth = num(v)? as u32,
            "max" => s.max = num(v)? as usize,
            "mode" => {
                s.pinned = match text(v)?.as_str() {
                    "pinned" => true,
                    "follow" => false,
                    _ => return Err(bad(*line, "mode is pinned or follow")),
                }
            }
            _ => return Err(bad(*line, format!("unknown scope key {k:?}"))),
        }
    }
    if s.graph.is_empty() || s.from.is_empty() {
        return Err(bad(n.line(), "a scope needs graph and from"));
    }
    Ok(s)
}

fn parse_grant(n: &Y) -> Result<Grant, Error> {
    let mut g = Grant {
        name: String::new(),
        deny: false,
        who: vec![],
        can: vec![],
        on: Selector::Project,
        until: None,
        why: String::new(),
    };
    let mut on = false;
    for (k, line, v) in map(n)? {
        match k.as_str() {
            "name" => g.name = text(v)?,
            "allow" | "deny" => {
                if !g.who.is_empty() {
                    return Err(bad(*line, "a grant has one of allow or deny"));
                }
                g.deny = k == "deny";
                g.who = words(v)?;
            }
            "can" => g.can = words(v)?,
            "on" => {
                g.on = Selector::parse(&text(v)?).map_err(|e| bad(*line, e))?;
                on = true;
            }
            "until" => {
                g.until =
                    Some(parse_until(&text(v)?).ok_or_else(|| bad(*line, "until is YYYY-MM-DD"))?)
            }
            "why" => g.why = text(v)?,
            _ => return Err(bad(*line, format!("unknown grant key {k:?}"))),
        }
    }
    if g.name.is_empty() || g.who.is_empty() || g.can.is_empty() || !on {
        return Err(bad(
            n.line(),
            "a grant needs name, allow or deny, can and on",
        ));
    }
    Ok(g)
}

impl Policy {
    /// Read a policy document.
    pub fn parse(text: &str) -> Result<Policy, Error> {
        let mut p = Policy::default();
        p.read(text)?;
        p.derive()?;
        Ok(p)
    }

    fn read(&mut self, doc: &str) -> Result<(), Error> {
        let root = yaml(doc)?.ok_or_else(|| bad(1, "empty"))?;
        let mut spec = None;
        for (k, line, v) in map(&root)? {
            match (k.as_str(), v) {
                ("apiVersion", _) | ("metadata", _) => {}
                ("kind", v) if text(v)? == "Access" => {}
                ("spec", v) => spec = Some(v),
                _ => return Err(bad(*line, format!("unexpected {k:?} (kind is Access)"))),
            }
        }
        let Some(spec) = spec else { return Ok(()) };
        for (k, line, v) in map(spec)? {
            match k.as_str() {
                "verbs" => self.verbs.extend(word_map(v)?),
                "roles" => self.roles.extend(word_map(v)?),
                "groups" => self.groups.extend(word_map(v)?),
                "scopes" => {
                    for (name, _, s) in map(v)? {
                        self.scopes.insert(name.clone(), parse_semantic(s)?);
                    }
                }
                "grants" => {
                    let Y::Seq(items, _) = v else {
                        return Err(bad(*line, "grants is a list"));
                    };
                    for g in items {
                        self.grants.push(parse_grant(g)?);
                    }
                }
                _ => return Err(bad(*line, format!("unknown key {k:?}"))),
            }
        }
        Ok(())
    }

    /// Check the policy and build its lookups.
    fn derive(&mut self) -> Result<(), Error> {
        let mut base = Policy::default();
        base.read(DEFAULTS)?;
        let mut verbs = base.verbs;
        verbs.extend(self.verbs.clone());
        let mut roles = base.roles;
        roles.extend(self.roles.clone());
        let mut words: BTreeMap<String, Vec<String>> = verbs.clone();
        for (r, v) in &roles {
            if words.insert(r.clone(), v.clone()).is_some() {
                return Err(bad(1, format!("{r:?} is both a verb and a role")));
            }
        }
        self.implied.clear();
        for w in words.keys() {
            let (mut seen, mut visited) = (BTreeSet::new(), BTreeSet::new());
            let mut todo = vec![w.clone()];
            while let Some(x) = todo.pop() {
                let Some(next) = words.get(&x) else {
                    return Err(bad(1, format!("{x:?} is not a verb or role")));
                };
                if !visited.insert(x.clone()) {
                    continue;
                }
                if verbs.contains_key(&x) {
                    seen.insert(x);
                }
                todo.extend(next.iter().cloned());
            }
            self.implied.insert(w.clone(), seen);
        }
        // Each group's own groups (those it is a member of), then each
        // subject's groups, transitively.
        self.member_of.clear();
        let mut parents: HashMap<String, Vec<String>> = HashMap::new();
        for (g, members) in &self.groups {
            for m in members.iter().filter(|m| m.starts_with("group:")) {
                parents
                    .entry(m.clone())
                    .or_default()
                    .push(format!("group:{g}"));
            }
        }
        let mut up: HashMap<String, BTreeSet<String>> = HashMap::new();
        for g in self.groups.keys() {
            let mut seen = BTreeSet::new();
            let mut todo = vec![format!("group:{g}")];
            while let Some(x) = todo.pop() {
                if seen.insert(x.clone()) {
                    todo.extend(parents.get(&x).into_iter().flatten().cloned());
                }
            }
            up.insert(g.clone(), seen);
        }
        for (g, members) in &self.groups {
            for m in members {
                self.member_of
                    .entry(m.clone())
                    .or_default()
                    .extend(up[g].iter().cloned());
            }
        }
        if verbs.len() > 64 {
            return Err(bad(1, "a policy holds at most 64 verbs"));
        }
        self.bits = verbs
            .keys()
            .enumerate()
            .map(|(i, v)| (v.clone(), 1 << i))
            .collect();
        self.by_subject.clear();
        let mut names = BTreeSet::new();
        for (i, g) in self.grants.iter().enumerate() {
            if !names.insert(&g.name) {
                return Err(bad(1, format!("two grants are named {:?}", g.name)));
            }
            for c in &g.can {
                if !self.implied.contains_key(c) {
                    return Err(bad(
                        1,
                        format!("grant {}: {c:?} is not a verb or role", g.name),
                    ));
                }
            }
            if let Selector::Semantic(s) = &g.on
                && !self.scopes.contains_key(s)
            {
                return Err(bad(1, format!("grant {}: no scope {s:?}", g.name)));
            }
            for w in &g.who {
                self.by_subject.entry(w.clone()).or_default().push(i);
            }
        }
        self.masks = self
            .grants
            .iter()
            .map(|g| self.verbs_of(g).iter().map(|v| self.bits[v]).sum())
            .collect();
        Ok(())
    }

    /// Every verb a grant's `can` gives.
    pub fn verbs_of(&self, g: &Grant) -> BTreeSet<String> {
        g.can
            .iter()
            .flat_map(|c| self.implied[c].iter().cloned())
            .collect()
    }

    /// The words a subject is known by: itself, its groups, `kind:*`, `*`.
    fn names(&self, who: &str) -> Vec<String> {
        let mut out = vec![who.to_string(), "*".into()];
        if let Some((kind, _)) = who.split_once(':') {
            out.push(format!("{kind}:*"));
        }
        if let Some(gs) = self.member_of.get(who) {
            out.extend(gs.iter().cloned());
        }
        out
    }

    fn covers(&self, on: &Selector, r: &Resource) -> bool {
        match (on, r) {
            (Selector::Project, _) => true,
            (Selector::Path(g), Resource::File(p)) => glob(g, p),
            (Selector::Config(g), Resource::Config(l)) => glob(g, l),
            (Selector::Secret(g), Resource::Secret(n)) => glob(g, n),
            (Selector::Fragments(f), Resource::Fragment(id)) => f.contains(id),
            (Selector::Records { start, end }, Resource::Record(k)) => {
                k >= start && end.as_ref().is_none_or(|e| k < e)
            }
            (Selector::Graph { path, prefix }, Resource::Node { graph, label }) => {
                path == graph && label.starts_with(prefix.as_str())
            }
            (Selector::Semantic(s), r) => {
                let (Some(sc), Some(res)) = (self.scopes.get(s), self.resolved.get(s)) else {
                    return false;
                };
                match r {
                    Resource::Node { graph, label } => {
                        *graph == sc.graph && res.labels.contains(label)
                    }
                    Resource::Fragment(id) => res.fragments.contains(id),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn applies(&self, i: usize, bit: u64, r: &Resource, now: u64) -> bool {
        let g = &self.grants[i];
        self.masks[i] & bit != 0 && g.until.is_none_or(|t| now < t) && self.covers(&g.on, r)
    }

    /// Whether `who` may `verb` the resource at `now` (seconds): denied
    /// unless a grant allows it, and any matching deny wins.
    pub fn check(&self, who: &str, verb: &str, r: &Resource, now: u64) -> Decision {
        let mut allow = None;
        let bit = self.bits.get(verb).copied().unwrap_or(0);
        for n in self.names(who) {
            for &i in self.by_subject.get(&n).into_iter().flatten() {
                let g = &self.grants[i];
                if !self.applies(i, bit, r, now) {
                    continue;
                }
                if g.deny {
                    return Decision {
                        allowed: false,
                        by: Some(g.name.clone()),
                    };
                }
                allow.get_or_insert_with(|| g.name.clone());
            }
        }
        Decision {
            allowed: allow.is_some(),
            by: allow,
        }
    }

    /// Group members, transitively, with the groups themselves.
    fn expand(&self, who: &str, out: &mut BTreeSet<String>) {
        if !out.insert(who.to_string()) {
            return;
        }
        if let Some(ms) = who.strip_prefix("group:").and_then(|g| self.groups.get(g)) {
            for m in ms {
                self.expand(m, out);
            }
        }
    }

    /// Who may `verb` the resource, each with the grant that allows it
    /// (subjects a deny reaches are left out).
    pub fn who_can(&self, verb: &str, r: &Resource, now: u64) -> Vec<(String, String)> {
        let mut out = BTreeMap::new();
        let bit = self.bits.get(verb).copied().unwrap_or(0);
        for (i, g) in self.grants.iter().enumerate() {
            if g.deny || !self.applies(i, bit, r, now) {
                continue;
            }
            let mut subs = BTreeSet::new();
            for w in &g.who {
                self.expand(w, &mut subs);
            }
            for s in subs {
                if self.check(&s, verb, r, now).allowed {
                    out.entry(s).or_insert_with(|| g.name.clone());
                }
            }
        }
        out.into_iter().collect()
    }

    /// The grants that name `who`, directly or through a group, each as a
    /// sentence.
    pub fn what(&self, who: &str, now: u64) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.names(who)
            .iter()
            .flat_map(|n| self.by_subject.get(n).into_iter().flatten())
            .filter(|&&i| seen.insert(i))
            .map(|&i| &self.grants[i])
            .filter(|g| g.until.is_none_or(|t| now < t))
            .map(|g| self.explain(g))
            .collect()
    }

    fn subject(&self, w: &str) -> String {
        match w.split_once(':') {
            _ if w == "*" => "anyone".into(),
            Some((k, "*")) => format!("any {k}"),
            Some(("group", g)) => {
                let mut all = BTreeSet::new();
                self.expand(w, &mut all);
                let people: Vec<_> = all
                    .iter()
                    .filter(|s| !s.starts_with("group:"))
                    .map(|s| s.split_once(':').map_or(s.as_str(), |x| x.1))
                    .collect();
                format!("group {g} ({})", people.join(", "))
            }
            Some((k, n)) => format!("{k} {n}"),
            None => w.into(),
        }
    }

    fn selector(&self, on: &Selector) -> String {
        let pat = |what: &str, g: &str| match g.strip_suffix('/').or_else(|| g.strip_suffix("/**"))
        {
            Some(d) if !d.contains('*') => format!("{what} under {d}/"),
            _ if !g.contains('*') => format!("{what} {g}"),
            _ => format!("{what} matching {g}"),
        };
        match on {
            Selector::Project => "everything in the project".into(),
            Selector::Path(g) => pat("files", g),
            Selector::Config(g) => pat("config", g),
            Selector::Secret(g) => pat("secrets", g),
            Selector::Fragments(f) => format!("{} listed fragments", f.len()),
            Selector::Records { start, end } => match end {
                Some(e) => format!("records from {start:?} up to {e:?}"),
                None => format!("records from {start:?} on"),
            },
            Selector::Graph { path, prefix } => {
                format!("nodes of graph {path} whose labels start with {prefix:?}")
            }
            Selector::Semantic(n) => {
                let s = &self.scopes[n];
                let walk = if s.follow.is_empty() {
                    String::new()
                } else {
                    format!(
                        " and what {} reach in up to {} steps",
                        s.follow.join(", "),
                        s.depth
                    )
                };
                let held = match self.resolved.get(n) {
                    Some(r) if s.pinned => {
                        format!(", pinned to {} nodes ({})", r.labels.len(), &r.id[..12])
                    }
                    Some(r) => format!(", now {} nodes, following the graph", r.labels.len()),
                    None => ", not yet resolved, so nothing".into(),
                };
                format!(
                    "the {n} scope: {} in graph {}{walk}{held}",
                    s.from.join(", "),
                    s.graph
                )
            }
        }
    }

    /// One grant as a sentence a person can check.
    pub fn explain(&self, g: &Grant) -> String {
        let who: Vec<_> = g.who.iter().map(|w| self.subject(w)).collect();
        let can: Vec<_> = g
            .can
            .iter()
            .map(|c| {
                let v = &self.implied[c];
                if v.len() == 1 && v.contains(c) {
                    c.clone()
                } else {
                    format!("{c} ({})", v.iter().cloned().collect::<Vec<_>>().join(", "))
                }
            })
            .collect();
        let until = g
            .until
            .map(|t| format!(", until {}", show_until(t)))
            .unwrap_or_default();
        let why = if g.why.is_empty() {
            String::new()
        } else {
            format!(" Why: {}", g.why)
        };
        format!(
            "{}: {} may{} {} {}{until}.{why}",
            g.name,
            who.join(" and "),
            if g.deny { " not" } else { "" },
            can.join(" and "),
            self.selector(&g.on),
        )
    }

    /// Whether grant `c` only narrows grant `p`: no verb, resource or time
    /// beyond it (the rule for a grant made through `share`).
    pub fn within(&self, c: &Grant, p: &Grant) -> Result<(), String> {
        if c.deny || p.deny {
            return Err("only allows are delegated".into());
        }
        let (cv, pv) = (self.verbs_of(c), self.verbs_of(p));
        if let Some(v) = cv.difference(&pv).next() {
            return Err(format!("{v} is not in {}", p.name));
        }
        match (c.until, p.until) {
            (_, None) => {}
            (Some(a), Some(b)) if a <= b => {}
            _ => return Err(format!("it outlasts {}", p.name)),
        }
        let ok = match (&c.on, &p.on) {
            (_, Selector::Project) => true,
            (Selector::Path(a), Selector::Path(b))
            | (Selector::Config(a), Selector::Config(b))
            | (Selector::Secret(a), Selector::Secret(b)) => glob_within(a, b),
            (Selector::Graph { path: a, prefix: x }, Selector::Graph { path: b, prefix: y }) => {
                a == b && x.starts_with(y.as_str())
            }
            (Selector::Records { start: a, end: x }, Selector::Records { start: b, end: y }) => {
                a >= b
                    && match (x, y) {
                        (_, None) => true,
                        (Some(x), Some(y)) => x <= y,
                        _ => false,
                    }
            }
            (Selector::Fragments(a), Selector::Fragments(b)) => a.is_subset(b),
            (Selector::Fragments(a), Selector::Semantic(s)) => self
                .resolved
                .get(s)
                .is_some_and(|r| a.is_subset(&r.fragments)),
            (Selector::Semantic(a), Selector::Semantic(b)) => {
                a == b
                    || match (
                        self.resolved.get(a),
                        self.resolved.get(b),
                        self.scopes.get(a),
                    ) {
                        (Some(x), Some(y), Some(s)) => {
                            s.pinned
                                && self.scopes[b].graph == s.graph
                                && x.labels.is_subset(&y.labels)
                        }
                        _ => false,
                    }
            }
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(format!("its scope is not inside {}'s", p.name))
        }
    }

    /// Resolve semantic scope `name` over `links`. A pinned scope already
    /// resolved keeps its set; a follow scope past its cap covers nothing.
    pub fn resolve(&mut self, name: &str, links: &impl Links) -> Result<Drift, Error> {
        let s = self
            .scopes
            .get(name)
            .ok_or_else(|| bad(1, format!("no scope {name:?}")))?;
        let mut labels = BTreeSet::new();
        let mut front: Vec<String> = Vec::new();
        for f in &s.from {
            let hits = links.labels(literal(f));
            front.extend(hits.into_iter().filter(|l| glob(f, l)));
        }
        for _ in 0..=s.depth {
            let mut next = Vec::new();
            for l in front.drain(..) {
                if !labels.insert(l.clone()) {
                    continue;
                }
                for f in &s.follow {
                    let (back, want) = match f.strip_prefix('~') {
                        Some(w) => (true, w),
                        None => (false, f.as_str()),
                    };
                    let es = if back { links.inn(&l) } else { links.out(&l) };
                    next.extend(
                        es.into_iter()
                            .filter(|(e, _)| want == "*" || e == want)
                            .map(|x| x.1),
                    );
                }
            }
            front = next;
        }
        let fragments = labels.iter().filter_map(|l| links.content(l)).collect();
        let mut h = blake3::Hasher::new();
        for l in &labels {
            h.update(l.as_bytes());
            h.update(b"\n");
        }
        let new = Resolved {
            id: h.finalize().to_hex()[..32].to_string(),
            labels,
            fragments,
        };
        let old = self.resolved.get(name);
        let d = Drift {
            size: new.labels.len(),
            added: new
                .labels
                .iter()
                .filter(|l| old.is_none_or(|o| !o.labels.contains(*l)))
                .count(),
            removed: old.map_or(0, |o| o.labels.difference(&new.labels).count()),
            applied: !(s.pinned && old.is_some()) && new.labels.len() <= s.max,
        };
        if d.applied {
            self.resolved.insert(name.into(), new);
        } else if !s.pinned {
            self.resolved.insert(name.into(), Resolved::default());
        }
        Ok(d)
    }

    /// The policy as graph nodes (its own entries, not the defaults), sorted
    /// by label: each object one node whose payload is its YAML, with
    /// `member`, `who`, `can` and `scope` edges to index nodes, so who can
    /// reach what is also a walk over the graph.
    pub fn to_nodes(&self) -> Vec<Node> {
        let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
        let flow = |ws: &[String]| {
            format!(
                "[{}]",
                ws.iter()
                    .map(|w| yaml_text(w))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut put = |label: String, body: Option<String>, edges: Vec<(&str, String)>| {
            for (_, to) in &edges {
                nodes.entry(to.clone()).or_insert_with(|| Node {
                    label: to.clone(),
                    target: Target::None,
                    edges: vec![],
                });
            }
            let mut edges: Vec<Edge> = edges
                .into_iter()
                .map(|(e, to)| Edge {
                    to: node_key(&to),
                    label: e.into(),
                })
                .collect();
            edges.sort();
            edges.dedup();
            let target = body.map_or(Target::None, |b| Target::Inline(b.into_bytes()));
            nodes.insert(
                label.clone(),
                Node {
                    label,
                    target,
                    edges,
                },
            );
        };
        for (k, v) in &self.verbs {
            put(format!("access/verb/{k}"), Some(flow(v)), vec![]);
        }
        for (k, v) in &self.roles {
            put(format!("access/role/{k}"), Some(flow(v)), vec![]);
        }
        for (k, v) in &self.groups {
            let e = v
                .iter()
                .map(|m| ("member", format!("access/who/{m}")))
                .collect();
            put(format!("access/group/{k}"), Some(flow(v)), e);
        }
        for (k, s) in &self.scopes {
            let body = format!(
                "{{graph: {}, from: {}, follow: {}, depth: {}, mode: {}, max: {}}}",
                yaml_text(&s.graph),
                flow(&s.from),
                flow(&s.follow),
                s.depth,
                if s.pinned { "pinned" } else { "follow" },
                s.max
            );
            put(format!("access/scope/{k}"), Some(body), vec![]);
        }
        for (k, r) in &self.resolved {
            let mut body = format!("{}\n", r.id);
            for l in &r.labels {
                body.push_str(&format!("n {l}\n"));
            }
            for f in &r.fragments {
                body.push_str(&format!("f {f}\n"));
            }
            put(format!("access/pin/{k}"), Some(body), vec![]);
        }
        for g in &self.grants {
            let mut body = format!(
                "{{name: {}, {}: {}, can: {}, on: {}",
                yaml_text(&g.name),
                if g.deny { "deny" } else { "allow" },
                flow(&g.who),
                flow(&g.can),
                yaml_text(&g.on.word())
            );
            if let Some(t) = g.until {
                body.push_str(&format!(", until: {}", show_until(t)));
            }
            if !g.why.is_empty() {
                body.push_str(&format!(", why: {}", yaml_text(&g.why)));
            }
            body.push('}');
            let mut e: Vec<(&str, String)> = g
                .who
                .iter()
                .map(|w| ("who", format!("access/who/{w}")))
                .collect();
            if let Selector::Semantic(s) = &g.on {
                e.push(("scope", format!("access/scope/{s}")));
            }
            put(format!("access/grant/{}", g.name), Some(body), e);
        }
        nodes.into_values().collect()
    }

    /// A policy read back from [`Policy::to_nodes`]'s nodes (other nodes
    /// are ignored).
    pub fn from_nodes(nodes: &[Node]) -> Result<Policy, Error> {
        let mut p = Policy::default();
        for n in nodes {
            let Target::Inline(b) = &n.target else {
                continue;
            };
            let body = std::str::from_utf8(b).map_err(|_| bad(0, "payload is not text"))?;
            let Some((kind, name)) = n
                .label
                .strip_prefix("access/")
                .and_then(|r| r.split_once('/'))
            else {
                continue;
            };
            let doc = || yaml(body)?.ok_or_else(|| bad(0, format!("{} is empty", n.label)));
            match kind {
                "verb" => _ = p.verbs.insert(name.into(), words(&doc()?)?),
                "role" => _ = p.roles.insert(name.into(), words(&doc()?)?),
                "group" => _ = p.groups.insert(name.into(), words(&doc()?)?),
                "scope" => _ = p.scopes.insert(name.into(), parse_semantic(&doc()?)?),
                "grant" => p.grants.push(parse_grant(&doc()?)?),
                "pin" => {
                    let mut lines = body.lines();
                    let mut r = Resolved {
                        id: lines.next().unwrap_or("").into(),
                        ..Default::default()
                    };
                    for l in lines {
                        match l.split_at_checked(2) {
                            Some(("n ", x)) => _ = r.labels.insert(x.into()),
                            Some(("f ", x)) => _ = r.fragments.insert(x.into()),
                            _ => return Err(bad(0, format!("{}: bad line", n.label))),
                        }
                    }
                    p.resolved.insert(name.into(), r);
                }
                _ => {}
            }
        }
        p.derive()?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "\
apiVersion: ikam/v1
kind: Access
metadata: {name: example}
spec:
  roles:
    reviewer: [propose]
  groups:
    reviewers: [user:ana, group:interns]
    interns: [user:cy]
  scopes:
    lignin:
      graph: links
      from: [concept/lignin]
      follow: [~about]
      depth: 1
  grants:
    - name: review-notes
      allow: [group:reviewers]
      can: [reviewer]
      on: path:notes/
      until: 2027-01-31
      why: reviewers suggest edits to the notes
    - name: no-drafts
      deny: [user:cy]
      can: [read]
      on: path:notes/drafts/**
    - name: db-password
      allow: [workload:db]
      can: [open]
      on: secret:db-*
    - name: owner
      allow: [user:eve]
      can: [owner]
      on: project
    - name: lignin-readers
      allow: [project:wood]
      can: [viewer]
      on: semantic:lignin
";

    const JAN: u64 = 1_798_000_000; // 2026-12-23
    const FEB: u64 = 1_802_000_000; // 2027-02-06
    fn file(p: &str) -> Resource {
        Resource::File(p.into())
    }

    #[test]
    fn globs() {
        assert!(glob("notes/", "notes/a/b.md"));
        assert!(!glob("notes/", "notes"));
        assert!(glob("*.md", "a.md") && !glob("*.md", "x/a.md"));
        assert!(glob("**/*.md", "x/y/a.md"));
        assert!(glob("db-*", "db-main") && !glob("db-*", "web"));
        assert!(glob_within("notes/a/*", "notes/") && !glob_within("notes/*", "notes/a/"));
        assert!(glob_within("notes/a.md", "notes/*.md") && !glob_within("x/*.md", "notes/*.md"));
        // Review of PR 232: a directory is not within a one-level glob.
        assert!(!glob_within("notes/a/", "notes/a/*") && !glob_within("notes/a/", "notes/*"));
        assert!(glob_within("notes/a/b.md", "notes/a/*"));
        // Non-ASCII paths under a pattern with `*` and a trailing `/`.
        assert!(glob("docs*/", "docsé/file") && !glob("docs*/", "dé/file"));
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(parse_until("2027-01-31"), Some(1_801_440_000));
        assert_eq!(show_until(1_801_440_000), "2027-01-31");
        for d in ["1970-01-01", "2024-02-29", "2026-12-31", "2100-03-01"] {
            assert_eq!(show_until(parse_until(d).unwrap()), d);
        }
        assert_eq!(parse_until("2027-13-01"), None);
        assert_eq!(parse_until("2027-02-31"), None);
        assert_eq!(parse_until("2027-04-31"), None);
        assert!(parse_until("2028-02-29").is_some() && parse_until("2027-02-29").is_none());
    }

    #[test]
    fn deny_wins_groups_and_roles() {
        let p = Policy::parse(DOC).unwrap();
        let d = p.check("user:ana", "read", &file("notes/a.md"), JAN);
        assert_eq!(
            d,
            Decision {
                allowed: true,
                by: Some("review-notes".into())
            }
        );
        assert!(
            p.check("user:ana", "propose", &file("notes/a.md"), JAN)
                .allowed
        );
        assert!(
            !p.check("user:ana", "write", &file("notes/a.md"), JAN)
                .allowed
        );
        // cy is a reviewer through interns, but the deny wins in drafts.
        assert!(p.check("user:cy", "read", &file("notes/a.md"), JAN).allowed);
        let d = p.check("user:cy", "read", &file("notes/drafts/x.md"), JAN);
        assert_eq!(
            d,
            Decision {
                allowed: false,
                by: Some("no-drafts".into())
            }
        );
        // Expired, unknown subject, outside the scope: refused, no grant.
        assert!(
            !p.check("user:ana", "read", &file("notes/a.md"), 1_801_440_000)
                .allowed
        );
        assert!(
            !p.check("user:zed", "read", &file("notes/a.md"), JAN)
                .allowed
        );
        assert!(!p.check("user:ana", "read", &file("src/a.rs"), JAN).allowed);
    }

    #[test]
    fn open_is_never_implied() {
        let p = Policy::parse(DOC).unwrap();
        let s = Resource::Secret("db-main".into());
        assert!(
            !p.check("user:eve", "open", &s, JAN).allowed,
            "owner does not open secrets"
        );
        assert!(p.check("user:eve", "write", &file("anything"), JAN).allowed);
        assert!(p.check("workload:db", "open", &s, JAN).allowed);
        assert!(
            !p.check("workload:db", "read", &file("notes/a.md"), JAN)
                .allowed
        );
    }

    #[test]
    fn sentences() {
        let p = Policy::parse(DOC).unwrap();
        let s = p.explain(&p.grants[0]);
        assert_eq!(
            s,
            "review-notes: group reviewers (ana, cy) may reviewer (propose, read, see) \
             files under notes/, until 2027-01-31. Why: reviewers suggest edits to the notes"
        );
        assert_eq!(
            p.explain(&p.grants[1]),
            "no-drafts: user cy may not read (read, see) files under notes/drafts/."
        );
        assert!(
            p.explain(&p.grants[4])
                .contains("not yet resolved, so nothing")
        );
        assert_eq!(p.what("user:cy", JAN).len(), 2);
        assert_eq!(p.what("user:cy", FEB).len(), 1, "expired grants drop out");
    }

    #[test]
    fn who_can_leaves_out_denied() {
        let p = Policy::parse(DOC).unwrap();
        let who: Vec<String> = p
            .who_can("read", &file("notes/drafts/x.md"), JAN)
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(
            who,
            ["group:interns", "group:reviewers", "user:ana", "user:eve"]
        );
    }

    fn links() -> MemLinks {
        let mut m = MemLinks::default();
        m.node("concept/lignin", None);
        m.node("doc/a", Some("aa".into()));
        m.node("doc/b", Some("bb".into()));
        m.node("doc/c", Some("cc".into()));
        m.edge("doc/a", "about", "concept/lignin");
        m.edge("doc/b", "about", "concept/lignin");
        m.edge("doc/c", "cites", "doc/a");
        m
    }

    #[test]
    fn semantic_pinned_keeps_its_set() {
        let mut p = Policy::parse(DOC).unwrap();
        let mut m = links();
        let d = p.resolve("lignin", &m).unwrap();
        assert_eq!((d.size, d.added, d.applied), (3, 3, true));
        let node = |l: &str| Resource::Node {
            graph: "links".into(),
            label: l.into(),
        };
        assert!(p.check("project:wood", "read", &node("doc/a"), JAN).allowed);
        assert!(
            p.check(
                "project:wood",
                "read",
                &Resource::Fragment("bb".into()),
                JAN
            )
            .allowed
        );
        assert!(!p.check("project:wood", "read", &node("doc/c"), JAN).allowed);
        // The graph grows: a pinned scope reports it and does not widen.
        m.node("doc/d", None);
        m.edge("doc/d", "about", "concept/lignin");
        let d = p.resolve("lignin", &m).unwrap();
        assert_eq!((d.size, d.added, d.applied), (4, 1, false));
        assert!(!p.check("project:wood", "read", &node("doc/d"), JAN).allowed);
    }

    #[test]
    fn semantic_follow_and_cap() {
        let doc = DOC.replace(
            "      depth: 1\n",
            "      depth: 2\n      follow: [~about, ~cites]\n      mode: follow\n      max: 3\n",
        );
        let doc = doc.replace("      follow: [~about]\n", "");
        let mut p = Policy::parse(&doc).unwrap();
        let d = p.resolve("lignin", &links()).unwrap();
        assert_eq!((d.size, d.applied), (4, false), "4 nodes pass the cap of 3");
        let node = Resource::Node {
            graph: "links".into(),
            label: "doc/a".into(),
        };
        assert!(
            !p.check("project:wood", "read", &node, JAN).allowed,
            "past its cap it covers nothing"
        );
    }

    #[test]
    fn delegation_only_narrows() {
        let mut p = Policy::parse(DOC).unwrap();
        p.resolve("lignin", &links()).unwrap();
        let g = |on: &str, can: &str, until: Option<u64>| Grant {
            name: "c".into(),
            deny: false,
            who: vec!["user:x".into()],
            can: vec![can.into()],
            on: Selector::parse(on).unwrap(),
            until,
            why: String::new(),
        };
        let parent = &p.grants[0];
        let t = parent.until;
        assert!(p.within(&g("path:notes/a/", "read", t), parent).is_ok());
        assert!(p.within(&g("path:notes/a/", "write", t), parent).is_err());
        assert!(p.within(&g("path:src/", "read", t), parent).is_err());
        assert!(p.within(&g("path:notes/a/", "read", None), parent).is_err());
        let sem = &p.grants[4];
        assert!(p.within(&g("fragments:aa,bb", "read", None), sem).is_ok());
        assert!(p.within(&g("fragments:aa,zz", "read", None), sem).is_err());
        assert!(
            p.within(
                &g("records:b..c", "read", None),
                &g("records:a..d", "read", None)
            )
            .is_ok()
        );
        assert!(
            p.within(
                &g("records:b..", "read", None),
                &g("records:a..d", "read", None)
            )
            .is_err()
        );
    }

    #[test]
    fn refuses_unclear_policies() {
        for (bad, why) in [
            (
                "    - {name: x, allow: [u:a], can: [fly], on: project}\n",
                "not a verb",
            ),
            ("    - {name: x, allow: [u:a], can: [read]}\n", "needs"),
            (
                "    - {name: x, allow: [u:a], can: [read], on: path:../x}\n",
                "pattern",
            ),
            (
                "    - {name: owner, allow: [u:a], can: [read], on: project}\n",
                "two grants",
            ),
            (
                "    - {name: x, allow: [u:a], deny: [u:b], can: [read], on: project}\n",
                "one of",
            ),
            (
                "    - {name: x, allow: [u:a], can: [read], on: semantic:nope}\n",
                "no scope",
            ),
        ] {
            let e = Policy::parse(&format!("{DOC}{bad}"))
                .unwrap_err()
                .to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn graph_form_round_trips() {
        let mut p = Policy::parse(DOC).unwrap();
        p.resolve("lignin", &links()).unwrap();
        let nodes = p.to_nodes();
        assert!(nodes.windows(2).all(|w| w[0].label < w[1].label));
        let q = Policy::from_nodes(&nodes).unwrap();
        // Grants come back by name: their order decides nothing.
        let mut sorted = p.grants.clone();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(q.grants, sorted);
        assert_eq!(q.resolved, p.resolved);
        assert_eq!(q.to_nodes(), nodes);
        // who reaches a grant is a walk: the grant's `who` edges.
        let links = MemLinks::from_graph(&nodes);
        let who: Vec<String> = links
            .out("access/grant/review-notes")
            .into_iter()
            .map(|e| e.1)
            .collect();
        assert_eq!(who, ["access/who/group:reviewers"]);
        let mut reach = links.inn("access/who/user:cy");
        reach.sort();
        let e = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            reach,
            [
                e("member", "access/group/interns"),
                e("who", "access/grant/no-drafts")
            ]
        );
    }

    #[test]
    fn graph_form_in_a_store() {
        let mut p = Policy::parse(DOC).unwrap();
        p.resolve("lignin", &links()).unwrap();
        let mut repo = crate::Repo::new(crate::MemStore::default());
        let root = repo.put_graph(p.to_nodes()).unwrap();
        let back = Policy::from_nodes(&repo.graph_nodes(&root).unwrap()).unwrap();
        assert_eq!(
            back.check("user:cy", "read", &file("notes/drafts/x"), JAN)
                .by
                .as_deref(),
            Some("no-drafts")
        );
    }
}
