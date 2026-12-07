//! E900: how the explorer shows a project, read from a spec in the
//! project's own tree (`project.yaml`, `kind: Project`) instead of written
//! into the code: its name and about line, its runs as a gallery of cards
//! (a picture, a verdict, a few numbers) with a page each, and its source.
//! The code knows how to draw a gallery, a run page and a source list;
//! what a run is, which view is its picture and which rows are its numbers
//! come from the spec. Off unless the host config names the spec
//! (`project-page NAME [PATH]`).

use ikam_kernel::spec::{Spec, SpecKind, Value};

/// The project's own spec, at this path in its tree, unless the config
/// line names another.
pub const DEFAULT_PATH: &str = "project.yaml";

/// Every key a Project spec may set, with what it means. Paths under
/// `runs.` are inside each run's folder, except `runs.source`.
pub const KEYS: &[(&str, &str)] = &[
    (
        "title",
        "the project's name on its pages (default: the host config's title)",
    ),
    ("about", "a line under the name"),
    ("runs.from", "the folder whose folders are runs, one each"),
    ("runs.heading", "the gallery's heading (default Runs)"),
    (
        "runs.label",
        "the key in each run's spec that names the run (default: its folder's name)",
    ),
    (
        "runs.picture",
        "the View drawn on the run's card and first on its page, as path or Label=path",
    ),
    (
        "runs.views",
        "the run page's tabs after the picture, each Label=path",
    ),
    (
        "runs.linked",
        "a tab that draws other tabs side by side, sharing the selections their views name (E910): their labels, the first as Tab=Label to name the tab (default Linked)",
    ),
    (
        "runs.table",
        "a TSV with a header line, then name and value rows",
    ),
    ("runs.verdict", "the table row shown as the card's badge"),
    (
        "runs.tones",
        "how a verdict is coloured, each words=good|warn|bad|neutral; the first whose words the verdict holds",
    ),
    (
        "runs.facts",
        "table rows shown on the card and the run page, each Label=row",
    ),
    (
        "runs.spec",
        "the spec the run was made from, kept in its folder; its annotations say what made it",
    ),
    (
        "runs.source",
        "where that spec is now, from the project's root ({name} is the run's folder); a run whose spec differs is marked",
    ),
    (
        "runs.rerun",
        "the runner (a host config runner line) that makes a run again when its spec at runs.source changes, and makes one for a spec there with no run (E914); none: a change is only marked",
    ),
    (
        "source.heading",
        "the source section's heading (default Source)",
    ),
    ("source.about", "a line under it"),
    (
        "source.paths",
        "the files and folders that are the project's source",
    ),
    ("source.mirror", "where the source is mirrored, as a URL"),
];

/// Tones a verdict may take.
pub const TONES: [&str; 4] = ["good", "warn", "bad", "neutral"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub title: Option<String>,
    pub about: Option<String>,
    pub runs: Option<Runs>,
    pub source: Option<Source>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Runs {
    pub from: String,
    pub heading: String,
    pub label: Option<String>,
    /// (tab label, path).
    pub picture: Option<(String, String)>,
    /// (label, path), in order.
    pub views: Vec<(String, String)>,
    /// E910: the tab of linked views: its label, and the (label, path) of
    /// each tab it draws, in order.
    pub linked: Option<(String, Vec<(String, String)>)>,
    pub table: Option<String>,
    pub verdict: Option<String>,
    /// (words, tone), tried in order.
    pub tones: Vec<(String, String)>,
    /// (label, row), in order.
    pub facts: Vec<(String, String)>,
    pub spec: Option<String>,
    pub source: Option<String>,
    /// E914: the runner that makes a run again when its spec changes.
    pub rerun: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub heading: String,
    pub about: Option<String>,
    pub paths: Vec<String>,
    pub mirror: Option<String>,
}

fn text(key: &str, v: &Value) -> Result<String, String> {
    match v {
        Value::Word(w) | Value::Str(w) => Ok(w.clone()),
        Value::Num(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("{key}: a single value")),
    }
}

fn list(key: &str, v: &Value) -> Result<Vec<String>, String> {
    match v {
        Value::List(vs) => vs.iter().map(|v| text(key, v)).collect(),
        v => Ok(vec![text(key, v)?]),
    }
}

/// `A=B` items, split at the first `=`, both sides trimmed.
fn pairs(key: &str, v: &Value) -> Result<Vec<(String, String)>, String> {
    list(key, v)?
        .into_iter()
        .map(|s| match s.split_once('=') {
            Some((a, b)) if !a.trim().is_empty() && !b.trim().is_empty() => {
                Ok((a.trim().to_string(), b.trim().to_string()))
            }
            _ => Err(format!("{key}: {s:?} is not Label=value")),
        })
        .collect()
}

/// A path inside the project: no empty, `.` or `..` parts.
fn path(key: &str, s: String) -> Result<String, String> {
    let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(format!("{key}: {s:?} is not a path inside the project"));
    }
    Ok(parts.join("/"))
}

