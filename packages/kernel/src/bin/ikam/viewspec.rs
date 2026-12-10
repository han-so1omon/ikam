//! View specs (E560, off: `ikam live --view-specs`, or `view-specs NAME` in
//! an `ikam host` config): a chart or a table described by a spec of kind
//! `View`, stored in the tree like any other file and drawn by the server as
//! SVG, so no project needs code of its own to be seen. Design in
//! `docs/plans/2026-11-30-view-specs.md`.
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: View
//! metadata:
//!   name: beam-load
//! spec:
//!   title: Load against deflection
//!   design: file:designs/lab.yaml
//!   source:
//!     run:
//!       from: file:runs/beam.tsv
//!       as: tsv
//!   mark: line
//!   x: {field: deflection, title: Deflection (mm)}
//!   y: {field: load, title: Load (N)}
//!   color: {field: sample}
//!   knob:
//!     top: {key: y.max, min: 100, max: 2000, step: 50, label: Load axis top}
//!   replay: {field: step}
//! ```
//!
//! Everything a view does is a key: what it reads (`source.<name>.from` and
//! `.as`, "load from here like this", as build specs say it), how it draws
//! (`mark`, `x`, `y`, `color`, `layer.<name>.*`, `table.*`), how it looks (a
//! `Design` spec of tokens named by `design`, and `style.<token>` for this
//! view only), the sliders the page shows (`knob.<name>.*`, each bound to a
//! numeric key) and how it replays (`replay.field`, rows up to or at each
//! value of a field, or `replay.over: versions`, the committed versions of
//! the data file). A source `as: output` reads a projection of an `Output`
//! spec, a small dataflow in the manner of Rama: an append-only log of
//! records kept as segments (a `corpus:` folder of JSON-lines files), and
//! projections named over it (`series`, `latest`, `group`). With
//! `dataflow: stream` (the default) each projection's state is kept by the
//! log prefix it covers, so a read after one more segment folds that segment
//! alone; `dataflow: batch` recomputes from the whole log. Both answer the
//! same table, bit for bit, because a fold over segments one by one is a
//! fold over them as one.
//!
//! Share sources (E603): on `ikam host`, a source may be
//! `file:share:SOURCE/SHARE/PATH`, a file another project shares with this
//! one (any right, `read` included); so may a view's `design`, and a
//! design's `use` and `css.from` (E605). A design read through a share
//! names its own files by `file:PATH` in the source project, read through
//! the same share. The host reads it through the share
//! before drawing, so the drawing shows what the share gives (its commit,
//! its scope) and nothing is stored in this project; a share that is
//! revoked, expired, given to another project or that does not cover the
//! path is refused. Outside a host such a source is refused.
//!
//! New views (E604): a data file's page (`.csv`, `.tsv`, `.jsonl`) links to a
//! new view over it, a first spec from its columns (`starter`) drawn and
//! open in the editor, saved only when Save is pressed.
//!
//! A `Design` has a page of its own (E606, `/design?path=P`): its tokens
//! as drawn, after `use` and `css.from`, with swatches, and the views of
//! the tree that draw with it (as their `design`, or through a design that
//! uses it). Unsaved text of the design is drawn in those views with
//! `with_draft`, so a change that breaks them is seen before it is saved.
//!
//! The same spec, the same input bytes and the same frame give the same SVG
//! bytes; the render key is the content id of the spec's canonical text,
//! each input's content id and the frame, so a stored drawing can be named
//! by what it was drawn from.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use ikam_kernel::spec::{Loc, Meta, Ref, RefKind, Spec, SpecKind, Value};
use ikam_kernel::{Id, Kind};

use crate::http::esc;
use crate::json::{self, Json};
use crate::live::{Live, norm};

/// Deepest chain of designs one design `use`s.
const MAX_USE: usize = 8;
/// Committed versions `replay.over: versions` reads.
const MAX_VERSIONS: usize = 200;
/// Rows one source may hold.
const MAX_ROWS: usize = 200_000;
/// Files one `corpus:` log may hold.
const MAX_SEGMENTS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
enum T {
    Num,
    Text,
    Bool,
    Ref,
    Texts,
    Word(&'static [&'static str]),
    /// Checked by another table (a design token, a filter value).
    Any,
}

const MARKS: &[&str] = &["line", "point", "bar", "area", "table"];
const SCALE_TYPES: &[&str] = &["quantitative", "nominal", "ordinal"];
const AGGREGATES: &[&str] = &["none", "sum", "mean", "count", "min", "max"];
const LOADERS: &[&str] = &["csv", "tsv", "jsonl", "output"];
/// E910: how a view writes a selection, how it reads one, and what reading
/// does to rows outside it.
const SELECT_AS: &[&str] = &["interval-x", "point"];
const RULES: &[&str] = &["crossfilter", "intersect", "union"];
const FILTER_MODES: &[&str] = &["filter", "highlight"];
/// E910: clauses one request may carry, and values one point clause may name.
const MAX_CLAUSES: usize = 64;
const MAX_PICKED: usize = 1000;

/// The keys of a `View`. `*` stands for one name; a trailing `*` for the
/// rest of the key.
const VIEW_KEYS: &[(&str, T, &str)] = &[
    ("title", T::Text, "the title over the view"),
    ("width", T::Num, "width in pixels (default 640)"),
    (
        "height",
        T::Num,
        "height in pixels (default 360; a table grows)",
    ),
    (
        "design",
        T::Ref,
        "a Design spec whose tokens style the view",
    ),
    ("style.*", T::Any, "a design token for this view only"),
    (
        "source.*.from",
        T::Ref,
        "where the source is (file: or corpus:)",
    ),
    ("source.*.as", T::Word(LOADERS), "how to read it"),
    (
        "source.*.delimiter",
        T::Text,
        "csv: the field delimiter (default ,)",
    ),
    (
        "source.*.header",
        T::Bool,
        "csv, tsv: the first line names the columns (default true)",
    ),
    (
        "source.*.projection",
        T::Text,
        "output: the projection to read (default: the only one, or the log)",
    ),
    (
        "source.*.where.*",
        T::Any,
        "keep rows whose field equals this value (or one of a list)",
    ),
    ("source.*.limit", T::Num, "keep the first N rows"),
    (
        "data",
        T::Text,
        "the source the main layer draws (default: the only one)",
    ),
    ("mark", T::Word(MARKS), "line, point, bar, area or table"),
    (
        "label",
        T::Text,
        "the main layer's legend name (default: its y title, where there are other layers)",
    ),
    ("x.field", T::Text, "the field across"),
    (
        "x.type",
        T::Word(SCALE_TYPES),
        "quantitative, nominal or ordinal (default: from the data)",
    ),
    ("x.title", T::Text, "the axis title (default: the field)"),
    ("x.min", T::Num, "the axis start"),
    ("x.max", T::Num, "the axis end"),
    ("x.zero", T::Bool, "the axis includes 0 (default false)"),
    ("y.field", T::Text, "the field up"),
    ("y.title", T::Text, "the axis title (default: the field)"),
    ("y.min", T::Num, "the axis start"),
    ("y.max", T::Num, "the axis end"),
    (
        "y.zero",
        T::Bool,
        "the axis includes 0 (default: for bars and areas)",
    ),
    (
        "y.aggregate",
        T::Word(AGGREGATES),
        "rows with the same x and color give one value",
    ),
    ("color.field", T::Text, "one series per value of this field"),
    ("color.title", T::Text, "the legend title"),
    (
        "color.domain",
        T::Texts,
        "the color field's values (or layers' legend names) in color order: each keeps its palette place on every drawing; others come after (E905)",
    ),
    (
        "order.field",
        T::Text,
        "line, area: join the points in this field's order (default: left to right)",
    ),
    (
        "aspect",
        T::Word(&["free", "equal"]),
        "equal: a unit across is as long as a unit up, for shapes (default free)",
    ),
    ("layer.*.data", T::Text, "the source this layer draws"),
    ("layer.*.mark", T::Word(MARKS), "this layer's mark"),
    ("layer.*.x.field", T::Text, "this layer's field across"),
    ("layer.*.y.field", T::Text, "this layer's field up"),
    (
        "layer.*.y.aggregate",
        T::Word(AGGREGATES),
        "this layer's aggregate",
    ),
    ("layer.*.color.field", T::Text, "this layer's series field"),
    ("layer.*.order.field", T::Text, "this layer's point order"),
    (
        "layer.*.label",
        T::Text,
        "the legend name of a layer without a color field",
    ),
    (
        "table.columns",
        T::Texts,
        "the columns a table shows, in order (default: all)",
    ),
    ("table.rows", T::Num, "the rows a table shows (default 50)"),
    ("knob.*.key", T::Text, "the numeric key the slider sets"),
    ("knob.*.min", T::Num, "the slider's lowest value"),
    ("knob.*.max", T::Num, "the slider's highest value"),
    (
        "knob.*.step",
        T::Num,
        "the slider's step (default 1/100 of the range)",
    ),
    (
        "knob.*.label",
        T::Text,
        "the slider's label (default its name)",
    ),
    (
        "replay.data",
        T::Text,
        "the source that replays (default the main layer's)",
    ),
    (
        "replay.field",
        T::Text,
        "replay over the values of this field",
    ),
    (
        "replay.mode",
        T::Word(&["upto", "at"]),
        "rows up to the frame's value, or at it (default upto)",
    ),
    (
        "replay.over",
        T::Word(&["field", "versions"]),
        "field (default with replay.field) or versions: the data file's commits",
    ),
    (
        "select.*.as",
        T::Word(SELECT_AS),
        "E910: how this view writes the selection NAME: interval-x (a drag across a numeric x) or point (a click on a legend entry)",
    ),
    (
        "select.*.field",
        T::Text,
        "the field the selection names (default: x.field for interval-x, color.field for point)",
    ),
    (
        "filter.*.rule",
        T::Word(RULES),
        "E910: how this view reads selection NAME: crossfilter (every clause but its own, default), intersect (every clause) or union (any clause)",
    ),
    (
        "filter.*.field",
        T::Text,
        "this view's field the clauses test (default: the field each clause names)",
    ),
    (
        "filter.*.data",
        T::Texts,
        "the sources filtered (default: every source with the field)",
    ),
    (
        "filter.*.mode",
        T::Word(FILTER_MODES),
        "filter (default): rows outside the selection leave; highlight: they stay, greyed; the axes stay either way",
    ),
];

/// Design tokens: key, type, default. A `Design` spec sets them, a view's
/// `style.<token>` overrides them, and `css.<token>` takes one from a CSS
/// custom property of the file at `css.from` (a design system exported as
/// CSS, such as one made in Claude).
const TOKENS: &[(&str, T, &str)] = &[
    ("color.background", T::Text, "#ffffff"),
    ("color.text", T::Text, "#1f2328"),
    ("color.muted", T::Text, "#59636e"),
    ("color.grid", T::Text, "#e6e8eb"),
    ("color.axis", T::Text, "#8c959f"),
    (
        "palette",
        T::Texts,
        "#2f6fdd #d1495b #2a9d8f #e9a03b #7b5ea7 #5c946e #c06c84 #3d5a80",
    ),
    (
        "font.family",
        T::Text,
        "system-ui, -apple-system, Segoe UI, sans-serif",
    ),
    ("font.size", T::Num, "12"),
    ("font.title", T::Num, "15"),
    ("space.pad", T::Num, "16"),
    ("line.width", T::Num, "2"),
    ("point.size", T::Num, "3"),
    ("bar.gap", T::Num, "0.2"),
    ("grid.show", T::Bool, "true"),
    // E904: light (default) draws with the tokens above, dark with the
    // dark.* ones, auto with both, following the page or the system.
    ("scheme", T::Word(&["light", "dark", "auto"]), "light"),
    ("dark.color.background", T::Text, "#1d1d1b"),
    ("dark.color.text", T::Text, "#ecebe7"),
    ("dark.color.muted", T::Text, "#a6a29a"),
    ("dark.color.grid", T::Text, "#34332f"),
    ("dark.color.axis", T::Text, "#6b6862"),
    (
        "dark.palette",
        T::Texts,
        "#6ea1f5 #f07a89 #47c1b1 #f2b54f #a98be0 #7dbf8f #e38fa8 #8aa8d6",
    ),
];

/// E904: the tokens a scheme swaps; each has a `dark.` twin.
const SCHEMED: [&str; 6] = [
    "color.background",
    "color.text",
    "color.muted",
    "color.grid",
    "color.axis",
    "palette",
];

const OUTPUT_KEYS: &[(&str, T, &str)] = &[
    (
        "log",
        T::Ref,
        "the records: a JSON-lines file, or a corpus: folder of them read in name order",
    ),
    (
        "dataflow",
        T::Word(&["stream", "batch"]),
        "stream (default): fold only the segments added since the last read; batch: recompute from the whole log",
    ),
    (
        "projection.*.as",
        T::Word(&["series", "latest", "group"]),
        "how the projection reads the log",
    ),
    (
        "projection.*.fields",
        T::Texts,
        "series, latest: the fields kept (default: all)",
    ),
    ("projection.*.by", T::Text, "latest, group: the key field"),
    (
        "projection.*.sum",
        T::Texts,
        "group: fields summed (columns sum_<field>)",
    ),
    (
        "projection.*.mean",
        T::Texts,
        "group: fields averaged (columns mean_<field>)",
    ),
    (
        "projection.*.count",
        T::Bool,
        "group: a count column (default true)",
    ),
    (
        "projection.*.where.*",
        T::Any,
        "keep records whose field equals this value",
    ),
];

fn matches(pattern: &str, key: &str) -> bool {
    let (p, k): (Vec<&str>, Vec<&str>) = (pattern.split('.').collect(), key.split('.').collect());
    for (i, seg) in p.iter().enumerate() {
        if *seg == "*" && i == p.len() - 1 && i < k.len() {
            return true;
        }
        match k.get(i) {
            Some(s) if *seg == "*" || seg == s => {}
            _ => return false,
        }
    }
    p.len() == k.len()
}

fn lookup(
    table: &'static [(&'static str, T, &'static str)],
    key: &str,
) -> Option<(&'static str, T)> {
    table
        .iter()
        .find(|(p, _, _)| matches(p, key))
        .map(|(p, t, _)| (*p, *t))
}

fn type_ok(t: T, v: &Value) -> Result<(), String> {
    let ok = match (t, v) {
        (T::Any, _) => true,
        (T::Num, Value::Num(n)) => n.is_finite(),
        (T::Text, Value::Word(_) | Value::Str(_)) => true,
        (T::Bool, Value::Bool(_)) => true,
        (T::Ref, Value::Ref(_)) => true,
        (T::Texts, Value::List(vs)) => vs
            .iter()
            .all(|v| matches!(v, Value::Word(_) | Value::Str(_))),
        (T::Word(ws), Value::Word(w) | Value::Str(w)) => {
            if !ws.contains(&w.as_str()) {
                return Err(format!("{w} is not one of {}", ws.join(", ")));
            }
            true
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{v} is not {}",
            match t {
                T::Num => "a number",
                T::Text => "text",
                T::Bool => "true or false",
                T::Ref => "a reference such as file:PATH",
                T::Texts => "a list of text, such as [a, b]",
                T::Word(_) | T::Any => "allowed here",
            }
        ))
    }
}

