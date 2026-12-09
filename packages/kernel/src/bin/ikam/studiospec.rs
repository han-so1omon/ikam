//! E619: the studio's kinds of graph and lenses for fragments, read from a
//! spec (`studio/studio.yaml`, then the project's own over it) instead of
//! written into the code. A kind says how a graph is told apart, what its
//! nodes' roles are, how its labels group in a diagram, what an edit must
//! still pass and how it is written; a lens says how a fragment is shown
//! and edited. The code knows only the checks and viewers they name.

use std::collections::BTreeMap;

use ikam_kernel::spec::{Spec, Value};

use crate::live::{Live, norm};

/// The defaults every project starts from.
pub const DEFAULTS: &str = include_str!("studio/studio.yaml");

/// The project's own spec, at this path in its tree, unless
/// `--studio-spec` names another.
pub const PROJECT_SPEC: &str = "studio.yaml";

/// Checks a kind may name, each something the kernel already does.
pub const CHECKS: [&str; 4] = ["draw", "net", "net_graph", "none"];
pub const LINKS: [&str; 3] = ["stored", "net", "net_graph"];
/// Ways a kind's edits are written.
pub const WRITES: [&str; 2] = ["render", "graph"];
/// Viewers a lens may name (the page implements these).
pub const VIEWS: [&str; 9] = [
    "text", "code", "grid", "markup", "spec", "net", "json", "image", "hex",
];

#[derive(Clone, Debug, PartialEq)]
pub struct GraphKind {
    pub name: String,
    pub rank: f64,
    pub head: Option<String>,
    pub roles: Vec<String>,
    pub every: bool,
    pub split: Vec<String>,
    pub check: String,
    pub write: String,
    pub order: Option<String>,
    /// Where the diagram's arrows come from: `stored`, the graph's own
    /// edges; `net` or `net_graph`, the arcs of the net it holds (places
    /// under the first role, transitions under the second).
    pub links: String,
    /// E621: a node's semantic type, by its head or role (`net=net`,
    /// `p/=place`); a node with none is typed by its role, its extension
    /// or as a fragment.
    pub types: Vec<(String, String)>,
    /// E621: the relation an edge stands for, by the edge label's first
    /// word (`next=then`, `in=reads`); an edge with none is its first word.
    pub relations: Vec<(String, String)>,
    /// E621: the relation of a drawn arc, by its direction (`in`, `out`).
    pub arcs: Vec<(String, String)>,
    /// E621: the first words of the edges the kind's check reads; any other
    /// edge is a free semantic link the check does not see. Empty: every
    /// edge is the kind's own.
    pub own: Vec<String>,
}

/// E621: what relations mean for computing, `studio.semantics.*`.
#[derive(Clone, Debug, PartialEq)]
pub struct Semantics {
    /// The relation every node in a part has to its part.
    pub part: String,
    /// Relations whose target is an input of their source: a change to
    /// the target recomputes the source (E623).
    pub bind: Vec<String>,
    /// Relations whose target the source rests on: a change to the target
    /// marks the source stale.
    pub watch: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lens {
    pub name: String,
    pub rank: f64,
    pub ext: Vec<String>,
    pub role: Vec<String>,
    pub kind: Vec<String>,
    pub sniff: Vec<String>,
    pub binary: Option<bool>,
    pub view: String,
    pub edit: String,
    pub language: Option<String>,
}

/// Limits of a diagram (`studio.view.*`).
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    pub fan: usize,
    pub items: usize,
    pub edges: usize,
    pub summaries: usize,
    pub head: usize,
    pub readers: usize,
    /// A graph of at most this many nodes is shown with its groups open.
    pub open_below: usize,
    /// The editor's layout: boxes in a column before it splits, and
    /// columns in a band before the next band starts below.
    pub rows: usize,
    pub wrap: usize,
    /// The smallest zoom, in percent, at which a box's text still reads:
    /// a band never holds more columns than fit the screen at this zoom.
    pub readable: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Registry {
    pub kinds: Vec<GraphKind>,
    pub lenses: Vec<Lens>,
    pub limits: Limits,
    pub semantics: Semantics,
    /// E622: the decompositions to score a graph by, and the one in use.
    pub decompose: crate::decompose::Spec,
    /// E623: whether and how a graph is run as one computation.
    pub flow: crate::flow::Spec,
}

/// E620: a part of a graph: the labels under the folder `prefix` (""
/// for the whole graph) read as one kind, its labels taken from the
/// folder. `n` is how many labels it holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub prefix: String,
    pub kind: usize,
    pub n: usize,
}