/// E910: `runs.linked`: the labels of the tabs drawn together (a list, or
/// one line split at commas), the first as `Tab=Label` to name the tab.
fn linked_tabs<'a>(
    v: &Value,
    tabs: impl Iterator<Item = &'a (String, String)> + Clone,
) -> Result<(String, Vec<(String, String)>), String> {
    const KEY: &str = "runs.linked";
    // A list keeps a label's own commas; one line is split at them.
    let mut items: Vec<String> = match v {
        Value::List(_) => list(KEY, v)?,
        v => text(KEY, v)?.split(',').map(str::to_string).collect(),
    }
    .into_iter()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .collect();
    let mut tab = "Linked".to_string();
    if let Some(first) = items.first_mut()
        && let Some((t, l)) = first.split_once('=')
    {
        if t.trim().is_empty() || l.trim().is_empty() {
            return Err(format!("{KEY}: {first:?} is not Tab=Label"));
        }
        tab = t.trim().to_string();
        *first = l.trim().to_string();
    }
    if items.len() < 2 || items.len() > crate::linked::MAX_VIEWS {
        return Err(format!(
            "{KEY}: 2 to {} tabs, by their labels",
            crate::linked::MAX_VIEWS
        ));
    }
    let mut out = Vec::new();
    for label in items {
        match tabs.clone().find(|(l, _)| *l == label) {
            Some(t) => out.push(t.clone()),
            None => {
                let known: Vec<&str> = tabs.clone().map(|(l, _)| l.as_str()).collect();
                return Err(format!(
                    "{KEY}: no tab {label:?}; tabs: {}",
                    known.join(", ")
                ));
            }
        }
    }
    if tabs.clone().any(|(l, _)| *l == tab) {
        return Err(format!("{KEY}: the tab {tab:?} is already a view's"));
    }
    Ok((tab, out))
}