fn check(
    table: &'static [(&'static str, T, &'static str)],
    kind: &str,
    spec: &Spec,
) -> Result<(), String> {
    for (k, v) in &spec.entries {
        let Some((_, t)) = lookup(table, k) else {
            return Err(format!(
                "{k} is not a {kind} key; {kind} keys: {}",
                table
                    .iter()
                    .map(|(p, _, _)| *p)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        type_ok(t, v).map_err(|e| format!("{k}: {e}"))?;
        if let Some(token) = k.strip_prefix("style.") {
            token_type(token)
                .and_then(|t| type_ok(t, v))
                .map_err(|e| format!("{k}: {e}"))?;
        }
    }
    Ok(())
}

/// E911: one key a spec may not hold as it is.
pub struct KeyIssue {
    pub key: String,
    /// `unknown-key`, `wrong-type` or `invalid`.
    pub code: &'static str,
    pub message: String,
}

/// E911: every key problem in a View, Design or Output spec at once (where
/// `check` stops at the first), each with its key; `None` for other kinds.
/// An unknown key names the nearest known one.
pub fn key_issues(spec: &Spec) -> Option<Vec<KeyIssue>> {
    let (table, kind) = match spec.kind {
        SpecKind::View => (VIEW_KEYS, "View"),
        SpecKind::Output => (OUTPUT_KEYS, "Output"),
        SpecKind::Design => return Some(design_issues(spec)),
        _ => return None,
    };
    let mut out = Vec::new();
    let wrong = |k: &str, e: String| KeyIssue {
        key: k.into(),
        code: "wrong-type",
        message: format!("{k}: {e}"),
    };
    if spec.kind == SpecKind::View && !spec.uses.is_empty() {
        out.push(KeyIssue {
            key: "use".into(),
            code: "invalid",
            message: "a View names its design with design:, not use:".into(),
        });
    }
    for (k, v) in &spec.entries {
        let Some((_, t)) = lookup(table, k) else {
            out.push(unknown_key(k, kind, table.iter().map(|(p, _, _)| *p)));
            continue;
        };
        if let Err(e) = type_ok(t, v) {
            out.push(wrong(k, e));
            continue;
        }
        if let Some(token) = k.strip_prefix("style.") {
            match token_type(token) {
                Err(_) => {
                    let styles: Vec<String> = TOKENS
                        .iter()
                        .map(|(t, _, _)| format!("style.{t}"))
                        .collect();
                    out.push(unknown_key(k, "style", styles.iter().map(String::as_str)));
                }
                Ok(t) => {
                    if let Err(e) = type_ok(t, v) {
                        out.push(wrong(k, e));
                    }
                }
            }
        }
    }
    Some(out)
}

fn unknown_key<'a>(k: &str, kind: &str, known: impl Iterator<Item = &'a str> + Clone) -> KeyIssue {
    let hint = match crate::specpatch::nearest(k, known.clone()) {
        Some(n) => format!("did you mean {n}?"),
        None => format!("{kind} keys: {}", known.collect::<Vec<_>>().join(", ")),
    };
    KeyIssue {
        key: k.into(),
        code: "unknown-key",
        message: format!("{k} is not a {kind} key; {hint}"),
    }
}

/// A Design's keys: its tokens, `css.from`, and `css.<token>` naming a
/// custom property of that CSS.
fn design_issues(spec: &Spec) -> Vec<KeyIssue> {
    let mut known: Vec<String> = TOKENS.iter().map(|(t, _, _)| t.to_string()).collect();
    known.push("css.from".into());
    known.extend(TOKENS.iter().map(|(t, _, _)| format!("css.{t}")));
    let mut out = Vec::new();
    for (k, v) in &spec.entries {
        let bad = |m: &str| KeyIssue {
            key: k.clone(),
            code: "wrong-type",
            message: format!("{k}: {m}"),
        };
        if k == "css.from" {
            if !matches!(v, Value::Ref(_)) {
                out.push(bad("takes file:PATH, a CSS file"));
            }
            continue;
        }
        let token = k.strip_prefix("css.").unwrap_or(k);
        match token_type(token) {
            Err(_) => out.push(unknown_key(k, "Design", known.iter().map(String::as_str))),
            Ok(_) if k.starts_with("css.") => {
                if text_of(v).is_none() && !matches!(v, Value::List(_)) {
                    out.push(bad("names a CSS custom property, such as --brand"));
                }
            }
            Ok(t) => {
                if let Err(e) = type_ok(t, v) {
                    out.push(bad(&e));
                }
            }
        }
    }
    out
}

fn token_type(token: &str) -> Result<T, String> {
    TOKENS
        .iter()
        .find(|(k, _, _)| *k == token)
        .map(|(_, t, _)| *t)
        .ok_or_else(|| {
            format!(
                "{token} is not a design token; tokens: {}",
                TOKENS
                    .iter()
                    .map(|(k, _, _)| *k)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Word(s) | Value::Str(s) => Some(s.clone()),
        Value::Num(n) => Some(plain(*n)),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn texts_of(v: &Value) -> Vec<String> {
    match v {
        Value::List(vs) => vs.iter().filter_map(text_of).collect(),
        v => text_of(v).into_iter().collect(),
    }
}

/// E606: one design token as a Design at a path draws it.
pub struct Token {
    pub key: String,
    /// The value as text (a list joined with ", ").
    pub value: String,
    /// The colors in it, checked as a design's colors are, for swatches.
    pub colors: Vec<String>,
    /// Set by the design (or a design it uses), not the default.
    pub set: bool,
}

/// E606: the tokens the Design at `path` draws with, after its `use` and
/// `css.from`, in key order; the design's own error if it does not load.
pub fn design_tokens(live: &mut Live, path: &str) -> Result<Vec<Token>, String> {
    let r = Ref {
        kind: RefKind::File,
        loc: Loc::Path {
            path: norm(path),
            rev: None,
        },
    };
    let mut d = Design::new();
    load_design(live, &r, 0, &mut d, &mut Vec::new())?;
    let base = Design::new();
    Ok(d.tokens
        .iter()
        .map(|(k, v)| Token {
            key: k.clone(),
            value: match v {
                Value::Num(n) => plain(*n),
                Value::Bool(b) => b.to_string(),
                v => texts_of(v).join(", "),
            },
            colors: if k.starts_with("color.") || k == "palette" || k.starts_with("dark.") {
                texts_of(v)
            } else {
                Vec::new()
            },
            set: base.tokens.get(k) != Some(v),
        })
        .collect())
}

/// E606: whether the View `text` draws with the Design at `path`: as its
/// `design`, or used by that design (through `use`, 8 deep), read in this
/// tree.
pub fn uses_design(live: &mut Live, text: &str, path: &str) -> bool {
    let target = norm(path);
    let Ok(spec) = Spec::parse(text) else {
        return false;
    };
    let Some(Value::Ref(r)) = spec.entries.get("design") else {
        return false;
    };
    let mut todo = vec![(r.clone(), 0)];
    let mut seen = BTreeSet::new();
    while let Some((r, depth)) = todo.pop() {
        let Loc::Path { path, rev: None } = &r.loc else {
            continue;
        };
        let p = norm(path);
        if p == target {
            return true;
        }
        if depth >= MAX_USE || !seen.insert(p) {
            continue;
        }
        let Ok((bytes, ..)) = read_file(live, &r, "design") else {
            continue;
        };
        if let Ok(d) = Spec::parse(&String::from_utf8_lossy(&bytes)) {
            todo.extend(d.uses.into_iter().map(|u| (u, depth + 1)));
        }
    }
    false
}

/// Whether these bytes are a `Design` spec (for a "design" link, E606).
pub fn is_design(bytes: &[u8]) -> bool {
    is_kind(bytes, "Design")
}

/// Whether these bytes are a `View` spec (for a "draw" link).
pub fn is_view(bytes: &[u8]) -> bool {
    is_kind(bytes, "View")
}

fn is_kind(bytes: &[u8], kind: &str) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let Ok(t) = std::str::from_utf8(head) else {
        return false;
    };
    t.starts_with("apiVersion: ikam/v1")
        && t.lines().any(|l| l.trim_end() == format!("kind: {kind}"))
}

// ---- design -------------------------------------------------------------

#[derive(Clone, Debug)]
struct Design {
    tokens: BTreeMap<String, Value>,
}

impl Design {
    fn new() -> Design {
        let mut tokens = BTreeMap::new();
        for (k, t, d) in TOKENS {
            let v = match t {
                T::Num => Value::Num(d.parse().unwrap()),
                T::Bool => Value::Bool(*d == "true"),
                T::Texts => Value::List(d.split(' ').map(|s| Value::Str(s.into())).collect()),
                _ => Value::Str((*d).into()),
            };
            tokens.insert((*k).to_string(), v);
        }
        Design { tokens }
    }

    fn set(&mut self, token: &str, v: Value) -> Result<(), String> {
        let t = token_type(token)?;
        type_ok(t, &v).map_err(|e| format!("{token}: {e}"))?;
        let v = match (t, v) {
            (T::Text, Value::Word(s)) => Value::Str(s),
            (T::Texts, Value::List(vs)) => {
                Value::List(vs.iter().filter_map(text_of).map(Value::Str).collect())
            }
            (_, v) => v,
        };
        let base = token.strip_prefix("dark.").unwrap_or(token);
        if base.starts_with("color.") {
            safe_color(&text_of(&v).unwrap_or_default()).map_err(|e| format!("{token}: {e}"))?;
        }
        if base == "palette" {
            let cs = texts_of(&v);
            if cs.is_empty() {
                return Err(format!("{token}: give at least one color"));
            }
            for c in &cs {
                safe_color(c).map_err(|e| format!("{token}: {e}"))?;
            }
        }
        if token == "font.family" {
            safe_font(&text_of(&v).unwrap_or_default())?;
        }
        if let Value::Num(n) = v
            && !(0.0..=10_000.0).contains(&n)
        {
            return Err(format!("{token}: {n} is out of range"));
        }
        self.tokens.insert(token.into(), v);
        Ok(())
    }

    fn s(&self, k: &str) -> String {
        text_of(&self.tokens[k]).unwrap_or_default()
    }

    fn n(&self, k: &str) -> f64 {
        match self.tokens[k] {
            Value::Num(n) => n,
            _ => 0.0,
        }
    }

    fn palette(&self) -> Vec<String> {
        texts_of(&self.tokens["palette"])
    }

    fn grid(&self) -> bool {
        matches!(self.tokens["grid.show"], Value::Bool(true))
    }

    /// E904: this design with its dark tokens in the light ones' places.
    fn darkened(&self) -> Design {
        let mut d = self.clone();
        for k in SCHEMED {
            d.tokens
                .insert(k.to_string(), self.tokens[&format!("dark.{k}")].clone());
        }
        d
    }

    /// E904: drawn for both schemes, the page or the system choosing.
    fn auto(&self) -> bool {
        self.s("scheme") == "auto"
    }
}

/// A color that cannot break out of an SVG attribute or a CSS value.
fn safe_color(c: &str) -> Result<(), String> {
    let hex = c.len() > 1
        && c.len() <= 9
        && c.starts_with('#')
        && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    let named = !c.is_empty() && c.len() <= 32 && c.bytes().all(|b| b.is_ascii_lowercase());
    let func = c
        .split_once('(')
        .filter(|(f, rest)| {
            matches!(
                *f,
                "rgb" | "rgba" | "hsl" | "hsla" | "oklch" | "oklab" | "lab" | "lch"
            ) && rest.ends_with(')')
                && rest[..rest.len() - 1]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" .,%/-".contains(&b))
        })
        .is_some();
    if hex || named || func {
        Ok(())
    } else {
        Err(format!(
            "{c:?} is not a color (#hex, a name, or rgb()/hsl()/oklch())"
        ))
    }
}

fn safe_font(f: &str) -> Result<(), String> {
    if !f.is_empty()
        && f.len() <= 200
        && f.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ,-_'".contains(&b))
    {
        Ok(())
    } else {
        Err(format!(
            "font.family: {f:?} holds characters a font list does not"
        ))
    }
}

/// CSS custom properties (`--name: value`), the first declaration of each;
/// `var(--other)` in a value is resolved.
fn css_vars(css: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let b = css.as_bytes();
    let mut i = 0;
    while let Some(off) = css[i..].find("--") {
        let start = i + off;
        let mut j = start + 2;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'_') {
            j += 1;
        }
        let name = &css[start..j];
        let mut k = j;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if k < b.len() && b[k] == b':' && name.len() > 2 {
            let end = css[k + 1..]
                .find([';', '}'])
                .map_or(css.len(), |e| k + 1 + e);
            out.entry(name.to_string())
                .or_insert_with(|| css[k + 1..end].trim().to_string());
            i = end;
        } else {
            i = j.max(start + 2);
        }
    }
    let raw = out.clone();
    for v in out.values_mut() {
        for _ in 0..4 {
            let Some(s) = v.strip_prefix("var(").and_then(|r| r.strip_suffix(')')) else {
                break;
            };
            let (name, fallback) = s.split_once(',').unwrap_or((s, ""));
            *v = raw
                .get(name.trim())
                .cloned()
                .unwrap_or_else(|| fallback.trim().to_string());
        }
    }
    out
}

fn load_design(
    live: &mut Live,
    r: &Ref,
    depth: usize,
    d: &mut Design,
    ids: &mut Vec<(String, Id)>,
) -> Result<(), String> {
    if depth > MAX_USE {
        return Err(format!("designs use each other more than {MAX_USE} deep"));
    }
    let (bytes, id, path) = read_file(live, r, "design")?;
    ids.push((format!("design:{path}"), id));
    let text = String::from_utf8(bytes).map_err(|_| format!("design {path} is not text"))?;
    let spec = Spec::parse(&text).map_err(|e| format!("design {path}: {e}"))?;
    if spec.kind != SpecKind::Design {
        return Err(format!(
            "design {path} is a {}, not a Design",
            spec.kind.name()
        ));
    }
    // E605: a design read through a share names its own files in the
    // source project, through the same share.
    for u in &spec.uses {
        let u = rebase(r, u).map_err(|e| format!("design {path}: use: {e}"))?;
        load_design(live, &u, depth + 1, d, ids)?;
    }
    let mut css: Option<BTreeMap<String, String>> = None;
    if let Some(v) = spec.entries.get("css.from") {
        let Value::Ref(c) = v else {
            return Err(format!("design {path}: css.from takes file:PATH"));
        };
        let c = rebase(r, c).map_err(|e| format!("design {path}: css.from: {e}"))?;
        let (b, id, p) = read_file(live, &c, "css.from")?;
        ids.push((format!("css:{p}"), id));
        css = Some(css_vars(&String::from_utf8_lossy(&b)));
    }
    for (k, v) in &spec.entries {
        if k == "css.from" {
            continue;
        }
        if let Some(token) = k.strip_prefix("css.") {
            let vars = css
                .as_ref()
                .ok_or_else(|| format!("design {path}: {k} needs css.from"))?;
            let pick = |name: &str| {
                vars.get(name)
                    .cloned()
                    .ok_or_else(|| format!("design {path}: {k}: no {name} in the CSS"))
            };
            let value = match v {
                Value::List(vs) => Value::List(
                    vs.iter()
                        .filter_map(text_of)
                        .map(|n| pick(&n).map(Value::Str))
                        .collect::<Result<_, _>>()?,
                ),
                v => {
                    let n = text_of(v)
                        .ok_or_else(|| format!("design {path}: {k} names a CSS property"))?;
                    let got = pick(&n)?;
                    match token_type(token)? {
                        T::Num => {
                            Value::Num(got.trim_end_matches("px").trim().parse().map_err(|_| {
                                format!("design {path}: {k}: {n} is {got}, not a number")
                            })?)
                        }
                        _ => Value::Str(got),
                    }
                }
            };
            d.set(token, value)
                .map_err(|e| format!("design {path}: {e}"))?;
        } else {
            d.set(k, v.clone())
                .map_err(|e| format!("design {path}: {e}"))?;
        }
    }
    Ok(())
}

// ---- data ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Cell {
    Num(f64),
    Text(String),
    Empty,
}

impl Cell {
    fn num(&self) -> Option<f64> {
        match self {
            Cell::Num(n) => Some(*n),
            _ => None,
        }
    }

    fn label(&self) -> String {
        match self {
            Cell::Num(n) => plain(*n),
            Cell::Text(s) => s.clone(),
            Cell::Empty => String::new(),
        }
    }

    fn parse(s: &str) -> Cell {
        let s = s.trim();
        if s.is_empty() {
            return Cell::Empty;
        }
        if s.bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
            && s.bytes().any(|b| b.is_ascii_digit())
            && let Ok(n) = s.parse::<f64>()
            && n.is_finite()
        {
            return Cell::Num(n);
        }
        Cell::Text(s.to_string())
    }

    fn equals(&self, v: &Value) -> bool {
        match (self, v) {
            (Cell::Num(a), Value::Num(b)) => a == b,
            (c, v) => text_of(v).is_some_and(|t| c.label() == t),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Cell>>,
}

impl Table {
    fn col(&self, name: &str, what: &str) -> Result<usize, String> {
        self.columns.iter().position(|c| c == name).ok_or_else(|| {
            format!(
                "{what}: no field {name:?}; fields: {}",
                self.columns.join(", ")
            )
        })
    }

    fn get(&self, row: usize, col: usize) -> &Cell {
        self.rows[row].get(col).unwrap_or(&Cell::Empty)
    }

    fn filter(&mut self, wheres: &[(String, Value)], what: &str) -> Result<(), String> {
        for (field, want) in wheres {
            let c = self.col(field, what)?;
            let wants: Vec<Value> = match want {
                Value::List(vs) => vs.clone(),
                v => vec![v.clone()],
            };
            self.rows.retain(|r| {
                wants
                    .iter()
                    .any(|w| r.get(c).unwrap_or(&Cell::Empty).equals(w))
            });
        }
        Ok(())
    }
}

fn delimited(text: &str, delim: char, quotes: bool, header: bool) -> Result<Table, String> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let (mut quoted, mut any) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if quotes && field.is_empty() => {
                quoted = true;
                any = true;
            }
            '\r' => {}
            '\n' => {
                if any || !field.is_empty() || !row.is_empty() {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                any = false;
            }
            c if c == delim => {
                row.push(std::mem::take(&mut field));
                any = true;
            }
            c => {
                field.push(c);
                any = true;
            }
        }
        if rows.len() > MAX_ROWS {
            return Err(format!("more than {MAX_ROWS} rows"));
        }
    }
    if quoted {
        return Err("a quoted field is not closed".into());
    }
    if any || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    let mut it = rows.into_iter();
    let columns = if header {
        it.next()
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.trim().to_string())
            .collect()
    } else {
        Vec::new()
    };
    let mut t = Table {
        columns,
        rows: it
            .map(|r| r.iter().map(|s| Cell::parse(s)).collect())
            .collect(),
    };
    let width = t.rows.iter().map(Vec::len).max().unwrap_or(0);
    while t.columns.len() < width {
        t.columns.push(format!("c{}", t.columns.len() + 1));
    }
    Ok(t)
}

fn jsonl(text: &str) -> Result<Table, String> {
    let mut t = Table::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Json::Obj(fields) = json::parse(line).map_err(|e| format!("line {}: {e}", n + 1))?
        else {
            return Err(format!("line {}: a record is a JSON object", n + 1));
        };
        let mut row = vec![Cell::Empty; t.columns.len()];
        for (k, v) in fields {
            let c = match t.columns.iter().position(|c| *c == k) {
                Some(c) => c,
                None => {
                    t.columns.push(k);
                    row.push(Cell::Empty);
                    t.columns.len() - 1
                }
            };
            row[c] = match v {
                Json::Num(x) if x.is_finite() => Cell::Num(x),
                Json::Str(s) => Cell::Text(s),
                Json::Bool(b) => Cell::Text(b.to_string()),
                Json::Null | Json::Num(_) => Cell::Empty,
                v => Cell::Text(v.encode()),
            };
        }
        t.rows.push(row);
        if t.rows.len() > MAX_ROWS {
            return Err(format!("more than {MAX_ROWS} records"));
        }
    }
    Ok(t)
}

thread_local! {
    /// E603: a host's reads of a view's `share:` sources, keyed by the ref
    /// (`share:SOURCE/SHARE/PATH`); `None` for one the project may not read.
    static SHARED: RefCell<Option<BTreeMap<String, Option<Vec<u8>>>>> =
        const { RefCell::new(None) };
}

/// E603: run `f` (a drawing) with `shared`, a host's reads of the view's
/// `share:` sources through the drawing project's shares.
pub fn with_shared<R>(shared: BTreeMap<String, Option<Vec<u8>>>, f: impl FnOnce() -> R) -> R {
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

/// E609: what a host read for `key` (`share:SOURCE/SHARE/PATH`): `None`
/// outside a host, `Some(None)` when this project may not read it.
pub fn shared_bytes(key: &str) -> Option<Option<Vec<u8>>> {
    SHARED.with(|s| s.borrow().as_ref().map(|m| m.get(key).cloned().flatten()))
}

/// E605: a reference inside a file read through `from`. In a file read
/// through a share, `file:PATH` is that path in the source project, read
/// through the same share (its scope and commit hold); anything else is
/// refused, as it would name a file of the project drawing, or a share the
/// source was given and this project was not. Elsewhere `r` is as it is.
fn rebase(from: &Ref, r: &Ref) -> Result<Ref, String> {
    let Loc::Share { alias, share, .. } = &from.loc else {
        return Ok(r.clone());
    };
    match (&r.kind, &r.loc) {
        (RefKind::File, Loc::Path { path, rev: None }) => Ok(Ref {
            kind: RefKind::File,
            loc: Loc::Share {
                alias: alias.clone(),
                share: share.clone(),
                path: norm(path),
            },
        }),
        _ => Err(format!(
            "{r}: a file read through a share names other files of its project as file:PATH only"
        )),
    }
}

/// Designs one drawing may follow when a host reads its shares first.
const MAX_SHARED_DESIGNS: usize = 64;

/// E605: every file read through a share that drawing the View `text` will
/// read: its share sources, its design, and the designs and CSS a design
/// uses, followed through this project's designs (read with `local`) and
/// shared ones (read with `shared`, each file once), with shared designs'
/// own files rebased as `rebase` says. A host reads them before drawing,
/// one project at a time, so a drawing never holds two projects at once.
/// Keyed as `read_file` looks them up; `None` for one that could not be
/// read through this project's shares.
#[allow(clippy::type_complexity)]
pub fn share_closure(
    text: &str,
    mut local: impl FnMut(&str) -> Option<Vec<u8>>,
    mut shared: impl FnMut(&str, &str, &str) -> Option<Vec<u8>>,
) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    let Ok(spec) = Spec::parse(text) else {
        return out;
    };
    let mut read = |r: &Ref, out: &mut BTreeMap<String, Option<Vec<u8>>>| match &r.loc {
        Loc::Share { alias, share, path } => {
            let key = format!("share:{alias}/{share}/{path}");
            if let Some(b) = out.get(&key) {
                return b.clone();
            }
            let b = shared(alias, share, path);
            out.insert(key, b.clone());
            b
        }
        Loc::Path { path, rev: None } if r.kind == RefKind::File => local(path),
        _ => None,
    };
    let mut designs: Vec<(Ref, usize)> = Vec::new();
    for (k, v) in &spec.entries {
        let Value::Ref(r) = v else { continue };
        if k == "design" {
            designs.push((r.clone(), 0));
        } else if matches!(r.loc, Loc::Share { .. }) {
            read(r, &mut out);
        }
    }
    let mut seen = BTreeSet::new();
    while let Some((r, depth)) = designs.pop() {
        if depth > MAX_USE || seen.len() >= MAX_SHARED_DESIGNS || !seen.insert(r.to_string()) {
            continue;
        }
        let Some(bytes) = read(&r, &mut out) else {
            continue;
        };
        let Ok(d) = Spec::parse(&String::from_utf8_lossy(&bytes)) else {
            continue;
        };
        if d.kind != SpecKind::Design {
            continue;
        }
        for u in &d.uses {
            if let Ok(u) = rebase(&r, u) {
                designs.push((u, depth + 1));
            }
        }
        if let Some(Value::Ref(c)) = d.entries.get("css.from")
            && let Ok(c) = rebase(&r, c)
            && matches!(c.loc, Loc::Share { .. })
        {
            read(&c, &mut out);
        }
    }
    out
}

thread_local! {
    /// E606: unsaved text read in place of one file, for one call.
    static DRAFT: RefCell<Option<(String, Vec<u8>)>> = const { RefCell::new(None) };
}

/// E606: run `f` with `bytes` read in place of the file at `path` (which
/// need not exist yet), so a design's unsaved text is drawn in the views
/// that use it. Only `file:PATH` references see it; nothing is written.
pub fn with_draft<R>(path: &str, bytes: Vec<u8>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<(String, Vec<u8>)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            DRAFT.with(|d| *d.borrow_mut() = prev);
        }
    }
    let _reset = Reset(DRAFT.with(|d| d.borrow_mut().replace((norm(path), bytes))));
    f()
}

/// A file a reference names in the served tree: its bytes, content id and
/// path (a `share:` source's ref, E603).
fn read_file(live: &mut Live, r: &Ref, what: &str) -> Result<(Vec<u8>, Id, String), String> {
    match (&r.kind, &r.loc) {
        (RefKind::File, Loc::Share { alias, share, path }) => {
            let key = format!("share:{alias}/{share}/{path}");
            match SHARED.with(|s| s.borrow().as_ref().map(|m| m.get(&key).cloned())) {
                None => Err(format!(
                    "{what}: {r}: share sources are read only on a host, through this project's shares"
                )),
                Some(Some(Some(b))) => {
                    let id = Id::of_content(&b);
                    Ok((b, id, key))
                }
                Some(_) => Err(format!(
                    "{what}: {r}: not readable through this project's shares (no such share to this project, revoked or expired, or the path is outside its scope)"
                )),
            }
        }
        (RefKind::File, Loc::Path { path, rev: None }) => {
            let path = norm(path);
            let draft = DRAFT.with(|d| {
                d.borrow()
                    .as_ref()
                    .filter(|(p, _)| *p == path)
                    .map(|(_, b)| b.clone())
            });
            if let Some(b) = draft {
                let id = Id::of_content(&b);
                return Ok((b, id, path));
            }
            match live.stat(&path)? {
                Some((Kind::File, id)) => Ok((live.read(&id)?.to_vec(), id, path)),
                Some(_) => Err(format!("{what}: {path} is a folder")),
                None => Err(format!("{what}: no file {path}")),
            }
        }
        (RefKind::File, Loc::Id(id)) => Ok((live.read(id)?.to_vec(), *id, format!("id:{id}"))),
        (RefKind::File, Loc::Path { rev: Some(_), .. }) => Err(format!(
            "{what}: PATH@REV is not read here; replay.over: versions draws a file's commits"
        )),
        _ => Err(format!(
            "{what}: {r} is not a file of this tree (file:PATH or file:id:HEX)"
        )),
    }
}

