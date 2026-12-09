//! Linked views (E910): views drawn together on one page share named
//! selections. A view writes one by its `select.NAME.*` keys (a drag across
//! its x, a click on a legend entry) and reads one by its `filter.NAME.*`
//! keys; the page keeps the selections (in its address, as `sel.NAME.VIEW`
//! pairs) and sends them with each request, so the server keeps no state of
//! its own. A change asks `views` for the views it reaches; each is drawn
//! again from the tree's data with the clauses compiled into filters on its
//! sources, and comes back as a patch for its element, in the manner of
//! Datastar's `patch-elements` over `text/event-stream`. Drawings are kept
//! by what names them (the tree, the view's text, the query and the clauses
//! that reach it), so the same brush twice is drawn once. Nothing changes
//! for a view that names no selection.

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ikam_kernel::Id;

use crate::http::{Request, Response, esc};
use crate::json::Json;
use crate::live::{Live, norm};
use crate::viewspec::{self, Clause, Selection};

/// Views one page links.
pub const MAX_VIEWS: usize = 12;
/// Drawings kept, and their bytes.
const KEEP: usize = 256;
const KEEP_BYTES: usize = 32 << 20;

static CACHE: Mutex<VecDeque<(Id, Arc<String>)>> = Mutex::new(VecDeque::new());

fn cached(key: Id) -> Option<Arc<String>> {
    let mut c = CACHE.lock().unwrap();
    let i = c.iter().position(|(k, _)| *k == key)?;
    let hit = c.remove(i)?;
    let svg = hit.1.clone();
    c.push_back(hit);
    Some(svg)
}

fn keep(key: Id, svg: Arc<String>) {
    let mut c = CACHE.lock().unwrap();
    c.retain(|(k, _)| *k != key);
    c.push_back((key, svg));
    while c.len() > KEEP || c.iter().map(|(_, s)| s.len()).sum::<usize>() > KEEP_BYTES {
        if c.pop_front().is_none() {
            break;
        }
    }
}

/// What one request for views drew.
#[derive(Debug, Default, PartialEq)]
pub struct Counts {
    pub drawn: usize,
    pub cached: usize,
    pub skipped: usize,
}

/// One view drawn as `client` on a page with these clauses, from the cache
/// when the same view, query and clauses were drawn over the same tree.
pub fn drawing(
    l: &mut Live,
    path: &str,
    text: &str,
    set: &[(String, String)],
    frame: Option<usize>,
    clauses: &[Clause],
    counts: &mut Counts,
) -> Result<Arc<String>, String> {
    let (reads, writes) = viewspec::selections_of(text);
    let mut reaching: Vec<Clause> = clauses
        .iter()
        .filter(|c| reads.contains(&c.selection) || writes.contains(&c.selection))
        .cloned()
        .collect();
    reaching.sort_by(|a, b| (&a.selection, &a.client).cmp(&(&b.selection, &b.client)));
    let mut name = format!(
        "ikam E910 views\n{}\n{path}\n{text}\nset={set:?}\nframe={frame:?}\n",
        l.work
    );
    for c in &reaching {
        writeln!(name, "{}\t{}\t{}", c.selection, c.client, c.json()).unwrap();
    }
    let key = Id::of(name.as_bytes());
    if let Some(svg) = cached(key) {
        counts.cached += 1;
        return Ok(svg);
    }
    let sel = Selection {
        client: path.to_string(),
        clauses: reaching,
    };
    let d = viewspec::draw_with(l, text, set, frame, &sel)?;
    counts.drawn += 1;
    let svg = Arc::new(d.svg);
    // A drawing that read a share, a draft or the commits is not named by
    // the tree alone, so it is not kept.
    if !d.outside {
        keep(key, svg.clone());
    }
    Ok(svg)
}

/// A patch of the element `selector`'s content, as an event.
fn patch(out: &mut String, selector: &str, html: &str) {
    out.push_str("event: datastar-patch-elements\ndata: selector ");
    out.push_str(selector);
    out.push_str("\ndata: mode inner\n");
    for line in html.split('\n') {
        out.push_str("data: elements ");
        out.push_str(line.trim_end_matches('\r'));
        out.push('\n');
    }
    out.push('\n');
}

/// The views a page names (`path=` each), in order.
pub fn paths_of(req: &Request) -> Result<Vec<String>, String> {
    let paths: Vec<String> = req.params("path").iter().map(|p| norm(p)).collect();
    if paths.is_empty() || paths.len() > MAX_VIEWS {
        return Err(format!("name 1 to {MAX_VIEWS} views, each as path="));
    }
    Ok(paths)
}