/// What a fragment is, for choosing its lens.
pub struct Fragment<'a> {
    pub ext: Option<&'a str>,
    pub role: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub bytes: Option<&'a [u8]>,
}

fn entries(text: &str, what: &str) -> Result<BTreeMap<String, Value>, String> {
    let spec = Spec::parse(text).map_err(|e| format!("{what}: {e}"))?;
    Ok(spec.entries)
}

/// The registry: the defaults, then `project` (a spec's text) over them.
pub fn parse(project: Option<&str>) -> Result<Registry, String> {
    let mut all = entries(DEFAULTS, "studio defaults")?;
    if let Some(text) = project {
        all.extend(entries(text, PROJECT_SPEC)?);
    }
    from_entries(&all)
}

/// The registry for the project open in `l`: its spec at `l.studio_spec`
/// over the defaults, or the defaults alone when it has none.
pub fn load(l: &mut Live) -> Result<Registry, String> {
    let path = norm(&l.studio_spec);
    let text = match l.stat(&path)? {
        Some((ikam_kernel::Kind::File, id)) => Some(
            String::from_utf8(l.read(&id)?.to_vec()).map_err(|_| format!("{path}: not text"))?,
        ),
        _ => None,
    };
    parse(text.as_deref())
}

pub fn text(v: &Value) -> Option<String> {
    match v {
        Value::Word(w) | Value::Str(w) => Some(w.clone()),
        Value::Num(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn list(key: &str, v: &Value) -> Result<Vec<String>, String> {
    match v {
        Value::List(vs) => vs
            .iter()
            .map(|x| text(x).ok_or_else(|| format!("{key}: a list of words")))
            .collect(),
        v => text(v)
            .map(|t| vec![t])
            .ok_or_else(|| format!("{key}: a word or a list of words")),
    }
}

/// A list of `name=value` words.
pub fn pairs(key: &str, v: &Value) -> Result<Vec<(String, String)>, String> {
    list(key, v)?
        .into_iter()
        .map(|w| match w.split_once('=') {
            Some((a, b)) if !a.is_empty() && !b.is_empty() => Ok((a.to_string(), b.to_string())),
            _ => Err(format!("{key}: {w} is not name=value")),
        })
        .collect()
}

fn semantics(all: &BTreeMap<String, Value>) -> Result<Semantics, String> {
    let lead = "studio.semantics.";
    let mut s = Semantics {
        part: "part_of".into(),
        bind: Vec::new(),
        watch: Vec::new(),
    };
    for (k, v) in all
        .range(lead.to_string()..)
        .take_while(|(k, _)| k.starts_with(lead))
    {
        match &k[lead.len()..] {
            "part" => s.part = text(v).ok_or_else(|| format!("{k}: a word"))?,
            "bind" => s.bind = list(k, v)?,
            "watch" => s.watch = list(k, v)?,
            f => return Err(format!("{lead}{f}: not one of part, bind, watch")),
        }
    }
    Ok(s)
}

pub fn num(key: &str, v: &Value) -> Result<f64, String> {
    match v {
        Value::Num(n) => Ok(*n),
        _ => Err(format!("{key}: a number")),
    }
}

pub fn flag(key: &str, v: &Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("{key}: true or false")),
    }
}

fn one_of(key: &str, v: &Value, allowed: &[&str]) -> Result<String, String> {
    let t = text(v).ok_or_else(|| format!("{key}: a word"))?;
    if allowed.contains(&t.as_str()) {
        Ok(t)
    } else {
        Err(format!("{key}: {t} is not one of {}", allowed.join(", ")))
    }
}

type Groups<'a> = BTreeMap<String, BTreeMap<String, (String, &'a Value)>>;