/// A `corpus:` folder's files in name order (depth first), unread: a log
/// kept as segments, and the content id of the listing.
fn corpus_files(
    live: &mut Live,
    path: &str,
    what: &str,
) -> Result<(Vec<(String, Id)>, Id), String> {
    let path = norm(path);
    let Some((Kind::Tree, root)) = live.stat(&path)? else {
        return Err(format!("{what}: no folder {path}"));
    };
    let mut out = Vec::new();
    let mut names = String::new();
    let mut stack = vec![(path.clone(), root)];
    while let Some((dir, id)) = stack.pop() {
        let entries = live.entries(&id)?;
        let mut subdirs = Vec::new();
        let mut sorted: Vec<_> = entries.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        for e in sorted {
            let p = format!("{dir}/{}", e.name);
            match e.kind {
                Kind::Tree => subdirs.push((p, e.id)),
                Kind::File => {
                    if out.len() == MAX_SEGMENTS {
                        return Err(format!("{what}: more than {MAX_SEGMENTS} files in {path}"));
                    }
                    writeln!(names, "{p} {}", e.id).unwrap();
                    out.push((p, e.id));
                }
                _ => {}
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    Ok((out, Id::of(names.as_bytes())))
}

/// A `corpus:` folder's files concatenated, a newline after each.
fn read_corpus(live: &mut Live, path: &str, what: &str) -> Result<(Vec<u8>, Id), String> {
    let (files, id) = corpus_files(live, path, what)?;
    let mut out = Vec::new();
    for (_, f) in files {
        let b = live.read(&f)?;
        out.extend_from_slice(&b);
        if !b.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    Ok((out, id))
}

/// How one source turns bytes into a table.
#[derive(Clone, Debug)]
enum Reader {
    Plain {
        loader: String,
        delimiter: char,
        header: bool,
    },
    Output {
        spec_path: String,
        projection: Option<(String, Projection)>,
    },
}

#[derive(Clone, Debug)]
struct Projection {
    how: String,
    fields: Vec<String>,
    by: Option<String>,
    sum: Vec<String>,
    mean: Vec<String>,
    count: bool,
    wheres: Vec<(String, Value)>,
}

impl Reader {
    fn table(&self, bytes: &[u8], what: &str) -> Result<Table, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| format!("{what} is not UTF-8 text"))?;
        match self {
            Reader::Plain {
                loader,
                delimiter,
                header,
            } => match loader.as_str() {
                "csv" => delimited(text, *delimiter, true, *header),
                "tsv" => delimited(text, '\t', false, *header),
                _ => jsonl(text),
            }
            .map_err(|e| format!("{what}: {e}")),
            Reader::Output {
                spec_path,
                projection,
            } => {
                let p = projection.as_ref().map(|(_, p)| p);
                let what = match projection {
                    Some((name, _)) => format!("{spec_path} projection {name}"),
                    None => format!("{spec_path} log"),
                };
                let mut f = Fold::default();
                f.add(jsonl(text).map_err(|e| format!("{spec_path} log: {e}"))?, p);
                f.table(p).map_err(|e| format!("{what}: {e}"))
            }
        }
    }
}

/// What a projection holds after some segments of its log: the fields the
/// records had, the rows kept (the log itself, a series, the latest record
/// per key) or the running totals of a group. Folding segment after
/// segment gives the same state as folding them as one, so a stream that
/// folds each segment once and a batch that folds the whole log agree.
#[derive(Clone, Debug, Default)]
struct Fold {
    rows: Table,
    at: BTreeMap<String, usize>,
    order: Vec<(String, Cell)>,
    acc: BTreeMap<String, Acc>,
}

/// A group's running count, its sums and its (sum, count) means.
type Acc = (f64, Vec<f64>, Vec<(f64, f64)>);

impl Fold {
    fn add(&mut self, seg: Table, p: Option<&Projection>) {
        let field = |name: &str| seg.columns.iter().position(|c| c == name);
        let cell =
            |r: usize, name: &str| field(name).map_or(Cell::Empty, |c| seg.get(r, c).clone());
        // The fields every record had, in the order first seen.
        for c in &seg.columns {
            if !self.rows.columns.contains(c) {
                self.rows.columns.push(c.clone());
            }
        }
        let wheres = p.map_or(&[][..], |p| &p.wheres[..]);
        let how = p.map_or("series", |p| p.how.as_str());
        for r in 0..seg.rows.len() {
            let keep = wheres.iter().all(|(f, want)| match want {
                Value::List(vs) => vs.iter().any(|w| cell(r, f).equals(w)),
                w => cell(r, f).equals(w),
            });
            if !keep {
                continue;
            }
            match how {
                "series" | "latest" => {
                    let row: Vec<Cell> = self.rows.columns.iter().map(|c| cell(r, c)).collect();
                    if how == "series" {
                        self.rows.rows.push(row);
                        continue;
                    }
                    let k = cell(r, p.and_then(|p| p.by.as_deref()).unwrap_or("")).label();
                    match self.at.get(&k) {
                        Some(&i) => self.rows.rows[i] = row,
                        None => {
                            self.at.insert(k, self.rows.rows.len());
                            self.rows.rows.push(row);
                        }
                    }
                }
                _ => {
                    let p = p.unwrap();
                    let by = cell(r, p.by.as_deref().unwrap_or(""));
                    let k = by.label();
                    let e = self.acc.entry(k.clone()).or_insert_with(|| {
                        self.order.push((k, by));
                        (0.0, vec![0.0; p.sum.len()], vec![(0.0, 0.0); p.mean.len()])
                    });
                    e.0 += 1.0;
                    for (i, f) in p.sum.iter().enumerate() {
                        e.1[i] += cell(r, f).num().unwrap_or(0.0);
                    }
                    for (i, f) in p.mean.iter().enumerate() {
                        if let Some(x) = cell(r, f).num() {
                            e.2[i].0 += x;
                            e.2[i].1 += 1.0;
                        }
                    }
                }
            }
        }
    }

    fn table(&self, p: Option<&Projection>) -> Result<Table, String> {
        let seen = &self.rows.columns;
        let need = |f: &str, what: &str| {
            if seen.iter().any(|c| c == f) {
                Ok(())
            } else {
                Err(format!(
                    "{what}: no field {f:?}; fields: {}",
                    seen.join(", ")
                ))
            }
        };
        let Some(p) = p else {
            return Ok(self.rows.clone());
        };
        for (f, _) in &p.wheres {
            need(f, "where")?;
        }
        if p.how != "series" {
            need(p.by.as_deref().ok_or(format!("{} needs by", p.how))?, "by")?;
        }
        if p.how != "group" {
            if p.fields.is_empty() {
                return Ok(self.rows.clone());
            }
            let cols = p
                .fields
                .iter()
                .map(|f| self.rows.col(f, "fields"))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Table {
                columns: p.fields.clone(),
                rows: (0..self.rows.rows.len())
                    .map(|r| cols.iter().map(|c| self.rows.get(r, *c).clone()).collect())
                    .collect(),
            });
        }
        for f in p.sum.iter().chain(&p.mean) {
            need(f, "sum or mean")?;
        }
        let mut columns = vec![p.by.clone().unwrap()];
        if p.count {
            columns.push("count".into());
        }
        columns.extend(p.sum.iter().map(|f| format!("sum_{f}")));
        columns.extend(p.mean.iter().map(|f| format!("mean_{f}")));
        let rows = self
            .order
            .iter()
            .map(|(k, cell)| {
                let (n, s, m) = &self.acc[k];
                let mut row = vec![cell.clone()];
                if p.count {
                    row.push(Cell::Num(*n));
                }
                row.extend(s.iter().map(|x| Cell::Num(*x)));
                row.extend(m.iter().map(|(t, n)| {
                    if *n > 0.0 {
                        Cell::Num(t / n)
                    } else {
                        Cell::Empty
                    }
                }));
                row
            })
            .collect();
        Ok(Table { columns, rows })
    }
}

/// Projection states by the log prefix they cover (E560 `dataflow:
/// stream`): the key after segment i is the key after segment i-1 and
/// segment i's content id, so a log that grew by one segment finds the
/// state of the log before it and folds the one new segment. Kept in
/// memory for this process; storing them is E564's question.
static FOLDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<Id, Fold>>> =
    std::sync::OnceLock::new();
/// States kept at once; all are dropped past this.
const MAX_FOLDS: usize = 256;

/// The segments of an output's log folded for one projection: in `stream`,
/// from the longest prefix already folded; in `batch`, from the start.
/// Answers the table and how many segments were folded (read) this time.
fn fold_log(
    live: &mut Live,
    start: Id,
    segments: &[(String, Id)],
    p: Option<&Projection>,
    stream: bool,
    what: &str,
) -> Result<(Table, usize), String> {
    let mut keys = Vec::with_capacity(segments.len());
    let mut k = start;
    for (_, id) in segments {
        k = Id::of(format!("{k}{id}").as_bytes());
        keys.push(k);
    }
    let folds = FOLDS.get_or_init(Default::default);
    let (mut state, from) = match stream {
        true => {
            let cached = folds.lock().unwrap();
            (0..keys.len())
                .rev()
                .find_map(|i| cached.get(&keys[i]).map(|f| (f.clone(), i + 1)))
                .unwrap_or_default()
        }
        false => (Fold::default(), 0),
    };
    for (path, id) in &segments[from..] {
        let b = live.read(id)?;
        let text = std::str::from_utf8(&b).map_err(|_| format!("{what}: {path} is not UTF-8"))?;
        state.add(jsonl(text).map_err(|e| format!("{what}: {path}: {e}"))?, p);
    }
    let table = state.table(p).map_err(|e| format!("{what}: {e}"))?;
    if stream && from < segments.len() {
        let mut cached = folds.lock().unwrap();
        if cached.len() >= MAX_FOLDS {
            cached.clear();
        }
        cached.insert(*keys.last().unwrap(), state);
    }
    Ok((table, segments.len() - from))
}

/// One loaded source: its table now, the reader that made it, the file
/// whose commits `replay.over: versions` walks (if it is one file) and the
/// content ids it was read from.
struct Source {
    reader: Reader,
    table: Table,
    /// An output's dataflow, and of its log's segments, how many were
    /// folded for this read and how many there are.
    flow: Option<(String, usize, usize)>,
    versioned: Option<String>,
    ids: Vec<(String, Id)>,
    wheres: Vec<(String, Value)>,
    limit: Option<usize>,
}

impl Source {
    fn finish(&self, mut t: Table, what: &str) -> Result<Table, String> {
        t.filter(&self.wheres, what)?;
        if let Some(n) = self.limit {
            t.rows.truncate(n);
        }
        Ok(t)
    }
}

fn load_source(live: &mut Live, name: &str, e: &BTreeMap<String, Value>) -> Result<Source, String> {
    let what = format!("source {name}");
    let key = |k: &str| e.get(&format!("source.{name}.{k}"));
    let Some(Value::Ref(from)) = key("from") else {
        return Err(format!("{what}: give source.{name}.from"));
    };
    let ext_loader = |p: &str| match p.rsplit_once('.').map(|(_, x)| x) {
        Some("csv") => "csv",
        Some("tsv" | "tab") => "tsv",
        Some("yaml" | "yml") => "output",
        _ => "jsonl",
    };
    let path_of = |r: &Ref| match &r.loc {
        Loc::Path { path, .. } | Loc::Share { path, .. } => norm(path),
        _ => String::new(),
    };
    let loader = key("as")
        .and_then(text_of)
        .unwrap_or_else(|| ext_loader(&path_of(from)).to_string());
    let wheres: Vec<(String, Value)> = e
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix(&format!("source.{name}.where."))
                .map(|f| (f.to_string(), v.clone()))
        })
        .collect();
    let limit = match key("limit") {
        Some(Value::Num(n)) if *n >= 0.0 => Some(*n as usize),
        _ => None,
    };
    let mut ids = Vec::new();
    let (mut flow, mut folded) = (None, None);
    let (reader, bytes, versioned) = if loader == "output" {
        let (b, id, spec_path) = read_file(live, from, &what)?;
        ids.push((format!("output:{spec_path}"), id));
        let text = String::from_utf8(b).map_err(|_| format!("{what}: {spec_path} is not text"))?;
        let spec = Spec::parse(&text).map_err(|e| format!("{spec_path}: {e}"))?;
        if spec.kind != SpecKind::Output {
            return Err(format!(
                "{what}: {spec_path} is a {}, not an Output",
                spec.kind.name()
            ));
        }
        check(OUTPUT_KEYS, "Output", &spec).map_err(|e| format!("{spec_path}: {e}"))?;
        let names: BTreeSet<String> = spec
            .entries
            .keys()
            .filter_map(|k| {
                k.strip_prefix("projection.")?
                    .split_once('.')
                    .map(|(n, _)| n.to_string())
            })
            .collect();
        let chosen = match key("projection").and_then(text_of) {
            Some(p) if p == "log" => None,
            Some(p) if names.contains(&p) => Some(p),
            Some(p) => {
                return Err(format!(
                    "{what}: {spec_path} has no projection {p}; it has {} (or log)",
                    names.iter().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
            None if names.len() == 1 => names.iter().next().cloned(),
            None if names.is_empty() => None,
            None => {
                return Err(format!(
                    "{what}: name source.{name}.projection: one of {}",
                    names.iter().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
        };
        let projection = chosen.map(|p| {
            let g = |k: &str| spec.entries.get(&format!("projection.{p}.{k}"));
            let how = g("as").and_then(text_of).unwrap_or_else(|| "series".into());
            let proj = Projection {
                how,
                fields: g("fields").map(texts_of).unwrap_or_default(),
                by: g("by").and_then(text_of),
                sum: g("sum").map(texts_of).unwrap_or_default(),
                mean: g("mean").map(texts_of).unwrap_or_default(),
                count: !matches!(g("count"), Some(Value::Bool(false))),
                wheres: spec
                    .entries
                    .iter()
                    .filter_map(|(k, v)| {
                        k.strip_prefix(&format!("projection.{p}.where."))
                            .map(|f| (f.to_string(), v.clone()))
                    })
                    .collect(),
            };
            (p, proj)
        });
        let Some(Value::Ref(log)) = spec.entries.get("log") else {
            return Err(format!("{spec_path}: give log: file:PATH or corpus:PATH"));
        };
        let log_what = format!("{spec_path} log");
        let (segments, versioned) = match (&log.kind, &log.loc) {
            (RefKind::Corpus, Loc::Path { path, rev: None }) => {
                let (files, id) = corpus_files(live, path, &log_what)?;
                ids.push((format!("log:{}", norm(path)), id));
                (files, None)
            }
            _ => {
                let (_, id, p) = read_file(live, log, &log_what)?;
                ids.push((format!("log:{p}"), id));
                (vec![(p.clone(), id)], Some(p))
            }
        };
        let stream = !matches!(
            spec.entries.get("dataflow").and_then(text_of).as_deref(),
            Some("batch")
        );
        // The chain starts from the output spec and the projection read.
        let start = Id::of(
            format!(
                "ikam E560 fold\n{}\n{:?}\n",
                spec.text(),
                projection.as_ref().map(|(n, _)| n)
            )
            .as_bytes(),
        );
        let (t, n) = fold_log(
            live,
            start,
            &segments,
            projection.as_ref().map(|(_, p)| p),
            stream,
            &log_what,
        )?;
        flow = Some((
            if stream { "stream" } else { "batch" }.to_string(),
            n,
            segments.len(),
        ));
        folded = Some(t);
        (
            Reader::Output {
                spec_path,
                projection,
            },
            Vec::new(),
            versioned,
        )
    } else {
        let delimiter = match key("delimiter").and_then(text_of) {
            Some(d) if d.chars().count() == 1 => d.chars().next().unwrap(),
            Some(d) => return Err(format!("{what}: delimiter {d:?} is one character")),
            None => ',',
        };
        let header = !matches!(key("header"), Some(Value::Bool(false)));
        let (bytes, versioned, id) = match (&from.kind, &from.loc) {
            (RefKind::Corpus, Loc::Path { path, rev: None }) => {
                let (b, id) = read_corpus(live, path, &what)?;
                (b, None, (format!("corpus:{}", norm(path)), id))
            }
            _ => {
                let (b, id, p) = read_file(live, from, &what)?;
                // E603: a share source has no commits of its own here.
                let versioned = (!matches!(from.loc, Loc::Share { .. })).then(|| p.clone());
                (b, versioned, (format!("file:{p}"), id))
            }
        };
        ids.push(id);
        (
            Reader::Plain {
                loader,
                delimiter,
                header,
            },
            bytes,
            versioned,
        )
    };
    let mut s = Source {
        flow,
        table: Table::default(),
        reader,
        versioned,
        ids,
        wheres,
        limit,
    };
    let t = match folded {
        Some(t) => t,
        None => s.reader.table(&bytes, &what)?,
    };
    s.table = s.finish(t, &what)?;
    Ok(s)
}

// ---- layers and scales --------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Line,
    Point,
    Bar,
    Area,
    Table,
}

impl Mark {
    fn parse(s: &str) -> Mark {
        match s {
            "point" => Mark::Point,
            "bar" => Mark::Bar,
            "area" => Mark::Area,
            "table" => Mark::Table,
            _ => Mark::Line,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mark::Line => "line",
            Mark::Point => "point",
            Mark::Bar => "bar",
            Mark::Area => "area",
            Mark::Table => "table",
        }
    }
}

#[derive(Clone, Debug)]
struct Layer {
    name: String,
    data: String,
    mark: Mark,
    x: Option<String>,
    y: Option<String>,
    agg: String,
    color: Option<String>,
    label: Option<String>,
    /// E890: join the points in this field's order (lines and areas).
    order: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum X {
    Num(f64),
    Cat(String),
}

#[derive(Clone, Debug)]
struct Series {
    layer: usize,
    name: String,
    /// The color field's value it was drawn for (E905).
    value: Option<String>,
    pts: Vec<(X, f64)>,
}

fn layers(e: &BTreeMap<String, Value>, sources: &[String]) -> Result<Vec<Layer>, String> {
    let only = || {
        if sources.len() == 1 {
            Ok(sources[0].clone())
        } else {
            Err(format!(
                "name the source to draw with data: (one of {})",
                sources.join(", ")
            ))
        }
    };
    let txt = |k: &str| e.get(k).and_then(text_of);
    let names: BTreeSet<String> = e
        .keys()
        .filter_map(|k| {
            k.strip_prefix("layer.")?
                .split_once('.')
                .map(|(n, _)| n.to_string())
        })
        .collect();
    let mut out = Vec::new();
    if e.contains_key("mark") || names.is_empty() {
        out.push(Layer {
            name: "main".into(),
            data: match txt("data") {
                Some(d) => d,
                None => only()?,
            },
            mark: Mark::parse(&txt("mark").unwrap_or_else(|| "line".into())),
            x: txt("x.field"),
            y: txt("y.field"),
            agg: txt("y.aggregate").unwrap_or_else(|| "none".into()),
            color: txt("color.field"),
            // E902: in a legend beside other layers, the main layer goes by
            // its label, else its y title, not by its internal name.
            label: txt("label").or_else(|| {
                (!names.is_empty() && !e.contains_key("color.field"))
                    .then(|| txt("y.title"))
                    .flatten()
            }),
            order: txt("order.field"),
        });
    }
    for n in names {
        let l = |k: &str| txt(&format!("layer.{n}.{k}"));
        out.push(Layer {
            data: match l("data").or_else(|| txt("data")) {
                Some(d) => d,
                None => only()?,
            },
            mark: Mark::parse(&l("mark").unwrap_or_else(|| "line".into())),
            x: l("x.field").or_else(|| txt("x.field")),
            y: l("y.field").or_else(|| txt("y.field")),
            agg: l("y.aggregate").unwrap_or_else(|| "none".into()),
            color: l("color.field"),
            label: l("label"),
            order: l("order.field").or_else(|| txt("order.field")),
            name: n,
        });
    }
    for l in &out {
        if !sources.contains(&l.data) {
            return Err(format!(
                "layer {}: no source {} (sources: {})",
                l.name,
                l.data,
                sources.join(", ")
            ));
        }
        if l.mark == Mark::Table && out.len() > 1 {
            return Err("a table is a view of its own, not a layer".into());
        }
        if l.mark != Mark::Table {
            if l.x.is_none() {
                return Err(format!("layer {}: give x.field", l.name));
            }
            if l.y.is_none() && l.agg != "count" {
                return Err(format!(
                    "layer {}: give y.field (or y.aggregate: count)",
                    l.name
                ));
            }
        }
    }
    Ok(out)
}

/// The series a layer draws from a table: one per color value (or one), in
/// the order they first appear, with aggregated points where it asks.
fn series(
    l: &Layer,
    li: usize,
    t: &Table,
    numeric_x: bool,
    many_layers: bool,
) -> Result<Vec<Series>, String> {
    let what = format!("layer {}", l.name);
    let xc = t.col(l.x.as_ref().unwrap(), &what)?;
    let yc = l.y.as_ref().map(|y| t.col(y, &what)).transpose()?;
    let cc = l.color.as_ref().map(|c| t.col(c, &what)).transpose()?;
    // E902: the main layer's own name is not shown where its color field
    // already names each series.
    let base = if many_layers || l.color.is_none() {
        l.label.clone().unwrap_or_else(|| {
            if many_layers && !(l.name == "main" && l.color.is_some()) {
                l.name.clone()
            } else {
                String::new()
            }
        })
    } else {
        String::new()
    };
    // E890: with an order field, rows are taken in its order (a number;
    // rows without one keep theirs, last), and lines are not sorted by x.
    let mut rows_in: Vec<usize> = (0..t.rows.len()).collect();
    if let Some(oc) = l.order.as_ref().map(|o| t.col(o, &what)).transpose()? {
        let key = |r: usize| t.get(r, oc).num().unwrap_or(f64::INFINITY);
        rows_in.sort_by(|a, b| key(*a).total_cmp(&key(*b)));
    }
    let mut order: Vec<String> = Vec::new();
    let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut groups: BTreeMap<String, Vec<(String, X, Option<f64>)>> = BTreeMap::new();
    for r in rows_in {
        let xv = t.get(r, xc);
        let x = if numeric_x {
            match xv.num() {
                Some(n) => X::Num(n),
                None => continue,
            }
        } else {
            match xv {
                Cell::Empty => continue,
                c => X::Cat(c.label()),
            }
        };
        let y = yc.and_then(|c| t.get(r, c).num());
        let value = cc.map(|c| t.get(r, c).label());
        let name = match &value {
            Some(v) if base.is_empty() => v.clone(),
            Some(v) => format!("{base}: {v}"),
            None => base.clone(),
        };
        if !groups.contains_key(&name) {
            order.push(name.clone());
            values.insert(name.clone(), value);
        }
        let xk = match &x {
            X::Num(n) => format!("n{n}"),
            X::Cat(s) => format!("c{s}"),
        };
        groups.entry(name).or_default().push((xk, x, y));
    }
    let mut out = Vec::new();
    for name in order {
        let rows = &groups[&name];
        let mut pts: Vec<(X, f64)> = Vec::new();
        if l.agg == "none" {
            pts.extend(
                rows.iter()
                    .filter_map(|(_, x, y)| y.map(|y| (x.clone(), y))),
            );
        } else {
            let mut xorder: Vec<(String, X)> = Vec::new();
            let mut acc: BTreeMap<String, Vec<f64>> = BTreeMap::new();
            let mut counts: BTreeMap<String, f64> = BTreeMap::new();
            for (k, x, y) in rows {
                if !counts.contains_key(k) {
                    xorder.push((k.clone(), x.clone()));
                }
                *counts.entry(k.clone()).or_default() += 1.0;
                if let Some(y) = y {
                    acc.entry(k.clone()).or_default().push(*y);
                }
            }
            for (k, x) in xorder {
                let ys = acc.get(&k).cloned().unwrap_or_default();
                let v = match l.agg.as_str() {
                    "count" => Some(counts[&k]),
                    _ if ys.is_empty() => None,
                    "sum" => Some(ys.iter().sum()),
                    "mean" => Some(ys.iter().sum::<f64>() / ys.len() as f64),
                    "min" => ys.iter().cloned().reduce(f64::min),
                    _ => ys.iter().cloned().reduce(f64::max),
                };
                if let Some(v) = v {
                    pts.push((x, v));
                }
            }
        }
        if numeric_x && l.order.is_none() && matches!(l.mark, Mark::Line | Mark::Area) {
            pts.sort_by(|a, b| match (&a.0, &b.0) {
                (X::Num(p), X::Num(q)) => p.total_cmp(q),
                _ => std::cmp::Ordering::Equal,
            });
        }
        out.push(Series {
            layer: li,
            value: values.remove(&name).flatten(),
            name,
            pts,
        });
    }
    Ok(out)
}

/// A linear axis: its domain and ticks.
#[derive(Clone, Debug)]
struct Axis {
    lo: f64,
    hi: f64,
    ticks: Vec<f64>,
    decimals: usize,
}

fn axis(
    mut lo: f64,
    mut hi: f64,
    fixed_lo: Option<f64>,
    fixed_hi: Option<f64>,
    zero: bool,
) -> Axis {
    if !lo.is_finite() || !hi.is_finite() {
        (lo, hi) = (0.0, 1.0);
    }
    if zero {
        lo = lo.min(0.0);
        hi = hi.max(0.0);
    }
    if let Some(v) = fixed_lo {
        lo = v;
    }
    if let Some(v) = fixed_hi {
        hi = v;
    }
    if hi < lo {
        std::mem::swap(&mut lo, &mut hi);
    }
    if hi - lo < 1e-12 {
        let d = if lo.abs() > 1e-12 {
            lo.abs() * 0.1
        } else {
            1.0
        };
        if fixed_lo.is_none() {
            lo -= d;
        }
        if fixed_hi.is_none() {
            hi += d;
        }
        if hi - lo < 1e-12 {
            hi = lo + 1.0;
        }
    }
    let raw = (hi - lo) / 5.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * mag);
    if fixed_lo.is_none() {
        lo = (lo / step).floor() * step;
    }
    if fixed_hi.is_none() {
        hi = (hi / step).ceil() * step;
    }
    let mut ticks = Vec::new();
    let mut t = (lo / step).ceil() * step;
    while t <= hi + step * 1e-9 && ticks.len() < 24 {
        ticks.push(if t.abs() < step * 1e-9 { 0.0 } else { t });
        t += step;
    }
    let decimals = if step >= 1.0 {
        0
    } else {
        (-step.log10() - 1e-9).ceil() as usize
    };
    Axis {
        lo,
        hi,
        ticks,
        decimals,
    }
}

/// E890: the two axes widened about their centres to one scale, units per
/// pixel, the larger of the two; bounds fixed, ticks inside them.
fn equalize(x: &Axis, y: &Axis, pw: f64, ph: f64) -> (Axis, Axis) {
    let u = ((x.hi - x.lo) / pw).max((y.hi - y.lo) / ph);
    let span = |a: &Axis, px: f64| {
        let (c, half) = ((a.lo + a.hi) / 2.0, u * px / 2.0);
        axis(c - half, c + half, Some(c - half), Some(c + half), false)
    };
    (span(x, pw), span(y, ph))
}

/// A number as short plain text, the same on every machine.
fn plain(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{}", n as i64);
    }
    let s = format!("{n:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

fn tick_text(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    if s.trim_start_matches('-')
        .chars()
        .all(|c| c == '0' || c == '.')
    {
        s.trim_start_matches('-').to_string()
    } else {
        s
    }
}

/// A coordinate, two decimals, no trailing zeros.
fn f(v: f64) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

// ---- the view -----------------------------------------------------------

/// A slider the page shows: it sets `key` to a number.
#[derive(Clone, Debug, PartialEq)]
pub struct Knob {
    pub name: String,
    pub label: String,
    pub key: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub value: f64,
    /// Whether the spec (or the design) gives the key a value; if not, the
    /// view draws as if there were no slider, and `value` is where it starts.
    pub set: bool,
}

/// A drawn view.
#[derive(Clone, Debug)]
pub struct Drawn {
    pub svg: String,
    /// The content id of what it was drawn from (spec, inputs, frame).
    pub key: Id,
    pub title: String,
    /// Replay frames by label, oldest first; empty without `replay`.
    pub frames: Vec<String>,
    pub frame: usize,
    pub knobs: Vec<Knob>,
    /// Each output source's dataflow: (source, stream or batch, segments
    /// folded for this drawing, segments in its log).
    pub flows: Vec<(String, String, usize, usize)>,
    /// Drawn from more than the tree (a draft, a share, the commits).
    pub outside: bool,
}

/// E910: what one view's brush or click chose: a clause of the selection
/// `selection`, written by the view `client` (its path on the page).
#[derive(Clone, Debug, PartialEq)]
pub struct Clause {
    pub selection: String,
    pub client: String,
    pub field: String,
    pub pick: Pick,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pick {
    /// Numbers from the first to the second, both kept.
    Range(f64, f64),
    /// Rows whose value is one of these.
    Values(Vec<String>),
}

impl Pick {
    fn holds(&self, c: &Cell) -> bool {
        match (self, c) {
            (Pick::Range(lo, hi), Cell::Num(n)) => lo <= n && n <= hi,
            (Pick::Range(..), _) => false,
            (Pick::Values(vs), c) => {
                let l = c.label();
                vs.contains(&l)
            }
        }
    }
}

impl Clause {
    /// The clause as the page sends it (`sel.SELECTION.CLIENT=` this).
    pub fn json(&self) -> String {
        let pick = match &self.pick {
            Pick::Range(a, b) => ("range", Json::Arr(vec![Json::Num(*a), Json::Num(*b)])),
            Pick::Values(vs) => (
                "in",
                Json::Arr(vs.iter().map(|v| Json::Str(v.clone())).collect()),
            ),
        };
        Json::Obj(vec![
            ("field".into(), Json::Str(self.field.clone())),
            (pick.0.into(), pick.1),
        ])
        .encode()
    }

    fn canon(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}",
            self.selection,
            self.client,
            self.field,
            self.json()
        )
    }
}

/// E910: the selections a page holds, sent with each request (the server
/// keeps none), and which view on the page is being drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub client: String,
    pub clauses: Vec<Clause>,
}

fn selection_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// E910: the clauses of a query: each `sel.SELECTION.CLIENT=JSON`, the JSON
/// `{"field": F, "range": [A, B]}` or `{"field": F, "in": [V, ...]}`.
/// Other pairs are left alone.
pub fn clauses_from(query: &str) -> Result<Vec<Clause>, String> {
    let mut out: Vec<Clause> = Vec::new();
    for kv in query.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let k = crate::http::decode(k, true);
        let Some(rest) = k.strip_prefix("sel.") else {
            continue;
        };
        let Some((selection, client)) = rest.split_once('.') else {
            return Err(format!("{k}: give sel.SELECTION.VIEW"));
        };
        if !selection_name(selection) || client.is_empty() || client.len() > 512 {
            return Err(format!("{k}: not a selection and a view"));
        }
        let what = format!("sel.{selection}");
        let j = json::parse(&crate::http::decode(v, true)).map_err(|e| format!("{what}: {e}"))?;
        let field = j
            .get("field")
            .and_then(|f| f.as_str())
            .filter(|f| !f.is_empty())
            .ok_or_else(|| format!("{what}: give a field"))?
            .to_string();
        let pick = match (j.get("range"), j.get("in")) {
            (Some(r), None) => match r.as_arr() {
                [Json::Num(a), Json::Num(b)] if a.is_finite() && b.is_finite() => {
                    Pick::Range(a.min(*b), a.max(*b))
                }
                _ => return Err(format!("{what}: range is two numbers")),
            },
            (None, Some(vs)) => {
                let vs: Vec<String> = vs
                    .as_arr()
                    .iter()
                    .map(|v| match v {
                        Json::Str(s) => Some(s.clone()),
                        Json::Num(n) => Some(plain(*n)),
                        _ => None,
                    })
                    .collect::<Option<_>>()
                    .ok_or_else(|| format!("{what}: in is a list of values"))?;
                if vs.is_empty() || vs.len() > MAX_PICKED {
                    return Err(format!("{what}: in names 1 to {MAX_PICKED} values"));
                }
                Pick::Values(vs)
            }
            _ => return Err(format!("{what}: give range or in")),
        };
        out.retain(|c| !(c.selection == selection && c.client == client));
        out.push(Clause {
            selection: selection.to_string(),
            client: client.to_string(),
            field,
            pick,
        });
        if out.len() > MAX_CLAUSES {
            return Err(format!("more than {MAX_CLAUSES} selection clauses"));
        }
    }
    Ok(out)
}

/// E910: a selection this view writes.
#[derive(Clone, Debug)]
struct Select {
    name: String,
    how: String,
    field: String,
    /// This view's own clause, drawn as its brush or its picked entries.
    own: Option<Clause>,
}

/// E910: the names a view's keys give under `prefix` (`select.`, `filter.`).
fn names_under(e: &BTreeMap<String, Value>, prefix: &str) -> BTreeSet<String> {
    e.keys()
        .filter_map(|k| {
            k.strip_prefix(prefix)?
                .split_once('.')
                .map(|(n, _)| n.to_string())
        })
        .collect()
}

/// E910: the selections a View spec reads (`filter.*`) and writes
/// (`select.*`), for a page to know which views a change reaches.
pub fn selections_of(text: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    match Spec::parse(text) {
        Ok(s) if s.kind == SpecKind::View => (
            names_under(&s.entries, "filter."),
            names_under(&s.entries, "select."),
        ),
        _ => (BTreeSet::new(), BTreeSet::new()),
    }
}

/// E910: does this view read `selection` with a rule that takes in its own
/// clause (intersect or union)?
pub fn reads_own(text: &str, selection: &str) -> bool {
    Spec::parse(text).is_ok_and(|s| {
        s.entries
            .get(&format!("filter.{selection}.rule"))
            .and_then(text_of)
            .is_some_and(|r| r != "crossfilter")
    })
}

struct Prepared {
    spec: Spec,
    design: Design,
    title: String,
    width: f64,
    height: f64,
    layers: Vec<Layer>,
    /// Each source's table for the frame shown, and every frame's rows (for
    /// the axes a replay keeps still).
    tables: BTreeMap<String, Table>,
    all: BTreeMap<String, Vec<Table>>,
    frames: Vec<String>,
    frame: usize,
    knobs: Vec<Knob>,
    flows: Vec<(String, String, usize, usize)>,
    key: Id,
    /// E910: each source a highlight filtered, as it was before (drawn
    /// greyed under the rows kept), and the selections this view writes.
    context: BTreeMap<String, Table>,
    selects: Vec<Select>,
    /// An input was read through a share, a draft or the commits: the
    /// drawing is not named by the tree alone.
    outside: bool,
}

/// `set`: key=value pairs (a page's sliders) laid over the spec's entries.
fn overrides(spec: &mut Spec, set: &[(String, String)]) -> Result<(), String> {
    for (k, v) in set {
        let Some((_, t)) = lookup(VIEW_KEYS, k) else {
            return Err(format!("set.{k}: not a View key"));
        };
        let value = match v.parse::<f64>() {
            Ok(n) if n.is_finite() => Value::Num(n),
            _ if v == "true" || v == "false" => Value::Bool(v == "true"),
            _ => Value::Str(v.clone()),
        };
        type_ok(t, &value).map_err(|e| format!("set.{k}: {e}"))?;
        if let Some(token) = k.strip_prefix("style.") {
            token_type(token)
                .and_then(|t| type_ok(t, &value))
                .map_err(|e| format!("set.{k}: {e}"))?;
        }
        spec.entries.insert(k.clone(), value);
    }
    Ok(())
}

fn prepare(
    live: &mut Live,
    text: &str,
    set: &[(String, String)],
    frame: Option<usize>,
    sel: &Selection,
) -> Result<Prepared, String> {
    let mut spec = Spec::parse(text).map_err(|e| e.to_string())?;
    if spec.kind != SpecKind::View {
        return Err(format!("this is a {}, not a View", spec.kind.name()));
    }
    if !spec.uses.is_empty() {
        return Err("a View names its design with design:, not use:".into());
    }
    check(VIEW_KEYS, "View", &spec)?;
    overrides(&mut spec, set)?;
    let e = spec.entries.clone();
    let mut ids: Vec<(String, Id)> = Vec::new();
    let mut design = Design::new();
    if let Some(Value::Ref(r)) = e.get("design") {
        load_design(live, r, 0, &mut design, &mut ids)?;
    }
    for (k, v) in &e {
        if let Some(token) = k.strip_prefix("style.") {
            design.set(token, v.clone())?;
        }
    }
    // E904: a dark scheme draws with the dark tokens; auto keeps both.
    if design.s("scheme") == "dark" {
        design = design.darkened();
    }
    let names: BTreeSet<String> = e
        .keys()
        .filter_map(|k| {
            k.strip_prefix("source.")?
                .split_once('.')
                .map(|(n, _)| n.to_string())
        })
        .collect();
    if names.is_empty() {
        return Err(
            "give a source: source.<name>.from (and .as: csv, tsv, jsonl or output)".into(),
        );
    }
    let mut sources: BTreeMap<String, Source> = BTreeMap::new();
    for n in &names {
        let s = load_source(live, n, &e)?;
        ids.extend(s.ids.iter().cloned());
        sources.insert(n.clone(), s);
    }
    let names: Vec<String> = names.into_iter().collect();
    let layers = layers(&e, &names)?;
    let txt = |k: &str| e.get(k).and_then(text_of);
    let mut tables: BTreeMap<String, Table> = sources
        .iter()
        .map(|(n, s)| (n.clone(), s.table.clone()))
        .collect();
    let mut all: BTreeMap<String, Vec<Table>> = sources
        .iter()
        .map(|(n, s)| (n.clone(), vec![s.table.clone()]))
        .collect();
    let (mut frames, mut chosen) = (Vec::new(), 0);
    let over = txt("replay.over").unwrap_or_else(|| "field".into());
    if e.contains_key("replay.field") || over == "versions" {
        let data = txt("replay.data").unwrap_or_else(|| layers[0].data.clone());
        let s = sources
            .get(&data)
            .ok_or_else(|| format!("replay.data: no source {data}"))?;
        if over == "versions" {
            let path = s.versioned.clone().ok_or_else(|| {
                format!("replay.over: versions walks one file's commits; source {data} is a folder or a share")
            })?;
            let mut vs: Vec<(String, Id)> = live
                .versions(&path)?
                .into_iter()
                .rev()
                .filter_map(|(c, msg, at)| {
                    at.map(|id| {
                        let m = msg.lines().next().unwrap_or("").trim();
                        let m: String = m.chars().take(40).collect();
                        (format!("{} {m}", &c.to_hex()[..8]).trim().to_string(), id)
                    })
                })
                .collect();
            if let Some((Kind::File, now)) = live.stat(&path)?
                && vs.last().map(|(_, id)| *id) != Some(now)
            {
                vs.push(("now (not committed)".into(), now));
            }
            if vs.len() > MAX_VERSIONS {
                vs.drain(..vs.len() - MAX_VERSIONS);
            }
            chosen = frame
                .unwrap_or(vs.len().saturating_sub(1))
                .min(vs.len().saturating_sub(1));
            let mut every = Vec::new();
            for (i, (_, id)) in vs.iter().enumerate() {
                let b = live.read(id)?;
                let t = s.finish(
                    s.reader.table(&b, &format!("{path} version {}", i + 1))?,
                    &data,
                )?;
                if i == chosen {
                    tables.insert(data.clone(), t.clone());
                }
                every.push(t);
            }
            if vs.is_empty() {
                return Err(format!("{path} has no versions yet"));
            }
            all.insert(data.clone(), every);
            ids.push(("frame".into(), vs[chosen].1));
            frames = vs.into_iter().map(|(l, _)| l).collect();
        } else {
            let field = txt("replay.field").unwrap();
            let t = &s.table;
            let c = t.col(&field, "replay.field")?;
            let mut nums: Vec<f64> = Vec::new();
            let mut cats: Vec<String> = Vec::new();
            let numeric =
                (0..t.rows.len()).all(|r| matches!(t.get(r, c), Cell::Num(_) | Cell::Empty));
            for r in 0..t.rows.len() {
                match t.get(r, c) {
                    Cell::Num(n) => nums.push(*n),
                    Cell::Text(s) => cats.push(s.clone()),
                    Cell::Empty => {}
                }
            }
            let values: Vec<Cell> = if numeric {
                nums.sort_by(f64::total_cmp);
                nums.dedup();
                nums.into_iter().map(Cell::Num).collect()
            } else {
                let mut seen = BTreeSet::new();
                cats.retain(|c| seen.insert(c.clone()));
                cats.into_iter().map(Cell::Text).collect()
            };
            if values.is_empty() {
                return Err(format!("replay.field: {field} has no values"));
            }
            chosen = frame.unwrap_or(values.len() - 1).min(values.len() - 1);
            let upto = txt("replay.mode").as_deref() != Some("at");
            let pos = |cell: &Cell| values.iter().position(|v| v == cell);
            let mut shown = t.clone();
            shown
                .rows
                .retain(|r| match pos(r.get(c).unwrap_or(&Cell::Empty)) {
                    Some(i) => {
                        if upto {
                            i <= chosen
                        } else {
                            i == chosen
                        }
                    }
                    None => false,
                });
            tables.insert(data.clone(), shown);
            frames = values
                .iter()
                .map(|v| format!("{field} {}", v.label()))
                .collect();
        }
    }
    // E910: each selection this view reads, compiled into a filter on its
    // sources: the clauses its rule takes (crossfilter leaves out the
    // view's own), every one held (intersect, crossfilter) or any (union),
    // over the frame's rows; the axes keep every row (`all`).
    let mut context: BTreeMap<String, Table> = BTreeMap::new();
    let mut sel_canon = String::new();
    for n in names_under(&e, "filter.") {
        let g = |k: &str| e.get(&format!("filter.{n}.{k}"));
        let rule = g("rule")
            .and_then(text_of)
            .unwrap_or_else(|| "crossfilter".into());
        let highlight = g("mode").and_then(text_of).as_deref() == Some("highlight");
        let field = g("field").and_then(text_of);
        let data: Option<Vec<String>> = g("data").map(texts_of);
        for d in data.iter().flatten() {
            if !tables.contains_key(d) {
                return Err(format!("filter.{n}.data: no source {d}"));
            }
        }
        let clauses: Vec<&Clause> = sel
            .clauses
            .iter()
            .filter(|c| c.selection == n && !(rule == "crossfilter" && c.client == sel.client))
            .collect();
        if clauses.is_empty() {
            continue;
        }
        writeln!(
            sel_canon,
            "filter {n} {rule} {highlight} {field:?} {data:?}"
        )
        .unwrap();
        for c in &clauses {
            writeln!(sel_canon, "{}", c.canon()).unwrap();
        }
        let named = data.is_some() || field.is_some();
        let targets: Vec<String> = data.unwrap_or_else(|| tables.keys().cloned().collect());
        let mut any = false;
        for t in targets {
            let table = &tables[&t];
            let mut tests: Vec<(usize, &Clause)> = Vec::new();
            for c in &clauses {
                let f = field.as_deref().unwrap_or(&c.field);
                match table.columns.iter().position(|col| col == f) {
                    Some(i) => tests.push((i, *c)),
                    None if named => {
                        return Err(format!("filter.{n}: source {t} has no field {f}"));
                    }
                    None => {}
                }
            }
            if tests.is_empty() {
                continue;
            }
            any = true;
            if highlight {
                context.entry(t.clone()).or_insert_with(|| table.clone());
            }
            let union = rule == "union";
            let keep = |row: &Vec<Cell>| {
                let hit =
                    |(i, c): &(usize, &Clause)| c.pick.holds(row.get(*i).unwrap_or(&Cell::Empty));
                if union {
                    tests.iter().any(hit)
                } else {
                    tests.iter().all(hit)
                }
            };
            let mut kept = table.clone();
            kept.rows.retain(keep);
            tables.insert(t, kept);
        }
        if !any && named {
            return Err(format!("filter.{n}: no source to filter"));
        }
    }
    let mut selects = Vec::new();
    for n in names_under(&e, "select.") {
        let g = |k: &str| e.get(&format!("select.{n}.{k}")).and_then(text_of);
        let how = g("as").ok_or_else(|| format!("select.{n}: give as: interval-x or point"))?;
        let main = &layers[0];
        let field = match how.as_str() {
            "point" => {
                let c = main.color.clone().ok_or_else(|| {
                    format!("select.{n}: point picks the color field's values; give color.field")
                })?;
                if let Some(f) = g("field").filter(|f| *f != c) {
                    return Err(format!(
                        "select.{n}: point picks the color field's values ({c}), not {f}"
                    ));
                }
                c
            }
            _ => g("field")
                .or_else(|| main.x.clone())
                .ok_or_else(|| format!("select.{n}: give field"))?,
        };
        if main.mark == Mark::Table {
            return Err(format!("select.{n}: a table writes no selection yet"));
        }
        let own = sel
            .clauses
            .iter()
            .find(|c| c.selection == n && c.client == sel.client)
            .cloned();
        if let Some(c) = &own {
            writeln!(sel_canon, "own {}", c.canon()).unwrap();
        }
        selects.push(Select {
            name: n,
            how,
            field,
            own,
        });
    }
    let mut knobs = Vec::new();
    let knob_names: BTreeSet<String> = e
        .keys()
        .filter_map(|k| {
            k.strip_prefix("knob.")?
                .split_once('.')
                .map(|(n, _)| n.to_string())
        })
        .collect();
    for n in knob_names {
        let g = |k: &str| e.get(&format!("knob.{n}.{k}"));
        let key = g("key")
            .and_then(text_of)
            .ok_or_else(|| format!("knob {n}: give key"))?;
        let numeric = match lookup(VIEW_KEYS, &key) {
            Some((_, T::Num)) => true,
            Some((_, T::Any)) if key.starts_with("style.") => token_type(&key[6..])? == T::Num,
            _ => false,
        };
        if !numeric || key.starts_with("knob.") {
            return Err(format!("knob {n}: {key} is not a numeric View key"));
        }
        let num = |k: &str| match g(k) {
            Some(Value::Num(x)) => Some(*x),
            _ => None,
        };
        let (Some(min), Some(max)) = (num("min"), num("max")) else {
            return Err(format!("knob {n}: give min and max"));
        };
        if max <= min {
            return Err(format!("knob {n}: max is not above min"));
        }
        let step = num("step")
            .filter(|s| *s > 0.0)
            .unwrap_or((max - min) / 100.0);
        let (value, set) = match e.get(&key) {
            Some(Value::Num(x)) => (*x, true),
            _ => match key.strip_prefix("style.") {
                Some(t) => (design.n(t), true),
                None => ((min + max) / 2.0, false),
            },
        };
        knobs.push(Knob {
            label: g("label").and_then(text_of).unwrap_or_else(|| n.clone()),
            name: n,
            key,
            min,
            max,
            step,
            value,
            set,
        });
    }
    let mut canon = format!("ikam view E560\n{}\nframe={chosen}\n", spec.text());
    for (n, id) in &ids {
        writeln!(canon, "{n}={id}").unwrap();
    }
    if !sel_canon.is_empty() {
        write!(canon, "E910\n{sel_canon}").unwrap();
    }
    // Drawn from more than the tree: a draft, a share, or the commits.
    let outside = DRAFT.with(|d| d.borrow().is_some())
        || ids.iter().any(|(n, _)| n.contains("share:"))
        || over == "versions";
    let num = |k: &str, d: f64| match e.get(k) {
        Some(Value::Num(x)) if *x >= 40.0 && *x <= 8000.0 => *x,
        _ => d,
    };
    Ok(Prepared {
        title: txt("title").unwrap_or_else(|| spec.meta.name.clone().unwrap_or_default()),
        width: num("width", 640.0),
        height: num("height", 360.0),
        design,
        layers,
        tables,
        all,
        frames,
        frame: chosen,
        knobs,
        flows: sources
            .iter()
            .filter_map(|(n, s)| {
                s.flow
                    .as_ref()
                    .map(|(f, a, b)| (n.clone(), f.clone(), *a, *b))
            })
            .collect(),
        key: Id::of(canon.as_bytes()),
        spec,
        context,
        selects,
        outside,
    })
}

fn text_w(s: &str, size: f64) -> f64 {
    s.chars().count() as f64 * size * 0.6
}

/// Draw the view in `text` (a `View` spec) from the served tree, with `set`
/// laid over its keys, at replay frame `frame` (default the last).
pub fn draw(
    live: &mut Live,
    text: &str,
    set: &[(String, String)],
    frame: Option<usize>,
) -> Result<Drawn, String> {
    draw_with(live, text, set, frame, &Selection::default())
}

/// E910: `draw` with a page's selections, as the view `sel.client` on it:
/// the clauses its `filter.*` keys read filter its rows, and its own
/// clauses of the selections it writes are drawn (a brush, picked entries).
pub fn draw_with(
    live: &mut Live,
    text: &str,
    set: &[(String, String)],
    frame: Option<usize>,
    sel: &Selection,
) -> Result<Drawn, String> {
    let p = prepare(live, text, set, frame, sel)?;
    let svg = if p.layers[0].mark == Mark::Table {
        table_svg(&p)?
    } else {
        chart_svg(&p)?
    };
    Ok(Drawn {
        svg,
        key: p.key,
        title: p.title,
        frames: p.frames,
        frame: p.frame,
        knobs: p.knobs,
        flows: p.flows,
        outside: p.outside,
    })
}

/// The drawing's id, for its clip path and, with scheme auto, its colors.
fn svg_id(p: &Prepared) -> String {
    format!("v{}", &p.key.to_hex()[..10])
}

/// A class naming a color's role, drawn with scheme auto only (E904).
fn role(p: &Prepared, class: &str) -> String {
    if p.design.auto() {
        format!(" class=\"{class}\"")
    } else {
        String::new()
    }
}

fn svg_open(p: &Prepared, w: f64, h: f64, slots: &[usize]) -> String {
    let d = &p.design;
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\"{id} width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\" \
font-family=\"{ff}\" font-size=\"{fs}\" role=\"img\" aria-label=\"{t}\">",
        id = if d.auto() {
            format!(" id=\"i{}\"", svg_id(p))
        } else {
            String::new()
        },
        w = f(w),
        h = f(h),
        ff = esc(&d.s("font.family")),
        fs = f(d.n("font.size")),
        t = esc(&p.title),
    );
    if d.auto() {
        out.push_str(&scheme_css(p, slots));
    }
    write!(
        out,
        "<rect width=\"{}\" height=\"{}\" fill=\"{}\"{}/>",
        f(w),
        f(h),
        esc(&d.s("color.background")),
        role(p, "ib")
    )
    .unwrap();
    out
}

/// E904: with scheme auto, each color is drawn by its role's class: the
/// light token as written, the dark one when the page says
/// `data-theme="dark"` on its root, or when the system is dark and the page
/// does not say light. Standing alone (opened, or in an `<img>`), the
/// drawing follows the system. Colors are checked by `safe_color`, so none
/// can leave the CSS value.
fn scheme_css(p: &Prepared, slots: &[usize]) -> String {
    let (d, k) = (&p.design, p.design.darkened());
    let id = format!("#i{}", svg_id(p));
    let (mut rules, mut vars) = (String::new(), String::new());
    for (class, prop, var, token) in [
        ("ib", "fill", "b", "color.background"),
        ("it", "fill", "t", "color.text"),
        ("im", "fill", "m", "color.muted"),
        ("ig", "stroke", "g", "color.grid"),
        ("ia", "stroke", "a", "color.axis"),
        ("ix", "fill", "x", "color.axis"),
    ] {
        write!(
            rules,
            "{id} .{class}{{{prop}:var(--ikv-{var},{})}}",
            d.s(token)
        )
        .unwrap();
        write!(vars, "--ikv-{var}:{};", k.s(token)).unwrap();
    }
    let (light, dark) = (d.palette(), k.palette());
    let mut seen = BTreeSet::new();
    for &i in slots {
        if !seen.insert(i) {
            continue;
        }
        let (l, n) = (&light[i % light.len()], &dark[i % dark.len()]);
        write!(
            rules,
            "{id} .f{i}{{fill:var(--ikv-{i},{l})}}{id} .s{i}{{stroke:var(--ikv-{i},{l})}}"
        )
        .unwrap();
        write!(vars, "--ikv-{i}:{n};").unwrap();
    }
    format!(
        "<style>{rules}@media (prefers-color-scheme:dark){{:root:not([data-theme=light]) {id},{id}:root{{{vars}}}}}\
:root[data-theme=dark] {id}{{{vars}}}</style>"
    )
}

fn chart_svg(p: &Prepared) -> Result<String, String> {
    let d = &p.design;
    let e = &p.spec.entries;
    let txt = |k: &str| e.get(k).and_then(text_of);
    let num = |k: &str| match e.get(k) {
        Some(Value::Num(x)) => Some(*x),
        _ => None,
    };
    let boolean = |k: &str| match e.get(k) {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    };
    let (fs, ft, pad) = (d.n("font.size"), d.n("font.title"), d.n("space.pad"));
    let many = p.layers.len() > 1;
    // The x scale: numbers when asked or when every x value is a number.
    let numeric_x = match txt("x.type").as_deref() {
        Some("quantitative") => true,
        Some(_) => false,
        None => {
            !p.layers.iter().any(|l| l.mark == Mark::Bar)
                && p.layers.iter().all(|l| {
                    let t = &p.tables[&l.data];
                    t.col(l.x.as_ref().unwrap(), "x")
                        .map(|c| (0..t.rows.len()).all(|r| !matches!(t.get(r, c), Cell::Text(_))))
                        .unwrap_or(false)
                })
        }
    };
    let mut shown: Vec<Series> = Vec::new();
    let mut every: Vec<Series> = Vec::new();
    for (i, l) in p.layers.iter().enumerate() {
        shown.extend(series(l, i, &p.tables[&l.data], numeric_x, many)?);
        for t in &p.all[&l.data] {
            every.extend(series(l, i, t, numeric_x, many)?);
        }
    }
    // E910: the color value each of the main layer's series is drawn for,
    // which a point selection picks.
    let picks: BTreeMap<String, String> = every
        .iter()
        .chain(&shown)
        .filter(|s| s.layer == 0)
        .filter_map(|s| s.value.clone().map(|v| (s.name.clone(), v)))
        .collect();
    let point = p.selects.iter().find(|s| s.how == "point");
    let picked = |name: &str| -> bool {
        let Some(Select {
            own:
                Some(Clause {
                    pick: Pick::Values(vs),
                    ..
                }),
            ..
        }) = point
        else {
            return true;
        };
        picks.get(name).is_none_or(|v| vs.contains(v))
    };
    // Series names, in order, for colors and the legend.
    let mut found: Vec<(String, Option<String>)> = Vec::new();
    for s in every.iter().chain(&shown) {
        if !found.iter().any(|(n, _)| *n == s.name) {
            found.push((s.name.clone(), s.value.clone()));
        }
    }
    // E905: with color.domain, a value's color is its place in the domain,
    // the same on every drawing that names it (a layer without a color
    // field goes by its legend name); series not in it come after, in
    // order. The legend follows the same order.
    let domain: Vec<String> = e.get("color.domain").map(texts_of).unwrap_or_default();
    let mut next = domain.len();
    let mut slotted: Vec<(usize, String)> = found
        .into_iter()
        .map(|(name, v)| {
            let v = v.unwrap_or_else(|| name.clone());
            let at = domain.iter().position(|d| *d == v);
            let slot = at.unwrap_or_else(|| {
                next += 1;
                next - 1
            });
            (slot, name)
        })
        .collect();
    slotted.sort_by_key(|(slot, _)| *slot);
    let names: Vec<String> = slotted.iter().map(|(_, n)| n.clone()).collect();
    let slots: Vec<usize> = slotted.iter().map(|(slot, _)| *slot).collect();
    let palette = d.palette();
    let slot_of = |name: &str| names.iter().position(|n| n == name).map_or(0, |i| slots[i]);
    let color_of = |name: &str| palette[slot_of(name) % palette.len()].clone();
    let mut cats: Vec<String> = Vec::new();
    let (mut xlo, mut xhi, mut ylo, mut yhi) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for s in &every {
        for (x, y) in &s.pts {
            match x {
                X::Num(n) => {
                    xlo = xlo.min(*n);
                    xhi = xhi.max(*n);
                }
                X::Cat(c) => {
                    if !cats.contains(c) {
                        cats.push(c.clone());
                    }
                }
            }
            ylo = ylo.min(*y);
            yhi = yhi.max(*y);
        }
    }
    let filled = p
        .layers
        .iter()
        .any(|l| matches!(l.mark, Mark::Bar | Mark::Area));
    let mut yaxis = axis(
        ylo,
        yhi,
        num("y.min"),
        num("y.max"),
        boolean("y.zero").unwrap_or(filled),
    );
    let mut xaxis = numeric_x.then(|| {
        axis(
            xlo,
            xhi,
            num("x.min"),
            num("x.max"),
            boolean("x.zero").unwrap_or(false),
        )
    });
    let (w, h) = (p.width, p.height);
    let title_h = if p.title.is_empty() { 0.0 } else { ft + 10.0 };
    // Legend rows, wrapped to the width.
    let legend: Vec<&String> = names.iter().filter(|n| !n.is_empty()).collect();
    let mut legend_items: Vec<(f64, f64, &String)> = Vec::new();
    let (mut lx, mut ly) = (pad, pad + title_h);
    let legend_title = txt("color.title").or_else(|| txt("color.field"));
    if !legend.is_empty() {
        if let Some(t) = &legend_title {
            lx += text_w(t, fs) + 10.0;
        }
        for n in &legend {
            let iw = 16.0 + text_w(n, fs) + 14.0;
            if lx + iw > w - pad && lx > pad + 1.0 {
                lx = pad;
                ly += fs + 8.0;
            }
            legend_items.push((lx, ly, n));
            lx += iw;
        }
    }
    let legend_h = if legend.is_empty() {
        0.0
    } else {
        ly - (pad + title_h) + fs + 10.0
    };
    let labels =
        |a: &Axis| -> Vec<String> { a.ticks.iter().map(|t| tick_text(*t, a.decimals)).collect() };
    let mut ylabels = labels(&yaxis);
    let ytitle = txt("y.title")
        .or_else(|| p.layers[0].y.clone())
        .or_else(|| Some("count".into()))
        .filter(|s| !s.is_empty());
    let xtitle = txt("x.title")
        .or_else(|| p.layers[0].x.clone())
        .filter(|s| !s.is_empty());
    let left_of = |ls: &[String]| {
        let ylab_w = ls.iter().map(|s| text_w(s, fs)).fold(0.0, f64::max);
        pad + if ytitle.is_some() { fs + 8.0 } else { 0.0 } + ylab_w + 8.0
    };
    let mut left = left_of(&ylabels);
    let top = pad + title_h + legend_h + 4.0;
    let bottom = pad + fs + 8.0 + if xtitle.is_some() { fs + 8.0 } else { 0.0 };
    let right = pad + 8.0;
    let (mut pw, ph) = (w - left - right, h - top - bottom);
    if pw < 40.0 || ph < 40.0 {
        return Err("the view is too small for its axes and legend; raise width or height".into());
    }
    // E890: an equal aspect widens the axis with fewer units per pixel; the
    // tick labels' width moves the plot's left edge, so twice.
    if txt("aspect").as_deref() == Some("equal") {
        for _ in 0..2 {
            let Some(xa) = &xaxis else { break };
            let (xa, ya) = equalize(xa, &yaxis, pw, ph);
            (xaxis, yaxis) = (Some(xa), ya);
            ylabels = labels(&yaxis);
            left = left_of(&ylabels);
            pw = w - left - right;
        }
    }
    let sy = |v: f64| top + ph - (v - yaxis.lo) / (yaxis.hi - yaxis.lo) * ph;
    let band = if numeric_x {
        0.0
    } else {
        pw / cats.len().max(1) as f64
    };
    let sx = |x: &X| match (x, &xaxis) {
        (X::Num(n), Some(a)) => left + (n - a.lo) / (a.hi - a.lo) * pw,
        (X::Cat(c), _) => {
            left + band * (cats.iter().position(|k| k == c).unwrap_or(0) as f64 + 0.5)
        }
        _ => left,
    };
    let clip = svg_id(p);
    let (text_c, muted, grid, axis_c) = (
        esc(&d.s("color.text")),
        esc(&d.s("color.muted")),
        esc(&d.s("color.grid")),
        esc(&d.s("color.axis")),
    );
    let (kt, km, kg, ka) = (role(p, "it"), role(p, "im"), role(p, "ig"), role(p, "ia"));
    let mut out = svg_open(p, w, h, &slots);
    write!(
        out,
        "<defs><clipPath id=\"{clip}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"/></clipPath></defs>",
        f(left),
        f(top),
        f(pw),
        f(ph)
    )
    .unwrap();
    if !p.title.is_empty() {
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" font-size=\"{}\" font-weight=\"600\" fill=\"{text_c}\"{kt}>{}</text>",
            f(pad),
            f(pad + ft),
            f(ft),
            esc(&p.title)
        )
        .unwrap();
    }
    if !legend.is_empty() {
        if let Some(t) = &legend_title {
            write!(
                out,
                "<text x=\"{}\" y=\"{}\" fill=\"{muted}\"{km}>{}</text>",
                f(pad),
                f(pad + title_h + fs),
                esc(t)
            )
            .unwrap();
        }
        for (x, y, n) in &legend_items {
            // E910: with a point selection, an entry of the main layer is
            // a toggle; those not picked are dimmed.
            let pick = point.zip(picks.get(*n));
            if let Some((sel, v)) = pick {
                write!(
                    out,
                    "<g class=\"ikam-pick\" data-ikam-sel=\"{}\" data-ikam-field=\"{}\" data-ikam-value=\"{}\" style=\"cursor:pointer\"{}>",
                    esc(&sel.name),
                    esc(&sel.field),
                    esc(v),
                    if picked(n) { "" } else { " opacity=\"0.35\"" }
                )
                .unwrap();
            }
            write!(
                out,
                "<rect x=\"{}\" y=\"{}\" width=\"12\" height=\"12\" rx=\"2\" fill=\"{}\"{}/><text x=\"{}\" y=\"{}\" fill=\"{text_c}\"{kt}>{}</text>",
                f(*x),
                f(y + fs - 10.0),
                esc(&color_of(n)),
                role(p, &format!("f{}", slot_of(n))),
                f(x + 16.0),
                f(y + fs),
                esc(n)
            )
            .unwrap();
            if pick.is_some() {
                out.push_str("</g>");
            }
        }
    }
    // Grid and axes.
    for (t, label) in yaxis.ticks.iter().zip(&ylabels) {
        let y = sy(*t);
        if d.grid() {
            write!(
                out,
                "<line x1=\"{}\" y1=\"{y}\" x2=\"{}\" y2=\"{y}\" stroke=\"{grid}\"{kg}/>",
                f(left),
                f(left + pw),
                y = f(y)
            )
            .unwrap();
        }
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" fill=\"{muted}\"{km}>{}</text>",
            f(left - 6.0),
            f(y + fs * 0.35),
            esc(label)
        )
        .unwrap();
    }
    match &xaxis {
        Some(a) => {
            for t in &a.ticks {
                let x = sx(&X::Num(*t));
                if d.grid() {
                    write!(
                        out,
                        "<line x1=\"{x}\" y1=\"{}\" x2=\"{x}\" y2=\"{}\" stroke=\"{grid}\"{kg}/>",
                        f(top),
                        f(top + ph),
                        x = f(x)
                    )
                    .unwrap();
                }
                write!(
                    out,
                    "<text x=\"{}\" y=\"{}\" text-anchor=\"middle\" fill=\"{muted}\"{km}>{}</text>",
                    f(x),
                    f(top + ph + fs + 4.0),
                    esc(&tick_text(*t, a.decimals))
                )
                .unwrap();
            }
        }
        None => {
            let widest = cats.iter().map(|c| text_w(c, fs) + 6.0).fold(1.0, f64::max);
            let every_k = ((widest / band.max(1.0)).ceil() as usize).max(1);
            for (i, c) in cats.iter().enumerate() {
                if i % every_k != 0 {
                    continue;
                }
                write!(
                    out,
                    "<text x=\"{}\" y=\"{}\" text-anchor=\"middle\" fill=\"{muted}\"{km}>{}</text>",
                    f(left + band * (i as f64 + 0.5)),
                    f(top + ph + fs + 4.0),
                    esc(c)
                )
                .unwrap();
            }
        }
    }
    write!(
        out,
        "<line x1=\"{l}\" y1=\"{b}\" x2=\"{r}\" y2=\"{b}\" stroke=\"{axis_c}\"{ka}/><line x1=\"{l}\" y1=\"{t}\" x2=\"{l}\" y2=\"{b}\" stroke=\"{axis_c}\"{ka}/>",
        l = f(left),
        r = f(left + pw),
        t = f(top),
        b = f(top + ph)
    )
    .unwrap();
    if let Some(t) = &xtitle {
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"middle\" fill=\"{text_c}\"{kt}>{}</text>",
            f(left + pw / 2.0),
            f(h - pad),
            esc(t)
        )
        .unwrap();
    }
    if let Some(t) = &ytitle {
        let (x, y) = (pad + fs, top + ph / 2.0);
        write!(
            out,
            "<text x=\"{x}\" y=\"{y}\" text-anchor=\"middle\" transform=\"rotate(-90 {x} {y})\" fill=\"{text_c}\"{kt}>{}</text>",
            esc(t),
            x = f(x),
            y = f(y)
        )
        .unwrap();
    }
    // Marks, clipped to the plot.
    write!(out, "<g clip-path=\"url(#{clip})\">").unwrap();
    let base = sy(yaxis.lo.max(0.0).min(yaxis.hi));
    let (lw, pr, gap) = (
        d.n("line.width"),
        d.n("point.size"),
        d.n("bar.gap").clamp(0.0, 0.9),
    );
    // E910: rows a highlight left out, greyed under the rows it kept.
    if !p.context.is_empty() {
        let (kx, ka) = (role(p, "ix"), role(p, "ia"));
        out.push_str("<g opacity=\"0.45\">");
        for (i, l) in p.layers.iter().enumerate() {
            let Some(t) = p.context.get(&l.data) else {
                continue;
            };
            for s in series(l, i, t, numeric_x, many)? {
                match l.mark {
                    Mark::Line | Mark::Area => {
                        if s.pts.is_empty() {
                            continue;
                        }
                        let mut path = String::new();
                        for (j, (x, y)) in s.pts.iter().enumerate() {
                            write!(
                                path,
                                "{}{},{}",
                                if j == 0 { "M" } else { "L" },
                                f(sx(x)),
                                f(sy(*y))
                            )
                            .unwrap();
                        }
                        write!(
                            out,
                            "<path d=\"{path}\" fill=\"none\" stroke=\"{axis_c}\"{ka} stroke-width=\"{}\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>",
                            f(lw)
                        )
                        .unwrap();
                    }
                    Mark::Point | Mark::Bar => {
                        for (x, y) in &s.pts {
                            write!(
                                out,
                                "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{axis_c}\"{kx}/>",
                                f(sx(x)),
                                f(sy(*y)),
                                f(pr)
                            )
                            .unwrap();
                        }
                    }
                    Mark::Table => {}
                }
            }
        }
        out.push_str("</g>");
    }
    // Bars of one x share the band, one slot per bar series.
    let bar_series: Vec<&Series> = shown
        .iter()
        .filter(|s| p.layers[s.layer].mark == Mark::Bar)
        .collect();
    for s in &shown {
        let c = esc(&color_of(&s.name));
        let (mut kf, mut ks) = (
            role(p, &format!("f{}", slot_of(&s.name))),
            role(p, &format!("s{}", slot_of(&s.name))),
        );
        // E910: a series a point selection did not pick is dimmed.
        if s.layer == 0 && !picked(&s.name) {
            kf.push_str(" opacity=\"0.25\"");
            ks.push_str(" opacity=\"0.25\"");
        }
        match p.layers[s.layer].mark {
            Mark::Line | Mark::Area => {
                if s.pts.is_empty() {
                    continue;
                }
                let mut path = String::new();
                for (i, (x, y)) in s.pts.iter().enumerate() {
                    write!(
                        path,
                        "{}{},{}",
                        if i == 0 { "M" } else { "L" },
                        f(sx(x)),
                        f(sy(*y))
                    )
                    .unwrap();
                }
                if p.layers[s.layer].mark == Mark::Area {
                    let (first, last) = (sx(&s.pts[0].0), sx(&s.pts[s.pts.len() - 1].0));
                    write!(
                        out,
                        "<path d=\"{path}L{},{b}L{},{b}Z\" fill=\"{c}\"{kf} fill-opacity=\"0.25\" stroke=\"none\"/>",
                        f(last),
                        f(first),
                        b = f(base)
                    )
                    .unwrap();
                }
                write!(
                    out,
                    "<path d=\"{path}\" fill=\"none\" stroke=\"{c}\"{ks} stroke-width=\"{}\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>",
                    f(lw)
                )
                .unwrap();
            }
            Mark::Point => {
                for (x, y) in &s.pts {
                    write!(
                        out,
                        "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{c}\"{kf}/>",
                        f(sx(x)),
                        f(sy(*y)),
                        f(pr)
                    )
                    .unwrap();
                }
            }
            Mark::Bar => {
                let slots = bar_series.len().max(1) as f64;
                let slot = bar_series
                    .iter()
                    .position(|b| std::ptr::eq(*b, s))
                    .unwrap_or(0) as f64;
                let width = if numeric_x {
                    (pw / 40.0).max(2.0)
                } else {
                    band * (1.0 - gap)
                };
                let bw = width / slots;
                for (x, y) in &s.pts {
                    let x0 = sx(x) - width / 2.0 + slot * bw;
                    let (y0, y1) = (sy(*y).min(base), sy(*y).max(base));
                    write!(
                        out,
                        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{c}\"{kf}/>",
                        f(x0),
                        f(y0),
                        f(bw.max(1.0)),
                        f((y1 - y0).max(0.5))
                    )
                    .unwrap();
                }
            }
            Mark::Table => {}
        }
    }
    out.push_str("</g>");
    // E910: an interval selection's area over the plot, with the scale a
    // page needs to turn a drag into data (`data-ikam-px` pixels to
    // `data-ikam-dx` values), and this view's own brush.
    for sel in p.selects.iter().filter(|s| s.how == "interval-x") {
        let Some(a) = &xaxis else {
            return Err(format!(
                "select.{}: interval-x needs numbers across (a quantitative x)",
                sel.name
            ));
        };
        write!(
            out,
            "<g class=\"ikam-select\" data-ikam-sel=\"{}\" data-ikam-as=\"interval-x\" data-ikam-field=\"{}\" \
data-ikam-px=\"{} {}\" data-ikam-dx=\"{} {}\" data-ikam-py=\"{} {}\">",
            esc(&sel.name),
            esc(&sel.field),
            f(left),
            f(left + pw),
            plain(a.lo),
            plain(a.hi),
            f(top),
            f(top + ph)
        )
        .unwrap();
        if let Some(Clause {
            pick: Pick::Range(lo, hi),
            ..
        }) = &sel.own
        {
            let (x0, x1) = (
                sx(&X::Num(*lo)).clamp(left, left + pw),
                sx(&X::Num(*hi)).clamp(left, left + pw),
            );
            write!(
                out,
                "<rect class=\"ikam-brush\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{text_c}\"{kt} fill-opacity=\"0.08\" stroke=\"{axis_c}\"{ka} stroke-dasharray=\"4 3\"/>",
                f(x0),
                f(top),
                f((x1 - x0).max(1.0)),
                f(ph)
            )
            .unwrap();
        }
        write!(
            out,
            "<rect class=\"ikam-area\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"transparent\" style=\"cursor:crosshair\"/></g>",
            f(left),
            f(top),
            f(pw),
            f(ph)
        )
        .unwrap();
    }
    out.push_str("</svg>");
    Ok(out)
}