/// Read a Project spec.
pub fn parse(src: &str) -> Result<Page, String> {
    let spec = Spec::parse(src).map_err(|e| e.to_string())?;
    if spec.kind != SpecKind::Project {
        return Err(format!("a {} spec, not a Project spec", spec.kind.name()));
    }
    if !spec.uses.is_empty() {
        return Err("a Project spec uses no other spec".into());
    }
    for k in spec.entries.keys() {
        if !KEYS.iter().any(|(n, _)| n == k) {
            let known: Vec<&str> = KEYS.iter().map(|(n, _)| *n).collect();
            return Err(format!("unknown key {k}; keys: {}", known.join(", ")));
        }
    }
    let e = &spec.entries;
    let get =
        |k: &str| -> Result<Option<String>, String> { e.get(k).map(|v| text(k, v)).transpose() };
    let at =
        |k: &str| -> Result<Option<String>, String> { get(k)?.map(|s| path(k, s)).transpose() };
    let runs = match at("runs.from")? {
        None => {
            if let Some(k) = e.keys().find(|k| k.starts_with("runs.")) {
                return Err(format!("{k} without runs.from"));
            }
            None
        }
        Some(from) => {
            let tones = match e.get("runs.tones") {
                Some(v) => pairs("runs.tones", v)?,
                None => Vec::new(),
            };
            if let Some((_, t)) = tones.iter().find(|(_, t)| !TONES.contains(&t.as_str())) {
                return Err(format!(
                    "runs.tones: {t} is not one of {}",
                    TONES.join(", ")
                ));
            }
            let mut views = Vec::new();
            if let Some(v) = e.get("runs.views") {
                for (label, p) in pairs("runs.views", v)? {
                    views.push((label, path("runs.views", p)?));
                }
            }
            let picture = match get("runs.picture")? {
                Some(v) => Some(match v.split_once('=') {
                    Some((l, p)) if !l.trim().is_empty() => (
                        l.trim().to_string(),
                        path("runs.picture", p.trim().to_string())?,
                    ),
                    _ => ("Picture".to_string(), path("runs.picture", v)?),
                }),
                None => None,
            };
            let linked = match e.get("runs.linked") {
                Some(v) => Some(linked_tabs(v, picture.iter().chain(&views))?),
                None => None,
            };
            let rerun = get("runs.rerun")?;
            if let Some(n) = &rerun {
                if !crate::rerun::valid_name(n) {
                    return Err(format!(
                        "runs.rerun: {n:?} is not a runner's name (lowercase letters, digits, - and _)"
                    ));
                }
                if !e.contains_key("runs.spec") || !e.contains_key("runs.source") {
                    return Err(
                        "runs.rerun needs runs.spec and runs.source: what a run kept, and where its spec is now".into(),
                    );
                }
            }
            Some(Runs {
                from,
                heading: get("runs.heading")?.unwrap_or_else(|| "Runs".into()),
                label: get("runs.label")?,
                picture,
                views,
                linked,
                table: at("runs.table")?,
                verdict: get("runs.verdict")?,
                tones,
                facts: match e.get("runs.facts") {
                    Some(v) => pairs("runs.facts", v)?,
                    None => Vec::new(),
                },
                spec: at("runs.spec")?,
                source: at("runs.source")?,
                rerun,
            })
        }
    };
    let source = if e.keys().any(|k| k.starts_with("source.")) {
        let mut paths = Vec::new();
        if let Some(v) = e.get("source.paths") {
            for p in list("source.paths", v)? {
                paths.push(path("source.paths", p)?);
            }
        }
        let mirror = get("source.mirror")?;
        if let Some(m) = &mirror {
            let lower = m.to_ascii_lowercase();
            if !lower.starts_with("https://") && !lower.starts_with("http://") {
                return Err(format!("source.mirror: {m:?} is not an http(s) URL"));
            }
        }
        Some(Source {
            heading: get("source.heading")?.unwrap_or_else(|| "Source".into()),
            about: get("source.about")?,
            paths,
            mirror,
        })
    } else {
        None
    };
    Ok(Page {
        title: get("title")?,
        about: get("about")?,
        runs,
        source,
    })
}

/// The tone a verdict takes: the first rule whose words it holds
/// (ignoring case), else neutral.
pub fn tone<'a>(rules: &'a [(String, String)], verdict: &str) -> &'a str {
    let v = verdict.to_lowercase();
    rules
        .iter()
        .find(|(w, _)| v.contains(&w.to_lowercase()))
        .map_or("neutral", |(_, t)| t.as_str())
}