/// `studio.SECTION.NAME.FIELD` entries, grouped by section and name.
fn groups<'a>(all: &'a BTreeMap<String, Value>, section: &str) -> Result<Groups<'a>, String> {
    let mut out: Groups = BTreeMap::new();
    let lead = format!("studio.{section}.");
    for (k, v) in all
        .range(lead.clone()..)
        .take_while(|(k, _)| k.starts_with(&lead))
    {
        let rest = &k[lead.len()..];
        let Some((name, field)) = rest.split_once('.') else {
            return Err(format!("{k}: keys are studio.{section}.<name>.<field>"));
        };
        out.entry(name.to_string())
            .or_default()
            .insert(field.to_string(), (k.clone(), v));
    }
    Ok(out)
}

fn kind(name: &str, f: &BTreeMap<String, (String, &Value)>) -> Result<GraphKind, String> {
    let mut k = GraphKind {
        name: name.to_string(),
        rank: 1000.0,
        head: None,
        roles: Vec::new(),
        every: false,
        split: vec!["/".into()],
        check: "none".into(),
        write: "graph".into(),
        order: None,
        links: "stored".into(),
        types: Vec::new(),
        relations: Vec::new(),
        arcs: Vec::new(),
        own: Vec::new(),
    };
    for (field, (key, v)) in f {
        match field.as_str() {
            "rank" => k.rank = num(key, v)?,
            "head" => k.head = Some(text(v).ok_or_else(|| format!("{key}: a label"))?),
            "roles" => k.roles = list(key, v)?,
            "every" => k.every = flag(key, v)?,
            "split" => k.split = list(key, v)?,
            "check" => k.check = one_of(key, v, &CHECKS)?,
            "write" => k.write = one_of(key, v, &WRITES)?,
            "order" => k.order = Some(text(v).ok_or_else(|| format!("{key}: a pattern"))?),
            "links" => k.links = one_of(key, v, &LINKS)?,
            "types" => k.types = pairs(key, v)?,
            "relations" => k.relations = pairs(key, v)?,
            "arcs" => k.arcs = pairs(key, v)?,
            "own" => k.own = list(key, v)?,
            "off" => {}
            _ => return Err(format!("{key}: not a field of a kind")),
        }
    }
    if k.links != "stored" && k.roles.len() < 2 {
        return Err(format!(
            "studio.kind.{name}: links: {} needs roles for places, then transitions",
            k.links
        ));
    }
    if k.write == "render" && k.check != "draw" {
        return Err(format!(
            "studio.kind.{name}: write: render needs check: draw"
        ));
    }
    Ok(k)
}

fn lens(name: &str, f: &BTreeMap<String, (String, &Value)>) -> Result<Lens, String> {
    let mut l = Lens {
        name: name.to_string(),
        rank: 1000.0,
        ext: Vec::new(),
        role: Vec::new(),
        kind: Vec::new(),
        sniff: Vec::new(),
        binary: None,
        view: "text".into(),
        edit: "none".into(),
        language: None,
    };
    let mut edits = VIEWS.to_vec();
    edits.push("none");
    for (field, (key, v)) in f {
        match field.as_str() {
            "rank" => l.rank = num(key, v)?,
            "ext" => l.ext = list(key, v)?,
            "role" => l.role = list(key, v)?,
            "kind" => l.kind = list(key, v)?,
            "sniff" => l.sniff = list(key, v)?.iter().map(|s| s.to_lowercase()).collect(),
            "binary" => l.binary = Some(flag(key, v)?),
            "view" => l.view = one_of(key, v, &VIEWS)?,
            "edit" => l.edit = one_of(key, v, &edits)?,
            "language" => l.language = text(v),
            "off" => {}
            _ => return Err(format!("{key}: not a field of a lens")),
        }
    }
    Ok(l)
}

fn is_off(f: &BTreeMap<String, (String, &Value)>) -> bool {
    matches!(f.get("off"), Some((_, Value::Bool(true))))
}

/// Names under `studio.view`.
const LIMITS: [&str; 10] = [
    "fan",
    "items",
    "edges",
    "summaries",
    "head",
    "readers",
    "open_below",
    "rows",
    "wrap",
    "readable",
];