fn table_svg(p: &Prepared) -> Result<String, String> {
    let d = &p.design;
    let e = &p.spec.entries;
    let t = &p.tables[&p.layers[0].data];
    let cols: Vec<String> = match e.get("table.columns") {
        Some(v) => texts_of(v),
        None => t.columns.clone(),
    };
    let idx = cols
        .iter()
        .map(|c| t.col(c, "table.columns"))
        .collect::<Result<Vec<_>, _>>()?;
    let limit = match e.get("table.rows") {
        Some(Value::Num(n)) if *n >= 1.0 => *n as usize,
        _ => 50,
    };
    let (fs, ft, pad) = (d.n("font.size"), d.n("font.title"), d.n("space.pad"));
    let title_h = if p.title.is_empty() { 0.0 } else { ft + 10.0 };
    let shown = t.rows.len().min(limit);
    let row_h = fs + 10.0;
    let w = p.width;
    let more = t.rows.len() > shown;
    let h = (pad * 2.0 + title_h + row_h * (shown as f64 + 1.0) + if more { row_h } else { 0.0 })
        .max(p.height.min(200.0));
    let cw = (w - pad * 2.0) / cols.len().max(1) as f64;
    let fit = |s: &str| {
        let max = ((cw - 8.0) / (fs * 0.6)).floor().max(1.0) as usize;
        if s.chars().count() <= max {
            s.to_string()
        } else {
            let mut c: String = s.chars().take(max.saturating_sub(1)).collect();
            c.push('…');
            c
        }
    };
    let (text_c, muted, grid) = (
        esc(&d.s("color.text")),
        esc(&d.s("color.muted")),
        esc(&d.s("color.grid")),
    );
    let (kt, km, kg) = (role(p, "it"), role(p, "im"), role(p, "ig"));
    let mut out = svg_open(p, w, h, &[]);
    if !p.title.is_empty() {
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" font-size=\"{}\" font-weight=\"600\" fill=\"{text_c}\"{kt}>{}</text>",
            f(pad),
            f(pad + ft),
            f(ft),
            esc(&p.title)
        )
        .unwrap();
    }
    let numeric: Vec<bool> = idx
        .iter()
        .map(|c| (0..t.rows.len()).all(|r| !matches!(t.get(r, *c), Cell::Text(_))))
        .collect();
    let top = pad + title_h;
    for (i, c) in cols.iter().enumerate() {
        let (x, anchor) = if numeric[i] {
            (pad + cw * (i as f64 + 1.0) - 4.0, "end")
        } else {
            (pad + cw * i as f64 + 4.0, "start")
        };
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"{anchor}\" font-weight=\"600\" fill=\"{text_c}\"{kt}>{}</text>",
            f(x),
            f(top + row_h - 6.0),
            esc(&fit(c))
        )
        .unwrap();
    }
    for r in 0..=shown {
        let y = top + row_h * (r as f64 + 1.0);
        write!(
            out,
            "<line x1=\"{}\" y1=\"{y}\" x2=\"{}\" y2=\"{y}\" stroke=\"{grid}\"{kg}/>",
            f(pad),
            f(w - pad),
            y = f(y)
        )
        .unwrap();
        if r == shown {
            break;
        }
        for (i, c) in idx.iter().enumerate() {
            let (x, anchor) = if numeric[i] {
                (pad + cw * (i as f64 + 1.0) - 4.0, "end")
            } else {
                (pad + cw * i as f64 + 4.0, "start")
            };
            write!(
                out,
                "<text x=\"{}\" y=\"{}\" text-anchor=\"{anchor}\" fill=\"{text_c}\"{kt}>{}</text>",
                f(x),
                f(y + row_h - 6.0),
                esc(&fit(&t.get(r, *c).label()))
            )
            .unwrap();
        }
    }
    if more {
        write!(
            out,
            "<text x=\"{}\" y=\"{}\" fill=\"{muted}\"{km}>{} more rows (table.rows)</text>",
            f(pad + 4.0),
            f(top + row_h * (shown as f64 + 2.0) - 6.0),
            t.rows.len() - shown
        )
        .unwrap();
    }
    out.push_str("</svg>");
    Ok(out)
}