/// `GET views?path=A&path=B...[&frame=N][&set.KEY=V]...[&sel.S.VIEW=C]...
/// [&changed=S&by=VIEW[&own=1]]`: the views of a page of linked views, each
/// drawn with the page's selections as the view at its path, as a stream of
/// patches, one for the element `#lv-I` of each view (I its place among the
/// paths) that the change reaches: a view that reads the selection `S`,
/// unless it wrote the change and leaves its own clause out (crossfilter),
/// and with `own=1` the view that wrote it (its picked entries are drawn).
/// Without `changed`, every view. A last `ikam-done` event counts the views
/// drawn, taken from the cache and left alone, and the time taken.
pub fn route(
    l: &mut Live,
    req: &Request,
    set: &[(String, String)],
    frame: Option<usize>,
) -> Response {
    let started = Instant::now();
    let r = (|| -> Result<Response, String> {
        let paths = paths_of(req)?;
        let clauses = viewspec::clauses_from(&req.query)?;
        let changed = req.param("changed");
        let by = req.param("by").map(|b| norm(&b));
        let own = req.param("own").is_some();
        let mut out = String::new();
        let mut counts = Counts::default();
        for (i, path) in paths.iter().enumerate() {
            let text = match crate::ui::view_text(l, path) {
                Ok((t, _)) => t,
                Err(e) => {
                    patch(
                        &mut out,
                        &format!("#lv-{i}"),
                        &format!("<p class=notice>{}</p>", esc(&e)),
                    );
                    continue;
                }
            };
            if let Some(c) = &changed {
                let (reads, writes) = viewspec::selections_of(&text);
                let wrote = by.as_deref() == Some(path.as_str());
                let reaches = (reads.contains(c) && (!wrote || viewspec::reads_own(&text, c)))
                    || (own && wrote && writes.contains(c));
                if !reaches {
                    counts.skipped += 1;
                    continue;
                }
            }
            let html = match drawing(l, path, &text, set, frame, &clauses, &mut counts) {
                Ok(svg) => svg,
                Err(e) => Arc::new(format!("<p class=notice>{}</p>", esc(&e))),
            };
            patch(&mut out, &format!("#lv-{i}"), &html);
        }
        let done = Json::Obj(vec![
            ("drawn".into(), Json::Num(counts.drawn as f64)),
            ("cached".into(), Json::Num(counts.cached as f64)),
            ("skipped".into(), Json::Num(counts.skipped as f64)),
            (
                "ms".into(),
                Json::Num((started.elapsed().as_secs_f64() * 1e4).round() / 10.0),
            ),
        ]);
        writeln!(out, "event: ikam-done\ndata: {}\n", done.encode()).unwrap();
        Ok(Response::new(200)
            .body("text/event-stream; charset=utf-8", out)
            .with("Cache-Control", "no-store"))
    })();
    r.unwrap_or_else(|e| Response::text(422, e))
}