fn limits(all: &BTreeMap<String, Value>) -> Result<Limits, String> {
    let lead = "studio.view.";
    if let Some(k) = all
        .keys()
        .filter_map(|k| k.strip_prefix(lead))
        .find(|k| !LIMITS.contains(k))
    {
        return Err(format!("{lead}{k}: not one of {}", LIMITS.join(", ")));
    }
    let get = |name: &str| -> Result<usize, String> {
        let key = format!("studio.view.{name}");
        let v = all.get(&key).ok_or_else(|| format!("{key} is missing"))?;
        let n = num(&key, v)?;
        if n < 1.0 || n.fract() != 0.0 {
            return Err(format!("{key}: a whole number, 1 or more"));
        }
        Ok(n as usize)
    };
    Ok(Limits {
        fan: get("fan")?.max(2),
        items: get("items")?,
        edges: get("edges")?,
        summaries: get("summaries")?,
        head: get("head")?,
        readers: get("readers")?,
        open_below: get("open_below")?,
        rows: get("rows")?,
        wrap: get("wrap")?,
        readable: get("readable")?,
    })
}

fn from_entries(all: &BTreeMap<String, Value>) -> Result<Registry, String> {
    if let Some(k) = all.keys().find(|k| {
        !(k.starts_with("studio.kind.")
            || k.starts_with("studio.lens.")
            || k.starts_with("studio.view.")
            || k.starts_with("studio.semantics.")
            || k.starts_with(crate::decompose::LEAD)
            || k.starts_with(crate::flow::LEAD))
    }) {
        return Err(format!(
            "{k}: a studio spec sets studio.kind, studio.lens, studio.view, \
             studio.semantics, studio.decompose and studio.flow"
        ));
    }
    let mut kinds = Vec::new();
    for (name, f) in groups(all, "kind")? {
        if !is_off(&f) {
            kinds.push(kind(&name, &f)?);
        }
    }
    let mut lenses = Vec::new();
    for (name, f) in groups(all, "lens")? {
        if !is_off(&f) {
            lenses.push(lens(&name, &f)?);
        }
    }
    kinds.sort_by(|a, b| a.rank.total_cmp(&b.rank).then(a.name.cmp(&b.name)));
    lenses.sort_by(|a, b| a.rank.total_cmp(&b.rank).then(a.name.cmp(&b.name)));
    Ok(Registry {
        kinds,
        lenses,
        limits: limits(all)?,
        semantics: semantics(all)?,
        decompose: crate::decompose::load(all)?,
        flow: crate::flow::load(all)?,
    })
}

/// An edge label's first word: up to a space or a slash.
pub fn first_word(label: &str) -> &str {
    label.split([' ', '/']).next().unwrap_or(label)
}