/// The view as a Vega-Lite spec, data inlined, for any Vega-Lite reader
/// (a notebook, a chat that renders Vega-Lite).
pub fn vega_lite(
    live: &mut Live,
    text: &str,
    set: &[(String, String)],
    frame: Option<usize>,
) -> Result<String, String> {
    let p = prepare(live, text, set, frame, &Selection::default())?;
    if p.layers[0].mark == Mark::Table {
        return Err("a table has no Vega-Lite form; draw it as SVG".into());
    }
    let d = &p.design;
    let e = &p.spec.entries;
    let txt = |k: &str| e.get(k).and_then(text_of);
    let num = |k: &str| match e.get(k) {
        Some(Value::Num(x)) => Some(*x),
        _ => None,
    };
    let s = |v: &str| Json::Str(v.to_string());
    let scale = |lo: Option<f64>, hi: Option<f64>, zero: Option<bool>| {
        let mut f = Vec::new();
        if let (Some(a), Some(b)) = (lo, hi) {
            f.push((
                "domain".to_string(),
                Json::Arr(vec![Json::Num(a), Json::Num(b)]),
            ));
        }
        if let Some(z) = zero {
            f.push(("zero".to_string(), Json::Bool(z)));
        }
        f
    };
    let boolean = |k: &str| match e.get(k) {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    };
    let xtype = txt("x.type");
    let mut layers = Vec::new();
    for l in &p.layers {
        let t = &p.tables[&l.data];
        let used: Vec<String> = [&l.x, &l.y, &l.color]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let cols: Vec<usize> = used
            .iter()
            .map(|c| t.col(c, "vega-lite"))
            .collect::<Result<_, _>>()?;
        let values = (0..t.rows.len())
            .map(|r| {
                Json::Obj(
                    used.iter()
                        .zip(&cols)
                        .map(|(n, c)| {
                            let v = match t.get(r, *c) {
                                Cell::Num(x) => Json::Num(*x),
                                Cell::Text(s) => Json::Str(s.clone()),
                                Cell::Empty => Json::Null,
                            };
                            (n.clone(), v)
                        })
                        .collect(),
                )
            })
            .collect();
        let numeric_x = match xtype.as_deref() {
            Some("quantitative") => true,
            Some(_) => false,
            None => {
                l.mark != Mark::Bar
                    && cols.first().is_some_and(|c| {
                        (0..t.rows.len()).all(|r| !matches!(t.get(r, *c), Cell::Text(_)))
                    })
            }
        };
        let mut x = vec![
            ("field".to_string(), s(l.x.as_ref().unwrap())),
            (
                "type".to_string(),
                s(if numeric_x {
                    "quantitative"
                } else {
                    xtype.as_deref().unwrap_or("nominal")
                }),
            ),
            (
                "title".to_string(),
                s(&txt("x.title").unwrap_or_else(|| l.x.clone().unwrap())),
            ),
        ];
        let xs = scale(num("x.min"), num("x.max"), boolean("x.zero"));
        if !xs.is_empty() && numeric_x {
            x.push(("scale".into(), Json::Obj(xs)));
        }
        let mut y = vec![("type".to_string(), s("quantitative"))];
        if let Some(f) = &l.y {
            y.push(("field".into(), s(f)));
        }
        if l.agg != "none" {
            y.push((
                "aggregate".into(),
                s(if l.agg == "mean" { "mean" } else { &l.agg }),
            ));
        }
        y.push((
            "title".into(),
            s(&txt("y.title")
                .or_else(|| l.y.clone())
                .unwrap_or_else(|| "count".into())),
        ));
        let ys = scale(num("y.min"), num("y.max"), boolean("y.zero"));
        if !ys.is_empty() {
            y.push(("scale".into(), Json::Obj(ys)));
        }
        let mut enc = vec![
            ("x".to_string(), Json::Obj(x)),
            ("y".to_string(), Json::Obj(y)),
        ];
        if let Some(o) = &l.order {
            enc.push((
                "order".into(),
                Json::Obj(vec![
                    ("field".into(), s(o)),
                    ("type".into(), s("quantitative")),
                ]),
            ));
        }
        match &l.color {
            Some(c) => {
                let mut color = vec![
                    ("field".into(), s(c)),
                    ("type".into(), s("nominal")),
                    (
                        "title".into(),
                        s(&txt("color.title").unwrap_or_else(|| c.clone())),
                    ),
                ];
                // E905: the domain first, then the values it leaves out.
                let mut domain: Vec<String> =
                    e.get("color.domain").map(texts_of).unwrap_or_default();
                if !domain.is_empty() {
                    for t in &p.all[&l.data] {
                        let at = t.col(c, "color.field")?;
                        for r in 0..t.rows.len() {
                            let v = t.get(r, at).label();
                            if !domain.contains(&v) {
                                domain.push(v);
                            }
                        }
                    }
                    color.push((
                        "scale".into(),
                        Json::Obj(vec![(
                            "domain".into(),
                            Json::Arr(domain.iter().map(|v| s(v)).collect()),
                        )]),
                    ));
                }
                enc.push(("color".into(), Json::Obj(color)));
            }
            None if p.layers.len() > 1 => enc.push((
                "color".into(),
                Json::Obj(vec![(
                    "datum".into(),
                    s(&l.label.clone().unwrap_or_else(|| l.name.clone())),
                )]),
            )),
            None => {}
        }
        let mut mark = vec![(
            "type".to_string(),
            s(match l.mark {
                Mark::Point => "circle",
                m => m.name(),
            }),
        )];
        match l.mark {
            Mark::Line => mark.push(("strokeWidth".into(), Json::Num(d.n("line.width")))),
            Mark::Point => mark.push(("size".into(), Json::Num((d.n("point.size") * 2.0).powi(2)))),
            Mark::Area => mark.push(("opacity".into(), Json::Num(0.25))),
            _ => {}
        }
        layers.push(Json::Obj(vec![
            (
                "data".into(),
                Json::Obj(vec![("values".into(), Json::Arr(values))]),
            ),
            ("mark".into(), Json::Obj(mark)),
            ("encoding".into(), Json::Obj(enc)),
        ]));
    }
    let axis_cfg = Json::Obj(vec![
        ("labelColor".into(), s(&d.s("color.muted"))),
        ("titleColor".into(), s(&d.s("color.text"))),
        ("gridColor".into(), s(&d.s("color.grid"))),
        ("domainColor".into(), s(&d.s("color.axis"))),
        ("tickColor".into(), s(&d.s("color.axis"))),
        ("grid".into(), Json::Bool(d.grid())),
        ("labelFontSize".into(), Json::Num(d.n("font.size"))),
        ("titleFontSize".into(), Json::Num(d.n("font.size"))),
    ]);
    let config = Json::Obj(vec![
        ("background".into(), s(&d.s("color.background"))),
        ("font".into(), s(&d.s("font.family"))),
        ("padding".into(), Json::Num(d.n("space.pad"))),
        (
            "range".into(),
            Json::Obj(vec![(
                "category".into(),
                Json::Arr(d.palette().iter().map(|c| s(c)).collect()),
            )]),
        ),
        ("axis".into(), axis_cfg),
        (
            "legend".into(),
            Json::Obj(vec![
                ("labelColor".into(), s(&d.s("color.text"))),
                ("titleColor".into(), s(&d.s("color.muted"))),
            ]),
        ),
        (
            "title".into(),
            Json::Obj(vec![
                ("color".into(), s(&d.s("color.text"))),
                ("fontSize".into(), Json::Num(d.n("font.title"))),
            ]),
        ),
    ]);
    let mut top = vec![
        (
            "$schema".to_string(),
            s("https://vega.github.io/schema/vega-lite/v6.json"),
        ),
        ("width".into(), Json::Num(p.width)),
        ("height".into(), Json::Num(p.height)),
    ];
    if !p.title.is_empty() {
        top.push(("title".into(), s(&p.title)));
    }
    if layers.len() == 1 {
        let Json::Obj(fields) = layers.pop().unwrap() else {
            unreachable!()
        };
        top.extend(fields);
    } else {
        top.push(("layer".into(), Json::Arr(layers)));
    }
    top.push(("config".into(), config));
    Ok(Json::Obj(top).encode())
}

