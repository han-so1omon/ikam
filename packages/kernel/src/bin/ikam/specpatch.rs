//! E911: every edit to a spec as a JSON Patch (RFC 6902) on its current
//! version: checked against the keys its kind may hold (a catalogue per
//! kind), refused with named issues an agent can fix, drawn where its kind
//! draws, and written as the file's next version through the live tree.
//! One path for the explorer's Save, the studio's spec pane and an agent's
//! `spec_patch` tool, off unless asked for (`--spec-patches`,
//! `mcp.spec.patches`, or `spec-patches NAME` in a host's config).
//!
//! A patch's paths are JSON Pointers into the spec as its YAML lays it out:
//! `/spec/title`, `/spec/source/sales/file` (the key `source.sales.file`;
//! `/spec/source.sales.file` names it too), `/spec/use/0`,
//! `/metadata/name`, `/metadata/labels/team`. An object sets the keys under
//! its path; removing a path removes every key under it; an index after a
//! key that holds a list names one item. Text reads as plain YAML reads it:
//! `file:data.csv` is a reference, `line` a word, `"3"` text.
//!
//! The answer names each issue by its path and a code (`bad-op`,
//! `bad-path`, `missing`, `test-failed`, `unknown-key`, `wrong-type`,
//! `parse`, `invalid`, `draw`, `render`, `stale`, `write`), so an agent can
//! fix the patch and send it again. A patch is all or nothing: with an
//! issue, nothing is written. A written spec keeps its comments and layout
//! where the change can be made line by line, a value inside a one-line
//! flow mapping included (`form: in-place`), and is written one dotted key
//! per line where it cannot (`canonical`); whole
//! text sent in place of a patch is written as given (`as-given`), and the
//! answer lists the change it made as patch operations.

use std::collections::{BTreeMap, BTreeSet};

use ikam_kernel::Kind;
use ikam_kernel::artifacts::Chain;
use ikam_kernel::spec::{self, Key, Ref, Spec, SpecKind, Value};

use crate::json::Json;
use crate::live::{self, Live, Op};
use crate::{backupcmd, mcpspec, projectspec, render, searchspec, servespec, viewspec};

/// What a page or tool says when patches are off.
pub const OFF: &str = "spec patches are off; start ikam live with --spec-patches (E911)";

/// One thing that stops a patch: where (a JSON Pointer), what kind of
/// problem, and what to change.
#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub path: String,
    pub code: &'static str,
    pub message: String,
}

fn issue(path: impl Into<String>, code: &'static str, message: impl Into<String>) -> Issue {
    Issue {
        path: path.into(),
        code,
        message: message.into(),
    }
}

/// One edit to make: to the spec at `path`, as patch operations or as its
/// whole text.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub path: String,
    pub patch: Option<Vec<Json>>,
    pub text: Option<String>,
    /// The version the edit was made on (8 or more hex digits of its id),
    /// or `new` for a spec that is not there yet.
    pub expect: Option<String>,
    /// Commit the edit at once, with this message.
    pub message: Option<String>,
    /// Check (and draw) only; write nothing.
    pub dry_run: bool,
    /// For a Render spec: the chain graph to draw it into after the write.
    pub graph: Option<String>,
}

impl Ask {
    /// An ask from a request: a JSON object (`patch` or `text`, `expect`,
    /// `message`, `dry_run`, `graph`, and `path` unless given), or a bare
    /// JSON Patch array with the rest in `query`.
    pub fn from_json(
        path: Option<String>,
        body: &Json,
        query: &[(&str, Option<String>)],
    ) -> Result<Ask, String> {
        let q = |k: &str| {
            query
                .iter()
                .find(|(n, _)| *n == k)
                .and_then(|(_, v)| v.clone())
        };
        let field = |k: &str| {
            body.get(k)
                .and_then(Json::as_str)
                .map(String::from)
                .or_else(|| q(k))
        };
        let path = path
            .or_else(|| field("path"))
            .ok_or("name the spec's file with path")?;
        let patch = match (body, body.get("patch")) {
            (Json::Arr(ops), _) => Some(ops.clone()),
            (_, Some(Json::Arr(ops))) => Some(ops.clone()),
            (_, Some(Json::Str(s))) => match crate::json::parse(s) {
                Ok(Json::Arr(ops)) => Some(ops),
                _ => return Err("patch is a list of operations".into()),
            },
            (_, Some(_)) => return Err("patch is a list of operations".into()),
            (_, None) => None,
        };
        let dry_run = match body.get("dry_run") {
            Some(Json::Bool(b)) => *b,
            Some(Json::Str(s)) => s == "true",
            _ => q("dry_run").is_some_and(|v| v != "false"),
        };
        Ok(Ask {
            path,
            patch,
            text: body.get("text").and_then(Json::as_str).map(String::from),
            expect: field("expect"),
            message: field("message").filter(|m| !m.trim().is_empty()),
            dry_run,
            graph: field("graph").filter(|g| !g.trim().is_empty()),
        })
    }
}

/// What came of an ask.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    /// 200 written or checked; 404 no spec to patch; 409 stale; 422
    /// refused with issues; 403 or 507 the write itself was refused.
    pub status: u16,
    pub path: String,
    pub kind: Option<&'static str>,
    pub previous: Option<String>,
    pub version: Option<String>,
    pub written: bool,
    /// `in-place`, `canonical` or `as-given`; empty when nothing was made.
    pub form: &'static str,
    /// The change as patch operations.
    pub changes: Vec<Json>,
    pub issues: Vec<Issue>,
    /// The spec's text after the change (written or not).
    pub text: Option<String>,
    /// For a View: its title and the content id of what it was drawn from.
    pub drawn: Option<(String, String)>,
    /// For a Render spec drawn into a graph: what the draw did.
    pub rendered: Option<String>,
    pub committed: Option<String>,
}

impl Answer {
    fn refused(mut self, status: u16, issues: Vec<Issue>) -> Answer {
        self.status = status;
        self.issues = issues;
        self.written = false;
        self
    }