impl GraphKind {
    /// E621: the semantic type of the node labelled `label` (read from its
    /// part's folder).
    pub fn type_of(&self, label: &str) -> String {
        let named = self.types.iter().find(|(k, _)| k == label).or_else(|| {
            self.role(label)
                .and_then(|r| self.types.iter().find(|(k, _)| k == r))
        });
        if let Some((_, t)) = named {
            return t.clone();
        }
        if let Some(r) = self.role(label) {
            return r.trim_end_matches('/').to_string();
        }
        match label.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.contains('/') => ext.to_lowercase(),
            _ => "fragment".into(),
        }
    }

    /// E621: the relation an edge labelled `edge` stands for.
    pub fn relation(&self, edge: &str) -> String {
        let w = first_word(edge);
        self.relations
            .iter()
            .find(|(k, _)| k == w)
            .map_or_else(|| w.to_string(), |(_, r)| r.clone())
    }

    /// E621: the relation of a drawn arc in direction `dir` (`in`, `out`).
    pub fn arc_relation(&self, dir: &str) -> String {
        self.arcs
            .iter()
            .find(|(k, _)| k == dir)
            .map_or_else(|| dir.to_string(), |(_, r)| r.clone())
    }

    /// E621: whether the kind's check reads an edge labelled `edge`.
    pub fn owns(&self, edge: &str) -> bool {
        self.own.is_empty() || self.own.iter().any(|w| w == first_word(edge))
    }

    /// The longest role prefix `label` starts with.
    pub fn role<'a>(&'a self, label: &str) -> Option<&'a str> {
        self.roles
            .iter()
            .filter(|r| label.starts_with(r.as_str()))
            .max_by_key(|r| r.len())
            .map(String::as_str)
    }

    /// E620: whether the kind can hold a part: one with neither a head nor
    /// roles for every label fits anything, so it only reads what no
    /// part holds.
    fn takes_parts(&self) -> bool {
        self.head.is_some() || self.every
    }

    /// E620: whether the labels under `prefix` (sorted, each starting
    /// with it) fit the kind, read from the folder.
    pub fn fits_at(&self, prefix: &str, labels: &[&str]) -> bool {
        if labels.is_empty() || !self.takes_parts() {
            return false;
        }
        let head = self.head.as_ref().map(|h| format!("{prefix}{h}"));
        if let Some(h) = &head
            && labels.binary_search(&h.as_str()).is_err()
        {
            return false;
        }
        !self.every
            || labels
                .iter()
                .all(|l| head.as_deref() == Some(*l) || self.role(&l[prefix.len()..]).is_some())
    }

    /// E620: why the labels under `prefix` no longer fit the kind.
    pub fn misfit(&self, prefix: &str, labels: &[&str]) -> String {
        if let Some(h) = &self.head
            && labels
                .binary_search(&format!("{prefix}{h}").as_str())
                .is_err()
        {
            return format!("it has no {prefix}{h}");
        }
        match labels.iter().find(|l| {
            self.role(&l[prefix.len()..]).is_none()
                && self.head.as_deref() != Some(&l[prefix.len()..])
        }) {
            Some(l) => format!(
                "{l} does not start with {prefix} and one of {}",
                self.roles.join(", ")
            ),
            None => "it does not fit".into(),
        }
    }

    fn fits<'a>(&self, labels: impl Iterator<Item = &'a str> + Clone) -> bool {
        if self.head.is_none() && !self.every {
            return true;
        }
        let mut any = false;
        let mut head = self.head.is_none();
        for l in labels {
            any = true;
            if self.head.as_deref() == Some(l) {
                head = true;
            } else if self.every && self.role(l).is_none() {
                return false;
            }
        }
        any && head
    }

    /// The edge label for input `i`, when the kind orders inputs by label.
    pub fn order_label(&self, i: usize) -> Option<String> {
        let p = self.order.as_ref()?;
        let (pre, rest) = p.split_once('{')?;
        let (fmt, post) = rest.split_once('}')?;
        let n = match fmt
            .strip_prefix("i:0")
            .and_then(|w| w.parse::<usize>().ok())
        {
            Some(w) => format!("{i:0w$}"),
            None if fmt == "i" => i.to_string(),
            None => return None,
        };
        Some(format!("{pre}{n}{post}"))
    }

    /// The position an edge label stands for under `order`, if it is one.
    pub fn order_index(&self, label: &str) -> Option<usize> {
        let p = self.order.as_ref()?;
        let (pre, rest) = p.split_once('{')?;
        let (_, post) = rest.split_once('}')?;
        let mid = label.strip_prefix(pre)?.strip_suffix(post)?;
        (!mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()))
            .then(|| mid.parse().ok())
            .flatten()
    }
}

impl Semantics {
    /// E621: what a relation means for computing: `bind`, `watch` or
    /// `none`.
    pub fn flow(&self, rel: &str) -> &'static str {
        if self.bind.iter().any(|r| r == rel) {
            "bind"
        } else if self.watch.iter().any(|r| r == rel) {
            "watch"
        } else {
            "none"
        }
    }
}