/// The spec's text with `set` written in: the canonical layout (one dotted
/// key a line), so comments are not kept.
pub fn with_values(text: &str, set: &[(String, String)]) -> Result<String, String> {
    let mut spec = Spec::parse(text).map_err(|e| e.to_string())?;
    if spec.kind != SpecKind::View {
        return Err(format!("this is a {}, not a View", spec.kind.name()));
    }
    check(VIEW_KEYS, "View", &spec)?;
    overrides(&mut spec, set)?;
    Ok(spec.text())
}

/// Whether a file is data a new view can start from (E604).
pub fn is_data(path: &str) -> bool {
    loader_of(path).is_some()
}

fn loader_of(path: &str) -> Option<&'static str> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "csv" => Some("csv"),
        "tsv" | "tab" => Some("tsv"),
        "jsonl" | "ndjson" => Some("jsonl"),
        _ => None,
    }
}

/// Distinct text values a column may have and still name the series.
const STARTER_SERIES: usize = 12;

/// E604: a first View over one data file, for the page that starts a new
/// view from it. The first column goes across and the last numeric column
/// goes up (measures tend to follow what they are measured by): a line when
/// the first column is numeric (one per value of a text column with at most
/// 12 values), bars otherwise (summed when a value across repeats). With no
/// numeric column it is a table. The text is the spec's canonical text,
/// read back and checked as any view is; nothing is saved.
pub fn starter(name: &str, data: &str, bytes: &[u8]) -> Result<String, String> {
    let Some(loader) = loader_of(data) else {
        return Err(format!(
            "{data}: a new view starts from a .csv, .tsv or .jsonl file"
        ));
    };
    let text = std::str::from_utf8(bytes).map_err(|_| format!("{data} is not text"))?;
    let t = match loader {
        "csv" => delimited(text, ',', true, true)?,
        "tsv" => delimited(text, '\t', false, true)?,
        _ => jsonl(text)?,
    };
    if t.columns.is_empty() || t.rows.is_empty() {
        return Err(format!("{data} has no rows to draw"));
    }
    // Each column: numeric (a number in some row, text in none), and its
    // distinct text values (counted up to one past the series limit).
    let kinds: Vec<(bool, usize)> = (0..t.columns.len())
        .map(|c| {
            let (mut num, mut text) = (false, false);
            let mut seen = BTreeSet::new();
            for r in 0..t.rows.len() {
                match t.get(r, c) {
                    Cell::Num(_) => num = true,
                    Cell::Text(v) => {
                        text = true;
                        if seen.len() <= STARTER_SERIES {
                            seen.insert(v.as_str());
                        }
                    }
                    Cell::Empty => {}
                }
            }
            (num && !text, seen.len())
        })
        .collect();
    let s = |v: &str| Value::Str(v.to_string());
    let word = |v: &str| Value::Word(v.to_string());
    // E609: a file another project shares is named as the share's source.
    let loc = match data
        .strip_prefix("share:")
        .map(|r| r.splitn(3, '/').collect::<Vec<_>>())
    {
        Some(parts) if parts.len() == 3 => Loc::Share {
            alias: parts[0].to_string(),
            share: parts[1].to_string(),
            path: parts[2].to_string(),
        },
        _ => Loc::Path {
            path: data.to_string(),
            rev: None,
        },
    };
    let from = Value::Ref(Ref {
        kind: RefKind::File,
        loc,
    });
    let mut e = BTreeMap::new();
    e.insert("source.data.from".to_string(), from.clone());
    e.insert("source.data.as".to_string(), word(loader));
    let x = &t.columns[0];
    match (1..t.columns.len()).rev().find(|&c| kinds[c].0) {
        None => {
            let file = data.rsplit('/').next().unwrap_or(data);
            e.insert("title".into(), s(file));
            e.insert("mark".into(), word("table"));
        }
        Some(yc) => {
            let y = &t.columns[yc];
            e.insert("title".into(), s(&format!("{y} by {x}")));
            e.insert("x.field".into(), s(x));
            e.insert("y.field".into(), s(y));
            if kinds[0].0 {
                e.insert("mark".into(), word("line"));
                if let Some(c) = (1..t.columns.len())
                    .find(|&c| !kinds[c].0 && (2..=STARTER_SERIES).contains(&kinds[c].1))
                {
                    e.insert("color.field".into(), s(&t.columns[c]));
                }
            } else {
                e.insert("mark".into(), word("bar"));
                let across: BTreeSet<String> =
                    (0..t.rows.len()).map(|r| t.get(r, 0).label()).collect();
                if across.len() < t.rows.len() {
                    e.insert("y.aggregate".into(), word("sum"));
                }
            }
        }
    }
    let spec = Spec {
        kind: SpecKind::View,
        meta: Meta {
            name: Some(name.to_string()),
            ..Meta::default()
        },
        uses: Vec::new(),
        entries: e,
    };
    let out = spec.text();
    let back = Spec::parse(&out).map_err(|e| format!("{data}: {e}"))?;
    if back.entries.get("source.data.from") != Some(&from) {
        return Err(format!(
            "{data}: a spec cannot name this file as it is; rename it without \": \" or \" #\""
        ));
    }
    for f in ["x.field", "y.field", "color.field"] {
        if spec.entries.get(f).and_then(text_of) != back.entries.get(f).and_then(text_of) {
            return Err(format!(
                "{data}: the column named in {f} does not read back"
            ));
        }
    }
    check(VIEW_KEYS, "View", &back)?;
    Ok(out)
}

