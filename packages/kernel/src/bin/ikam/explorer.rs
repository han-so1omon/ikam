//! E440: the explorer of `ikam host`: one page listing the projects a
//! caller may open, each with its links (the running project, its demos,
//! anything the config names), and one page per project. Host names given
//! with `explorer HOSTNAME` answer with it; `/p/NAME/` there serves the
//! project itself, so one address (such as one Tailscale Serve port) reaches them
//! all. What a project shows comes from its `title`, `about` and `link`
//! lines in the host's config.
//!
//! E900: a project whose config names a Project spec (`project-page NAME
//! [PATH]`, off by default) shows its runs as a gallery of cards and its
//! source, as the spec says (`projectspec.rs`), with a page per run at
//! `/projects/NAME/runs/RUN`: its picture with Play, its other views as
//! tabs and the spec it was made from beside them, marked when the spec
//! has changed since. E902: one look for the explorer's pages, light and
//! dark.

use std::collections::{BTreeMap, BTreeSet};

use ikam_kernel::Kind;
use ikam_kernel::spec::{Spec, Value};

use crate::host::{Link, Project, Role};
use crate::http::{Request, Response, enc, esc};
use crate::json::Json;
use crate::live::{Live, is_junk, norm};
use crate::projectspec::{self, Page, Runs};
use crate::viewspec;

/// E904: the dark tokens, used where the system is dark and the page is
/// not set to light, and where the page is set to dark.
macro_rules! dark_tokens {
    () => {
        "--bg:#141413;--surface:#1d1d1b;--sunk:#252523;--ink:#ecebe7;--muted:#a6a29a;--faint:#949088;\
--line:#32312e;--accent:#8fc4d8;--accent-ink:#10191d;--good:#86d3a6;--good-bg:#17301f;--bad:#f0a191;\
--bad-bg:#3a1d17;--warn:#eec46c;--warn-bg:#342910;--chip:#2a2a27;--shadow:none;"
    };
}