impl Registry {
    /// The first kind (by rank) the labels fit; the last kind fits any.
    pub fn kind_of<'a>(&self, labels: impl Iterator<Item = &'a str> + Clone) -> &GraphKind {
        self.kinds
            .iter()
            .find(|k| k.fits(labels.clone()))
            .unwrap_or_else(|| self.kinds.last().expect("a studio spec names a kind"))
    }

    /// E620: the kind for what no part holds: the first (by rank) with
    /// neither a head nor roles for every label, or the last.
    pub fn fallback(&self) -> &GraphKind {
        self.kinds
            .iter()
            .find(|k| !k.takes_parts())
            .unwrap_or_else(|| self.kinds.last().expect("a studio spec names a kind"))
    }

    /// E620: the parts of a graph whose labels are `labels`, sorted. The
    /// whole graph, then each folder in it, is taken by the first kind (by
    /// rank) its labels fit, read from the folder; a folder taken is not
    /// looked into, so no label is in two parts. Kinds that fit anything
    /// take no part: they read what no part holds.
    pub fn parts(&self, labels: &[&str]) -> Vec<Part> {
        let mut out = Vec::new();
        self.scan("", labels, &mut out);
        out
    }

    fn scan(&self, prefix: &str, labels: &[&str], out: &mut Vec<Part>) {
        if labels.is_empty() {
            return;
        }
        let taking = self.kinds.iter().take_while(|k| k.takes_parts());
        if let Some(k) = taking.into_iter().position(|k| k.fits_at(prefix, labels)) {
            out.push(Part {
                prefix: prefix.to_string(),
                kind: k,
                n: labels.len(),
            });
            return;
        }
        let mut i = 0;
        while i < labels.len() {
            let Some(cut) = labels[i][prefix.len()..].find('/') else {
                i += 1;
                continue;
            };
            let folder = &labels[i][..prefix.len() + cut + 1];
            let j = i + labels[i..].partition_point(|l| l.starts_with(folder));
            self.scan(folder, &labels[i..j], out);
            i = j;
        }
    }

    #[cfg(test)]
    pub fn kind(&self, name: &str) -> Option<&GraphKind> {
        self.kinds.iter().find(|k| k.name == name)
    }

    /// The first lens (by rank) whose conditions all hold for `f`.
    pub fn lens_for(&self, f: &Fragment) -> Option<&Lens> {
        let head: String = f
            .bytes
            .map(|b| {
                let t = String::from_utf8_lossy(&b[..b.len().min(64)]);
                t.trim_start().to_lowercase()
            })
            .unwrap_or_default();
        let binary = f.bytes.map(|b| std::str::from_utf8(b).is_err());
        self.lenses.iter().find(|l| {
            (l.ext.is_empty() || f.ext.is_some_and(|e| l.ext.iter().any(|x| x == e)))
                && (l.role.is_empty() || f.role.is_some_and(|r| l.role.iter().any(|x| x == r)))
                && (l.kind.is_empty() || f.kind.is_some_and(|k| l.kind.iter().any(|x| x == k)))
                && (l.sniff.is_empty()
                    || binary == Some(false) && l.sniff.iter().any(|s| head.starts_with(s)))
                && l.binary.is_none_or(|want| binary == Some(want))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_read_and_tell_the_kinds_apart() {
        let r = parse(None).unwrap();
        let k = |ls: &[&str]| r.kind_of(ls.iter().copied()).name.clone();
        assert_eq!(k(&["src/a", "out/b"]), "chain");
        assert_eq!(k(&["net", "p/a", "t/b"]), "net");
        assert_eq!(k(&["net", "place/a", "transition/b"]), "net_graph");
        assert_eq!(k(&["net", "x"]), "graph");
        assert_eq!(k(&[]), "graph");
        let chain = r.kind("chain").unwrap();
        assert_eq!(chain.role("src/home_t0001"), Some("src/"));
        assert_eq!(chain.order_label(7).as_deref(), Some("in/007"));
        assert_eq!(chain.order_index("in/012"), Some(12));
        assert_eq!(chain.order_index("reads"), None);
        assert_eq!(r.limits.fan, 48);
        assert_eq!((r.limits.wrap, r.limits.readable), (8, 70));
        // E621: types, relations and free links, from the YAML.
        let net = r.kind("net").unwrap();
        assert_eq!(chain.type_of("op/total"), "operation");
        assert_eq!(net.type_of("net"), "net");
        assert_eq!(net.type_of("t/go"), "transition");
        assert_eq!(r.fallback().type_of("data/sales.csv"), "csv");
        assert_eq!(r.fallback().type_of("notes/why"), "fragment");
        assert_eq!(net.relation("next p/b"), "then");
        assert_eq!(chain.relation("in/003"), "reads");
        assert_eq!(r.fallback().relation("evidence"), "evidence");
        assert_eq!(net.arc_relation("out"), "produced_by");
        assert!(net.owns("place p/a") && !net.owns("evidence"));
        assert!(r.fallback().owns("anything"));
        assert_eq!(r.semantics.flow("reads"), "bind");
        assert_eq!(r.semantics.flow("evidence"), "watch");
        assert_eq!(r.semantics.flow("then"), "none");
        assert_eq!(r.semantics.part, "part_of");
    }

    #[test]
    fn a_project_spec_adds_changes_and_drops_kinds_and_lenses() {
        let project = "apiVersion: ikam/v1\nkind: Build\nspec:\n  studio:\n    kind:\n      \
                       ops:\n        rank: 5\n        head: outputs\n        roles: [n]\n        \
                       order: \"a{i}\"\n      net_graph:\n        off: true\n    lens:\n      \
                       table:\n        ext: [csv, tsv, psv]\n    view:\n      fan: 12\n";
        let r = parse(Some(project)).unwrap();
        let ops = r.kind_of(["outputs", "n000001", "n000002"].into_iter());
        assert_eq!(ops.name, "ops");
        assert_eq!(ops.order_label(3).as_deref(), Some("a3"));
        assert!(r.kind("net_graph").is_none());
        assert_eq!(r.limits.fan, 12);
        let f = Fragment {
            ext: Some("psv"),
            role: None,
            kind: None,
            bytes: Some(b"a|b\n1|2\n"),
        };
        assert_eq!(r.lens_for(&f).unwrap().view, "grid");
        let bad = project.replace("fan: 12", "colour: 12");
        assert!(
            parse(Some(&bad))
                .unwrap_err()
                .contains("studio.view.colour")
        );
        let bad = project.replace("order: \"a{i}\"", "check: fly");
        assert!(parse(Some(&bad)).unwrap_err().contains("not one of"));
    }

    #[test]
    fn one_graph_holds_parts_of_many_kinds() {
        let r = parse(None).unwrap();
        let parts = |ls: &[&str]| -> Vec<(String, String, usize)> {
            let mut v = ls.to_vec();
            v.sort();
            r.parts(&v)
                .into_iter()
                .map(|p| (p.prefix, r.kinds[p.kind].name.clone(), p.n))
                .collect()
        };
        let p = |a: &str, k: &str, n: usize| (a.to_string(), k.to_string(), n);
        // A whole chain is one part, as it was one kind.
        assert_eq!(parts(&["src/a", "out/b"]), [p("", "chain", 2)]);
        // A net, a chain and knowledge in folders, with plain data beside
        // them that no part holds.
        let mixed = [
            "orders/net",
            "orders/p/new",
            "orders/t/pay",
            "report/src/page",
            "report/op/table",
            "report/out/page",
            "claims/c/growth",
            "claims/f/notes.md",
            "data/sales.csv",
            "specs/report.yaml",
            "readme",
        ];
        assert_eq!(
            parts(&mixed),
            [
                p("claims/", "semantic_links", 2),
                p("orders/", "net", 3),
                p("report/", "chain", 3)
            ]
        );
        // Folders inside folders; a folder that no longer fits is plain.
        assert_eq!(
            parts(&["a/b/net", "a/b/p/x", "a/notes", "a/c/net", "a/c/x"]),
            [p("a/b/", "net", 2)]
        );
        let net = r.kind("net").unwrap();
        assert!(net.fits_at("a/c/", &["a/c/net", "a/c/p/x"]));
        assert_eq!(
            net.misfit("a/c/", &["a/c/net", "a/c/x"]),
            "a/c/x does not start with a/c/ and one of p/, t/"
        );
        assert_eq!(net.misfit("o/", &["o/p/x"]), "it has no o/net");
        assert_eq!(r.fallback().name, "graph");
    }

    #[test]
    fn lenses_follow_extension_role_and_content() {
        let r = parse(None).unwrap();
        let view = |ext: Option<&str>, role: Option<&str>, b: &[u8]| {
            let f = Fragment {
                ext,
                role,
                kind: None,
                bytes: Some(b),
            };
            r.lens_for(&f).map(|l| l.view.clone()).unwrap_or_default()
        };
        assert_eq!(view(Some("csv"), None, b"a,b\n1,2\n"), "grid");
        assert_eq!(view(None, Some("op/"), b"table rows"), "code");
        assert_eq!(view(None, None, b"  <!DOCTYPE html><p>x"), "markup");
        assert_eq!(
            view(None, None, b"apiVersion: ikam/v1\nkind: View\n"),
            "spec"
        );
        assert_eq!(view(None, None, &[0xff, 0xfe, 0]), "hex");
        assert_eq!(view(Some("png"), None, &[0x89, b'P']), "image");
        assert_eq!(view(None, None, b"plain words"), "text");
    }
}