/// The keys of each kind, for the page's help.
pub fn keys_help() -> String {
    let mut out = String::new();
    for (kind, table) in [("View", VIEW_KEYS), ("Output", OUTPUT_KEYS)] {
        writeln!(out, "{kind}:").unwrap();
        for (k, _, doc) in table {
            writeln!(out, "  {k}: {doc}").unwrap();
        }
    }
    writeln!(out, "Design (and a View's style.<token>):").unwrap();
    for (k, _, d) in TOKENS {
        writeln!(out, "  {k}: default {d}").unwrap();
    }
    writeln!(
        out,
        "  css.from: a CSS file; css.<token>: \"--property\" takes the token from it"
    )
    .unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::Op;

    fn live(name: &str, files: &[(&str, &str)]) -> Live {
        let dir = std::env::temp_dir().join(format!("ikam-viewspec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.index_all(false).unwrap();
        put(&mut l, files);
        l
    }

    fn put(l: &mut Live, files: &[(&str, &str)]) {
        l.apply(
            files
                .iter()
                .map(|(p, b)| Op::Put(p.to_string(), b.as_bytes().to_vec()))
                .collect(),
        )
        .unwrap();
    }

    const CURVES: &str = "step\tsample\tdeflection\tload\n\
        1\ta\t0\t0\n2\ta\t1.5\t120\n3\ta\t3\t260\n4\ta\t4.5\t300\n\
        1\tb\t0\t0\n2\tb\t1.2\t150\n3\tb\t2.8\t310\n4\tb\t4.1\t390\n";

    const VIEW: &str = "apiVersion: ikam/v1\nkind: View\nmetadata:\n  name: curves\nspec:\n  \
        title: Load against deflection\n  source:\n    run:\n      from: file:data/curves.tsv\n  \
        mark: line\n  x: {field: deflection}\n  y: {field: load, title: Load (N)}\n  color: {field: sample}\n";

    fn count(s: &str, pat: &str) -> usize {
        s.matches(pat).count()
    }

    /// Points in each line path, in order.
    fn points(svg: &str) -> Vec<usize> {
        svg.split("<path d=\"")
            .skip(1)
            .filter(|p| p.contains("stroke-linejoin"))
            .map(|p| p[..p.find('"').unwrap()].matches(['M', 'L']).count())
            .collect()
    }

    /// E604: a first view from a data file's columns, drawn as it is.
    #[test]
    fn starts_a_view_from_a_data_file() {
        let odd = "\"2024\",true,\"a: b\",\"x #y\",na\u{ef}ve,\"say \"\"hi\"\"\"\nq,1,2,3,4,5\nr,2,3,4,5,6\n";
        let mut l = live(
            "starter",
            &[
                ("data/curves.tsv", CURVES),
                (
                    "data/sales.csv",
                    "region,units\nnorth,3\nsouth,4\nnorth,5\n",
                ),
                ("data/names.csv", "name,team\nada,x\nbo,y\n"),
                ("data/odd.csv", odd),
                (
                    "data/runs.jsonl",
                    "{\"t\":1,\"loss\":0.9}\n{\"t\":2,\"loss\":0.5}\n",
                ),
            ],
        );
        let start = |l: &mut Live, data: &str| {
            let id = match l.stat(data).unwrap() {
                Some((Kind::File, id)) => id,
                _ => panic!("{data}"),
            };
            let bytes = l.read(&id).unwrap().to_vec();
            let text = starter("v", data, &bytes).unwrap();
            let d = draw(l, &text, &[], None).unwrap_or_else(|e| panic!("{data}: {e}\n{text}"));
            (text, d)
        };
        let (text, d) = start(&mut l, "data/curves.tsv");
        let e = Spec::parse(&text).unwrap().entries;
        assert_eq!(e["mark"], Value::Word("line".into()), "{text}");
        assert_eq!(text_of(&e["x.field"]).unwrap(), "step");
        assert_eq!(text_of(&e["y.field"]).unwrap(), "load");
        assert_eq!(text_of(&e["color.field"]).unwrap(), "sample");
        assert_eq!(points(&d.svg), vec![4, 4]);
        let (text, d) = start(&mut l, "data/sales.csv");
        assert!(
            text.contains("mark: bar") && text.contains("aggregate: sum"),
            "{text}"
        );
        assert!(d.svg.contains(">units by region<"), "{}", d.svg);
        let (text, _) = start(&mut l, "data/names.csv");
        assert!(
            text.contains("mark: table") && !text.contains("field"),
            "{text}"
        );
        let (text, _) = start(&mut l, "data/runs.jsonl");
        assert!(
            text.contains("mark: line") && text.contains("as: jsonl"),
            "{text}"
        );
        // Column names that look like numbers, words, keys or comments.
        let (text, _) = start(&mut l, "data/odd.csv");
        let e = Spec::parse(&text).unwrap().entries;
        assert_eq!(text_of(&e["x.field"]).unwrap(), "2024", "{text}");
        assert_eq!(text_of(&e["y.field"]).unwrap(), "say \"hi\"", "{text}");
        assert_eq!(e["mark"], Value::Word("bar".into()));
        // What it does not start from.
        let no = |data: &str, b: &[u8]| starter("v", data, b).err().unwrap();
        assert!(no("data/a.txt", b"a,b\n1,2\n").contains(".csv, .tsv or .jsonl"));
        assert!(no("data/a.csv", b"").contains("no rows"));
        assert!(no("data/a.csv", b"a,b\n").contains("no rows"));
        assert!(no("data/a.csv", &[0xff, 0xfe]).contains("not text"));
        assert!(no("data/a: b.csv", b"a,b\n1,2\n").contains("rename"));
    }

    #[test]
    fn draws_a_line_per_series_the_same_every_time() {
        let mut l = live("line", &[("data/curves.tsv", CURVES)]);
        let a = draw(&mut l, VIEW, &[], None).unwrap();
        let b = draw(&mut l, VIEW, &[], None).unwrap();
        assert_eq!(a.svg, b.svg);
        assert_eq!(a.key, b.key);
        assert!(
            a.svg
                .starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\"")
        );
        assert_eq!(count(&a.svg, "stroke-linejoin"), 2, "{}", a.svg);
        assert!(a.svg.contains(">Load against deflection<"));
        assert!(a.svg.contains(">Load (N)<"));
        // The default palette's first two colors, one per sample.
        assert!(a.svg.contains("stroke=\"#2f6fdd\"") && a.svg.contains("stroke=\"#d1495b\""));
        // Changed data, another key.
        put(
            &mut l,
            &[("data/curves.tsv", &CURVES.replace("390", "400"))],
        );
        assert_ne!(draw(&mut l, VIEW, &[], None).unwrap().key, a.key);
    }

    #[test]
    fn designs_set_tokens_from_yaml_and_css() {
        let design = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: lab\nspec:\n  \
            css.from: file:designs/tokens.css\n  css.color.background: \"--surface\"\n  \
            css.palette: [\"--chart-1\", \"--chart-2\"]\n  font.size: 13\n";
        let css = ":root {\n  --surface: #fafaf7;\n  --brand: #0b6e4f;\n  --chart-1: var(--brand);\n  --chart-2: #c2410c;\n}\n\
            .dark { --surface: #111111; }\n";
        let view = VIEW.replace(
            "  mark: line",
            "  design: file:designs/lab.yaml\n  style.line.width: 3\n  mark: line",
        );
        let mut l = live(
            "design",
            &[
                ("data/curves.tsv", CURVES),
                ("designs/lab.yaml", design),
                ("designs/tokens.css", css),
            ],
        );
        let d = draw(&mut l, &view, &[], None).unwrap();
        assert!(
            d.svg.contains("fill=\"#fafaf7\""),
            "the first --surface wins: {}",
            d.svg
        );
        assert!(d.svg.contains("stroke=\"#0b6e4f\"") && d.svg.contains("stroke=\"#c2410c\""));
        assert!(d.svg.contains("font-size=\"13\"") && d.svg.contains("stroke-width=\"3\""));
        // A token that could leave its attribute is refused.
        let bad = design.replace("font.size: 13", "color.text: \"red\\\" onload=\\\"x\"");
        put(&mut l, &[("designs/lab.yaml", &bad)]);
        let e = draw(&mut l, &view, &[], None).unwrap_err();
        assert!(e.contains("is not a color"), "{e}");
    }

    #[test]
    fn knobs_set_numeric_keys() {
        let view = format!(
            "{VIEW}  knob:\n    top: {{key: y.max, min: 100, max: 1000, step: 50, label: Load axis top}}\n"
        );
        let mut l = live("knob", &[("data/curves.tsv", CURVES)]);
        let d = draw(&mut l, &view, &[], None).unwrap();
        assert_eq!(d.knobs.len(), 1);
        assert_eq!(
            (d.knobs[0].key.as_str(), d.knobs[0].value, d.knobs[0].set),
            ("y.max", 550.0, false)
        );
        let set = vec![("y.max".to_string(), "1000".to_string())];
        let up = draw(&mut l, &view, &set, None).unwrap();
        assert!(up.svg.contains(">1000<") && !d.svg.contains(">1000<"));
        assert_ne!(up.key, d.key);
        let written = with_values(&view, &set).unwrap();
        assert!(written.contains("y.max: 1000"), "{written}");
        assert!(
            draw(&mut l, &view, &[("nope".into(), "1".into())], None)
                .unwrap_err()
                .contains("not a View key")
        );
        let bad = view.replace("key: y.max", "key: title");
        assert!(
            draw(&mut l, &bad, &[], None)
                .unwrap_err()
                .contains("not a numeric View key")
        );
    }

    #[test]
    fn replays_by_field_with_the_axes_kept_still() {
        let view = format!("{VIEW}  replay: {{field: step}}\n");
        let mut l = live("replay", &[("data/curves.tsv", CURVES)]);
        let last = draw(&mut l, &view, &[], None).unwrap();
        assert_eq!(last.frames, vec!["step 1", "step 2", "step 3", "step 4"]);
        assert_eq!(last.frame, 3);
        let first = draw(&mut l, &view, &[], Some(1)).unwrap();
        // Two points per sample up to step 2, four at the end; the axes stay.
        assert_eq!(points(&first.svg), vec![2, 2]);
        assert_eq!(points(&last.svg), vec![4, 4]);
        let ticks = |s: &str| s.matches("text-anchor=\"end\"").count();
        assert_eq!(ticks(&first.svg), ticks(&last.svg));
        assert!(
            first.svg.contains(">400<"),
            "the axis reaches the last frame's top"
        );
        // `at` draws the frame's rows alone.
        let at = format!("{VIEW}  replay: {{field: step, mode: at}}\n")
            .replace("mark: line", "mark: point");
        let one = draw(&mut l, &at, &[], Some(2)).unwrap();
        assert_eq!(count(&one.svg, "<circle"), 2);
        let bad = format!("{VIEW}  replay: {{field: step}}\n  mark.x: 1\n");
        assert!(
            draw(&mut l, &bad, &[], None)
                .unwrap_err()
                .contains("not a View key")
        );
    }

    /// E890: a shape (a circle traced by angle, so x goes back) is joined in
    /// its order field's order, and with an equal aspect a unit across is as
    /// many pixels as a unit up.
    #[test]
    fn draws_a_shape_in_order_and_to_scale() {
        let mut rows = String::from("s\tx\ty\n");
        for k in 0..=12 {
            let a = k as f64 * std::f64::consts::PI / 6.0;
            rows += &format!("{k}\t{}\t{}\n", a.cos(), a.sin());
        }
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    ring:\n      \
            from: file:data/ring.tsv\n  mark: line\n  x: {field: x}\n  y: {field: y}\n  \
            order: {field: s}\n  aspect: equal\n";
        let mut l = live("shape", &[("data/ring.tsv", &rows)]);
        let d = draw(&mut l, view, &[], None).unwrap();
        let path = d.svg.split("<path d=\"").nth(1).unwrap();
        let xy: Vec<(f64, f64)> = path[..path.find('"').unwrap()]
            .split(['M', 'L'])
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (a, b) = p.split_once(',').unwrap();
                (a.parse().unwrap(), b.parse().unwrap())
            })
            .collect();
        assert_eq!(xy.len(), 13);
        let (xs, ys): (Vec<f64>, Vec<f64>) = xy.iter().cloned().unzip();
        let span = |v: &[f64]| {
            v.iter().cloned().fold(f64::MIN, f64::max) - v.iter().cloned().fold(f64::MAX, f64::min)
        };
        // It starts at angle 0, the rightmost point, and closes on itself.
        assert_eq!(xs[0], xs.iter().cloned().fold(f64::MIN, f64::max));
        assert!((xs[0] - xs[12]).abs() < 0.02 && (ys[0] - ys[12]).abs() < 0.02);
        assert!((span(&xs) - span(&ys)).abs() < 0.1, "{xy:?}");
        // Free, the default, stretches it to the plot; without an order the
        // points are joined left to right.
        let free = draw(&mut l, &view.replace("  aspect: equal\n", ""), &[], None).unwrap();
        assert_ne!(free.svg, d.svg);
        let sorted = draw(
            &mut l,
            &view.replace("  order: {field: s}\n", ""),
            &[],
            None,
        )
        .unwrap();
        let p = sorted.svg.split("<path d=\"").nth(1).unwrap();
        let first: f64 = p[1..p.find(',').unwrap()].parse().unwrap();
        assert_eq!(first, xs.iter().cloned().fold(f64::MAX, f64::min));
        let vl = vega_lite(&mut l, view, &[], None).unwrap();
        assert!(vl.contains("\"order\":{\"field\":\"s\""), "{vl}");
    }

    #[test]
    fn replays_a_files_commits() {
        let view = format!("{VIEW}  replay: {{over: versions}}\n");
        let mut l = live(
            "versions",
            &[(
                "data/curves.tsv",
                &CURVES[..CURVES.find("\n1\tb").unwrap() + 1],
            )],
        );
        l.flush_with(true, Some("sample a")).unwrap();
        put(&mut l, &[("data/curves.tsv", CURVES)]);
        l.flush_with(true, Some("sample b")).unwrap();
        let d = draw(&mut l, &view, &[], None).unwrap();
        assert_eq!(d.frames.len(), 2, "{:?}", d.frames);
        assert!(d.frames[0].ends_with("sample a") && d.frames[1].ends_with("sample b"));
        assert_eq!(count(&d.svg, "stroke-linejoin"), 2);
        let old = draw(&mut l, &view, &[], Some(0)).unwrap();
        assert_eq!(count(&old.svg, "stroke-linejoin"), 1);
        // Both samples stay in the legend, so colors do not move between frames.
        assert!(old.svg.contains(">b<"));
        put(
            &mut l,
            &[("data/curves.tsv", &CURVES.replace("390", "395"))],
        );
        let now = draw(&mut l, &view, &[], None).unwrap();
        assert_eq!(now.frames.last().unwrap(), "now (not committed)");
    }

    #[test]
    fn a_main_layer_goes_by_its_label_or_y_title_in_a_legend() {
        let tsv = "s\tv\tlim\n0\t1\t3\n1\t2\t3\n";
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    t:\n      from: file:t.tsv\n  \
            mark: line\n  x: {field: s}\n  y: {field: v, title: inner face (%)}\n  layer:\n    \
            limit:\n      mark: line\n      y: {field: lim}\n      label: crushing limit\n";
        let mut l = live("legend", &[("t.tsv", tsv)]);
        // The y title is the axis title; a second one is the legend's.
        let titles = |svg: &str| count(svg, ">inner face (%)<");
        let d = draw(&mut l, view, &[], None).unwrap();
        assert_eq!(titles(&d.svg), 2, "{}", d.svg);
        assert!(d.svg.contains(">crushing limit<") && !d.svg.contains(">main<"));
        let named = view.replace("  mark: line\n  x:", "  label: strip\n  mark: line\n  x:");
        let named = draw(&mut l, &named, &[], None).unwrap();
        assert!(named.svg.contains(">strip<"), "{}", named.svg);
        assert_eq!(titles(&named.svg), 1);
        // Alone, the main layer has no legend, as before.
        let alone = view.split("  layer:").next().unwrap().to_string();
        assert_eq!(titles(&draw(&mut l, &alone, &[], None).unwrap().svg), 1);
    }

    #[test]
    fn a_scheme_draws_light_dark_or_both() {
        // E904: light (the default) as before; dark with the dark.* tokens;
        // auto with both, by role, the page or the system choosing.
        let tsv = "s\tv\tpart\n0\t1\ta\n1\t2\ta\n0\t2\tb\n1\t3\tb\n";
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    t:\n      from: file:t.tsv\n  \
            mark: line\n  x: {field: s}\n  y: {field: v}\n  color: {field: part}\n";
        let mut l = live("scheme", &[("t.tsv", tsv)]);
        let set = |v: &str| [("style.scheme".to_string(), v.to_string())];
        let light = draw(&mut l, view, &[], None).unwrap().svg;
        assert!(light.contains("fill=\"#ffffff\"") && light.contains("stroke=\"#2f6fdd\""));
        assert!(!light.contains("<style>") && !light.contains("class="));
        let said = draw(&mut l, view, &set("light"), None).unwrap().svg;
        assert!(said.contains("stroke=\"#2f6fdd\"") && !said.contains("class="));
        let dark = draw(&mut l, view, &set("dark"), None).unwrap().svg;
        assert!(dark.contains("fill=\"#1d1d1b\"") && dark.contains("stroke=\"#6ea1f5\""));
        assert!(dark.contains("fill=\"#ecebe7\"") && !dark.contains("#2f6fdd"));
        let auto = draw(&mut l, view, &set("auto"), None).unwrap().svg;
        // Light as written, so a reader without CSS still sees it.
        assert!(auto.contains("fill=\"#ffffff\" class=\"ib\""), "{auto}");
        assert!(auto.contains("stroke=\"#2f6fdd\" class=\"s0\""));
        assert!(auto.contains("fill=\"#d1495b\" class=\"f1\""));
        let id = &auto[auto.find(" id=\"").unwrap() + 5..][..12];
        assert!(auto.contains(&format!("#{id} .it{{fill:var(--ikv-t,#1f2328)}}")));
        assert!(auto.contains(&format!(
            "@media (prefers-color-scheme:dark){{:root:not([data-theme=light]) #{id},#{id}:root{{--ikv-b:#1d1d1b;"
        )));
        assert!(auto.contains(&format!(":root[data-theme=dark] #{id}{{--ikv-b:#1d1d1b;")));
        assert!(auto.contains("--ikv-1:#f07a89;"));
        // A design or the view gives the dark colors, checked as colors are.
        let mine = view.replace(
            "  mark:",
            "  style.dark.palette: [\"#ffaa00\", \"#00aaff\"]\n  mark:",
        );
        let d = draw(&mut l, &mine, &set("dark"), None).unwrap().svg;
        assert!(d.contains("stroke=\"#ffaa00\"") && d.contains("stroke=\"#00aaff\""));
        let bad = view.replace(
            "  mark:",
            "  style.dark.color.text: \"red\\\" onload=\\\"x\"\n  mark:",
        );
        let e = draw(&mut l, &bad, &[], None).unwrap_err();
        assert!(e.contains("dark.color.text"), "{e}");
        assert!(draw(&mut l, view, &set("dusk"), None).is_err());
    }

    #[test]
    fn a_color_domain_keeps_each_values_color_on_every_drawing() {
        // E905: a part has its color whichever parts a drawing shows.
        fn drawn(l: &mut Live, file: &str, domain: &str) -> String {
            let view = format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    t:\n      from: file:{file}\n  \
                 mark: line\n  x: {{field: s}}\n  y: {{field: v}}\n  color: {{field: part{domain}}}\n"
            );
            draw(l, &view, &[], None).unwrap().svg
        }
        // The legend swatch drawn before a part's name.
        fn swatch(svg: &str, part: &str) -> String {
            let at = svg.find(&format!(">{part}</text>")).unwrap();
            let r = svg[..at].rfind("<rect").unwrap();
            let f = r + svg[r..].find("fill=\"").unwrap() + 6;
            svg[f..f + 7].to_string()
        }
        let one = "s\tv\tpart\n0\t1\theld\n1\t2\theld\n0\t2\tstrip\n1\t3\tstrip\n";
        let two = "s\tv\tpart\n0\t2\tstrip\n1\t3\tstrip\n0\t1\tform\n1\t1\tform\n";
        let mut l = live("domain", &[("one.tsv", one), ("two.tsv", two)]);
        // Without one, colors go by order of appearance, and move.
        let (a, b) = (drawn(&mut l, "one.tsv", ""), drawn(&mut l, "two.tsv", ""));
        assert_ne!(swatch(&a, "strip"), swatch(&b, "strip"));
        let dom = ", domain: [strip, held, form]";
        let (a, b) = (drawn(&mut l, "one.tsv", dom), drawn(&mut l, "two.tsv", dom));
        assert_eq!(swatch(&a, "strip"), "#2f6fdd");
        assert_eq!(swatch(&b, "strip"), "#2f6fdd");
        assert_eq!(swatch(&a, "held"), "#d1495b");
        assert_eq!(swatch(&b, "form"), "#2a9d8f");
        // The legend follows the domain.
        assert!(a.find(">strip<").unwrap() < a.find(">held<").unwrap());
        // Values it leaves out come after it, in order.
        let c = drawn(&mut l, "one.tsv", ", domain: [form]");
        assert_eq!(swatch(&c, "held"), "#d1495b");
        assert_eq!(swatch(&c, "strip"), "#2a9d8f");
        // A layer without a color field goes by its legend name.
        let layered = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    t:\n      from: file:one.tsv\n    \
             f:\n      from: file:two.tsv\n  data: t\n  mark: line\n  x: {field: s}\n  y: {field: v}\n  \
             color: {field: part, domain: [strip, held, \"the form\"]}\n  layer:\n    f:\n      data: f\n      \
             mark: line\n      x: {field: s}\n      y: {field: v}\n      label: the form\n";
        let g = draw(&mut l, layered, &[], None).unwrap().svg;
        assert_eq!(swatch(&g, "the form"), "#2a9d8f", "{g}");
        assert_eq!(swatch(&g, "strip"), "#2f6fdd");
        // Vega-Lite gets the same order.
        let view = format!(
            "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    t:\n      from: file:one.tsv\n  \
             mark: line\n  x: {{field: s}}\n  y: {{field: v}}\n  color: {{field: part{dom}}}\n"
        );
        let vl = vega_lite(&mut l, &view, &[], None).unwrap();
        assert!(
            vl.contains("\"scale\":{\"domain\":[\"strip\",\"held\",\"form\"]}"),
            "{vl}"
        );
    }

    #[test]
    fn bars_aggregate_and_tables_list() {
        let csv = "phase,kind,energy\nwarm,\"heat, dry\",3\nwarm,cool,1\nrun,heat,5\nrun,heat,2\n";
        let bar = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    e:\n      from: file:e.csv\n  \
            mark: bar\n  x: {field: phase}\n  y: {field: energy, aggregate: sum}\n";
        let mut l = live("bars", &[("e.csv", csv)]);
        let d = draw(&mut l, bar, &[], None).unwrap();
        assert_eq!(
            count(&d.svg, "<rect x="),
            2 + 1,
            "two bars and the clip: {}",
            d.svg
        );
        assert!(d.svg.contains(">warm<") && d.svg.contains(">run<"));
        let table = "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Energy\n  source:\n    e:\n      from: file:e.csv\n  \
            mark: table\n  table: {columns: [kind, energy], rows: 2}\n";
        let t = draw(&mut l, table, &[], None).unwrap();
        assert!(
            t.svg.contains(">heat, dry<") && t.svg.contains("2 more rows"),
            "{}",
            t.svg
        );
        assert!(!t.svg.contains(">warm<"));
    }

    #[test]
    fn outputs_are_drawn_through_their_projections() {
        let log1 = "{\"step\":1,\"sensor\":\"s1\",\"phase\":\"warm\",\"energy\":2}\n\
            {\"step\":1,\"sensor\":\"s2\",\"phase\":\"warm\",\"energy\":3}\n";
        let log2 = "{\"step\":2,\"sensor\":\"s1\",\"phase\":\"run\",\"energy\":5}\n\
            {\"step\":3,\"sensor\":\"s1\",\"phase\":\"run\",\"energy\":7}\n";
        let output = "apiVersion: ikam/v1\nkind: Output\nmetadata:\n  name: run7\nspec:\n  \
            log: corpus:out/run7/log\n  projection:\n    totals:\n      as: group\n      by: phase\n      sum: [energy]\n    \
            latest:\n      as: latest\n      by: sensor\n      fields: [sensor, step, energy]\n";
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    r:\n      from: file:out/run7/output.yaml\n      \
            projection: totals\n  mark: bar\n  x: {field: phase}\n  y: {field: sum_energy}\n";
        let mut l = live(
            "output",
            &[
                ("out/run7/log/0001.jsonl", log1),
                ("out/run7/log/0002.jsonl", log2),
                ("out/run7/output.yaml", output),
            ],
        );
        let d = draw(&mut l, view, &[], None).unwrap();
        assert!(d.svg.contains(">warm<") && d.svg.contains(">run<"));
        let latest = view
            .replace("projection: totals", "projection: latest")
            .replace("mark: bar", "mark: table")
            .replace("  x: {field: phase}\n  y: {field: sum_energy}\n", "");
        let t = draw(&mut l, &latest, &[], None).unwrap();
        // s1's last record is step 3; s2's is step 1.
        assert!(t.svg.contains(">7<") && !t.svg.contains(">5<"), "{}", t.svg);
        // Another segment appended: the projection moves, the key too.
        put(
            &mut l,
            &[(
                "out/run7/log/0003.jsonl",
                "{\"step\":4,\"sensor\":\"s2\",\"phase\":\"run\",\"energy\":1}\n",
            )],
        );
        let after = draw(&mut l, view, &[], None).unwrap();
        assert_ne!(after.key, d.key);
        let missing = view.replace("projection: totals", "projection: nope");
        assert!(
            draw(&mut l, &missing, &[], None)
                .unwrap_err()
                .contains("no projection nope")
        );
    }

    #[test]
    fn a_stream_folds_new_segments_and_agrees_with_a_batch() {
        let seg = |i: usize| {
            (0..50)
                .map(|j| {
                    format!(
                        "{{\"t\":{},\"unit\":\"u{}\",\"phase\":\"p{}\",\"v\":{}.{}}}\n",
                        i * 50 + j,
                        j % 7,
                        (i + j) % 3,
                        j,
                        i
                    )
                })
                .collect::<String>()
        };
        let output = |flow: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: Output\nspec:\n  log: corpus:out/log\n  dataflow: {flow}\n  \
                projection:\n    by_phase: {{as: group, by: phase, sum: [v], mean: [v]}}\n"
            )
        };
        let view = |path: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    r:\n      from: file:{path}\n  \
                mark: table\n"
            )
        };
        let mut l = live(
            "flow",
            &[
                ("out/log/0001.jsonl", &seg(1)),
                ("out/log/0002.jsonl", &seg(2)),
                ("out/stream.yaml", &output("stream")),
                ("out/batch.yaml", &output("batch")),
            ],
        );
        let s = draw(&mut l, &view("out/stream.yaml"), &[], None).unwrap();
        assert_eq!(s.flows, vec![("r".into(), "stream".into(), 2, 2)]);
        let again = draw(&mut l, &view("out/stream.yaml"), &[], None).unwrap();
        assert_eq!(again.flows[0].2, 0, "nothing new: nothing folded");
        assert_eq!(again.svg, s.svg);
        put(&mut l, &[("out/log/0003.jsonl", &seg(3))]);
        let s3 = draw(&mut l, &view("out/stream.yaml"), &[], None).unwrap();
        assert_eq!(s3.flows[0].2, 1, "one new segment: one folded");
        let b3 = draw(&mut l, &view("out/batch.yaml"), &[], None).unwrap();
        assert_eq!(b3.flows[0], ("r".into(), "batch".into(), 3, 3));
        // The same table either way (the svg differs only in its clip id).
        let rows = |svg: &str| {
            svg.split("<text")
                .skip(1)
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&s3.svg), rows(&b3.svg));
        assert_ne!(rows(&s3.svg), rows(&s.svg));
    }

    /// E560's dataflow measure: a log of 200 segments of 1,000 records,
    /// one appended, read through a group projection by stream and by
    /// batch. `cargo test --release --bin ikam dataflow_bench -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore]
    fn dataflow_bench() {
        let seg = |i: usize| {
            (0..1000)
                .map(|j| {
                    format!(
                        "{{\"t\":{},\"unit\":\"u{}\",\"v\":{}.5}}\n",
                        i * 1000 + j,
                        j % 97,
                        j
                    )
                })
                .collect::<String>()
        };
        let mut files: Vec<(String, String)> = (0..200)
            .map(|i| (format!("out/log/{i:05}.jsonl"), seg(i)))
            .collect();
        for flow in ["stream", "batch"] {
            files.push((
                format!("out/{flow}.yaml"),
                format!(
                    "apiVersion: ikam/v1\nkind: Output\nspec:\n  log: corpus:out/log\n  dataflow: {flow}\n  \
                    projection:\n    units: {{as: group, by: unit, sum: [v]}}\n"
                ),
            ));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut l = live("flowbench", &refs);
        let view = |flow: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  source:\n    r:\n      from: file:out/{flow}.yaml\n  \
                mark: bar\n  x: {{field: unit}}\n  y: {{field: sum_v}}\n"
            )
        };
        let time = |l: &mut Live, flow: &str| {
            let t = std::time::Instant::now();
            let d = draw(l, &view(flow), &[], None).unwrap();
            (t.elapsed().as_secs_f64() * 1e3, d.flows[0].2, d.svg)
        };
        let (cold, n0, _) = time(&mut l, "stream");
        put(&mut l, &[("out/log/99999.jsonl", &seg(200))]);
        let (warm, n1, s) = time(&mut l, "stream");
        let (batch, n2, b) = time(&mut l, "batch");
        println!(
            "stream cold {cold:.1} ms ({n0} segments); stream +1 {warm:.1} ms ({n1}); batch {batch:.1} ms ({n2})"
        );
        // The same bars either way (the drawings differ only in their clip id).
        let bars = |svg: &str| {
            svg.split("<rect")
                .filter(|r| !r.contains("clip"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(bars(&s), bars(&b));
    }

    #[test]
    fn vega_lite_carries_the_data_and_the_design() {
        let mut l = live("vl", &[("data/curves.tsv", CURVES)]);
        let vl = vega_lite(&mut l, VIEW, &[], None).unwrap();
        let j = json::parse(&vl).unwrap();
        assert_eq!(
            j.get("mark")
                .and_then(|m| m.get("type"))
                .and_then(Json::as_str),
            Some("line")
        );
        assert_eq!(
            j.get("encoding")
                .and_then(|e| e.get("x"))
                .and_then(|x| x.get("field"))
                .and_then(Json::as_str),
            Some("deflection")
        );
        assert_eq!(
            j.get("data")
                .and_then(|d| d.get("values"))
                .map(|v| v.as_arr().len()),
            Some(8)
        );
        let cat = j
            .get("config")
            .and_then(|c| c.get("range"))
            .and_then(|r| r.get("category"))
            .unwrap();
        assert_eq!(cat.as_arr()[0].as_str(), Some("#2f6fdd"));
    }

    #[test]
    fn share_sources_read_what_a_host_gives() {
        // E603: a source may name a share; outside a host it is refused,
        // on a host it draws the bytes the host read, keyed by content.
        let mut l = live("share-src", &[]);
        let view = VIEW.replace(
            "file:data/curves.tsv",
            "file:share:lab/runs/data/curves.tsv",
        );
        let reads = |t: &str| {
            share_closure(t, |_| None, |a, s, p| Some(format!("{a}/{s}/{p}").into()))
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(reads(&view), vec!["share:lab/runs/data/curves.tsv"]);
        assert!(reads(VIEW).is_empty());
        let e = draw(&mut l, &view, &[], None).err().unwrap();
        assert!(e.contains("only on a host"), "{e}");
        let key = "share:lab/runs/data/curves.tsv".to_string();
        let refused = with_shared(BTreeMap::from([(key.clone(), None)]), || {
            draw(&mut l, &view, &[], None).err().unwrap()
        });
        assert!(refused.contains("not readable"), "{refused}");
        let a = with_shared(BTreeMap::from([(key.clone(), Some(CURVES.into()))]), || {
            draw(&mut l, &view, &[], None).unwrap()
        });
        let local = {
            put(&mut l, &[("data/curves.tsv", CURVES)]);
            draw(&mut l, VIEW, &[], None).unwrap()
        };
        assert_eq!(points(&a.svg), points(&local.svg));
        let more = CURVES.replace("390", "400");
        let b = with_shared(BTreeMap::from([(key, Some(more.into()))]), || {
            draw(&mut l, &view, &[], None).unwrap()
        });
        assert_ne!(a.key, b.key);
        // The bytes are gone after the call.
        assert!(draw(&mut l, &view, &[], None).is_err());
    }

    /// What a host would read for `view` from `l` and from a project
    /// sharing `src` as `lab/brand`.
    fn closure(
        l: &mut Live,
        view: &str,
        src: &[(&str, &str)],
    ) -> BTreeMap<String, Option<Vec<u8>>> {
        share_closure(
            view,
            |p| match l.stat(&norm(p)) {
                Ok(Some((Kind::File, id))) => l.read(&id).ok().map(|b| b.to_vec()),
                _ => None,
            },
            |a, s, p| {
                src.iter()
                    .find(|f| (a, s, p) == ("lab", "brand", f.0))
                    .map(|f| f.1.as_bytes().to_vec())
            },
        )
    }

    #[test]
    fn shared_designs_read_their_own_files_through_the_share() {
        // E605: a design read through a share names its CSS and the designs
        // it uses by path in its own project, read through the same share;
        // the drawing project's files of the same names are not read.
        let base =
            "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: base\nspec:\n  font.size: 13\n";
        let brand = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: brand\nspec:\n  \
            use: file:designs/base.yaml\n  css.from: file:designs/tokens.css\n  \
            css.palette: [\"--chart-1\", \"--chart-2\"]\n";
        let css = ":root { --chart-1: #0b6e4f; --chart-2: #c2410c; }\n";
        let src = [
            ("designs/brand.yaml", brand),
            ("designs/base.yaml", base),
            ("designs/tokens.css", css),
        ];
        let with = |d: &str| VIEW.replace("  mark: line", &format!("  design: {d}\n  mark: line"));
        let view = with("file:share:lab/brand/designs/brand.yaml");
        let mut l = live(
            "shared-design",
            &[
                ("data/curves.tsv", CURVES),
                (
                    "designs/tokens.css",
                    ":root { --chart-1: #ff00ff; --chart-2: #00ffff; }\n",
                ),
                ("designs/base.yaml", &base.replace("13", "21")),
            ],
        );
        let got = closure(&mut l, &view, &src);
        assert_eq!(
            got.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "share:lab/brand/designs/base.yaml",
                "share:lab/brand/designs/brand.yaml",
                "share:lab/brand/designs/tokens.css"
            ]
        );
        let d = with_shared(got, || draw(&mut l, &view, &[], None).unwrap());
        assert!(d.svg.contains("stroke=\"#0b6e4f\"") && d.svg.contains("font-size=\"13\""));
        assert!(!d.svg.contains("#ff00ff") && !d.svg.contains("font-size=\"21\""));
        // A file outside the share's scope is refused, not read locally.
        let scoped = &src[..2];
        let got = closure(&mut l, &view, scoped);
        let e = with_shared(got, || draw(&mut l, &view, &[], None).unwrap_err());
        assert!(e.contains("css.from") && e.contains("not readable"), "{e}");
        // A shared design names files of its own project only.
        for (from, to) in [
            ("file:designs/tokens.css", "file:share:lab/other/tokens.css"),
            ("file:designs/tokens.css", "file:designs/tokens.css@main"),
            (
                "use: file:designs/base.yaml",
                "use: template:designs/base.yaml",
            ),
        ] {
            let odd = brand.replace(from, to);
            let src = [("designs/brand.yaml", odd.as_str()), src[1], src[2]];
            let got = closure(&mut l, &view, &src);
            assert!(!got.contains_key("share:lab/other/tokens.css"));
            let e = with_shared(got, || draw(&mut l, &view, &[], None).unwrap_err());
            assert!(e.contains("file:PATH only"), "{to}: {e}");
        }
        // A design of this project may use a shared one, and overrides it.
        let mine = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: mine\nspec:\n  \
            use: file:share:lab/brand/designs/brand.yaml\n  font.size: 17\n";
        put(&mut l, &[("designs/mine.yaml", mine)]);
        let view = with("file:designs/mine.yaml");
        let got = closure(&mut l, &view, &src);
        assert_eq!(got.len(), 3);
        let d = with_shared(got, || draw(&mut l, &view, &[], None).unwrap());
        assert!(d.svg.contains("stroke=\"#0b6e4f\"") && d.svg.contains("font-size=\"17\""));
        // Rebasing leaves a design of this project as it is.
        let file = |path: &str| Ref {
            kind: RefKind::File,
            loc: Loc::Path {
                path: path.into(),
                rev: None,
            },
        };
        let (local, r) = (file("designs/mine.yaml"), file("designs/tokens.css"));
        assert_eq!(rebase(&local, &r).unwrap(), r);
    }

    #[test]
    fn designs_list_their_tokens_and_draw_drafts() {
        // E606: a design's tokens as drawn, which views use it (also
        // through another design), and its unsaved text drawn in them.
        let lab = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: lab\nspec:\n  \
            css.from: file:designs/tokens.css\n  css.palette: [\"--chart-1\", \"--chart-2\"]\n";
        let report = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: report\nspec:\n  \
            use: file:designs/lab.yaml\n  font.size: 15\n";
        let mut l = live(
            "design-page",
            &[
                ("data/curves.tsv", CURVES),
                ("designs/lab.yaml", lab),
                ("designs/report.yaml", report),
                (
                    "designs/tokens.css",
                    ":root { --chart-1: #0b6e4f; --chart-2: #c2410c; }\n",
                ),
            ],
        );
        let tokens = design_tokens(&mut l, "designs/report.yaml").unwrap();
        let get = |k: &str| tokens.iter().find(|t| t.key == k).unwrap();
        assert_eq!(get("palette").colors, ["#0b6e4f", "#c2410c"]);
        assert!(get("palette").set && get("font.size").set && get("font.size").value == "15");
        assert!(!get("grid.show").set);
        let with =
            |d: &str| VIEW.replace("  mark: line", &format!("  design: file:{d}\n  mark: line"));
        let view = with("designs/report.yaml");
        assert!(uses_design(&mut l, &view, "designs/lab.yaml"));
        assert!(uses_design(&mut l, &view, "./designs/report.yaml"));
        assert!(!uses_design(&mut l, &view, "designs/tokens.css"));
        assert!(!uses_design(&mut l, VIEW, "designs/lab.yaml"));
        // A draft of lab is drawn in the view, through report; then gone.
        let draft = lab.replace(
            "css.palette: [\"--chart-1\", \"--chart-2\"]",
            "palette: [\"#1d4ed8\", \"#c2410c\"]",
        );
        let d = with_draft("designs/lab.yaml", draft.into(), || {
            draw(&mut l, &view, &[], None).unwrap()
        });
        assert!(d.svg.contains("stroke=\"#1d4ed8\"") && !d.svg.contains("#0b6e4f"));
        let after = draw(&mut l, &view, &[], None).unwrap();
        assert!(after.svg.contains("stroke=\"#0b6e4f\"") && after.key != d.key);
        // A design that does not load says why.
        let typo = lab.replace("--chart-2", "--chart-9");
        let e = with_draft("designs/lab.yaml", typo.into(), || {
            design_tokens(&mut l, "designs/lab.yaml").err().unwrap()
        });
        assert!(e.contains("no --chart-9"), "{e}");
        assert!(
            is_design(lab.as_bytes()) && !is_design(VIEW.as_bytes()) && !is_view(lab.as_bytes())
        );
    }

    #[test]
    fn text_is_escaped_and_mistakes_name_the_key() {
        let mut l = live("esc", &[("data/curves.tsv", CURVES)]);
        let view = VIEW.replace("Load against deflection", "\"<script>x</script>\"");
        let d = draw(&mut l, &view, &[], None).unwrap();
        assert!(!d.svg.contains("<script>") && d.svg.contains("&lt;script&gt;"));
        let e = draw(
            &mut l,
            &VIEW.replace("field: load", "field: weight"),
            &[],
            None,
        )
        .unwrap_err();
        assert!(
            e.contains("no field \"weight\"") && e.contains("deflection"),
            "{e}"
        );
        let e = draw(&mut l, &VIEW.replace("mark: line", "mark: pie"), &[], None).unwrap_err();
        assert!(e.contains("pie is not one of"), "{e}");
        assert!(is_view(VIEW.as_bytes()) && !is_view(b"apiVersion: ikam/v1\nkind: Build\n"));
    }

    /// E910: a page's selections, as the view `client` on it.
    fn on_page(client: &str, query: &str) -> Selection {
        Selection {
            client: client.into(),
            clauses: clauses_from(query).unwrap(),
        }
    }

    /// Every group the drawing opens, it closes.
    fn svg_parses(svg: &str) -> bool {
        svg.starts_with("<svg")
            && svg.ends_with("</svg>")
            && count(svg, "<g ") + count(svg, "<g>") == count(svg, "</g>")
    }

    const BRUSH: &str = "  select:\n    along: {as: interval-x}\n";

    fn reading(how: &str) -> String {
        format!("{VIEW}  filter:\n    along: {{{how}}}\n")
    }

    /// E910: clauses come from `sel.SELECTION.VIEW=JSON` pairs; a newer
    /// clause of the same selection and view replaces the older.
    #[test]
    fn selection_clauses_parse_from_the_query() {
        let q = "path=a&sel.along.v%2Fa.yaml=%7B%22field%22%3A%22deflection%22%2C%22range%22%3A%5B3.5%2C1%5D%7D\
&sel.pick.v/b.yaml={\"field\":\"sample\",\"in\":[\"a\",2]}\
&sel.along.v/a.yaml={\"field\":\"deflection\",\"range\":[0,2]}&set.style.scheme=auto";
        let c = clauses_from(q).unwrap();
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(
            (c[0].selection.as_str(), c[0].client.as_str(), &c[0].pick),
            (
                "pick",
                "v/b.yaml",
                &Pick::Values(vec!["a".into(), "2".into()])
            )
        );
        assert_eq!(
            (c[1].selection.as_str(), c[1].client.as_str(), &c[1].pick),
            ("along", "v/a.yaml", &Pick::Range(0.0, 2.0))
        );
        // A range is kept low to high, and the JSON goes back as it came.
        let r = clauses_from("sel.along.v={\"field\":\"x\",\"range\":[3.5,1]}").unwrap();
        assert_eq!(r[0].pick, Pick::Range(1.0, 3.5));
        assert_eq!(
            clauses_from(&format!("sel.along.v={}", r[0].json())).unwrap(),
            r
        );
        for (bad, why) in [
            (
                "sel.along={\"field\":\"x\",\"range\":[1,2]}",
                "sel.SELECTION.VIEW",
            ),
            (
                "sel.a%20b.v={\"field\":\"x\",\"range\":[1,2]}",
                "not a selection",
            ),
            ("sel.along.v={\"field\":\"x\",\"range\":[1]}", "two numbers"),
            ("sel.along.v={\"field\":\"x\"}", "range or in"),
            ("sel.along.v={\"range\":[1,2]}", "give a field"),
            ("sel.along.v={\"field\":\"x\",\"in\":[]}", "1 to"),
            (
                "sel.along.v={\"field\":\"x\",\"in\":[null]}",
                "list of values",
            ),
            ("sel.along.v=not json", "sel.along"),
        ] {
            let e = clauses_from(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let many: Vec<String> = (0..=MAX_CLAUSES)
            .map(|i| format!("sel.along.v{i}={{\"field\":\"x\",\"range\":[1,2]}}"))
            .collect();
        assert!(
            clauses_from(&many.join("&"))
                .unwrap_err()
                .contains("more than")
        );
    }

    /// E910: a view that reads a selection is drawn with only the rows its
    /// clauses hold; the view that wrote one draws its scale and its brush;
    /// a view that names no selection is drawn as before, to the byte.
    #[test]
    fn a_brush_filters_the_views_that_read_it() {
        let mut l = live("linked", &[("data/curves.tsv", CURVES)]);
        let q = "sel.along.v/w.yaml={\"field\":\"deflection\",\"range\":[1,3.5]}";
        let reader = reading("rule: crossfilter");
        let plain = draw(&mut l, &reader, &[], None).unwrap();
        assert_eq!(points(&plain.svg), vec![4, 4]);
        let d = draw_with(&mut l, &reader, &[], None, &on_page("v/r.yaml", q)).unwrap();
        assert_eq!(points(&d.svg), vec![2, 2]);
        assert_ne!(d.key, plain.key);
        let same = draw_with(&mut l, &reader, &[], None, &Selection::default()).unwrap();
        assert_eq!((same.svg, same.key), (plain.svg.clone(), plain.key));
        // A clause of a selection it does not read changes nothing.
        let other = "sel.other.v/w.yaml={\"field\":\"deflection\",\"range\":[1,3.5]}";
        let d = draw_with(&mut l, &reader, &[], None, &on_page("v/r.yaml", other)).unwrap();
        assert_eq!(d.key, plain.key);
        let none = draw(&mut l, VIEW, &[], None).unwrap();
        let with = draw_with(&mut l, VIEW, &[], None, &on_page("v/x.yaml", q)).unwrap();
        assert_eq!((none.svg, none.key), (with.svg, with.key));
        assert!(
            !plain.svg.contains("ikam-"),
            "no selection markup when none is named"
        );

        // The writer: its area, with the scale a page turns a drag into
        // data with, and its own brush; another view's is not drawn on it.
        let writer = format!("{VIEW}{BRUSH}");
        let w = draw_with(&mut l, &writer, &[], None, &on_page("v/w.yaml", q)).unwrap();
        assert_eq!(count(&w.svg, "class=\"ikam-select\""), 1);
        assert!(
            w.svg.contains(
                "data-ikam-sel=\"along\" data-ikam-as=\"interval-x\" data-ikam-field=\"deflection\""
            ),
            "{}",
            w.svg
        );
        assert!(w.svg.contains("data-ikam-dx=\"0 "), "the x axis' own range");
        assert_eq!(count(&w.svg, "class=\"ikam-brush\""), 1);
        assert_eq!(count(&w.svg, "class=\"ikam-area\""), 1);
        assert_eq!(points(&w.svg), vec![4, 4]);
        let o = draw_with(&mut l, &writer, &[], None, &on_page("v/o.yaml", q)).unwrap();
        assert_eq!(count(&o.svg, "ikam-brush"), 0);
        assert!(svg_parses(&w.svg));

        // Crossfilter leaves the writer's own clause out; intersect and
        // union take it in.
        let both = format!("{writer}  filter:\n    along: {{rule: crossfilter}}\n");
        let d = draw_with(&mut l, &both, &[], None, &on_page("v/w.yaml", q)).unwrap();
        assert_eq!(points(&d.svg), vec![4, 4]);
        let inter = both.replace("crossfilter", "intersect");
        let d = draw_with(&mut l, &inter, &[], None, &on_page("v/w.yaml", q)).unwrap();
        assert_eq!(points(&d.svg), vec![2, 2]);
        assert!(!reads_own(&both, "along") && reads_own(&inter, "along"));
        let along = BTreeSet::from(["along".to_string()]);
        assert_eq!(selections_of(&both), (along.clone(), along.clone()));
        assert_eq!(selections_of(VIEW), (BTreeSet::new(), BTreeSet::new()));

        // Union: rows any clause holds; intersect: rows every clause holds.
        let two = "sel.along.v/a.yaml={\"field\":\"deflection\",\"range\":[0,0.5]}\
&sel.along.v/b.yaml={\"field\":\"deflection\",\"range\":[4,5]}";
        let u = draw_with(
            &mut l,
            &reading("rule: union"),
            &[],
            None,
            &on_page("v/r.yaml", two),
        )
        .unwrap();
        assert_eq!(points(&u.svg), vec![2, 2]);
        let i = draw_with(
            &mut l,
            &reading("rule: intersect"),
            &[],
            None,
            &on_page("v/r.yaml", two),
        );
        assert_eq!(points(&i.unwrap().svg), Vec::<usize>::new());
    }

    /// E910: a highlight keeps every row in view, the ones its clauses do
    /// not hold greyed under the ones they do.
    #[test]
    fn a_highlight_greys_the_rows_left_out() {
        let mut l = live("highlight", &[("data/curves.tsv", CURVES)]);
        let q = "sel.along.v/w.yaml={\"field\":\"deflection\",\"range\":[1,3.5]}";
        let h = reading("mode: highlight, data: [run]");
        let d = draw_with(&mut l, &h, &[], None, &on_page("v/r.yaml", q)).unwrap();
        assert_eq!(
            points(&d.svg),
            vec![4, 4, 2, 2],
            "the context first, then the kept rows"
        );
        assert_eq!(count(&d.svg, "<g opacity=\"0.45\">"), 1);
        assert!(svg_parses(&d.svg));
        let plain = draw(&mut l, &h, &[], None).unwrap();
        assert_eq!(count(&plain.svg, "<g opacity=\"0.45\">"), 0);
        // Named sources and fields are checked.
        let e = draw_with(
            &mut l,
            &reading("data: [nope]"),
            &[],
            None,
            &on_page("v/r.yaml", q),
        )
        .unwrap_err();
        assert!(e.contains("no source nope"), "{e}");
        let e = draw_with(
            &mut l,
            &reading("field: nope"),
            &[],
            None,
            &on_page("v/r.yaml", q),
        )
        .unwrap_err();
        assert!(e.contains("has no field nope"), "{e}");
        let e = draw(&mut l, &reading("mode: fade"), &[], None).unwrap_err();
        assert!(e.contains("filter.along.mode"), "{e}");
    }

    /// E910: a point selection makes the legend's entries toggles; a pick
    /// dims the series it leaves out, and filters the views that read it.
    #[test]
    fn a_legend_pick_dims_and_filters() {
        let mut l = live("pick", &[("data/curves.tsv", CURVES)]);
        let picker = format!("{VIEW}  select:\n    which: {{as: point}}\n");
        let d = draw(&mut l, &picker, &[], None).unwrap();
        assert_eq!(count(&d.svg, "class=\"ikam-pick\""), 2);
        assert!(
            d.svg.contains(
                "data-ikam-sel=\"which\" data-ikam-field=\"sample\" data-ikam-value=\"a\""
            )
        );
        assert_eq!(count(&d.svg, "opacity=\"0.25\""), 0);
        let q = "sel.which.v/p.yaml={\"field\":\"sample\",\"in\":[\"a\"]}";
        let d = draw_with(&mut l, &picker, &[], None, &on_page("v/p.yaml", q)).unwrap();
        assert_eq!(count(&d.svg, "opacity=\"0.35\""), 1, "the entry not picked");
        assert!(
            count(&d.svg, "opacity=\"0.25\"") >= 1,
            "the series not picked"
        );
        assert_eq!(points(&d.svg), vec![4, 4]);
        let reader = format!("{VIEW}  filter:\n    which: {{rule: crossfilter}}\n");
        let r = draw_with(&mut l, &reader, &[], None, &on_page("v/r.yaml", q)).unwrap();
        assert_eq!(points(&r.svg), vec![4]);
        // A point picks the color field's values.
        let no_color = picker.replace("  color: {field: sample}\n", "");
        let e = draw(&mut l, &no_color, &[], None).unwrap_err();
        assert!(e.contains("give color.field"), "{e}");
        let e = draw(
            &mut l,
            &picker.replace("as: point", "as: point, field: load"),
            &[],
            None,
        )
        .unwrap_err();
        assert!(e.contains("not load"), "{e}");
        let e = draw(&mut l, &picker.replace("as: point", "as: lasso"), &[], None).unwrap_err();
        assert!(e.contains("select.which.as"), "{e}");
    }
}