/// E902: the explorer's look: tokens first, light then dark. E904: the
/// page follows the system unless its switch (kept in the browser's
/// localStorage as `ikam-theme`) says light or dark, set on the root as
/// `data-theme` before the page draws, so it does not flash.
pub const STYLE: &str = concat!(
    r#"
:root{--bg:#f6f5f1;--surface:#fff;--sunk:#f1efea;--ink:#1c1b19;--muted:#66635c;--faint:#6f6b63;--line:#e4e1d9;
--accent:#2d5f73;--accent-ink:#fff;--good:#1c6a44;--good-bg:#e3f2e8;--bad:#a2321e;--bad-bg:#fbe8e3;--warn:#865800;
--warn-bg:#fcf0d5;--chip:#edebe5;--shadow:0 1px 2px rgba(28,27,25,.05),0 4px 14px rgba(28,27,25,.05);color-scheme:light dark}
@media(prefers-color-scheme:dark){:root:not([data-theme=light]){"#,
    dark_tokens!(),
    r#"}}
:root[data-theme=dark]{"#,
    dark_tokens!(),
    r#"color-scheme:dark}
:root[data-theme=light]{color-scheme:light}
*{box-sizing:border-box}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
a.card:focus-visible{outline-offset:3px}
html{background:var(--bg)}
body{margin:0;background:var(--bg);color:var(--ink);font:15px/1.5 -apple-system,BlinkMacSystemFont,"SF Pro Text","Segoe UI",Inter,Roboto,system-ui,sans-serif;-webkit-font-smoothing:antialiased}
a{color:inherit;text-decoration:none}a:hover{text-decoration:underline}
.wrap{max-width:1160px;margin:0 auto;padding:0 28px}
header.top{background:var(--surface);border-bottom:1px solid var(--line)}
header.top .wrap{display:flex;align-items:center;gap:10px;height:52px;font-size:14px;color:var(--muted);white-space:nowrap;overflow:hidden}
header.top .brand{display:flex;align-items:center;gap:8px;font-weight:700;color:var(--ink);letter-spacing:-.01em;padding-right:14px;margin-right:4px;border-right:1px solid var(--line)}
header.top .brand i{width:14px;height:14px;border-radius:4px;background:var(--accent);display:block}
header.top .home{font-weight:600;color:var(--ink)}
header.top .sep{color:var(--faint)}
header.top .here{color:var(--ink);overflow:hidden;text-overflow:ellipsis}
main{padding-top:34px;padding-bottom:72px}
h1{font-size:30px;line-height:1.18;font-weight:680;letter-spacing:-.02em;margin:0 0 8px}
.lede{color:var(--muted);font-size:16px;max-width:70ch;margin:0 0 20px}
.actions{display:flex;flex-wrap:wrap;align-items:center;gap:8px;margin:0 0 40px}
.actions form{margin:0;display:flex;gap:6px}
.btn{display:inline-block;height:32px;padding:0 13px;border:1px solid var(--line);border-radius:8px;background:var(--surface);font:inherit;font-size:13px;font-weight:550;color:var(--ink);line-height:30px;cursor:pointer;white-space:nowrap}
.btn:hover{text-decoration:none;border-color:var(--faint)}
.btn.primary{background:var(--accent);border-color:var(--accent);color:var(--accent-ink)}
.btn.on{background:var(--ink);border-color:var(--ink);color:var(--surface)}
.search{height:32px;width:240px;padding:0 12px;border:1px solid var(--line);border-radius:8px;background:var(--surface);color:var(--ink);font:inherit;font-size:13px}
.role{font-size:12px;color:var(--faint);margin-left:4px}
h2{display:flex;align-items:center;gap:8px;margin:0 0 14px;font-size:12px;font-weight:650;letter-spacing:.07em;text-transform:uppercase;color:var(--muted)}
.count{background:var(--chip);color:var(--muted);border-radius:999px;padding:1px 8px;font-size:12px;letter-spacing:0;font-weight:600}
section{margin:0 0 44px}
.grid{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:20px}
@media(max-width:760px){.grid{grid-template-columns:minmax(0,1fr)}}
.card{display:block;background:var(--surface);border:1px solid var(--line);border-radius:14px;box-shadow:var(--shadow);overflow:hidden}
a.card:hover{text-decoration:none;border-color:var(--faint)}
.pic{background:var(--surface);border-bottom:1px solid var(--line);padding:10px 12px 6px}
.pic img,.pic svg{width:100%;height:auto;display:block}
.pic.none{height:120px;display:flex;align-items:center;justify-content:center;background:var(--sunk);color:var(--faint);font-size:13px}
.cb{padding:14px 16px 16px}
.name{font-size:15px;font-weight:620;line-height:1.3;margin:0 0 10px}
.sub{font-size:12px;color:var(--faint);font-family:ui-monospace,"SF Mono",Menlo,monospace}
.badge{display:inline-block;border-radius:999px;padding:2px 10px;font-size:12px;font-weight:650;line-height:18px;background:var(--chip);color:var(--muted)}
.badge.good{background:var(--good-bg);color:var(--good)}.badge.bad{background:var(--bad-bg);color:var(--bad)}.badge.warn,.badge.changed{background:var(--warn-bg);color:var(--warn)}
.badge+.badge{margin-left:6px}
dl.facts{display:grid;grid-template-columns:auto 1fr;gap:5px 14px;margin:12px 0 0;font-size:13px}
dl.facts dt{color:var(--muted)}dl.facts dd{margin:0;text-align:right;font-variant-numeric:tabular-nums}
.panel{background:var(--surface);border:1px solid var(--line);border-radius:14px;box-shadow:var(--shadow);padding:18px 20px}
.panel h3{margin:0 0 12px;font-size:14px;font-weight:650}
.panel p{margin:0 0 12px;color:var(--muted);font-size:14px}
.chips{display:flex;flex-wrap:wrap;gap:8px}
.chip{display:inline-block;height:28px;line-height:26px;padding:0 10px;border-radius:7px;background:var(--sunk);border:1px solid var(--line);font-size:13px;font-family:ui-monospace,"SF Mono",Menlo,monospace}
.chip .k{color:var(--faint);margin-right:6px;font-size:11px}
.links{margin:0;padding:0;list-style:none;font-size:14px;columns:2 320px;column-gap:28px}
.links li{break-inside:avoid;padding:6px 0;border-bottom:1px solid var(--line)}
.links .g{color:var(--faint);font-size:12px;margin-right:8px}
.notice{border:1px solid var(--warn);background:var(--warn-bg);color:var(--warn);border-radius:10px;padding:10px 14px;margin:0 0 24px;font-size:14px}
.stats{display:flex;flex-wrap:wrap;gap:12px;margin:6px 0 26px}
.stat{flex:1 1 200px;background:var(--surface);border:1px solid var(--line);border-radius:12px;padding:12px 14px}
.stat .l{font-size:12px;color:var(--muted);margin:0 0 2px}
.stat .v{font-size:17px;font-weight:620;font-variant-numeric:tabular-nums;line-height:1.3}
.split{display:grid;grid-template-columns:minmax(0,1fr) 360px;gap:20px;align-items:start}.split.wide{grid-template-columns:minmax(0,1fr)}
@media(max-width:900px){.split{grid-template-columns:1fr}}
.tabs{display:flex;flex-wrap:wrap;gap:6px;margin:0 0 12px}
.view{padding:12px}
.viewbox{background:var(--surface);border-radius:10px;padding:6px}
.viewbox svg{max-width:100%;height:auto;display:block;margin:0 auto}
.controls{display:flex;align-items:center;gap:12px;padding:12px 4px 2px;font-size:13px;color:var(--muted)}
.controls input[type=range]{flex:1;accent-color:var(--accent)}
.controls .lab{min-width:90px;font-variant-numeric:tabular-nums;color:var(--ink)}
.controls .grow{flex:1}
.state{font-size:13px;margin:0 0 12px;padding:10px 12px;border-radius:9px}
.state ul{margin:6px 0 0;padding:0 0 0 18px;font:12px/1.6 ui-monospace,"SF Mono",Menlo,monospace}
.state.same{background:var(--good-bg);color:var(--good)}.state.diff{background:var(--warn-bg);color:var(--warn)}.state.none{background:var(--sunk);color:var(--muted)}
dl.made{display:grid;grid-template-columns:auto 1fr;gap:4px 12px;margin:0 0 14px;font-size:13px}
dl.made dt{color:var(--muted)}dl.made dd{margin:0;word-break:break-word;font-family:ui-monospace,"SF Mono",Menlo,monospace;font-size:12px}
pre.spec{margin:0;background:var(--sunk);border:1px solid var(--line);border-radius:10px;padding:12px 14px;font:12px/1.55 ui-monospace,"SF Mono",Menlo,monospace;white-space:pre-wrap;word-break:break-word;max-height:560px;overflow:auto}
pre.spec .k{color:var(--accent)}pre.spec .c{color:var(--faint)}
.btns{display:flex;flex-wrap:wrap;gap:8px;margin:14px 0 0}
.pcard{padding:18px 20px}
.pcard .name{font-size:17px;margin:0 0 4px}
.pcard p{margin:0 0 14px;color:var(--muted);font-size:14px}
.meta{display:flex;flex-wrap:wrap;align-items:center;gap:6px 14px;font-size:13px;color:var(--muted)}
.meta a{color:var(--accent);font-weight:550}
.seg{margin-left:auto;display:inline-flex;gap:2px;padding:2px;border:1px solid var(--line);border-radius:9px;background:var(--sunk);text-transform:none;letter-spacing:0}
.seg a{padding:2px 12px;border-radius:7px;font-size:13px;font-weight:550;color:var(--muted)}
.seg a:hover{text-decoration:none;color:var(--ink)}
.seg a[aria-current=page]{background:var(--surface);color:var(--ink);box-shadow:0 1px 2px rgba(0,0,0,.14)}
.tablewrap{padding:0;overflow-x:auto}
table.runs{border-collapse:collapse;width:100%;font-size:13px}
table.runs th,table.runs td{padding:9px 12px;border-bottom:1px solid var(--line);text-align:left;vertical-align:middle;white-space:nowrap}
table.runs thead th{font-size:12px;font-weight:650;color:var(--muted);background:var(--sunk);white-space:normal;vertical-align:bottom}
table.runs tbody th{font-weight:600;white-space:normal;min-width:11em;background:var(--surface)}
table.runs tr>:first-child{position:sticky;left:0;z-index:1;box-shadow:inset -1px 0 var(--line)}
table.runs tbody tr:last-child>*{border-bottom:0}
table.runs tbody tr:hover,table.runs tbody tr:hover>th{background:var(--sunk)}
table.runs .n{text-align:right;font-variant-numeric:tabular-nums}
table.runs td.n{white-space:normal;min-width:6em}
table.runs .lim{display:inline-block;white-space:nowrap;color:var(--muted)}
table.runs .k{font-family:ui-monospace,"SF Mono",Menlo,monospace;font-size:12px}
table.runs .none{color:var(--faint)}
.tnote{margin:0;padding:10px 14px;border-top:1px solid var(--line);font-size:12px;color:var(--muted)}
.theme{margin-left:auto;flex:none;display:flex;gap:2px;padding:2px;border:1px solid var(--line);border-radius:9px;background:var(--sunk)}
.theme[hidden]{display:none}
.theme button{width:30px;height:26px;padding:0;border:0;border-radius:7px;background:none;color:var(--muted);display:grid;place-items:center;cursor:pointer}
.theme button:hover{color:var(--ink)}
.theme button[aria-pressed=true]{background:var(--surface);color:var(--ink);box-shadow:0 1px 2px rgba(0,0,0,.14)}
.theme svg{width:16px;height:16px;fill:none;stroke:currentColor;stroke-width:1.5;stroke-linecap:round;stroke-linejoin:round}
"#
);

/// E904: set before the page draws, so a chosen theme does not flash.
const THEME_HEAD: &str = "<script>try{var t=localStorage.getItem('ikam-theme');\
if(t==='light'||t==='dark')document.documentElement.dataset.theme=t}catch(e){}</script>";

/// E904: the switch: system, light or dark. Hidden without scripts (the
/// page then follows the system); kept in step across tabs.
const THEME_SWITCH: &str = "<div class=theme role=group aria-label=\"Theme\" hidden>\
<button type=button value=system title=\"Match the system\" aria-label=\"Match the system\">\
<svg viewBox=\"0 0 16 16\" width=16 height=16 fill=none stroke=currentColor stroke-width=1.5 stroke-linecap=round stroke-linejoin=round aria-hidden=true><rect x=\"2\" y=\"2.5\" width=\"12\" height=\"8.5\" rx=\"1.5\"/><path d=\"M5.5 14h5M8 11v3\"/></svg></button>\
<button type=button value=light title=Light aria-label=Light>\
<svg viewBox=\"0 0 16 16\" width=16 height=16 fill=none stroke=currentColor stroke-width=1.5 stroke-linecap=round stroke-linejoin=round aria-hidden=true><circle cx=\"8\" cy=\"8\" r=\"2.8\"/><path d=\"M8 1.5v1.6M8 12.9v1.6M1.5 8h1.6M12.9 8h1.6M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M3.4 12.6l1.1-1.1M11.5 4.5l1.1-1.1\"/></svg></button>\
<button type=button value=dark title=Dark aria-label=Dark>\
<svg viewBox=\"0 0 16 16\" width=16 height=16 fill=none stroke=currentColor stroke-width=1.5 stroke-linecap=round stroke-linejoin=round aria-hidden=true><path d=\"M13.6 9.6A5.8 5.8 0 0 1 6.4 2.4a5.8 5.8 0 1 0 7.2 7.2z\"/></svg></button></div>";

const THEME_SCRIPT: &str = r#"<script>(function(){var r=document.documentElement,b=document.querySelector('.theme');
if(!b)return;b.hidden=false;
function set(t){if(t==='light'||t==='dark')r.dataset.theme=t;else delete r.dataset.theme;
b.querySelectorAll('button').forEach(function(x){x.setAttribute('aria-pressed',String(x.value===(r.dataset.theme||'system')))})}
b.addEventListener('click',function(e){var x=e.target.closest('button');if(!x)return;
try{if(x.value==='system')localStorage.removeItem('ikam-theme');else localStorage.setItem('ikam-theme',x.value)}catch(_){}
set(x.value)});
addEventListener('storage',function(e){if(e.key==='ikam-theme')set(e.newValue)});
set(r.dataset.theme)})()</script>"#;

fn shell(title: &str, crumbs: &[(String, String)], body: &str) -> Response {
    let mut nav = String::from(
        "<a class=brand href=\"/\"><i></i>ikam</a><a class=home href=\"/\">Projects</a>",
    );
    for (i, (href, label)) in crumbs.iter().enumerate() {
        nav += "<span class=sep>/</span>";
        if i + 1 == crumbs.len() {
            nav += &format!("<span class=here>{}</span>", esc(label));
        } else {
            nav += &a(href, label);
        }
    }
    Response::html(format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
<meta name=color-scheme content=\"light dark\">{THEME_HEAD}\
<title>{t}</title><style>{STYLE}</style><header class=top><div class=wrap>{nav}{THEME_SWITCH}</div></header>\
<main class=wrap>{body}</main>{THEME_SCRIPT}</html>",
        t = esc(title),
    ))
}

fn title(p: &Project) -> &str {
    p.title.as_deref().unwrap_or(&p.name)
}

/// Where a link goes: URLs and `/paths` as given, other paths inside the
/// project (under `/p/NAME/`).
fn href(p: &Project, l: &Link) -> String {
    let u = l.url.as_str();
    let lower = u.to_ascii_lowercase();
    if u.starts_with('/') || lower.starts_with("https://") || lower.starts_with("http://") {
        u.to_string()
    } else {
        format!("/p/{}/{u}", p.name)
    }
}

fn a(href: &str, label: &str) -> String {
    format!("<a href=\"{}\">{}</a>", esc(href), esc(label))
}

fn btn(href: &str, label: &str, class: &str) -> String {
    format!(
        "<a class=\"btn {class}\" href=\"{}\">{}</a>",
        esc(href),
        esc(label)
    )
}

/// The groups of a project's links, in the order each group first comes.
fn groups(p: &Project) -> Vec<(&str, Vec<&Link>)> {
    let mut out: Vec<(&str, Vec<&Link>)> = Vec::new();
    for l in &p.links {
        match out.iter_mut().find(|(g, _)| *g == l.group) {
            Some((_, ls)) => ls.push(l),
            None => out.push((&l.group, vec![l])),
        }
    }
    out
}

fn read_text(l: &mut Live, path: &str) -> Option<String> {
    match l.stat(&norm(path)) {
        Ok(Some((Kind::File, id))) => String::from_utf8(l.read(&id).ok()?.to_vec()).ok(),
        _ => None,
    }
}

/// The project's Project spec: none when the config names none, an error
/// when it names one that cannot be read.
fn page_spec(p: &Project, l: &mut Live) -> Option<Result<Page, String>> {
    let path = p.project_page.as_deref()?;
    Some(match read_text(l, path) {
        Some(t) => projectspec::parse(&t).map_err(|e| format!("{path}: {e}")),
        None => Err(format!("{path}: no such file in the project")),
    })
}

/// The runs' folder names, sorted.
fn run_names(l: &mut Live, r: &Runs) -> Vec<String> {
    let Ok(Some((Kind::Tree, id))) = l.stat(&r.from) else {
        return Vec::new();
    };
    let Ok(entries) = l.entries(&id) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .iter()
        .filter(|e| e.kind == Kind::Tree && !is_junk(&e.name) && !e.name.starts_with('.'))
        .map(|e| e.name.clone())
        .collect();
    names.sort();
    names
}

/// One run as its files tell it.
struct Run {
    name: String,
    dir: String,
    label: String,
    verdict: Option<String>,
    tone: String,
    facts: Vec<(String, String)>,
    spec_text: Option<String>,
    annotations: Vec<(String, String)>,
    /// Where its spec is now, and what differs from the spec it was made
    /// from: empty when nothing, none when there is nothing to compare.
    source: Option<(String, Option<Vec<String>>)>,
}

/// What differs between the spec a run kept (`was`) and the spec now:
/// kind, uses and keys, whatever their layout, comments and metadata; one
/// line each.
fn spec_changes(was: &str, now: &str) -> Vec<String> {
    let (Ok(x), Ok(y)) = (Spec::parse(was), Spec::parse(now)) else {
        return if was == now {
            Vec::new()
        } else {
            vec!["its text (it no longer reads as a spec)".into()]
        };
    };
    let mut out = Vec::new();
    if x.kind != y.kind {
        out.push(format!("kind: {} → {}", x.kind.name(), y.kind.name()));
    }
    if x.uses != y.uses {
        out.push("uses".into());
    }
    let keys: std::collections::BTreeSet<&String> =
        x.entries.keys().chain(y.entries.keys()).collect();
    for k in keys {
        match (x.entries.get(k), y.entries.get(k)) {
            (Some(a), Some(b)) if a != b => out.push(format!("{k}: {a} → {b}")),
            (Some(a), None) => out.push(format!("{k}: {a} → removed")),
            (None, Some(b)) => out.push(format!("{k}: added, {b}")),
            _ => {}
        }
    }
    out
}

fn gather(l: &mut Live, r: &Runs, name: &str) -> Run {
    let dir = format!("{}/{name}", r.from);
    let rows = r
        .table
        .as_ref()
        .and_then(|t| read_text(l, &format!("{dir}/{t}")))
        .map(|t| projectspec::rows(&t))
        .unwrap_or_default();
    let row = |k: &str| rows.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let verdict = r.verdict.as_deref().and_then(row);
    let tone = projectspec::tone(&r.tones, verdict.as_deref().unwrap_or("")).to_string();
    let facts = r
        .facts
        .iter()
        .filter_map(|(label, k)| Some((label.clone(), row(k)?)))
        .collect();
    let spec_text = r
        .spec
        .as_ref()
        .and_then(|s| read_text(l, &format!("{dir}/{s}")));
    let parsed = spec_text.as_deref().and_then(|t| Spec::parse(t).ok());
    let label = r
        .label
        .as_ref()
        .zip(parsed.as_ref())
        .and_then(|(k, s)| match s.entries.get(k) {
            Some(Value::Word(w) | Value::Str(w)) if !w.trim().is_empty() => Some(w.clone()),
            _ => None,
        })
        .unwrap_or_else(|| name.to_string());
    let annotations = parsed
        .map(|s| s.meta.annotations.into_iter().collect())
        .unwrap_or_default();
    let source = r.source.as_ref().map(|s| {
        let path = projectspec::fill(s, name);
        let now = read_text(l, &path);
        let changes = match (&spec_text, &now) {
            (Some(a), Some(b)) => Some(spec_changes(a, b)),
            _ => None,
        };
        (path, changes)
    });
    Run {
        name: name.to_string(),
        dir,
        label,
        verdict,
        tone,
        facts,
        spec_text,
        annotations,
        source,
    }
}

fn badges(run: &Run) -> String {
    let mut s = match &run.verdict {
        Some(v) => format!("<span class=\"badge {}\">{}</span>", run.tone, esc(v)),
        None => String::new(),
    };
    if matches!(&run.source, Some((_, Some(c))) if !c.is_empty()) {
        s += "<span class=\"badge changed\">spec changed since</span>";
    }
    s
}

/// E904: the explorer draws every view for both schemes, so its pictures
/// follow the page's theme (a view's design gives its dark colors with
/// `dark.*` tokens).
fn auto() -> [(String, String); 1] {
    [("style.scheme".into(), "auto".into())]
}

fn run_url(p: &Project, name: &str) -> String {
    format!("/projects/{}/runs/{}", p.name, enc(name))
}

fn card(p: &Project, l: &mut Live, r: &Runs, run: &Run, views: bool) -> String {
    // E904: drawn into the page (not an <img>), so the theme reaches it.
    let drawn = match &r.picture {
        Some((_, v)) if views => {
            let path = format!("{}/{v}", run.dir);
            Some(match read_text(l, &path) {
                Some(t) => viewspec::draw(l, &t, &auto(), None).map(|d| d.svg),
                None => Err(format!("no view {path}")),
            })
        }
        _ => None,
    };
    let pic = match drawn {
        Some(Ok(svg)) => format!("<div class=pic aria-hidden=true>{svg}</div>"),
        Some(Err(e)) => format!(
            "<div class=\"pic none\" title=\"{}\">The picture could not be drawn</div>",
            esc(&e)
        ),
        None => "<div class=\"pic none\">no picture</div>".into(),
    };
    let mut facts = String::new();
    for (k, v) in &run.facts {
        facts += &format!("<dt>{}</dt><dd>{}</dd>", esc(k), esc(v));
    }
    if !facts.is_empty() {
        facts = format!("<dl class=facts>{facts}</dl>");
    }
    format!(
        "<a class=card href=\"{}\">{pic}<div class=cb><div class=name>{}</div>{}{facts}</div></a>",
        esc(&run_url(p, &run.name)),
        esc(&run.label),
        badges(run),
    )
}

/// A link in a segmented switch, marked when it is the page shown.
fn seg(href: &str, label: &str, on: bool) -> String {
    if on {
        format!(
            "<a aria-current=page href=\"{}\">{}</a>",
            esc(href),
            esc(label)
        )
    } else {
        a(href, label)
    }
}

/// E907: the runs as one table to compare, as MLflow and Aim compare
/// runs: each run's verdict and facts, the keys of its kept spec whose
/// values differ between runs (the label key aside), and whether its spec
/// has changed since.
/// A fact for a table cell: a closing parenthetical, like "(limit 1.50%)",
/// is kept whole and quieter, so a narrow column breaks before it.
fn fact_text(v: &str) -> String {
    match v.rfind(" (") {
        Some(i) if v.ends_with(')') && i > 0 => {
            format!(
                "{} <span class=lim>{}</span>",
                esc(&v[..i]),
                esc(&v[i + 1..])
            )
        }
        _ => esc(v),
    }
}

fn runs_table(p: &Project, r: &Runs, runs: &[Run]) -> String {
    let specs: Vec<BTreeMap<String, String>> = runs
        .iter()
        .map(|run| {
            run.spec_text
                .as_deref()
                .and_then(|t| Spec::parse(t).ok())
                .map(|s| {
                    s.entries
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_string()))
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();
    let keys: BTreeSet<&String> = specs.iter().flat_map(|m| m.keys()).collect();
    let differ: Vec<&String> = keys
        .into_iter()
        .filter(|k| r.label.as_deref() != Some(k.as_str()))
        .filter(|k| specs.iter().any(|m| m.get(*k) != specs[0].get(*k)))
        .collect();
    let mut facts: Vec<&String> = Vec::new();
    for run in runs {
        for (k, _) in &run.facts {
            if !facts.contains(&k) {
                facts.push(k);
            }
        }
    }
    let mut head = String::from("<th scope=col>Run</th>");
    if r.verdict.is_some() {
        head += "<th scope=col>Verdict</th>";
    }
    for k in &facts {
        head += &format!("<th scope=col class=n>{}</th>", esc(k));
    }
    for k in &differ {
        // A long key may break after a dot.
        head += &format!(
            "<th scope=col class=k>{}</th>",
            esc(k).replace('.', ".<wbr>")
        );
    }
    if r.source.is_some() {
        head += "<th scope=col>Spec now</th>";
    }
    let mut rows = String::new();
    for (run, spec) in runs.iter().zip(&specs) {
        rows += &format!(
            "<tr><th scope=row><a href=\"{}\">{}</a></th>",
            esc(&run_url(p, &run.name)),
            esc(&run.label)
        );
        if r.verdict.is_some() {
            rows += &match &run.verdict {
                Some(v) => format!(
                    "<td><span class=\"badge {}\">{}</span></td>",
                    run.tone,
                    esc(v)
                ),
                None => "<td class=none>none</td>".into(),
            };
        }
        for k in &facts {
            rows += &match run.facts.iter().find(|(f, _)| f == *k) {
                Some((_, v)) => format!("<td class=n>{}</td>", fact_text(v)),
                None => "<td class=\"n none\">none</td>".into(),
            };
        }
        for k in &differ {
            rows += &match spec.get(*k) {
                Some(v) => format!("<td class=k>{}</td>", esc(v)),
                None => "<td class=\"k none\">not set</td>".into(),
            };
        }
        if r.source.is_some() {
            rows += match &run.source {
                Some((_, Some(c))) if c.is_empty() => "<td>the same</td>",
                Some((_, Some(_))) => "<td><span class=\"badge changed\">changed since</span></td>",
                _ => "<td class=none>none to compare</td>",
            };
        }
        rows += "</tr>";
    }
    let note = if differ.is_empty() {
        String::new()
    } else {
        "<p class=tnote>Spec keys shown are those whose values differ between the runs.</p>".into()
    };
    format!(
        "<div class=\"panel tablewrap\"><table class=runs><thead><tr>{head}</tr></thead><tbody>{rows}</tbody></table>{note}</div>"
    )
}

fn actions(p: &Project, role: Role) -> String {
    let files = format!("/p/{}/", p.name);
    format!(
        "<div class=actions>{}{}<form action=\"{}\"><input class=search name=q placeholder=\"Search this project\" aria-label=Search><button class=btn>Search</button></form>\
<span class=role>your role: {}</span></div>",
        btn(&files, "Files", ""),
        btn(&format!("{files}log"), "Changes", ""),
        esc(&format!("{files}search")),
        format!("{role:?}").to_lowercase(),
    )
}

fn links_section(p: &Project) -> String {
    let mut body = String::new();
    for (g, ls) in groups(p) {
        body += &format!(
            "<section><h2>{} <span class=count>{}</span></h2><ul class=links>",
            esc(g),
            ls.len()
        );
        for l in ls {
            body += &format!("<li>{}</li>", a(&href(p, l), &l.label));
        }
        body += "</ul></section>";
    }
    body
}

fn source_section(p: &Project, l: &mut Live, page: &Page) -> String {
    let Some(s) = &page.source else {
        return String::new();
    };
    let mut chips = String::new();
    for path in &s.paths {
        let (url, kind) = match l.stat(path) {
            Ok(Some((Kind::Tree, _))) => (format!("/p/{}/?dir={}", p.name, enc(path)), "dir"),
            Ok(Some((Kind::File, _))) => (format!("/p/{}/file?path={}", p.name, enc(path)), "file"),
            _ => continue,
        };
        chips += &format!(
            "<a class=chip href=\"{}\"><span class=k>{kind}</span>{}</a>",
            esc(&url),
            esc(path)
        );
    }
    let mirror = match &s.mirror {
        Some(m) => format!("<div class=btns>{}</div>", btn(m, "Open the mirror", "")),
        None => String::new(),
    };
    format!(
        "<section><h2>{}</h2><div class=panel>{}<div class=chips>{chips}</div>{mirror}</div></section>",
        esc(&s.heading),
        s.about
            .as_deref()
            .map(|t| format!("<p>{}</p>", esc(t)))
            .unwrap_or_default(),
    )
}

/// `/`: every project the caller opens, with its links.
/// E968: one node as the explorer read it: the name the host's config
/// gives it, its address, and its listing (or why there is none).
pub struct NodeView {
    pub name: String,
    pub url: String,
    pub listing: Result<Json, String>,
}

/// E968: reads each node's listing (`GET URL/node`, as `ikam node
/// beat-serve --listing` answers it), all at once, each within two seconds,
/// so one slow node holds the page no longer than that.
pub fn read_nodes(nodes: &[(String, String)]) -> Vec<NodeView> {
    let reads: Vec<_> = nodes
        .iter()
        .map(|(name, url)| {
            let (name, url) = (name.clone(), url.clone());
            std::thread::spawn(move || {
                let listing = read_listing(&format!("{url}/node"));
                NodeView { name, url, listing }
            })
        })
        .collect();
    reads
        .into_iter()
        .zip(nodes)
        .map(|(t, (name, url))| {
            t.join().unwrap_or_else(|_| NodeView {
                name: name.clone(),
                url: url.clone(),
                listing: Err("the read failed".into()),
            })
        })
        .collect()
}

fn read_listing(url: &str) -> Result<Json, String> {
    let (code, body) = crate::watch::http_request(
        "GET",
        url,
        None,
        &[],
        b"",
        std::time::Duration::from_secs(2),
    )?;
    if code != 200 {
        return Err(format!("answered {code}"));
    }
    crate::json::parse(&String::from_utf8_lossy(&body))
}

/// E968: the nodes section of the index: each node, whether it is alive,
/// its workloads and the projects it hosts, each linked through the host
/// that serves it (that host's own roles and shares apply there).
fn nodes_section(nodes: &[NodeView]) -> String {
    if nodes.is_empty() {
        return String::new();
    }
    let mut cards = String::new();
    for n in nodes {
        let (badge, body) = match &n.listing {
            Err(why) => (
                "<span class=\"badge bad\">unreachable</span>".to_string(),
                format!("<p>{} (asked {}/node)</p>", esc(why), esc(&n.url)),
            ),
            Ok(j) => {
                let alive = matches!(j.get("alive"), Some(Json::Bool(true)));
                let badge = if alive {
                    "<span class=\"badge good\">alive</span>"
                } else {
                    "<span class=\"badge bad\">not beating</span>"
                };
                let node = j.get("node");
                let own = node
                    .and_then(|v| v.get("name"))
                    .and_then(Json::as_str)
                    .filter(|o| !o.is_empty() && *o != n.name)
                    .map(|o| format!("<p>calls itself {}</p>", esc(o)))
                    .unwrap_or_default();
                let mut work = String::new();
                for w in node
                    .and_then(|v| v.get("workloads"))
                    .map(Json::as_arr)
                    .unwrap_or(&[])
                {
                    let name = w.get("name").and_then(Json::as_str).unwrap_or("?");
                    let state = w.get("state").and_then(Json::as_str).unwrap_or("?");
                    work += &format!(
                        "<span class=chip><span class=k>{}</span>{}</span>",
                        esc(state),
                        esc(name)
                    );
                }
                let mut projects = Vec::new();
                for p in node
                    .and_then(|v| v.get("projects"))
                    .map(Json::as_arr)
                    .unwrap_or(&[])
                {
                    let name = p.get("name").and_then(Json::as_str).unwrap_or("?");
                    let url = p.get("url").and_then(Json::as_str).unwrap_or("");
                    let up = matches!(p.get("up"), Some(Json::Bool(true)));
                    let label = if up {
                        name.to_string()
                    } else {
                        format!("{name} (down)")
                    };
                    let lower = url.to_ascii_lowercase();
                    projects.push(
                        if lower.starts_with("http://") || lower.starts_with("https://") {
                            a(
                                &format!("{}/projects/{name}", url.trim_end_matches('/')),
                                &label,
                            )
                        } else {
                            esc(&label)
                        },
                    );
                }
                let projects = if projects.is_empty() {
                    "<span>hosts no projects</span>".to_string()
                } else {
                    format!(
                        "<span><span class=role>projects:</span> {}</span>",
                        projects.join(", ")
                    )
                };
                (
                    badge.to_string(),
                    format!("{own}<div class=chips>{work}</div><div class=meta>{projects}</div>"),
                )
            }
        };
        cards += &format!(
            "<div class=\"card pcard\"><div class=name>{} {badge}</div>{body}</div>",
            esc(&n.name)
        );
    }
    format!("<section><h2>Nodes</h2><div class=grid>{cards}</div></section>")
}

pub fn index(open: &[(&Project, Role)], nodes: &[NodeView]) -> Response {
    let mut cards = String::new();
    for (p, role) in open {
        let mut name = title(p).to_string();
        let mut about = p.about.clone();
        let mut meta = vec![
            a(&format!("/projects/{}", p.name), "Open"),
            a(&format!("/p/{}/", p.name), "files"),
        ];
        if p.project_page.is_some() {
            let mut l = p.live.lock().unwrap();
            if let Some(Ok(page)) = page_spec(p, &mut l) {
                name = page.title.clone().unwrap_or(name);
                about = page.about.clone().or(about);
                if let Some(r) = &page.runs {
                    let n = run_names(&mut l, r).len();
                    meta.push(format!(
                        "<span>{n} {}</span>",
                        esc(&r.heading.to_lowercase())
                    ));
                }
            }
        }
        for (g, ls) in groups(p) {
            let ls: Vec<String> = ls.iter().map(|l| a(&href(p, l), &l.label)).collect();
            meta.push(format!(
                "<span><span class=role>{}:</span> {}</span>",
                esc(g),
                ls.join(", ")
            ));
        }
        cards += &format!(
            "<div class=\"card pcard\"><div class=name>{}</div>{}<div class=meta>{}<span class=role>your role: {}</span></div></div>",
            a(&format!("/projects/{}", p.name), &name),
            about
                .map(|t| format!("<p>{}</p>", esc(&t)))
                .unwrap_or_default(),
            meta.join(""),
            format!("{role:?}").to_lowercase(),
        );
    }
    shell(
        "Projects",
        &[],
        &format!(
            "<h1>Projects</h1><p class=lede>Every project you can open here.</p>{}{}<div class=grid>{cards}</div>",
            nodes_section(nodes),
            if nodes.is_empty() {
                ""
            } else {
                "<h2>On this host</h2>"
            }
        ),
    )
}

/// `/projects/NAME`: one project's page: its gallery and source when its
/// Project spec says so, then its links.
pub fn project(p: &Project, role: Role, req: &Request) -> Response {
    let mut l = p.live.lock().unwrap();
    let (page, notice) = match page_spec(p, &mut l) {
        Some(Ok(page)) => (Some(page), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };
    let name = page
        .as_ref()
        .and_then(|g| g.title.clone())
        .unwrap_or_else(|| title(p).to_string());
    let about = page
        .as_ref()
        .and_then(|g| g.about.clone())
        .or_else(|| p.about.clone());
    let mut body = format!("<h1>{}</h1>", esc(&name));
    if let Some(t) = &about {
        body += &format!("<p class=lede>{}</p>", esc(t));
    }
    body += &actions(p, role);
    if let Some(e) = notice {
        body += &format!("<div class=notice>{}</div>", esc(&e));
    }
    if let Some(page) = &page {
        if let Some(r) = &page.runs {
            let names = run_names(&mut l, r);
            // E907: cards (the default) or one table to compare the runs.
            let table = req.param("runs").as_deref() == Some("table");
            let here = format!("/projects/{}", p.name);
            let toggle = if names.is_empty() {
                String::new()
            } else {
                format!(
                    "<span class=seg role=group aria-label=\"Show the runs as\">{}{}</span>",
                    seg(&here, "Cards", !table),
                    seg(&format!("{here}?runs=table"), "Table", table)
                )
            };
            body += &format!(
                "<section><h2>{} <span class=count>{}</span>{toggle}</h2>",
                esc(&r.heading),
                names.len()
            );
            if names.is_empty() {
                body += &format!(
                    "<div class=panel><p>No runs yet: each folder in {} is one.</p></div>",
                    esc(&r.from)
                );
            } else {
                if !l.view_specs && (r.picture.is_some() || !r.views.is_empty()) {
                    body += &views_off(p);
                }
                let views = l.view_specs;
                if table {
                    let runs: Vec<Run> = names.iter().map(|n| gather(&mut l, r, n)).collect();
                    body += &runs_table(p, r, &runs);
                } else {
                    body += "<div class=grid>";
                    for n in &names {
                        let run = gather(&mut l, r, n);
                        body += &card(p, &mut l, r, &run, views);
                    }
                    body += "</div>";
                }
            }
            body += "</section>";
        }
        body += &source_section(p, &mut l, page);
    }
    body += &links_section(p);
    shell(&name, &[(String::new(), name.clone())], &body)
}

/// The runs' pictures and views are drawn only where the host config
/// turns views on for the project.
fn views_off(p: &Project) -> String {
    format!(
        "<div class=notice>The pictures need views on: add <code>view-specs {}</code> to the host config.</div>",
        esc(&p.name)
    )
}

/// YAML shown with its keys and comments marked.
fn yaml_html(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('#') {
            out += &format!("<span class=c>{}</span>\n", esc(line));
            continue;
        }
        let body = t.strip_prefix("- ").unwrap_or(t);
        match body.find(':') {
            Some(i)
                if i > 0
                    && body[..i]
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_-./ ".contains(c)) =>
            {
                let lead = line.len() - body.len();
                out += &format!(
                    "{}<span class=k>{}</span>{}\n",
                    esc(&line[..lead]),
                    esc(&body[..i]),
                    esc(&body[i..])
                );
            }
            _ => out += &format!("{}\n", esc(line)),
        }
    }
    out
}

/// JSON inside a `<script>` element: nothing in it can close the element.
fn in_script(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// `/projects/NAME/runs/RUN[?tab=N][&frame=F]`: one run: its numbers,
/// view tab N (the picture first) with its replay at step F (the last by
/// default) and Play, and beside them the spec it was made from.
pub fn run(p: &Project, role: Role, name: &str, req: &Request) -> Response {
    let mut l = p.live.lock().unwrap();
    let Some(Ok(page)) = page_spec(p, &mut l) else {
        return Response::text(404, "no such page");
    };
    let Some(r) = &page.runs else {
        return Response::text(404, "no such page");
    };
    if !run_names(&mut l, r).iter().any(|n| n == name) {
        return Response::text(404, "no such run");
    }
    let run = gather(&mut l, r, name);
    let project_name = page.title.clone().unwrap_or_else(|| title(p).to_string());
    let tabs: Vec<(String, String)> = r.picture.iter().chain(&r.views).cloned().collect();
    // E910: the tab of linked views comes after the others.
    let linked = r.linked.as_ref();
    let chosen: usize = req
        .param("tab")
        .and_then(|t| t.parse().ok())
        .filter(|t| *t < tabs.len() + usize::from(linked.is_some()))
        .unwrap_or(0);
    // `frame=N` opens the replay at step N (the last by default).
    let frame: Option<usize> = req.param("frame").and_then(|f| f.parse().ok());
    let mut body = format!(
        "<h1>{}</h1><p class=lede>{} <span class=sub>{}</span></p>",
        esc(&run.label),
        badges(&run),
        esc(&run.dir),
    );
    if !run.facts.is_empty() {
        body += "<div class=stats>";
        for (k, v) in &run.facts {
            body += &format!(
                "<div class=stat><div class=l>{}</div><div class=v>{}</div></div>",
                esc(k),
                esc(v)
            );
        }
        body += "</div>";
    }
    // The chosen view, drawn here; its replay redraws through the
    // project's own view route.
    let mut main = String::new();
    if !tabs.is_empty() && !l.view_specs {
        main += &views_off(p);
    } else if !tabs.is_empty() {
        main += "<div class=tabs>";
        for (i, (label, _)) in tabs.iter().enumerate() {
            let url = format!("{}?tab={i}", run_url(p, name));
            main += &btn(&url, label, if i == chosen { "on" } else { "" });
        }
        if let Some((label, _)) = linked {
            let i = tabs.len();
            let url = format!("{}?tab={i}", run_url(p, name));
            main += &btn(&url, label, if i == chosen { "on" } else { "" });
        }
        main += "</div>";
    }
    if let Some((_, views)) = linked.filter(|_| chosen == tabs.len() && l.view_specs) {
        let views: Vec<(String, String)> = views
            .iter()
            .map(|(label, v)| (label.clone(), format!("{}/{v}", run.dir)))
            .collect();
        let clauses = match viewspec::clauses_from(&req.query) {
            Ok(c) => c,
            Err(e) => {
                main += &format!("<div class=notice>{}</div>", esc(&e));
                Vec::new()
            }
        };
        main += &format!(
            "<div class=\"panel view\">{}</div>",
            crate::linked::grid(
                &mut l,
                &format!("/p/{}/", p.name),
                &views,
                &auto(),
                frame,
                &clauses,
                "Drag across a chart to pick a stretch of it, or click a legend entry; the other views show what lies in it.",
            )
        );
    } else if !tabs.is_empty() && l.view_specs {
        let path = format!("{}/{}", run.dir, tabs[chosen].1);
        let drawn = match read_text(&mut l, &path) {
            Some(t) => viewspec::draw(&mut l, &t, &auto(), frame),
            None => Err(format!("no view {path}")),
        };
        let open = btn(
            &format!("/p/{}/view?path={}", p.name, enc(&path)),
            "Open the view",
            "",
        );
        match drawn {
            Ok(d) if !d.frames.is_empty() => {
                let labels = Json::Arr(d.frames.iter().map(|f| Json::Str(f.clone())).collect());
                main += &format!(
                    "<div class=\"panel view\"><div class=viewbox id=chart>{}</div><div class=controls>\
<button class=\"btn primary\" type=button id=play onclick=\"play()\">Play</button>\
<input type=range id=frame min=0 max={} value={} oninput=\"show(+this.value)\"><span class=lab id=framelabel>{}</span>{open}</div></div>\
<script>const VIEW={},BASE={},LABELS={};{RUN_SCRIPT}</script>",
                    d.svg,
                    d.frames.len() - 1,
                    d.frame,
                    esc(&d.frames[d.frame]),
                    in_script(&Json::Str(path.clone()).encode()),
                    in_script(&Json::Str(format!("/p/{}/", p.name)).encode()),
                    in_script(&labels.encode()),
                );
            }
            Ok(d) => {
                main += &format!(
                    "<div class=\"panel view\"><div class=viewbox id=chart>{}</div><div class=controls><span class=grow></span>{open}</div></div>",
                    d.svg
                );
            }
            Err(e) => main += &format!("<div class=notice>{}</div>", esc(&e)),
        }
    }
    // Beside it: what made the run, and whether its spec has changed.
    let mut side = String::from("<div class=panel><h3>Made from</h3>");
    match &run.source {
        Some((src, Some(c))) if c.is_empty() => {
            side += &format!(
                "<div class=\"state same\">The same spec as {} now.</div>",
                esc(src)
            )
        }
        Some((src, Some(c))) => {
            const SHOWN: usize = 8;
            let mut list: String = c
                .iter()
                .take(SHOWN)
                .map(|l| format!("<li>{}</li>", esc(l)))
                .collect();
            if c.len() > SHOWN {
                list += &format!("<li>and {} more</li>", c.len() - SHOWN);
            }
            side += &format!(
                "<div class=\"state diff\">{} has changed since this run. Run it again to see the new result.<ul>{list}</ul></div>",
                esc(src)
            )
        }
        Some((src, None)) => {
            side += &format!(
                "<div class=\"state none\">Nothing to compare with: {} is not in the project.</div>",
                esc(src)
            )
        }
        None => {}
    }
    if !run.annotations.is_empty() {
        side += "<dl class=made>";
        for (k, v) in &run.annotations {
            let k = k.rsplit('/').next().unwrap_or(k);
            side += &format!("<dt>{}</dt><dd>{}</dd>", esc(k), esc(v));
        }
        side += "</dl>";
    }
    match &run.spec_text {
        Some(t) => side += &format!("<pre class=spec>{}</pre>", yaml_html(t)),
        None => side += "<p>No spec kept with this run.</p>",
    }
    let mut btns = Vec::new();
    if let Some((src, _)) = &run.source {
        let (verb, route) = match role {
            Role::Read => ("View", "file"),
            _ => ("Edit", "edit"),
        };
        btns.push(btn(
            &format!("/p/{}/{route}?path={}", p.name, enc(src)),
            &format!("{verb} the spec"),
            "",
        ));
    }
    btns.push(btn(
        &format!("/p/{}/?dir={}", p.name, enc(&run.dir)),
        "The run's files",
        "",
    ));
    side += &format!("<div class=btns>{}</div></div>", btns.join(""));
    // E910: linked views take the page's width, what made the run under them.
    let split = if linked.is_some() && chosen == tabs.len() {
        "\"split wide\""
    } else {
        "split"
    };
    body += &format!("<div class={split}><div>{main}</div><div>{side}</div></div>");
    shell(
        &format!("{} · {project_name}", run.label),
        &[
            (format!("/projects/{}", p.name), project_name.clone()),
            (String::new(), run.label.clone()),
        ],
        &body,
    )
}

/// E900: the run page's replay: Play steps the slider, each frame drawn by
/// the project's view route.
const RUN_SCRIPT: &str = r#"
let playing = false;
async function show(i) {
  document.getElementById('frame').value = i;
  document.getElementById('framelabel').textContent = LABELS[i];
  const r = await fetch(BASE + 'view?path=' + encodeURIComponent(VIEW) + '&as=svg&set.style.scheme=auto&frame=' + i);
  if (r.ok) document.getElementById('chart').innerHTML = await r.text();
}
async function play() {
  const f = document.getElementById('frame'), b = document.getElementById('play');
  if (playing) { playing = false; return; }
  playing = true; b.textContent = 'Pause';
  let i = +f.value >= +f.max ? 0 : +f.value;
  while (playing) {
    await show(i);
    await new Promise(r => setTimeout(r, 120));
    if (i >= +f.max) break;
    i += 1;
  }
  playing = false; b.textContent = 'Play';
}
"#;