/// The page's own state, written into its script.
fn script_json(s: &str) -> String {
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Views drawn side by side as one page of linked views: each with its
/// label over it, drawn with the page's selections in `#lv-I`, a replay
/// slider when one of them replays, a way to clear the selections, and the
/// script that turns a drag or a click into a clause and patches the views
/// it reaches through `BASE`views.
#[allow(clippy::too_many_arguments)]
pub fn grid(
    l: &mut Live,
    base: &str,
    views: &[(String, String)],
    set: &[(String, String)],
    frame: Option<usize>,
    clauses: &[Clause],
    hint: &str,
) -> String {
    let mut figs = String::new();
    let mut labels: Option<(Vec<String>, usize)> = None;
    let mut counts = Counts::default();
    let mut selections = BTreeSet::new();
    for (i, (label, path)) in views.iter().enumerate() {
        // As `views` names it, so a clause's view is the same on both.
        let path = &norm(path);
        let drawn = crate::ui::view_text(l, path).and_then(|(text, _)| {
            let (reads, writes) = viewspec::selections_of(&text);
            selections.extend(reads.into_iter().chain(writes));
            if labels.is_none() && text.contains("replay") {
                // The replay's labels, from the first view that replays.
                if let Ok(d) = viewspec::draw(l, &text, set, frame)
                    && !d.frames.is_empty()
                {
                    labels = Some((d.frames, d.frame));
                }
            }
            drawing(l, path, &text, set, frame, clauses, &mut counts)
        });
        let inner = match drawn {
            Ok(svg) => svg.to_string(),
            Err(e) => format!("<p class=notice>{}</p>", esc(&e)),
        };
        write!(
            figs,
            "<figure class=lv><figcaption>{}</figcaption><div class=viewbox id=lv-{i} data-path=\"{}\">{inner}</div></figure>",
            esc(label),
            esc(path)
        )
        .unwrap();
    }
    let mut controls = String::new();
    if let Some((ls, at)) = &labels {
        write!(
            controls,
            "<button class=\"btn primary\" type=button id=lplay>Play</button>\
<input type=range id=lframe min=0 max={} value={at}><span class=lab id=lframelabel>{}</span>",
            ls.len() - 1,
            esc(&ls[*at])
        )
        .unwrap();
    }
    write!(
        controls,
        "<span class=grow></span><button class=btn type=button id=lclear{}>Clear the selection</button>",
        if clauses.is_empty() { " disabled" } else { "" }
    )
    .unwrap();
    let sel = Json::Obj(
        clauses
            .iter()
            .filter(|c| selections.contains(&c.selection))
            .map(|c| {
                (
                    format!("{}.{}", c.selection, c.client),
                    crate::json::parse(&c.json()).unwrap_or(Json::Null),
                )
            })
            .collect(),
    );
    let state = Json::Obj(vec![
        ("base".into(), Json::Str(base.to_string())),
        (
            "paths".into(),
            Json::Arr(views.iter().map(|(_, p)| Json::Str(norm(p))).collect()),
        ),
        (
            "set".into(),
            Json::Obj(
                set.iter()
                    .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                    .collect(),
            ),
        ),
        (
            "labels".into(),
            Json::Arr(
                labels
                    .iter()
                    .flat_map(|(ls, _)| ls.iter().map(|l| Json::Str(l.clone())))
                    .collect(),
            ),
        ),
        (
            "frame".into(),
            match (&labels, frame) {
                (Some((_, at)), _) => Json::Num(*at as f64),
                (None, _) => Json::Null,
            },
        ),
        ("sel".into(), sel),
    ]);
    format!(
        "<style>{CSS}</style><p class=hint>{}</p><div class=linked>{figs}</div><div class=\"controls lcontrols\">{controls}</div>\
<script>const LINK={};{SCRIPT}</script>",
        esc(hint),
        script_json(&state.encode())
    )
}

/// Two to a row on a wide page, one on a narrow one.
const CSS: &str = ".linked{display:flex;flex-wrap:wrap;gap:16px;margin:12px 0}\
.linked figure{margin:0;min-width:0;flex:1 1 380px;max-width:calc(50% - 8px)}\
@media(max-width:900px){.linked figure{max-width:100%}}.linked figcaption{font-weight:600;margin:0 0 6px}\
.linked svg{display:block;width:100%;height:auto;touch-action:none;-webkit-user-select:none;user-select:none}\
.lcontrols{display:flex;gap:10px;align-items:center;flex-wrap:wrap}";

/// The page's side: a drag across a view's `.ikam-area` writes a range
/// clause, a click on an `.ikam-pick` entry toggles a value; each change
/// asks for the views it reaches, one request at a time (the newest change
/// waits, older ones are dropped), and patches them in by id. The page's
/// address keeps its selections and frame, so a reload or a shared link
/// draws the same.
const SCRIPT: &str = r#"
(() => {
const L = LINK, sel = new Map(Object.entries(L.sel));
let frame = L.frame, busy = false, pending = null, drag = null;
const clearBtn = document.getElementById('lclear');
function query(changed, by, own) {
  const q = L.paths.map(p => 'path=' + encodeURIComponent(p));
  for (const [k, v] of Object.entries(L.set)) q.push('set.' + encodeURIComponent(k) + '=' + encodeURIComponent(v));
  for (const [k, c] of sel) q.push('sel.' + encodeURIComponent(k) + '=' + encodeURIComponent(JSON.stringify(c)));
  if (frame !== null) q.push('frame=' + frame);
  if (changed) { q.push('changed=' + encodeURIComponent(changed), 'by=' + encodeURIComponent(by)); if (own) q.push('own=1'); }
  return q.join('&');
}
function remember() {
  const u = new URL(location.href);
  for (const k of [...u.searchParams.keys()]) if (k.startsWith('sel.') || k == 'frame') u.searchParams.delete(k);
  for (const [k, c] of sel) u.searchParams.set('sel.' + k, JSON.stringify(c));
  if (frame !== null) u.searchParams.set('frame', frame);
  history.replaceState(null, '', u);
  if (clearBtn) clearBtn.disabled = sel.size == 0;
}
function apply(text) {
  for (const ev of text.split('\n\n')) {
    let name = '', selector = '';
    const html = [];
    for (const line of ev.split('\n')) {
      if (line.startsWith('event: ')) name = line.slice(7);
      else if (line.startsWith('data: selector ')) selector = line.slice(15);
      else if (line.startsWith('data: elements ')) html.push(line.slice(15));
    }
    if (name == 'datastar-patch-elements' && selector) {
      const el = document.querySelector(selector);
      if (el) el.innerHTML = html.join('\n');
    }
  }
}
async function redraw(changed, by, own) {
  if (busy) {
    const same = pending && pending[0] == changed && pending[1] == by;
    pending = !pending || same ? [changed, by, own || (pending && pending[2])] : [null, null, false];
    return;
  }
  busy = true;
  try {
    const r = await fetch(L.base + 'views?' + query(changed, by, own));
    if (r.ok) apply(await r.text());
  } catch (e) {
  } finally {
    busy = false;
    if (pending) { const [c, b, o] = pending; pending = null; redraw(c, b, o); }
  }
}
function svgX(svg, ev) {
  const pt = svg.createSVGPoint();
  pt.x = ev.clientX; pt.y = ev.clientY;
  return pt.matrixTransform(svg.getScreenCTM().inverse()).x;
}
const nums = s => s.split(' ').map(Number);
document.addEventListener('pointerdown', ev => {
  const area = ev.target.closest && ev.target.closest('.ikam-area');
  if (!area) return;
  const g = area.parentNode, svg = area.ownerSVGElement, box = g.closest('[data-path]');
  const [p0, p1] = nums(g.dataset.ikamPx), [d0, d1] = nums(g.dataset.ikamDx), [y0, y1] = nums(g.dataset.ikamPy);
  let rect = g.querySelector('.ikam-brush');
  if (!rect) {
    rect = document.createElementNS('http://www.w3.org/2000/svg', 'rect');
    for (const [k, v] of [['class', 'ikam-brush'], ['fill', 'currentColor'], ['fill-opacity', '0.08'], ['stroke', 'currentColor'], ['stroke-dasharray', '4 3'], ['y', y0], ['height', y1 - y0]]) rect.setAttribute(k, v);
    g.insertBefore(rect, area);
  }
  const clamp = x => Math.min(p1, Math.max(p0, x));
  drag = {g, svg, box, rect, clamp, start: clamp(svgX(svg, ev)), p0, p1, d0, d1};
  area.setPointerCapture(ev.pointerId);
  ev.preventDefault();
  move(ev);
});
function move(ev) {
  if (!drag) return;
  const d = drag, x = d.clamp(svgX(d.svg, ev)), a = Math.min(d.start, x), b = Math.max(d.start, x);
  d.rect.setAttribute('x', a); d.rect.setAttribute('width', Math.max(1, b - a));
  const name = d.g.dataset.ikamSel, key = name + '.' + d.box.dataset.path;
  const val = px => +(d.d0 + (px - d.p0) / (d.p1 - d.p0) * (d.d1 - d.d0)).toPrecision(6);
  const had = sel.has(key);
  if (b - a < 3) sel.delete(key); else sel.set(key, {field: d.g.dataset.ikamField, range: [val(a), val(b)]});
  if (had || sel.has(key)) redraw(name, d.box.dataset.path);
}
document.addEventListener('pointermove', move);
document.addEventListener('pointerup', ev => {
  if (!drag) return;
  const d = drag;
  move(ev);
  drag = null;
  if (!sel.has(d.g.dataset.ikamSel + '.' + d.box.dataset.path)) d.rect.remove();
  remember();
});
document.addEventListener('click', ev => {
  const g = ev.target.closest && ev.target.closest('.ikam-pick');
  if (!g) return;
  const box = g.closest('[data-path]'), name = g.dataset.ikamSel, key = name + '.' + box.dataset.path;
  const c = sel.get(key) || {field: g.dataset.ikamField, in: []}, v = g.dataset.ikamValue, i = c.in.indexOf(v);
  if (i >= 0) c.in.splice(i, 1); else c.in.push(v);
  if (c.in.length) sel.set(key, c); else sel.delete(key);
  remember();
  redraw(name, box.dataset.path, true);
});
if (clearBtn) clearBtn.addEventListener('click', () => {
  sel.clear();
  for (const r of document.querySelectorAll('.linked .ikam-brush')) r.remove();
  remember();
  redraw(null);
});
const f = document.getElementById('lframe'), lab = document.getElementById('lframelabel'), play = document.getElementById('lplay');
function show(i) { frame = i; f.value = i; lab.textContent = L.labels[i]; remember(); return redraw(null); }
if (f) {
  f.addEventListener('input', () => show(+f.value));
  let playing = false;
  play.addEventListener('click', async () => {
    if (playing) { playing = false; return; }
    playing = true; play.textContent = 'Pause';
    let i = +f.value >= +f.max ? 0 : +f.value;
    while (playing) {
      await show(i);
      await new Promise(r => setTimeout(r, 160));
      if (i >= +f.max) break;
      i += 1;
    }
    playing = false; play.textContent = 'Play';
  });
}
})();
"#;