/// Name and value rows of a TSV with a header line; extra columns and
/// rows without a name are left out.
pub fn rows(tsv: &str) -> Vec<(String, String)> {
    tsv.lines()
        .skip(1)
        .filter_map(|l| {
            let mut c = l.split('\t');
            let (k, v) = (c.next()?.trim(), c.next()?.trim());
            (!k.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// `{name}` in a path, filled with a run's folder name.
pub fn fill(template: &str, name: &str) -> String {
    template.replace("{name}", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "apiVersion: ikam/v1\nkind: Project\nmetadata:\n  name: bends\nspec:\n  \
title: Bends\n  about: Strips bent, step by step.\n  runs:\n    from: runs\n    heading: Bends\n    \
label: title\n    picture: Bend=views/shape.yaml\n    views:\n      - Outer face=views/outer.yaml\n      \
- Results=views/summary.yaml\n    table: data/summary.tsv\n    verdict: verdict\n    \
tones: [within=good, cracks=bad]\n    facts:\n      - Stretch=outer face, most stretch\n    \
spec: spec.yaml\n    source: specs/{name}.yaml\n  source:\n    paths: [src, specs, README.md]\n    \
mirror: https://example.com/bends\n";

    /// E910: the tab of linked views names tabs the run has.
    #[test]
    fn a_linked_tab_names_the_tabs_it_draws() {
        // `runs.linked` sits under runs:, before source:.
        let at = |v: &str| {
            parse(&FULL.replace(
                "    table: data/summary.tsv\n",
                &format!("    linked: {v}\n    table: data/summary.tsv\n"),
            ))
        };
        let r = at("[Bend, Outer face]").unwrap().runs.unwrap();
        let both = vec![
            ("Bend".to_string(), "views/shape.yaml".to_string()),
            ("Outer face".to_string(), "views/outer.yaml".to_string()),
        ];
        assert_eq!(r.linked, Some(("Linked".to_string(), both.clone())));
        let r = at("\"Together=Bend, Outer face\"").unwrap().runs.unwrap();
        assert_eq!(r.linked, Some(("Together".to_string(), both)));
        assert_eq!(parse(FULL).unwrap().runs.unwrap().linked, None);
        for (bad, why) in [
            ("[Bend]", "2 to"),
            ("[Bend, Nope]", "no tab \"Nope\""),
            ("[Results=Bend, Outer face]", "already a view's"),
            ("[=Bend, Outer face]", "is not Tab=Label"),
        ] {
            let e = at(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    /// E914: a rerun names a runner, and needs what the run kept and
    /// where its spec is now.
    #[test]
    fn a_rerun_names_its_runner() {
        let with = |v: &str| {
            parse(&FULL.replace(
                "    spec: spec.yaml\n",
                &format!("    rerun: {v}\n    spec: spec.yaml\n"),
            ))
        };
        assert_eq!(
            with("bends").unwrap().runs.unwrap().rerun.as_deref(),
            Some("bends")
        );
        assert!(with("Bends").unwrap_err().contains("not a runner's name"));
        let e = parse(&FULL.replace("    spec: spec.yaml\n", "    rerun: bends\n")).unwrap_err();
        assert!(e.contains("needs runs.spec and runs.source"), "{e}");
    }

    #[test]
    fn reads_every_key() {
        let p = parse(FULL).unwrap();
        assert_eq!(p.title.as_deref(), Some("Bends"));
        let r = p.runs.unwrap();
        assert_eq!(r.from, "runs");
        assert_eq!(r.heading, "Bends");
        assert_eq!(
            r.picture,
            Some(("Bend".to_string(), "views/shape.yaml".to_string()))
        );
        assert_eq!(
            r.views,
            vec![
                ("Outer face".to_string(), "views/outer.yaml".to_string()),
                ("Results".to_string(), "views/summary.yaml".to_string())
            ]
        );
        assert_eq!(
            r.facts,
            vec![(
                "Stretch".to_string(),
                "outer face, most stretch".to_string()
            )]
        );
        assert_eq!(r.source.as_deref(), Some("specs/{name}.yaml"));
        assert_eq!(r.rerun, None);
        assert_eq!(tone(&r.tones, "Outer face CRACKS"), "bad");
        assert_eq!(tone(&r.tones, "within both limits"), "good");
        assert_eq!(tone(&r.tones, "inner face crushes"), "neutral");
        let s = p.source.unwrap();
        assert_eq!(s.heading, "Source");
        assert_eq!(s.paths, vec!["src", "specs", "README.md"]);
    }

    #[test]
    fn refuses_what_it_cannot_show() {
        let with = |body: &str| {
            parse(&format!(
                "apiVersion: ikam/v1\nkind: Project\nspec:\n{body}"
            ))
        };
        assert!(
            with("  titel: x\n")
                .unwrap_err()
                .contains("unknown key titel")
        );
        assert!(
            with("  runs:\n    picture: a.yaml\n")
                .unwrap_err()
                .contains("without runs.from")
        );
        for from in ["\"../up\"", "a/../b", "\".\""] {
            let e = with(&format!("  runs:\n    from: {from}\n")).unwrap_err();
            assert!(e.contains("not a path inside"), "{from}: {e}");
        }
        assert!(
            with("  runs:\n    from: r\n    tones: [x=red]\n")
                .unwrap_err()
                .contains("not one of")
        );
        assert!(
            with("  runs:\n    from: r\n    facts: [no label]\n")
                .unwrap_err()
                .contains("not Label=value")
        );
        assert!(
            with("  source:\n    mirror: javascript:alert(1)\n")
                .unwrap_err()
                .contains("not an http(s) URL")
        );
        assert!(
            parse("apiVersion: ikam/v1\nkind: View\nspec:\n  mark: line\n")
                .unwrap_err()
                .contains("not a Project spec")
        );
        // Nothing but a title is a page with no gallery.
        let p = with("  title: Plain\n").unwrap();
        assert!(p.runs.is_none() && p.source.is_none());
    }

    #[test]
    fn rows_skip_the_header_and_blank_values() {
        let t = "quantity\tvalue\nverdict\tholds\nempty\t\n\tnameless\nwide\ta\tb\n";
        assert_eq!(
            rows(t),
            vec![
                ("verdict".to_string(), "holds".to_string()),
                ("empty".to_string(), String::new()),
                ("wide".to_string(), "a".to_string())
            ]
        );
    }
}