    pub fn json(&self) -> Json {
        let opt = |v: &Option<String>| v.clone().map_or(Json::Null, Json::Str);
        let mut f = vec![
            ("ok".into(), Json::Bool(self.status == 200)),
            ("path".into(), Json::Str(self.path.clone())),
            (
                "kind".into(),
                self.kind.map_or(Json::Null, |k| Json::Str(k.into())),
            ),
            ("written".into(), Json::Bool(self.written)),
            ("previous".into(), opt(&self.previous)),
            ("version".into(), opt(&self.version)),
            ("form".into(), Json::Str(self.form.into())),
            ("changes".into(), Json::Arr(self.changes.clone())),
            (
                "issues".into(),
                Json::Arr(
                    self.issues
                        .iter()
                        .map(|i| {
                            Json::Obj(vec![
                                ("path".into(), Json::Str(i.path.clone())),
                                ("code".into(), Json::Str(i.code.into())),
                                ("message".into(), Json::Str(i.message.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
        ];
        if let Some((title, key)) = &self.drawn {
            f.push((
                "drawn".into(),
                Json::Obj(vec![
                    ("title".into(), Json::Str(title.clone())),
                    ("key".into(), Json::Str(key.clone())),
                ]),
            ));
        }
        if let Some(r) = &self.rendered {
            f.push(("rendered".into(), Json::Str(r.clone())));
        }
        if let Some(c) = &self.committed {
            f.push(("committed".into(), Json::Str(c.clone())));
        }
        if let Some(t) = &self.text {
            f.push(("text".into(), Json::Str(t.clone())));
        }
        Json::Obj(f)
    }

    /// The answer as an agent reads it: one line, then each issue.
    pub fn summary(&self) -> String {
        let mut out = if self.status != 200 {
            format!("{}: not written", self.path)
        } else if self.written {
            format!(
                "{} is now version {} ({}, {} change(s))",
                self.path,
                self.version
                    .as_deref()
                    .map_or("?", |v| &v[..v.len().min(12)]),
                self.form,
                self.changes.len()
            )
        } else if self.version.is_some() {
            format!("{}: the spec did not change", self.path)
        } else {
            format!("{}: checks pass; nothing was written (dry run)", self.path)
        };
        if let Some((title, _)) = &self.drawn {
            out += &format!("\ndrawn: {title}");
        }
        if let Some(r) = &self.rendered {
            out += &format!("\nrendered: {r}");
        }
        if let Some(c) = &self.committed {
            out += &format!("\ncommitted {}", &c[..c.len().min(12)]);
        }
        for i in &self.issues {
            out += &format!(
                "\n{} {}: {}",
                i.code,
                if i.path.is_empty() { "-" } else { &i.path },
                i.message
            );
        }
        out
    }
}

/// Check `ask`, and unless it is a dry run, write it: the whole of E911's
/// path from an edit to the spec's next version.
pub fn run(l: &mut Live, ask: &Ask) -> Answer {
    let path = live::norm(&ask.path);
    let mut a = Answer {
        path: path.clone(),
        ..Answer::default()
    };
    if path.is_empty() {
        return a.refused(
            422,
            vec![issue("", "bad-path", "name the spec's file with path")],
        );
    }
    let current = match l.stat(&path) {
        Err(e) => return a.refused(500, vec![issue("", "write", e)]),
        Ok(Some((Kind::File, id))) => Some(id),
        Ok(Some(_)) => {
            return a.refused(
                422,
                vec![issue(
                    "",
                    "bad-path",
                    format!("{path} is a folder, not a spec"),
                )],
            );
        }
        Ok(None) => None,
    };
    a.previous = current.map(|id| id.to_hex());
    if let Some(want) = &ask.expect
        && let Err(m) = expected(&path, want, a.previous.as_deref())
    {
        return a.refused(409, vec![issue("", "stale", m)]);
    }
    let old_text = match current.map(|id| l.read(&id)) {
        None => None,
        Some(Err(e)) => return a.refused(500, vec![issue("", "write", e)]),
        Some(Ok(b)) => match String::from_utf8(b.to_vec()) {
            Ok(t) => Some(t),
            Err(_) => {
                return a.refused(422, vec![issue("", "parse", format!("{path} is not text"))]);
            }
        },
    };
    let old_spec = old_text.as_deref().map(Spec::parse);
    let (text, next) = match (&ask.patch, &ask.text) {
        (Some(_), Some(_)) => {
            return a.refused(
                422,
                vec![issue("", "bad-op", "send patch or text, not both")],
            );
        }
        (None, None) => {
            return a.refused(
                422,
                vec![issue(
                    "",
                    "bad-op",
                    "send patch (a list of operations) or text (the whole spec)",
                )],
            );
        }
        (Some(ops), None) => {
            let (Some(old), Some(base)) = (&old_text, &old_spec) else {
                return a.refused(
                    404,
                    vec![issue(
                        "",
                        "missing",
                        format!("no spec at {path}; send text to make one"),
                    )],
                );
            };
            let base = match base {
                Ok(s) => s,
                Err(e) => {
                    return a.refused(
                        422,
                        vec![issue(
                            "",
                            "parse",
                            format!(
                                "{path} does not read as a spec ({e}); send text to replace it"
                            ),
                        )],
                    );
                }
            };
            let mut next = base.clone();
            if let Err(i) = apply(&mut next, ops) {
                return a.refused(422, vec![i]);
            }
            a.changes = ops.clone();
            let (text, form) = written(old, base, &next);
            a.form = form;
            (text, next)
        }
        (None, Some(t)) => {
            let next = match Spec::parse(t) {
                Ok(s) => s,
                Err(e) => return a.refused(422, vec![issue("", "parse", e.to_string())]),
            };
            a.changes = match &old_spec {
                Some(Ok(base)) => diff(base, &next),
                _ => vec![Json::Obj(vec![
                    ("op".into(), Json::Str("add".into())),
                    ("path".into(), Json::Str("/spec".into())),
                ])],
            };
            a.form = "as-given";
            (t.clone(), next)
        }
    };
    a.kind = Some(next.kind.name());
    a.text = Some(text.clone());
    let mut issues = catalogue(&next);
    if ask.graph.is_some() && next.kind != SpecKind::Render {
        issues.push(issue(
            "",
            "bad-op",
            "graph is for a Render spec, which draws into it",
        ));
    }
    if ask.graph.is_some() && !l.render_tools {
        issues.push(issue(
            "",
            "render",
            "the render tools are off here (--render-tools, or render-tools in a host's config)",
        ));
    }
    if issues.is_empty() {
        issues = deep_check(l, &path, &text, &next, &mut a);
    }
    if !issues.is_empty() {
        return a.refused(422, issues);
    }
    a.status = 200;
    let same_text = old_text.as_deref() == Some(text.as_str());
    if same_text {
        a.changes.clear();
    }
    if ask.dry_run {
        return a;
    }
    if same_text && ask.graph.is_none() {
        a.version = a.previous.clone();
        return a;
    }
    if !l.has_room(text.len()) {
        return a.refused(
            507,
            vec![issue("", "write", "the store is full (--max-store)")],
        );
    }
    if !same_text {
        if let Err(e) = l.apply(vec![Op::Put(path.clone(), text.clone().into_bytes())]) {
            return a.refused(403, vec![issue("", "write", e)]);
        }
        a.written = true;
    }
    if let Some(graph) = &ask.graph {
        match render::render(l, Some(&path), graph, false) {
            Ok(r) => a.rendered = Some(r),
            Err(e) => {
                // A chain that does not draw changes nothing; neither does
                // its spec's edit.
                if a.written {
                    let undo = match &old_text {
                        Some(t) => Op::Put(path.clone(), t.clone().into_bytes()),
                        None => Op::Remove(path.clone()),
                    };
                    if let Err(u) = l.apply(vec![undo]) {
                        return a.refused(
                            500,
                            vec![issue(
                                "",
                                "render",
                                format!("{e}; and undoing the write failed: {u}"),
                            )],
                        );
                    }
                }
                let p = pointer_in(&e, &next);
                return a.refused(422, vec![issue(p, "render", e)]);
            }
        }
    }
    a.version = match l.stat(&path) {
        Ok(Some((_, id))) => Some(id.to_hex()),
        _ => None,
    };
    if let Some(m) = &ask.message {
        match l.flush_with(true, Some(m)) {
            Ok(Some(c)) => a.committed = Some(c.to_hex()),
            Ok(None) => {}
            Err(e) => a.issues.push(issue(
                "",
                "write",
                format!("written, but not committed: {e}"),
            )),
        }
    }
    a
}

/// `next` as it is written over `old`: line by line where it can be, else
/// one dotted key per line.
fn written(old: &str, base: &Spec, next: &Spec) -> (String, &'static str) {
    match in_place(old, base, next) {
        Some(t) => (t, "in-place"),
        None => (next.text(), "canonical"),
    }
}

/// The text `ask` would leave the spec with, unchecked (`None` where it
/// would be refused before any check): what a host reads the `share:`
/// sources of, through the project's shares, before the edit is checked
/// and drawn.
pub fn preview(l: &mut Live, ask: &Ask) -> Option<String> {
    if let Some(t) = &ask.text {
        return Some(t.clone());
    }
    let ops = ask.patch.as_ref()?;
    let id = match l.stat(&live::norm(&ask.path)).ok()?? {
        (Kind::File, id) => id,
        _ => return None,
    };
    let old = String::from_utf8(l.read(&id).ok()?.to_vec()).ok()?;
    let base = Spec::parse(&old).ok()?;
    let mut next = base.clone();
    apply(&mut next, ops).ok()?;
    Some(written(&old, &base, &next).0)
}

/// Whether the spec is still the version `want` names (see `mcp`'s
/// `expect`).
fn expected(path: &str, want: &str, now: Option<&str>) -> Result<(), String> {
    let want = want.trim().trim_matches('"').to_ascii_lowercase();
    if want == "new" {
        return match now {
            None => Ok(()),
            Some(_) => Err(format!("{path} is already there, so nothing was written")),
        };
    }
    if want.len() < 8 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expect is the version you edited (8 or more hex digits), or new".into());
    }
    match now {
        Some(h) if h.starts_with(&want) => Ok(()),
        Some(h) => Err(format!(
            "{path} changed since you opened it (it is now version {}), so nothing was written",
            &h[..12]
        )),
        None => Err(format!(
            "{path} is gone since you opened it, so nothing was written"
        )),
    }
}

// ---------- the catalogue ----------

/// The typed keys a Build spec's settings take, by their first segment.
const FAMILIES: &[(&str, &[Key])] = &[
    ("mcp", mcpspec::MCP_KEYS),
    ("auth", servespec::SERVE_KEYS),
    ("search", searchspec::SEARCH_KEYS),
    ("backup", backupcmd::BACKUP_KEYS),
];

/// Every key the spec may not hold as it is, all at once.
pub fn catalogue(s: &Spec) -> Vec<Issue> {
    if let Some(found) = viewspec::key_issues(s) {
        return found
            .into_iter()
            .map(|k| issue(pointer(&k.key), k.code, k.message))
            .collect();
    }
    let mut out = Vec::new();
    match s.kind {
        SpecKind::Project => {
            let known = || projectspec::KEYS.iter().map(|(n, _)| *n);
            for k in s.entries.keys() {
                if !known().any(|n| n == k) {
                    out.push(unknown(k, "Project", known()));
                }
            }
        }
        SpecKind::Build => {
            for (k, v) in &s.entries {
                let family = k.split('.').next().unwrap_or("");
                let Some((_, keys)) = FAMILIES.iter().find(|(f, _)| *f == family) else {
                    continue;
                };
                match keys.iter().find(|key| key.name == k) {
                    None => out.push(unknown(k, family, keys.iter().map(|key| key.name))),
                    Some(key) => {
                        if let Err(e) = spec::fits(key.ty, v) {
                            out.push(issue(pointer(k), "wrong-type", format!("{k}: {e}")));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn unknown<'a>(k: &str, kind: &str, known: impl Iterator<Item = &'a str> + Clone) -> Issue {
    let hint = match nearest(k, known.clone()) {
        Some(n) => format!("did you mean {n}?"),
        None => format!("{kind} keys: {}", known.collect::<Vec<_>>().join(", ")),
    };
    issue(
        pointer(k),
        "unknown-key",
        format!("{k} is not a {kind} key; {hint}"),
    )
}

/// The known key nearest `key` by edit distance, if one is near enough to
/// be a slip. A `*` in a pattern stands for the key's own segment there (a
/// trailing one for the rest of it).
pub fn nearest<'a>(key: &str, known: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let segs: Vec<&str> = key.split('.').collect();
    let mut best: Option<(usize, String)> = None;
    for p in known {
        let ps: Vec<&str> = p.split('.').collect();
        let inst: Vec<String> = ps
            .iter()
            .enumerate()
            .map(|(i, s)| match *s {
                "*" if i == ps.len() - 1 && segs.len() > i => segs[i..].join("."),
                "*" => segs.get(i).copied().unwrap_or("name").to_string(),
                s => s.to_string(),
            })
            .collect();
        let cand = inst.join(".");
        let d = distance(key, &cand);
        if best.as_ref().is_none_or(|(b, _)| d < *b) {
            best = Some((d, cand));
        }
    }
    let (d, cand) = best?;
    (d > 0 && d <= (key.len() / 3).max(2)).then_some(cand)
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// What only reading the whole spec shows: a View drawn, a Design's
/// tokens, a Project page, a Render chain.
fn deep_check(l: &mut Live, path: &str, text: &str, s: &Spec, a: &mut Answer) -> Vec<Issue> {
    let found = match s.kind {
        SpecKind::View => match viewspec::draw(l, text, &[], None) {
            Ok(d) => {
                a.drawn = Some((d.title.clone(), d.key.to_hex()));
                return Vec::new();
            }
            Err(e) => Some(("draw", e)),
        },
        SpecKind::Design => viewspec::with_draft(path, text.as_bytes().to_vec(), || {
            viewspec::design_tokens(l, path)
        })
        .err()
        .map(|e| ("invalid", e)),
        SpecKind::Project => projectspec::parse(text).err().map(|e| ("invalid", e)),
        SpecKind::Render => Chain::parse(text).err().map(|e| ("invalid", e.to_string())),
        _ => None,
    };
    found
        .map(|(code, e)| vec![issue(pointer_in(&e, s), code, e)])
        .unwrap_or_default()
}

/// The pointer of the longest key of `s` that a message starts with (or
/// names after a file's `path: `), else `/spec`.
fn pointer_in(message: &str, s: &Spec) -> String {
    let mut best: Option<&str> = None;
    for k in s.entries.keys() {
        let named = message.match_indices(k.as_str()).any(|(i, _)| {
            let before = &message[..i];
            let after = &message[i + k.len()..];
            (before.is_empty() || before.ends_with(": ") || before.ends_with(' '))
                && (after.starts_with(':') || after.starts_with(' ') || after.is_empty())
        });
        if named && best.is_none_or(|b| k.len() > b.len()) {
            best = Some(k);
        }
    }
    best.map_or_else(|| "/spec".into(), pointer)
}

/// The JSON Pointer of a key: `source.sales.file` is
/// `/spec/source/sales/file`.
pub fn pointer(key: &str) -> String {
    if key.is_empty() {
        return "/spec".into();
    }
    format!(
        "/spec/{}",
        key.replace('~', "~0").replace('/', "~1").replace('.', "/")
    )
}

// ---------- applying operations ----------

enum Item {
    At(usize),
    End,
}

enum At {
    /// The key, or every key under it ("" for all of `spec`).
    Keys(String),
    /// One item of the list a key holds.
    Item(String, Item),
    Use(Option<Item>),
    Name,
    Label(String),
    Note(String),
}

fn item(seg: &str) -> Option<Item> {
    if seg == "-" {
        return Some(Item::End);
    }
    if seg.is_empty()
        || !seg.bytes().all(|b| b.is_ascii_digit())
        || (seg.len() > 1 && seg.starts_with('0'))
    {
        return None;
    }
    seg.parse().ok().map(Item::At)
}

fn target(s: &Spec, ptr: &str) -> Result<At, String> {
    let Some(rest) = ptr.strip_prefix('/') else {
        return Err(
            "a path is a JSON Pointer under /spec or /metadata, such as /spec/title".into(),
        );
    };
    let segs: Vec<String> = rest
        .split('/')
        .map(|p| p.replace("~1", "/").replace("~0", "~"))
        .collect();
    match segs[0].as_str() {
        "spec" => {
            let rest = &segs[1..];
            match rest {
                [] => return Ok(At::Keys(String::new())),
                [u] if u == "use" => return Ok(At::Use(None)),
                [u, i] if u == "use" => {
                    return item(i)
                        .map(|i| At::Use(Some(i)))
                        .ok_or_else(|| format!("{i} is not an index of use"));
                }
                _ => {}
            }
            if let [head @ .., last] = rest
                && !head.is_empty()
                && let Some(i) = item(last)
            {
                let key = head.join(".");
                if matches!(s.entries.get(&key), Some(Value::List(_))) {
                    return Ok(At::Item(key, i));
                }
            }
            let key = rest.join(".");
            if !spec::is_key(&key) {
                return Err(format!(
                    "{key} is not a key: dotted names of lowercase letters, digits and _, starting with a letter"
                ));
            }
            Ok(At::Keys(key))
        }
        "metadata" => match &segs[1..] {
            [n] if n == "name" => Ok(At::Name),
            [m, k] if m == "labels" => Ok(At::Label(k.clone())),
            [m, k] if m == "annotations" => Ok(At::Note(k.clone())),
            _ => Err("under /metadata a patch sets name, labels/KEY or annotations/KEY".into()),
        },
        "kind" | "apiVersion" => {
            Err("a spec's kind stays as it is; send its whole text to write another".into())
        }
        _ => Err("a path is a JSON Pointer under /spec or /metadata, such as /spec/title".into()),
    }
}

/// A JSON value as a spec value: one that is not a mapping.
fn scalar(j: &Json) -> Result<Value, String> {
    match j {
        Json::Null => Ok(Value::Unset),
        Json::Bool(b) => Ok(Value::Bool(*b)),
        Json::Num(n) if n.is_finite() => Ok(Value::Num(*n)),
        Json::Num(_) => Err("numbers are finite".into()),
        Json::Str(s) => Ok(spec::text_value(s)),
        Json::Arr(vs) => vs
            .iter()
            .map(|v| match v {
                Json::Arr(_) | Json::Obj(_) => {
                    Err("a list holds text, numbers and references".to_string())
                }
                v => scalar(v),
            })
            .collect::<Result<_, _>>()
            .map(Value::List),
        Json::Obj(_) => Err("an object sets the keys under its path".into()),
    }
}

/// The keys a JSON value sets under `key`: itself, or each key of an
/// object under it.
fn keys_of(key: &str, j: &Json, out: &mut Vec<(String, Value)>) -> Result<(), String> {
    match j {
        Json::Obj(fields) => {
            if fields.is_empty() {
                return Err(format!(
                    "{}: an empty object sets nothing",
                    if key.is_empty() { "spec" } else { key }
                ));
            }
            for (k, v) in fields {
                let full = if key.is_empty() {
                    k.clone()
                } else {
                    format!("{key}.{k}")
                };
                if !spec::is_key(&full) {
                    return Err(format!("{full} is not a key"));
                }
                keys_of(&full, v, out)?;
            }
            Ok(())
        }
        _ if key.is_empty() => Err("the spec is a mapping; give an object".into()),
        j => {
            out.push((key.to_string(), scalar(j)?));
            Ok(())
        }
    }
}

fn under(key: &str, k: &str) -> bool {
    key.is_empty() || k == key || k.strip_prefix(key).is_some_and(|r| r.starts_with('.'))
}

fn subtree(s: &Spec, key: &str) -> Vec<(String, Value)> {
    s.entries
        .iter()
        .filter(|(k, _)| under(key, k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn clear(s: &mut Spec, key: &str) -> usize {
    let before = s.entries.len();
    s.entries.retain(|k, _| !under(key, k));
    before - s.entries.len()
}

/// A spec value as JSON (a reference as its text).
pub fn json_of(v: &Value) -> Json {
    match v {
        Value::Num(n) => Json::Num(*n),
        Value::Bool(b) => Json::Bool(*b),
        Value::Word(s) | Value::Str(s) => Json::Str(s.clone()),
        Value::Ref(r) => Json::Str(r.to_string()),
        Value::List(vs) => Json::Arr(vs.iter().map(json_of).collect()),
        Value::Unset => Json::Null,
    }
}

fn same(a: &[(String, Value)], b: &[(String, Value)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((ka, va), (kb, vb))| ka == kb && json_of(va) == json_of(vb))
}

fn use_refs(j: &Json) -> Result<Vec<Ref>, String> {
    let one = |j: &Json| match j.as_str().map(spec::text_value) {
        Some(Value::Ref(r)) => Ok(r),
        _ => Err(format!(
            "{} is not a reference such as file:base.yaml",
            j.encode()
        )),
    };
    match j {
        Json::Arr(vs) => vs.iter().map(one).collect(),
        j => one(j).map(|r| vec![r]),
    }
}

fn text_arg(j: &Json) -> Result<String, String> {
    j.as_str()
        .map(String::from)
        .ok_or_else(|| "takes text".into())
}

/// Apply `ops` to `s` in order, all or none.
pub fn apply(s: &mut Spec, ops: &[Json]) -> Result<(), Issue> {
    let mut work = s.clone();
    for (n, op) in ops.iter().enumerate() {
        let at = op
            .get("path")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let fail = |code, m: String| issue(at.clone(), code, format!("operation {}: {m}", n + 1));
        let Some(name) = op.get("op").and_then(Json::as_str) else {
            return Err(fail("bad-op", "each operation names its op (add, remove, replace, move, copy or test) and its path".into()));
        };
        if op.get("path").and_then(Json::as_str).is_none() {
            return Err(fail("bad-op", format!("{name} needs a path")));
        }
        let value = op.get("value");
        let needs_value = matches!(name, "add" | "replace" | "test");
        if needs_value && value.is_none() {
            return Err(fail("bad-op", format!("{name} needs a value")));
        }
        let t = target(&work, &at).map_err(|e| fail("bad-path", e))?;
        let r = match name {
            "add" | "replace" | "remove" | "test" => one(&mut work, name, t, value),
            "move" | "copy" => {
                let from = op.get("from").and_then(Json::as_str).unwrap_or("");
                let src = match target(&work, from) {
                    Ok(At::Keys(k)) if !k.is_empty() => k,
                    Ok(_) => {
                        return Err(fail(
                            "bad-op",
                            format!("{name} takes keys under /spec (from and path)"),
                        ));
                    }
                    Err(e) => {
                        return Err(issue(from, "bad-path", format!("operation {}: {e}", n + 1)));
                    }
                };
                let At::Keys(dst) = t else {
                    return Err(fail(
                        "bad-op",
                        format!("{name} takes keys under /spec (from and path)"),
                    ));
                };
                carry(&mut work, name == "move", &src, &dst)
            }
            other => Err((
                "bad-op",
                format!(
                    "{other} is not an operation; ops are add, remove, replace, move, copy and test"
                ),
            )),
        };
        r.map_err(|(code, m)| fail(code, m))?;
    }
    *s = work;
    Ok(())
}

type OpResult = Result<(), (&'static str, String)>;

fn one(s: &mut Spec, name: &str, t: At, value: Option<&Json>) -> OpResult {
    let v = || value.cloned().unwrap_or(Json::Null);
    let wrong = |e: String| ("wrong-type", e);
    match t {
        At::Keys(key) => {
            let now = subtree(s, &key);
            match name {
                "test" => {
                    let mut want = Vec::new();
                    keys_of(&key, &v(), &mut want).map_err(wrong)?;
                    want.sort_by(|a, b| a.0.cmp(&b.0));
                    if !same(&now, &want) {
                        return Err((
                            "test-failed",
                            format!("{} is not {}", show(&key), v().encode()),
                        ));
                    }
                }
                "remove" => {
                    if clear(s, &key) == 0 {
                        return Err(("missing", format!("{} is not set", show(&key))));
                    }
                }
                _ => {
                    if name == "replace" && now.is_empty() && !key.is_empty() {
                        return Err(("missing", format!("{} is not set; add it", show(&key))));
                    }
                    let mut set = Vec::new();
                    keys_of(&key, &v(), &mut set).map_err(wrong)?;
                    clear(s, &key);
                    s.entries.extend(set);
                }
            }
        }
        At::Item(key, i) => {
            let Some(Value::List(list)) = s.entries.get_mut(&key) else {
                return Err(("missing", format!("{key} holds no list")));
            };
            let len = list.len();
            match (name, i) {
                ("add", Item::End) => list.push(scalar(&v()).map_err(wrong)?),
                ("add", Item::At(n)) if n <= len => list.insert(n, scalar(&v()).map_err(wrong)?),
                ("replace", Item::At(n)) if n < len => list[n] = scalar(&v()).map_err(wrong)?,
                ("remove", Item::At(n)) if n < len => {
                    list.remove(n);
                }
                ("test", Item::At(n)) if n < len => {
                    if json_of(&list[n]) != json_of(&scalar(&v()).map_err(wrong)?) {
                        return Err((
                            "test-failed",
                            format!("{key} item {n} is not {}", v().encode()),
                        ));
                    }
                }
                _ => return Err(("missing", format!("{key} has {len} item(s); no such item"))),
            }
        }
        At::Use(None) => match name {
            "remove" if s.uses.is_empty() => return Err(("missing", "use is not set".into())),
            "remove" => s.uses.clear(),
            "replace" if s.uses.is_empty() => {
                return Err(("missing", "use is not set; add it".into()));
            }
            "test" => {
                let want = use_refs(&v()).map_err(wrong)?;
                if want != s.uses {
                    return Err(("test-failed", format!("use is not {}", v().encode())));
                }
            }
            _ => s.uses = use_refs(&v()).map_err(wrong)?,
        },
        At::Use(Some(i)) => {
            let len = s.uses.len();
            let r = || {
                use_refs(&v()).and_then(|mut rs| {
                    if rs.len() == 1 {
                        Ok(rs.remove(0))
                    } else {
                        Err("one reference".into())
                    }
                })
            };
            match (name, i) {
                ("add", Item::End) => s.uses.push(r().map_err(wrong)?),
                ("add", Item::At(n)) if n <= len => s.uses.insert(n, r().map_err(wrong)?),
                ("replace", Item::At(n)) if n < len => s.uses[n] = r().map_err(wrong)?,
                ("remove", Item::At(n)) if n < len => {
                    s.uses.remove(n);
                }
                ("test", Item::At(n)) if n < len => {
                    if s.uses[n] != r().map_err(wrong)? {
                        return Err((
                            "test-failed",
                            format!("use item {n} is not {}", v().encode()),
                        ));
                    }
                }
                _ => return Err(("missing", format!("use has {len} item(s); no such item"))),
            }
        }
        At::Name => match name {
            "remove" if s.meta.name.is_none() => {
                return Err(("missing", "metadata.name is not set".into()));
            }
            "remove" => s.meta.name = None,
            "replace" if s.meta.name.is_none() => {
                return Err(("missing", "metadata.name is not set; add it".into()));
            }
            "test" => {
                if s.meta.name.as_deref() != v().as_str() {
                    return Err((
                        "test-failed",
                        format!("metadata.name is not {}", v().encode()),
                    ));
                }
            }
            _ => s.meta.name = Some(text_arg(&v()).map_err(wrong)?),
        },
        At::Label(k) => meta_entry(&mut s.meta.labels, "labels", &k, name, value)?,
        At::Note(k) => meta_entry(&mut s.meta.annotations, "annotations", &k, name, value)?,
    }
    Ok(())
}

/// An operation on one of `metadata.labels` or `metadata.annotations`.
fn meta_entry(
    map: &mut BTreeMap<String, String>,
    field: &str,
    k: &str,
    name: &str,
    value: Option<&Json>,
) -> OpResult {
    let v = value.cloned().unwrap_or(Json::Null);
    match name {
        "remove" => {
            if map.remove(k).is_none() {
                return Err(("missing", format!("metadata.{field}.{k} is not set")));
            }
        }
        "test" => {
            if map.get(k).map(String::as_str) != v.as_str() {
                return Err((
                    "test-failed",
                    format!("metadata.{field}.{k} is not {}", v.encode()),
                ));
            }
        }
        _ => {
            if name == "replace" && !map.contains_key(k) {
                return Err((
                    "missing",
                    format!("metadata.{field}.{k} is not set; add it"),
                ));
            }
            map.insert(
                k.to_string(),
                text_arg(&v).map_err(|e| ("wrong-type", format!("metadata.{field}.{k} {e}")))?,
            );
        }
    }
    Ok(())
}

fn show(key: &str) -> String {
    if key.is_empty() {
        "spec".into()
    } else {
        key.into()
    }
}

/// `move` (or `copy`) the keys at `src` to `dst`.
fn carry(s: &mut Spec, remove: bool, src: &str, dst: &str) -> OpResult {
    if src == dst {
        return Ok(());
    }
    if remove && under(src, dst) {
        return Err(("bad-op", format!("{src} cannot move under itself")));
    }
    let keys = subtree(s, src);
    if keys.is_empty() {
        return Err(("missing", format!("{src} is not set")));
    }
    if remove {
        clear(s, src);
    }
    clear(s, dst);
    for (k, v) in keys {
        let rest = &k[src.len()..];
        s.entries.insert(format!("{dst}{rest}"), v);
    }
    Ok(())
}

/// The change from `a` to `b` as patch operations, key by key.
pub fn diff(a: &Spec, b: &Spec) -> Vec<Json> {
    let op = |o: &str, p: String, v: Option<Json>| {
        let mut f = vec![
            ("op".into(), Json::Str(o.into())),
            ("path".into(), Json::Str(p)),
        ];
        if let Some(v) = v {
            f.push(("value".into(), v));
        }
        Json::Obj(f)
    };
    let mut out = Vec::new();
    if a.kind != b.kind {
        out.push(op(
            "replace",
            "/kind".into(),
            Some(Json::Str(b.kind.name().into())),
        ));
    }
    if a.meta.name != b.meta.name {
        out.push(match &b.meta.name {
            Some(n) => op(
                if a.meta.name.is_some() {
                    "replace"
                } else {
                    "add"
                },
                "/metadata/name".into(),
                Some(Json::Str(n.clone())),
            ),
            None => op("remove", "/metadata/name".into(), None),
        });
    }
    for (field, ma, mb) in [
        ("labels", &a.meta.labels, &b.meta.labels),
        ("annotations", &a.meta.annotations, &b.meta.annotations),
    ] {
        let p = |k: &str| {
            format!(
                "/metadata/{field}/{}",
                k.replace('~', "~0").replace('/', "~1")
            )
        };
        for k in ma.keys().filter(|k| !mb.contains_key(*k)) {
            out.push(op("remove", p(k), None));
        }
        for (k, v) in mb {
            match ma.get(k) {
                None => out.push(op("add", p(k), Some(Json::Str(v.clone())))),
                Some(o) if o != v => out.push(op("replace", p(k), Some(Json::Str(v.clone())))),
                _ => {}
            }
        }
    }
    if a.uses != b.uses {
        let refs = || {
            Some(Json::Arr(
                b.uses.iter().map(|r| Json::Str(r.to_string())).collect(),
            ))
        };
        out.push(match (a.uses.is_empty(), b.uses.is_empty()) {
            (true, _) => op("add", "/spec/use".into(), refs()),
            (_, true) => op("remove", "/spec/use".into(), None),
            _ => op("replace", "/spec/use".into(), refs()),
        });
    }
    for k in a.entries.keys().filter(|k| !b.entries.contains_key(*k)) {
        out.push(op("remove", pointer(k), None));
    }
    for (k, v) in &b.entries {
        match a.entries.get(k) {
            None => out.push(op("add", pointer(k), Some(json_of(v)))),
            Some(o) if o != v => out.push(op("replace", pointer(k), Some(json_of(v)))),
            _ => {}
        }
    }
    out
}

// ---------- writing the change in place ----------

struct Leaf {
    line: usize,
    start: usize,
    end: usize,
}

struct Block {
    line: usize,
    child: usize,
    last: usize,
}

struct Layout<'a> {
    lines: Vec<&'a str>,
    leaves: BTreeMap<String, Leaf>,
    blocks: BTreeMap<String, Block>,
    /// Keys whose lines are not one plain `key: value` (block lists, block
    /// text, flow mappings, lines not read): changed only in canonical form.
    rough: Vec<String>,
    /// Keys written as one-line flow mappings: their values change in place,
    /// but keys added under them or taken out go to the canonical form.
    fixed: Vec<String>,
    body_last: usize,
    body_indent: Option<usize>,
}

impl Layout<'_> {
    fn blocked(&self, key: &str) -> bool {
        self.rough.iter().any(|r| under(r, key) || under(key, r))
    }
}

fn indent(l: &str) -> Option<usize> {
    let t = l.trim_start_matches(' ');
    if t.is_empty() || t.starts_with('#') {
        None
    } else {
        Some(l.len() - t.len())
    }
}

/// `key: rest` at the start of `t`: the key and where its value starts.
fn split_key(t: &str) -> Option<(&str, &str)> {
    let end = t.find(':')?;
    let k = &t[..end];
    let rest = &t[end + 1..];
    let ok = !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.');
    (ok && (rest.is_empty() || rest.starts_with(' '))).then_some((k, rest))
}

/// The value in `rest` (after a key's colon): its start and end, before a
/// comment; and whether its quotes and brackets close on the line.
fn value_span(rest: &str) -> (usize, usize, bool) {
    let start = rest.len() - rest.trim_start_matches(' ').len();
    let (mut single, mut double, mut depth, mut esc) = (false, false, 0i32, false);
    let mut end = rest.len();
    let b = rest.as_bytes();
    for i in start..b.len() {
        let c = b[i];
        if double {
            match (esc, c) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => double = false,
                _ => {}
            }
            continue;
        }
        if single {
            if c == b'\'' {
                single = false;
            }
            continue;
        }
        match c {
            b'"' => double = true,
            b'\'' => single = true,
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth -= 1,
            b'#' if i > 0 && (b[i - 1] == b' ' || b[i - 1] == b'\t') => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let end = start + rest[start..end].trim_end().len();
    (start, end.max(start), !single && !double && depth == 0)
}

/// The values of the one-line flow mapping whose `{` is at `at` in `line`:
/// each one's dotted key under `prefix` and its span. Gives where the
/// mapping ends, or `None` for what this reader does not take apart (quoted
/// keys, anchors, an empty mapping, a mapping inside a list).
fn flow_leaves(
    line: &str,
    at: usize,
    prefix: &str,
    out: &mut Vec<(String, usize, usize)>,
) -> Option<usize> {
    let b = line.as_bytes();
    let skip = |mut i: usize| {
        while b.get(i) == Some(&b' ') {
            i += 1;
        }
        i
    };
    let mut i = at + 1;
    loop {
        i = skip(i);
        let ks = i;
        while b
            .get(i)
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.".contains(c))
        {
            i += 1;
        }
        if i == ks || b.get(i) != Some(&b':') || b.get(i + 1) != Some(&b' ') {
            return None;
        }
        let key = format!("{prefix}.{}", &line[ks..i]);
        i = skip(i + 1);
        i = if b.get(i) == Some(&b'{') {
            flow_leaves(line, i, &key, out)?
        } else {
            let (s, e) = flow_scalar(line, i)?;
            out.push((key, s, e));
            e
        };
        i = skip(i);
        match b.get(i)? {
            b',' => i += 1,
            b'}' => return Some(i + 1),
            _ => return None,
        }
    }
}

/// A value inside a flow mapping, starting at `at`: a quoted string, a flow
/// list, or plain text up to the next `,` or `}`.
fn flow_scalar(line: &str, at: usize) -> Option<(usize, usize)> {
    let b = line.as_bytes();
    let end = match *b.get(at)? {
        b'&' | b'*' | b'!' | b'|' | b'>' | b'#' | b',' | b'}' => return None,
        q @ (b'"' | b'\'') => {
            let mut i = at + 1;
            loop {
                match *b.get(i)? {
                    b'\\' if q == b'"' => i += 2,
                    c if c == q && q == b'\'' && b.get(i + 1) == Some(&q) => i += 2,
                    c if c == q => break i + 1,
                    _ => i += 1,
                }
            }
        }
        b'[' => {
            let (mut i, mut depth, mut quote) = (at, 0i32, None);
            loop {
                let c = *b.get(i)?;
                match (quote, c) {
                    (Some(b'"'), b'\\') => i += 1,
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, b'"' | b'\'') => quote = Some(c),
                    (None, b'[') => depth += 1,
                    (None, b'{' | b'#') => return None,
                    (None, b']') => {
                        depth -= 1;
                        if depth == 0 {
                            break i + 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            let mut i = at;
            while let Some(&c) = b.get(i) {
                match c {
                    b',' | b'}' => break,
                    b'[' | b']' | b'{' => return None,
                    b'#' if b[i - 1] == b' ' => return None,
                    _ => i += 1,
                }
            }
            at + line[at..i].trim_end().len()
        }
    };
    Some((at, end))
}

fn layout(text: &str) -> Option<Layout<'_>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let spec_line = lines.iter().position(|l| {
        l.strip_prefix("spec:")
            .is_some_and(|r| r.trim().is_empty() || r.trim_start().starts_with('#'))
    })?;
    let mut lay = Layout {
        lines: lines.clone(),
        leaves: BTreeMap::new(),
        blocks: BTreeMap::new(),
        rough: Vec::new(),
        fixed: Vec::new(),
        body_last: spec_line,
        body_indent: None,
    };
    if lines.iter().any(|l| l.contains('\t') || l.contains('\r')) {
        return None;
    }
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut i = spec_line + 1;
    let next_content =
        |from: usize| (from..lines.len()).find_map(|j| indent(lines[j]).map(|d| (j, d)));
    while i < lines.len() {
        let Some(ind) = indent(lines[i]) else {
            i += 1;
            continue;
        };
        if ind == 0 {
            break;
        }
        lay.body_indent.get_or_insert(ind);
        while stack.last().is_some_and(|(d, _)| *d >= ind) {
            stack.pop();
        }
        let prefix = stack.last().map(|(_, p)| p.clone()).unwrap_or_default();
        let t = &lines[i][ind..];
        // The lines this one owns: those more indented after it.
        let mut owned_last = i;
        while let Some((j, d)) = next_content(owned_last + 1) {
            if d > ind {
                owned_last = j;
            } else {
                break;
            }
        }
        let touch = |lay: &mut Layout, stack: &[(usize, String)], last: usize| {
            for (_, p) in stack {
                if let Some(b) = lay.blocks.get_mut(p) {
                    b.last = last;
                }
            }
            lay.body_last = last;
        };
        let Some((k, rest)) = split_key(t) else {
            lay.rough.push(prefix);
            touch(&mut lay, &stack, owned_last);
            i = owned_last + 1;
            continue;
        };
        let full = if prefix.is_empty() {
            k.to_string()
        } else {
            format!("{prefix}.{k}")
        };
        if full == "use" && prefix.is_empty() {
            lay.rough.push(full);
            touch(&mut lay, &stack, owned_last);
            i = owned_last + 1;
            continue;
        }
        let (s, e, closed) = value_span(rest);
        let value = &rest[s..e];
        if value.is_empty() {
            match next_content(i + 1) {
                Some((j, d)) if d > ind && split_key(&lines[j][d..]).is_some() => {
                    touch(&mut lay, &stack, i);
                    lay.blocks.insert(
                        full.clone(),
                        Block {
                            line: i,
                            child: d,
                            last: i,
                        },
                    );
                    stack.push((ind, full));
                    i += 1;
                    continue;
                }
                _ => lay.rough.push(full),
            }
        } else if !closed || owned_last > i || value.starts_with(['|', '>', '&', '*', '!']) {
            lay.rough.push(full);
        } else if value.starts_with('{') {
            let start = ind + k.len() + 1 + s;
            let mut found = Vec::new();
            if flow_leaves(lines[i], start, &full, &mut found) == Some(start + value.len()) {
                for (key, start, end) in found {
                    lay.leaves.insert(
                        key,
                        Leaf {
                            line: i,
                            start,
                            end,
                        },
                    );
                }
                lay.fixed.push(full);
            } else {
                lay.rough.push(full);
            }
        } else {
            let start = ind + k.len() + 1 + s;
            lay.leaves.insert(
                full,
                Leaf {
                    line: i,
                    start,
                    end: start + value.len(),
                },
            );
        }
        touch(&mut lay, &stack, owned_last);
        i = owned_last + 1;
    }
    Some(lay)
}

/// `next` written as `old` is laid out, changing only the lines its new
/// keys touch; `None` where that cannot be done (and the canonical form is
/// written instead). The result reads back as `next` or is not given.
fn in_place(old: &str, base: &Spec, next: &Spec) -> Option<String> {
    if base.kind != next.kind || base.meta != next.meta || base.uses != next.uses {
        return None;
    }
    let lay = layout(old)?;
    let in_flow = |k: &str| lay.fixed.iter().any(|f| under(f, k));
    // Lines taken out, and values changed within a line (several where the
    // line is a flow mapping).
    let mut gone: BTreeSet<usize> = BTreeSet::new();
    let mut spans: BTreeMap<usize, Vec<(usize, usize, String)>> = BTreeMap::new();
    let mut after: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
    for (k, v) in &base.entries {
        match next.entries.get(k) {
            Some(n) if n == v => continue,
            _ if lay.blocked(k) => return None,
            Some(n) => {
                let leaf = lay.leaves.get(k)?;
                spans
                    .entry(leaf.line)
                    .or_default()
                    .push((leaf.start, leaf.end, n.to_string()));
            }
            None if in_flow(k) => return None,
            None => {
                gone.insert(lay.leaves.get(k)?.line);
            }
        }
    }
    for (k, v) in next
        .entries
        .iter()
        .filter(|(k, _)| !base.entries.contains_key(*k))
    {
        if lay.blocked(k) || in_flow(k) {
            return None;
        }
        let parent = lay
            .blocks
            .iter()
            .filter(|(p, _)| {
                k.strip_prefix(p.as_str())
                    .is_some_and(|r| r.starts_with('.'))
            })
            .max_by_key(|(p, _)| p.len());
        let (at, ind, rest, owner) = match parent {
            Some((p, b)) => (b.last, b.child, &k[p.len() + 1..], p.clone()),
            None => (
                lay.body_last,
                lay.body_indent.unwrap_or(2),
                k.as_str(),
                String::new(),
            ),
        };
        after
            .entry(at)
            .or_default()
            .push((owner, format!("{}{rest}: {v}", " ".repeat(ind))));
    }
    // A mapping whose keys are all gone goes too, deepest first.
    let mut blocks: Vec<(&String, &Block)> = lay.blocks.iter().collect();
    blocks.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    for (p, b) in blocks {
        let kept =
            (b.line + 1..=b.last).any(|j| indent(lay.lines[j]).is_some() && !gone.contains(&j));
        let added = after.values().flatten().any(|(owner, _)| under(p, owner));
        if !kept && !added {
            gone.insert(b.line);
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(lay.lines.len() + after.len());
    for (i, l) in lay.lines.iter().enumerate() {
        if !gone.contains(&i) {
            let mut l = l.to_string();
            let mut edits = spans.remove(&i).unwrap_or_default();
            edits.sort_by_key(|e| std::cmp::Reverse(e.0));
            for (start, end, text) in edits {
                l.replace_range(start..end, &text);
            }
            out.push(l);
        }
        if let Some(ins) = after.get(&i) {
            out.extend(ins.iter().map(|(_, t)| t.clone()));
        }
    }
    let text = out.join("\n");
    (Spec::parse(&text).ok().as_ref() == Some(next)).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse as json;

    const CURVES: &str = "step\tsample\tdeflection\tload\n\
        1\ta\t0\t0\n2\ta\t1.5\t120\n3\ta\t3\t260\n4\ta\t4.5\t300\n\
        1\tb\t0\t0\n2\tb\t1.2\t150\n3\tb\t2.8\t310\n4\tb\t4.1\t390\n";

    /// A View laid out as a person writes one: comments, a block, flow
    /// mappings.
    const VIEW: &str = "apiVersion: ikam/v1\nkind: View\nmetadata:\n  name: curves\n\
        spec:\n  # what the page calls it\n  title: Load against deflection  # shown on top\n  \
        source:\n    run:\n      from: file:data/curves.tsv\n  mark: line\n  \
        x: {field: deflection}\n  y: {field: load, title: Load (N)}\n  color: {field: sample}\n";

    fn live(name: &str, files: &[(&str, &str)]) -> (std::path::PathBuf, Live) {
        let dir =
            std::env::temp_dir().join(format!("ikam-specpatch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.spec_patches = true;
        l.apply(
            files
                .iter()
                .map(|(p, b)| Op::Put(p.to_string(), b.as_bytes().to_vec()))
                .collect(),
        )
        .unwrap();
        (dir, l)
    }

    fn read(l: &mut Live, path: &str) -> String {
        let (_, id) = l.stat(path).unwrap().unwrap();
        String::from_utf8(l.read(&id).unwrap().to_vec()).unwrap()
    }

    fn ops(s: &str) -> Vec<Json> {
        match json(s).unwrap() {
            Json::Arr(v) => v,
            j => panic!("{j:?}"),
        }
    }

    fn patch(path: &str, p: &str) -> Ask {
        Ask {
            path: path.into(),
            patch: Some(ops(p)),
            ..Ask::default()
        }
    }

    #[test]
    fn operations_set_keys_by_their_pointers() {
        let mut s = Spec::parse(VIEW).unwrap();
        apply(
            &mut s,
            &ops(r#"[
                {"op": "replace", "path": "/spec/title", "value": "Bends"},
                {"op": "add", "path": "/spec/style/line/width", "value": 3},
                {"op": "add", "path": "/spec/source.run.select", "value": "sample=a"},
                {"op": "remove", "path": "/spec/color"},
                {"op": "add", "path": "/spec/y", "value": {"field": "load", "scale": "log"}},
                {"op": "test", "path": "/spec/mark", "value": "line"},
                {"op": "add", "path": "/metadata/labels/team", "value": "wood"},
                {"op": "add", "path": "/spec/use/-", "value": "file:designs/lab.yaml"}
            ]"#),
        )
        .unwrap();
        let e = &s.entries;
        assert_eq!(e["title"], Value::Word("Bends".into()));
        assert_eq!(e["style.line.width"], Value::Num(3.0));
        assert_eq!(e["source.run.select"], Value::Str("sample=a".into()));
        assert!(!e.keys().any(|k| k.starts_with("color")));
        // An object replaces every key under its path.
        assert_eq!(e["y.scale"], Value::Word("log".into()));
        assert!(!e.contains_key("y.title"));
        // Text reads as YAML reads it: a reference stays one.
        assert!(matches!(e["source.run.from"], Value::Ref(_)));
        assert_eq!(s.meta.labels["team"], "wood");
        assert_eq!(s.uses.len(), 1);
    }

    #[test]
    fn a_patch_is_all_or_nothing_and_names_what_stops_it() {
        let base = Spec::parse(VIEW).unwrap();
        let mut s = base.clone();
        let fails = |s: &mut Spec, p: &str| apply(s, &ops(p)).unwrap_err();
        let i = fails(
            &mut s,
            r#"[{"op": "replace", "path": "/spec/title", "value": "x"},
                {"op": "replace", "path": "/spec/subtitle", "value": "y"}]"#,
        );
        assert_eq!(s, base, "the first operation is not kept");
        assert_eq!((i.path.as_str(), i.code), ("/spec/subtitle", "missing"));
        assert!(
            i.message
                .starts_with("operation 2: subtitle is not set; add it"),
            "{}",
            i.message
        );
        let cases = [
            (
                r#"[{"op": "replace", "path": "/kind", "value": "Design"}]"#,
                "bad-path",
            ),
            (
                r#"[{"op": "add", "path": "/spec/Title", "value": "x"}]"#,
                "bad-path",
            ),
            (
                r#"[{"op": "test", "path": "/spec/mark", "value": "bar"}]"#,
                "test-failed",
            ),
            (
                r#"[{"op": "add", "path": "/spec/tags", "value": [[1]]}]"#,
                "wrong-type",
            ),
            (r#"[{"op": "add", "path": "/spec/title"}]"#, "bad-op"),
            (
                r#"[{"op": "merge", "path": "/spec/title", "value": 1}]"#,
                "bad-op",
            ),
            (
                r#"[{"op": "remove", "path": "/metadata/labels/none"}]"#,
                "missing",
            ),
            (
                r#"[{"op": "move", "from": "/spec/source", "path": "/spec/source/run"}]"#,
                "bad-op",
            ),
        ];
        for (p, code) in cases {
            let i = fails(&mut s, p);
            assert_eq!(i.code, code, "{p}: {i:?}");
            assert_eq!(s, base);
        }
    }

    #[test]
    fn list_items_moves_and_copies() {
        let mut s =
            Spec::parse("apiVersion: ikam/v1\nkind: View\nspec:\n  tags: [a, b]\n  x.field: t\n")
                .unwrap();
        apply(
            &mut s,
            &ops(r#"[
                {"op": "add", "path": "/spec/tags/-", "value": "c"},
                {"op": "remove", "path": "/spec/tags/0"},
                {"op": "replace", "path": "/spec/tags/0", "value": "B"},
                {"op": "test", "path": "/spec/tags/1", "value": "c"},
                {"op": "copy", "from": "/spec/x", "path": "/spec/y"},
                {"op": "move", "from": "/spec/x", "path": "/spec/color"}
            ]"#),
        )
        .unwrap();
        assert_eq!(
            s.entries["tags"],
            Value::List(vec![Value::Word("B".into()), Value::Word("c".into())])
        );
        assert_eq!(s.entries["y.field"], Value::Word("t".into()));
        assert_eq!(s.entries["color.field"], Value::Word("t".into()));
        assert!(!s.entries.contains_key("x.field"));
        let i = apply(
            &mut s,
            &ops(r#"[{"op": "remove", "path": "/spec/tags/5"}]"#),
        )
        .unwrap_err();
        assert_eq!(i.code, "missing");
    }

    #[test]
    fn a_diff_applied_gives_the_other_spec() {
        let a = Spec::parse(VIEW).unwrap();
        let b = Spec::parse(
            "apiVersion: ikam/v1\nkind: View\nmetadata:\n  name: bends\n  labels:\n    team: wood\nspec:\n  \
             use: [file:designs/lab.yaml]\n  title: Bends\n  source.run.from: file:data/curves.tsv\n  \
             mark: point\n  x.field: deflection\n  y.field: load\n",
        )
        .unwrap();
        let mut c = a.clone();
        apply(&mut c, &diff(&a, &b)).unwrap();
        assert_eq!(c, b);
        assert!(diff(&b, &b).is_empty());
    }

    #[test]
    fn an_edit_keeps_the_layout_where_it_can() {
        let base = Spec::parse(VIEW).unwrap();
        let edit = |p: &str| {
            let mut next = base.clone();
            apply(&mut next, &ops(p)).unwrap();
            in_place(VIEW, &base, &next)
        };
        let t =
            edit(r#"[{"op": "replace", "path": "/spec/title", "value": "Bends: load"}]"#).unwrap();
        assert!(t.contains("  # what the page calls it\n"), "{t}");
        assert!(
            t.contains("  title: \"Bends: load\"  # shown on top\n"),
            "{t}"
        );
        assert_eq!(t.lines().count(), VIEW.lines().count());
        // A key added under a block goes in the block, at its indent.
        let t = edit(r#"[{"op": "add", "path": "/spec/source/run/select", "value": "sample=a"}]"#)
            .unwrap();
        assert!(
            t.contains(
                "      from: file:data/curves.tsv\n      select: \"sample=a\"\n  mark: line\n"
            ),
            "{t}"
        );
        let t = edit(r#"[{"op": "add", "path": "/spec/frame/width", "value": 640}]"#).unwrap();
        assert!(
            t.ends_with("  color: {field: sample}\n  frame.width: 640\n"),
            "{t}"
        );
        // A block whose keys all go, goes with them; comments stay.
        let t = edit(
            r#"[{"op": "remove", "path": "/spec/source"},
                         {"op": "add", "path": "/spec/data", "value": "file:data/curves.tsv"}]"#,
        )
        .unwrap();
        assert!(!t.contains("source:") && !t.contains("run:"), "{t}");
        assert!(t.contains("# shown on top"));
        // A value inside a flow mapping changes where it stands, the rest of
        // its line kept; two on one line both change.
        let t = edit(
            r#"[{"op": "replace", "path": "/spec/y/field", "value": "force"},
                {"op": "replace", "path": "/spec/y/title", "value": "Force, kN"}]"#,
        )
        .unwrap();
        assert!(
            t.contains("\n  y: {field: force, title: \"Force, kN\"}\n"),
            "{t}"
        );
        assert!(t.contains("# shown on top"));
        // A key added to a flow mapping or taken out of one is written in
        // canonical form.
        assert!(edit(r#"[{"op": "add", "path": "/spec/x/title", "value": "D"}]"#).is_none());
        assert!(edit(r#"[{"op": "remove", "path": "/spec/y/title"}]"#).is_none());
        let flow = |line: &str| {
            let mut out = Vec::new();
            let at = line.find('{').unwrap();
            flow_leaves(line, at, "k", &mut out).map(|end| (end, out))
        };
        assert_eq!(
            flow("  a: {in: [x, \"y, z\"], with: {col: q2}, s: 'it''s'}  # c"),
            Some((
                51,
                vec![
                    ("k.in".into(), 10, 21),
                    ("k.with.col".into(), 35, 37),
                    ("k.s".into(), 43, 50)
                ]
            ))
        );
        assert_eq!(flow("  a: {}"), None);
        assert_eq!(flow("  a: {\"q\": 1}"), None);
        assert_eq!(flow("  a: {l: [{b: 1}]}"), None);
        assert_eq!(flow("  a: {b: &x 1}"), None);
        assert!(edit(r#"[{"op": "add", "path": "/metadata/labels/a", "value": "b"}]"#).is_none());
    }

    #[test]
    fn unknown_keys_are_named_with_the_nearest_one() {
        assert_eq!(
            nearest("titel", ["title", "mark"]).as_deref(),
            Some("title")
        );
        assert_eq!(
            nearest("source.run.form", ["source.*.from"]).as_deref(),
            Some("source.run.from")
        );
        assert_eq!(nearest("css.colour.bg", ["css.*"]).as_deref(), None);
        assert_eq!(nearest("zzzzzz", ["title", "mark"]), None);
        let s = Spec::parse(&VIEW.replace("  mark: line", "  mark: line\n  titel: x")).unwrap();
        let found = catalogue(&s);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0].path.as_str(), found[0].code),
            ("/spec/titel", "unknown-key")
        );
        assert!(
            found[0].message.contains("did you mean title?"),
            "{}",
            found[0].message
        );
        let build = |body: &str| {
            Spec::parse(&format!("apiVersion: ikam/v1\nkind: Build\nspec:\n{body}")).unwrap()
        };
        let found = catalogue(&build(
            "  mcp.spec.patches: maybe\n  mcp.render.tool: true\n  other.key: 1\n",
        ));
        let codes: Vec<_> = found.iter().map(|i| (i.path.as_str(), i.code)).collect();
        assert_eq!(
            codes,
            [
                ("/spec/mcp/render/tool", "unknown-key"),
                ("/spec/mcp/spec/patches", "wrong-type")
            ]
        );
        assert!(found[0].message.contains("did you mean mcp.render.tools?"));
        assert!(catalogue(&build("  mcp.spec.patches: true\n")).is_empty());
        let project =
            Spec::parse("apiVersion: ikam/v1\nkind: Project\nspec:\n  titel: x\n").unwrap();
        assert_eq!(catalogue(&project)[0].code, "unknown-key");
    }

    #[test]
    fn a_view_is_checked_drawn_and_written_as_its_next_version() {
        let (dir, mut l) = live(
            "view",
            &[("data/curves.tsv", CURVES), ("views/curves.yaml", VIEW)],
        );
        let before = l.stat("views/curves.yaml").unwrap().unwrap().1.to_hex();
        let a = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "replace", "path": "/spec/title", "value": "Bends"}]"#,
            ),
        );
        assert_eq!(a.status, 200, "{}", a.summary());
        assert!(a.written && a.form == "in-place");
        assert_eq!(a.previous.as_deref(), Some(before.as_str()));
        assert_ne!(a.version, a.previous);
        assert_eq!(a.drawn.as_ref().map(|d| d.0.as_str()), Some("Bends"));
        let now = read(&mut l, "views/curves.yaml");
        assert!(now.contains("  title: Bends  # shown on top\n"), "{now}");
        assert!(
            a.summary().starts_with("views/curves.yaml is now version "),
            "{}",
            a.summary()
        );

        // The same edit again changes nothing.
        let b = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "replace", "path": "/spec/title", "value": "Bends"}]"#,
            ),
        );
        assert_eq!(b.status, 200);
        assert!(!b.written && b.changes.is_empty() && b.version == a.version);
        assert!(b.summary().contains("did not change"), "{}", b.summary());

        // An edit made on an older version is refused.
        let mut stale = patch(
            "views/curves.yaml",
            r#"[{"op": "replace", "path": "/spec/mark", "value": "point"}]"#,
        );
        stale.expect = Some(before[..12].into());
        let c = run(&mut l, &stale);
        assert_eq!((c.status, c.issues[0].code), (409, "stale"));
        stale.expect = Some(a.version.clone().unwrap()[..8].into());
        assert_eq!(run(&mut l, &stale).status, 200);

        // A key the kind does not take, and a field the data does not have.
        let d = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "add", "path": "/spec/colour/field", "value": "sample"}]"#,
            ),
        );
        assert_eq!(
            (d.status, d.issues[0].code, d.issues[0].path.as_str()),
            (422, "unknown-key", "/spec/colour/field")
        );
        let e = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "add", "path": "/spec/x", "value": {"field": "strain"}}]"#,
            ),
        );
        assert_eq!(
            (e.status, e.issues[0].code),
            (422, "draw"),
            "{}",
            e.summary()
        );
        assert!(e.issues[0].message.contains("strain"), "{}", e.summary());
        assert!(!e.written && read(&mut l, "views/curves.yaml").contains("x: {field: deflection}"));

        // A dry run checks and draws, and writes nothing.
        let mut dry = patch(
            "views/curves.yaml",
            r#"[{"op": "replace", "path": "/spec/title", "value": "Dry"}]"#,
        );
        dry.dry_run = true;
        let f = run(&mut l, &dry);
        assert_eq!(f.status, 200);
        assert!(
            !f.written
                && f.drawn.as_ref().unwrap().0 == "Dry"
                && f.text.as_deref().unwrap().contains("title: Dry")
        );
        assert!(f.summary().contains("dry run"));
        assert!(!read(&mut l, "views/curves.yaml").contains("Dry"));

        // A value in a flow mapping changes in place; a key added to one
        // writes the spec in its canonical form.
        let g = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "replace", "path": "/spec/x/field", "value": "step"}]"#,
            ),
        );
        assert_eq!((g.status, g.form), (200, "in-place"), "{}", g.summary());
        assert!(read(&mut l, "views/curves.yaml").contains("\n  x: {field: step}\n"));
        let g = run(
            &mut l,
            &patch(
                "views/curves.yaml",
                r#"[{"op": "add", "path": "/spec/x/title", "value": "Step"}]"#,
            ),
        );
        assert_eq!((g.status, g.form), (200, "canonical"), "{}", g.summary());
        assert!(read(&mut l, "views/curves.yaml").contains("\n  x.field: step\n"));

        // Only a Render spec draws into a graph.
        let mut graph = patch(
            "views/curves.yaml",
            r#"[{"op": "replace", "path": "/spec/mark", "value": "point"}]"#,
        );
        graph.graph = Some("views/curves.graph".into());
        assert_eq!(run(&mut l, &graph).issues[0].code, "bad-op");

        // With a message, the version is committed.
        let mut m = patch(
            "views/curves.yaml",
            r#"[{"op": "replace", "path": "/spec/mark", "value": "line"}]"#,
        );
        m.message = Some("bends: lines".into());
        let h = run(&mut l, &m);
        assert!(h.written && h.committed.is_some(), "{}", h.summary());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn whole_text_makes_a_spec_and_patches_need_one() {
        let (dir, mut l) = live(
            "text",
            &[("data/curves.tsv", CURVES), ("views/a/b.md", "x")],
        );
        let p = run(
            &mut l,
            &patch(
                "views/new.yaml",
                r#"[{"op": "add", "path": "/spec/title", "value": "x"}]"#,
            ),
        );
        assert_eq!((p.status, p.issues[0].code), (404, "missing"));
        let folder = run(&mut l, &patch("views/a", "[]"));
        assert_eq!((folder.status, folder.issues[0].code), (422, "bad-path"));
        let both = Ask {
            text: Some(VIEW.into()),
            ..patch("views/new.yaml", "[]")
        };
        assert_eq!(run(&mut l, &both).issues[0].code, "bad-op");
        let make = Ask {
            path: "views/new.yaml".into(),
            text: Some(VIEW.into()),
            expect: Some("new".into()),
            ..Ask::default()
        };
        let a = run(&mut l, &make);
        assert_eq!((a.status, a.form), (200, "as-given"), "{}", a.summary());
        assert_eq!(read(&mut l, "views/new.yaml"), VIEW);
        assert_eq!(run(&mut l, &make).status, 409);
        // Whole text over a spec lists what it changed as operations.
        let b = run(
            &mut l,
            &Ask {
                path: "views/new.yaml".into(),
                text: Some(VIEW.replace("mark: line", "mark: point")),
                ..Ask::default()
            },
        );
        assert_eq!(
            b.changes,
            ops(r#"[{"op": "replace", "path": "/spec/mark", "value": "point"}]"#)
        );
        let bad = Ask {
            path: "views/new.yaml".into(),
            text: Some("apiVersion: ikam/v1\nkind: View\nspec: [\n".into()),
            ..Ask::default()
        };
        assert_eq!(run(&mut l, &bad).issues[0].code, "parse");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn designs_and_projects_are_checked_as_their_pages_read_them() {
        let design =
            "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: lab\nspec:\n  font.size: 13\n";
        let project =
            "apiVersion: ikam/v1\nkind: Project\nspec:\n  title: Bends\n  runs:\n    from: runs\n";
        let (dir, mut l) = live(
            "kinds",
            &[("designs/lab.yaml", design), ("project.yaml", project)],
        );
        let a = run(
            &mut l,
            &patch(
                "designs/lab.yaml",
                r##"[{"op": "add", "path": "/spec/color/grid", "value": "#dddddd"}]"##,
            ),
        );
        assert_eq!(a.status, 200, "{}", a.summary());
        let b = run(
            &mut l,
            &patch(
                "designs/lab.yaml",
                r##"[{"op": "add", "path": "/spec/colr/grid", "value": "#dddddd"}]"##,
            ),
        );
        assert_eq!(
            (b.status, b.issues[0].code),
            (422, "unknown-key"),
            "{}",
            b.summary()
        );
        let c = run(
            &mut l,
            &patch(
                "project.yaml",
                r#"[{"op": "add", "path": "/spec/runs/heading", "value": "Bends"}]"#,
            ),
        );
        assert_eq!(c.status, 200, "{}", c.summary());
        assert!(read(&mut l, "project.yaml").contains("    from: runs\n    heading: Bends\n"));
        let d = run(
            &mut l,
            &patch(
                "project.yaml",
                r#"[{"op": "add", "path": "/spec/runs/heding", "value": "Bends"}]"#,
            ),
        );
        assert!(
            d.issues[0].message.contains("did you mean runs.heading?"),
            "{}",
            d.summary()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    const SPEC: &str = "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    \
        one: {from: file:pub/one.md}\n    two: {from: file:pub/two.md}\n    both: {join: [one, two]}\n  \
        artifact:\n    both: {node: both, to: out/both.md}\n";

    #[test]
    fn a_render_spec_is_drawn_into_its_graph_or_left_as_it_was() {
        let (dir, mut l) = live(
            "render",
            &[
                ("pub/one.md", "alpha\n"),
                ("pub/two.md", "beta\n"),
                ("pub/three.md", "gamma\n"),
                ("render/n.yaml", SPEC),
            ],
        );
        let mut ask = patch(
            "render/n.yaml",
            r#"[{"op": "replace", "path": "/spec/node/two/from", "value": "file:pub/three.md"}]"#,
        );
        ask.graph = Some("render/n.graph".into());
        let off = run(&mut l, &ask);
        assert_eq!((off.status, off.issues[0].code), (422, "render"));
        l.render_tools = true;
        let a = run(&mut l, &ask);
        assert_eq!(a.status, 200, "{}", a.summary());
        assert_eq!(a.form, "in-place");
        assert!(read(&mut l, "render/n.yaml").contains("\n    two: {from: file:pub/three.md}\n"));
        assert!(
            a.rendered.as_deref().unwrap().contains("out/both.md"),
            "{}",
            a.summary()
        );
        assert_eq!(read(&mut l, "out/both.md"), "alpha\ngamma\n");
        // A chain that does not draw leaves the spec as it was.
        let before = read(&mut l, "render/n.yaml");
        let mut bad = patch(
            "render/n.yaml",
            r#"[{"op": "replace", "path": "/spec/node/two/from", "value": "file:pub/none.md"}]"#,
        );
        bad.graph = ask.graph.clone();
        let b = run(&mut l, &bad);
        assert_eq!(
            (b.status, b.issues[0].code),
            (422, "render"),
            "{}",
            b.summary()
        );
        assert!(!b.written);
        assert_eq!(read(&mut l, "render/n.yaml"), before);
        // A chain that does not read is refused before anything is written.
        let c = run(
            &mut l,
            &patch(
                "render/n.yaml",
                r#"[{"op": "replace", "path": "/spec/node/both/join", "value": ["one", "six"]}]"#,
            ),
        );
        assert_eq!(
            (c.status, c.issues[0].code),
            (422, "invalid"),
            "{}",
            c.summary()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_ask_reads_from_a_body_or_a_bare_patch() {
        let a = Ask::from_json(
            None,
            &json(r#"{"path": "v.yaml", "patch": "[{\"op\":\"remove\",\"path\":\"/spec/a\"}]", "dry_run": "true", "message": " "}"#).unwrap(),
            &[],
        )
        .unwrap();
        assert_eq!(a.path, "v.yaml");
        assert_eq!(a.patch.unwrap().len(), 1);
        assert!(a.dry_run && a.message.is_none());
        let b = Ask::from_json(
            Some("w.yaml".into()),
            &json(r#"[{"op":"remove","path":"/spec/a"}]"#).unwrap(),
            &[
                ("expect", Some("new".into())),
                ("dry_run", Some(String::new())),
            ],
        )
        .unwrap();
        assert_eq!(
            (b.path.as_str(), b.expect.as_deref(), b.dry_run),
            ("w.yaml", Some("new"), true)
        );
        assert!(
            Ask::from_json(
                None,
                &json(r#"{"path": "v.yaml", "patch": {}}"#).unwrap(),
                &[]
            )
            .is_err()
        );
    }

    /// E911's measure: every key of every spec under `IKAM_SPECS` (default:
    /// the repository's packages) changed by one patch, one key at a time;
    /// how many are written in place, and that each written text reads
    /// back as the patched spec. `cargo test --release --bin ikam
    /// specpatch::tests::layout_kept -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn layout_kept_over_the_specs_in_the_tree() {
        let root = std::env::var("IKAM_SPECS").unwrap_or_else(|_| "..".into());
        let mut files = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(root)];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if p.is_dir() && name != "target" && !name.starts_with('.') {
                    stack.push(p);
                } else if name.ends_with(".yaml")
                    && let Ok(t) = std::fs::read_to_string(&p)
                    && t.lines().any(|l| l.trim_end() == "apiVersion: ikam/v1")
                {
                    files.push((p, t));
                }
            }
        }
        files.sort();
        let changed = |v: &Value| -> Json {
            match v {
                Value::Num(n) => Json::Num(n + 1.0),
                Value::Bool(b) => Json::Bool(!b),
                Value::Word(w) | Value::Str(w) => Json::Str(format!("{w}x")),
                Value::Ref(r) => Json::Str(format!("{r}x")),
                Value::List(vs) => {
                    let mut out: Vec<Json> = vs.iter().map(json_of).collect();
                    out.push(Json::Str("x".into()));
                    Json::Arr(out)
                }
                Value::Unset => Json::Num(1.0),
            }
        };
        let (mut specs, mut edits, mut kept, mut lines_touched, mut wrong) = (0, 0, 0, 0usize, 0);
        let (mut adds, mut adds_kept, mut removes, mut removes_kept) = (0, 0, 0, 0);
        let mut kinds: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        let started = std::time::Instant::now();
        for (_, text) in &files {
            let Ok(base) = Spec::parse(text) else {
                continue;
            };
            specs += 1;
            let mut try_ops = |op: Json| -> Option<bool> {
                let mut next = base.clone();
                apply(&mut next, &[op]).ok()?;
                let (t, form) = written(text, &base, &next);
                if Spec::parse(&t).ok().as_ref() != Some(&next) {
                    wrong += 1;
                }
                if form == "in-place" {
                    // Lines changed: those of one text the other does not
                    // have, counted as a multiset, the larger side.
                    let mut count: BTreeMap<&str, i64> = BTreeMap::new();
                    for l in text.lines() {
                        *count.entry(l).or_default() += 1;
                    }
                    for l in t.lines() {
                        *count.entry(l).or_default() -= 1;
                    }
                    let out: i64 = count.values().filter(|c| **c > 0).sum();
                    let added: i64 = -count.values().filter(|c| **c < 0).sum::<i64>();
                    lines_touched += out.max(added) as usize;
                }
                Some(form == "in-place")
            };
            for (k, v) in &base.entries {
                let op = Json::Obj(vec![
                    ("op".into(), Json::Str("replace".into())),
                    ("path".into(), Json::Str(pointer(k))),
                    ("value".into(), changed(v)),
                ]);
                if let Some(inplace) = try_ops(op) {
                    edits += 1;
                    let e = kinds.entry(base.kind.name()).or_default();
                    e.0 += 1;
                    if inplace {
                        kept += 1;
                        e.1 += 1;
                    }
                }
                let rm = Json::Obj(vec![
                    ("op".into(), Json::Str("remove".into())),
                    ("path".into(), Json::Str(pointer(k))),
                ]);
                if let Some(inplace) = try_ops(rm) {
                    removes += 1;
                    removes_kept += usize::from(inplace);
                }
                let parent = k.rsplit_once('.').map_or("", |(p, _)| p);
                let new_key = if parent.is_empty() {
                    "zz_added".to_string()
                } else {
                    format!("{parent}.zz_added")
                };
                let add = Json::Obj(vec![
                    ("op".into(), Json::Str("add".into())),
                    ("path".into(), Json::Str(pointer(&new_key))),
                    ("value".into(), Json::Num(1.0)),
                ]);
                if let Some(inplace) = try_ops(add) {
                    adds += 1;
                    adds_kept += usize::from(inplace);
                }
            }
        }
        eprintln!(
            "{} spec files, {specs} read; replace: {kept} of {edits} in place; remove: {removes_kept} of {removes}; \
             add: {adds_kept} of {adds}; by kind (edits, in place): {kinds:?}; lines changed per in-place edit: {:.2}; \
             written text not the patched spec: {wrong}; {:.1} ms",
            files.len(),
            lines_touched as f64 / (kept + removes_kept + adds_kept).max(1) as f64,
            started.elapsed().as_secs_f64() * 1e3
        );
        assert_eq!(wrong, 0);
    }
}
