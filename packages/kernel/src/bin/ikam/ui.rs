//! The web page of `ikam live`: browse the current tree, open, edit, upload,
//! rename and delete files, search, ask questions, and see what changed.
//! Changes go through the WebDAV endpoint (`fetch` with PUT, DELETE, MOVE),
//! the same path a mounted folder takes. `/api/...` answers in JSON, for
//! scripts and the live bench.

use std::sync::Mutex;
use std::time::Instant;

use ikam_kernel::{Id, Kind};

use crate::http::{Request, Response, enc, esc};
use crate::json::{Json, quote};
use crate::live::{self, Live, humantime, norm};
use crate::{ask, corpus, json as jsonfmt, mcp, serve, text, viewspec};

const PREVIEW: usize = 256 * 1024;

pub fn handle(live: &Mutex<Live>, req: &Request) -> Response {
    STUDIO.with(|s| s.set(live.lock().unwrap().studio));
    let route = req.path.trim_start_matches('/');
    let (name, rest) = route.split_once('/').unwrap_or((route, ""));
    let result = match (req.method.as_str(), name) {
        ("GET", "") => dir_page(
            &mut live.lock().unwrap(),
            &req.param("dir").unwrap_or_default(),
        ),
        ("GET", "file") => {
            let mut l = live.lock().unwrap();
            match rest.parse::<Id>() {
                Ok(id) => file_page(&mut l, None, id),
                Err(_) => {
                    let path = norm(&req.param("path").unwrap_or_default());
                    match l.stat(&path) {
                        Ok(Some((Kind::File, id))) => file_page(&mut l, Some(&path), id),
                        Ok(_) => Err(format!("no file {path}")),
                        Err(e) => Err(e),
                    }
                }
            }
        }
        ("GET", "edit") => edit_page(
            &mut live.lock().unwrap(),
            &req.param("path").unwrap_or_default(),
        ),
        ("GET", "search") => {
            search_page(&live.lock().unwrap(), &req.param("q").unwrap_or_default())
        }
        ("GET", "ask") => ask_page(
            live,
            &req.param("q").unwrap_or_default(),
            req.param("llm").is_some(),
        ),
        ("GET", "log") => log_page(&mut live.lock().unwrap()),
        ("GET", "stats") => stats_page(&live.lock().unwrap()),
        ("GET", "view") => return view_route(live, req),
        ("GET", "views") => {
            let mut l = live.lock().unwrap();
            if !l.view_specs {
                return Response::text(404, VIEWS_OFF);
            }
            let (set, frame) = view_query(req);
            return crate::linked::route(&mut l, req, &set, frame);
        }
        ("GET", "linked") => return linked_page(live, req),
        ("GET", "design") => return design_route(live, req),
        ("GET", "studio") => {
            let l = live.lock().unwrap();
            if !l.studio {
                return Response::text(404, crate::studio::OFF);
            }
            return crate::studio::page(
                &req.param("open").unwrap_or_default(),
                may_write(),
                l.render_tools,
                l.spec_patches,
            );
        }
        ("GET", "api") => return api(live, rest, req),
        ("POST", "api") => return api(live, rest, req),
        _ => return Response::text(404, "no such page"),
    };
    match result {
        Ok(r) => r,
        Err(e) => Response::new(404).body(
            "text/html; charset=utf-8",
            page("Not found", &format!("<p>{}</p>", esc(&e))),
        ),
    }
}

thread_local! {
    /// E608: whether the page is drawn for a host project's owner, who
    /// manages its shares (`GET /shares/page`); set by the host for the
    /// call. Outside a host, and for other users, the nav has no link.
    static OWNER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// E609: whether the page is drawn for a project on a host, whose
    /// users see what other projects share with it (`GET /shared`).
    static HOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// E611: what the user a page is drawn for may do: change the project,
    /// and run its maintenance (repack). A host sets both for each call
    /// from the user's role; outside a host the one user does both.
    static RIGHTS: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((true, true)) };
    /// E615: whether the studio is on, so the nav links it.
    static STUDIO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// E608: run `f` with the nav linking the shares page when `owner`.
pub fn with_owner<T>(owner: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            OWNER.with(|o| o.set(self.0));
        }
    }
    let _reset = Reset(OWNER.with(|o| o.replace(owner)));
    f()
}

/// E609: run `f` with the nav linking what other projects share.
pub fn hosted<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            HOSTED.with(|o| o.set(self.0));
        }
    }
    let _reset = Reset(HOSTED.with(|o| o.replace(true)));
    f()
}

/// E611: run `f` with pages drawn for a user who may `write` and
/// `maintain`; controls the user may not use are left off the pages.
pub fn with_rights<T>(write: bool, maintain: bool, f: impl FnOnce() -> T) -> T {
    struct Reset((bool, bool));
    impl Drop for Reset {
        fn drop(&mut self) {
            RIGHTS.with(|r| r.set(self.0));
        }
    }
    let _reset = Reset(RIGHTS.with(|r| r.replace((write, maintain))));
    f()
}

/// E611: whether the page's user may change the project.
fn may_write() -> bool {
    RIGHTS.with(|r| r.get().0)
}

/// E611: what a page says in place of the controls a reader may not use.
const READ_ONLY: &str = "<p class=ev>You may read this project but not change it.</p>";

pub fn page(title: &str, body: &str) -> Vec<u8> {
    let shares = if OWNER.with(|o| o.get()) {
        " · <a href=\"shares/page\">shares</a>"
    } else {
        ""
    };
    let studio = if STUDIO.with(|o| o.get()) {
        " · <a href=\"studio\">studio</a>"
    } else {
        ""
    };
    let shared = if HOSTED.with(|o| o.get()) {
        " · <a href=\"shared\">shared with us</a>"
    } else {
        ""
    };
    format!(
        "<!doctype html><meta charset=utf-8><base href=\"/\"><meta name=viewport content=\"width=device-width\"><title>{t}</title><style>{}{EXTRA}</style>\
<nav><a href=\"./\">files</a> · <a href=\"log\">changes</a> · <a href=\"stats\">store</a>{studio}{shares}{shared}\
<form action=\"search\"><input name=q placeholder=\"search text\"></form>\
<form action=\"ask\"><input name=q placeholder=\"ask a question\" size=30></form></nav><h1>{t}</h1>{body}<script>{SCRIPT}</script>",
        serve::STYLE,
        t = esc(title),
    )
    .into_bytes()
}

fn html(title: &str, body: &str) -> Response {
    Response::new(200).body("text/html; charset=utf-8", page(title, body))
}

const EXTRA: &str = "nav{display:flex;gap:.6rem;align-items:center;flex-wrap:wrap}nav form{margin:0}\
button{font:inherit}textarea{width:100%;font:13px/1.4 ui-monospace,monospace}.ev{font:12px ui-monospace,monospace;color:#777}\
.bar{display:flex;gap:.5rem;flex-wrap:wrap;margin:.5rem 0}\
.issues{border-left:3px solid #c62828;padding:.1rem .7rem;margin:.5rem 0}.issues p{margin:.3rem 0}";

/// Edits through WebDAV; the mutating API calls carry `X-Ikam: 1`, which a
/// cross-site form cannot send. A refused edit shows the host's reason
/// with its status (E614), cut to 300 characters.
const SCRIPT: &str = r#"
async function dav(method, path, body, headers, also) {
  const r = await fetch('dav/' + path.split('/').map(encodeURIComponent).join('/'),
    {method, body, headers: Object.assign({'X-Ikam': '1'}, headers || {})});
  if (!r.ok && !(also || []).includes(r.status)) {
    const why = (await r.text()).trim().slice(0, 300);
    alert(method + ' ' + path + ': ' + r.status + (why ? ' ' + why : ''));
    throw r.status;
  }
  return r;
}
async function api(name) {
  const r = await fetch('api/' + name, {method: 'POST', headers: {'X-Ikam': '1'}});
  const t = await r.text(); alert(t); location.reload();
}
async function upload(dir, input) {
  for (const f of input.files) {
    const p = (dir ? dir + '/' : '') + f.name;
    const r = await dav('PUT', p, f, {'If-None-Match': '*'}, [412]);
    if (r.status == 412 && confirm(p + ' is already there. Replace it?')) await dav('PUT', p, f);
  }
  location.reload();
}
async function newfile(dir) {
  const n = prompt('New file name'); if (!n) return;
  const p = (dir ? dir + '/' : '') + n;
  const r = await dav('PUT', p, '', {'If-None-Match': '*'}, [412]);
  if (r.status == 412) alert(p + ' is already there, so it opens as it is.');
  location = 'edit?path=' + encodeURIComponent(p);
}
async function newdir(dir) {
  const n = prompt('New folder name'); if (!n) return;
  await dav('MKCOL', (dir ? dir + '/' : '') + n); location.reload();
}
async function rm(p) { if (confirm('Delete ' + p + '?')) { await dav('DELETE', p); location.reload(); } }
async function mv(p) {
  const to = prompt('Move or rename to', p); if (!to || to == p) return;
  const r = await dav('MOVE', p, null, {Overwrite: 'F', Destination: new URL('dav/' + to.split('/').map(encodeURIComponent).join('/'), document.baseURI).pathname}, [412]);
  if (r.status == 412) { alert(to + ' is already there, so nothing moved.'); return; }
  location.reload();
}
// E911: a spec's whole text through the patch route: checked, drawn and
// written as its next version, or its issues shown under the box.
async function patchSave(p, text, tag, box) {
  const r = await fetch('api/patch?path=' + encodeURIComponent(p), {method: 'POST',
    headers: {'X-Ikam': '1', 'Content-Type': 'application/json'},
    body: JSON.stringify({text: text, expect: tag || 'new'})});
  let a = null;
  try { a = await r.json(); } catch (e) {}
  if (r.ok) return true;
  if (r.status == 409) {
    alert(p + ' changed after you opened it, so your text was not saved. It is still in the box: copy it, then open the file again to see the other change.');
    return false;
  }
  let el = document.getElementById('issues');
  if (!el) {
    el = document.createElement('div');
    el.id = 'issues'; el.className = 'issues'; el.setAttribute('role', 'alert');
    box.after(el);
  }
  const list = a && a.issues && a.issues.length ? a.issues : [{path: '', message: 'not saved (' + r.status + ')'}];
  const line = (t, c) => { const e = document.createElement('p'); e.textContent = t; if (c) e.className = c; return e; };
  el.replaceChildren(line('Not saved. Fix these, then save again:'),
    ...list.map(i => line((i.path ? i.path + ': ' : '') + i.message, 'ev')));
  return false;
}
async function save(p, tag, patched) {
  const box = document.getElementById('body');
  if (patched && /\.ya?ml$/.test(p) && /^apiVersion:[ \t]*ikam\/v1[ \t]*$/m.test(box.value)) {
    if (await patchSave(p, box.value, tag, box)) location = 'file?path=' + encodeURIComponent(p);
    return;
  }
  const r = await dav('PUT', p, box.value,
    tag ? {'If-Match': '"' + tag + '"'} : {'If-None-Match': '*'}, [412]);
  if (r.status == 412) {
    alert(p + ' changed after you opened it, so your text was not saved. It is still in the box: copy it, then open the file again to see the other change.');
    return;
  }
  location = 'file?path=' + encodeURIComponent(p);
}
"#;

/// E911: the third argument of a page's `save`, which sends a spec's text
/// through the patch route when spec patches are on.
fn patched(l: &Live) -> &'static str {
    if l.spec_patches { ", 1" } else { "" }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.into()
    } else {
        format!("{dir}/{name}")
    }
}

fn js(s: &str) -> String {
    esc(&quote(s))
}

/// E602: `s` as a JavaScript string inside a `<script>` element, where
/// character references are not decoded (unlike `js`, which is for
/// attributes): JSON with `<`, `>`, `&` and the two line separators
/// escaped, so no text can close the element or break the script.
fn js_in_script(s: &str) -> String {
    quote(s)
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn dir_page(l: &mut Live, dir: &str) -> Result<Response, String> {
    let dir = norm(dir);
    let tree = match l.stat(&dir)? {
        Some((Kind::Tree, id)) => id,
        _ => return Err(format!("no folder {dir}")),
    };
    let entries = l.entries(&tree)?;
    let mut crumbs = "<a href=\"./\">/</a>".to_string();
    let mut acc = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        acc = join(&acc, part);
        crumbs += &format!(" <a href=\"?dir={}\">{}</a> /", enc(&acc), esc(part));
    }
    let (write, maintain) = RIGHTS.with(|r| r.get());
    let repack = if maintain {
        "<button onclick=\"api('repack')\">Repack</button>"
    } else {
        ""
    };
    let bar = if write {
        format!(
            "<div class=bar><label><button onclick=\"this.nextElementSibling.click()\">Upload</button><input type=file multiple hidden onchange='upload({d},this)'></label>\
<button onclick='newfile({d})'>New file</button><button onclick='newdir({d})'>New folder</button>\
<button onclick=\"api('commit')\">Commit now ({})</button>{repack}</div>",
            l.pending(),
            d = js(&dir),
        )
    } else {
        READ_ONLY.to_string()
    };
    let mut body = format!("<p>{crumbs}</p>{bar}<table>");
    for e in entries.iter() {
        let path = join(&dir, &e.name);
        let actions = if write {
            format!(
                "<button onclick='mv({p})'>move</button> <button onclick='rm({p})'>delete</button>",
                p = js(&path)
            )
        } else {
            String::new()
        };
        match e.kind {
            Kind::Tree => {
                body += &format!(
                    "<tr><td><a href=\"?dir={}\">{}/</a></td><td></td><td></td><td>{actions}</td></tr>",
                    enc(&path),
                    esc(&e.name)
                )
            }
            Kind::File => {
                let size = l.size(&e.id)?;
                body += &format!(
                    "<tr><td><a href=\"file?path={}\">{}</a></td><td class=n>{size}</td><td class=s>{}</td><td>{actions}</td></tr>",
                    enc(&path),
                    esc(&e.name),
                    humantime(l.mtime(&path))
                )
            }
            Kind::Graph => {}
        }
    }
    body += "</table><h2>Activity</h2>";
    for ev in l.events.iter().rev().take(30) {
        body += &format!("<div class=ev>{}</div>", esc(ev));
    }
    Ok(html(&format!("ikam live: /{dir}"), &body))
}

fn file_page(l: &mut Live, path: Option<&str>, id: Id) -> Result<Response, String> {
    let bytes = l.read(&id)?;
    let mut body = String::new();
    if let Some(path) = path {
        let draw = if l.view_specs && viewspec::is_view(&bytes) {
            format!(" · <a href=\"view?path={}\">draw</a>", enc(path))
        } else if l.view_specs && viewspec::is_data(path) {
            // E604: a new view over this file, next to it, not saved yet.
            format!(
                " · <a href=\"view?path={}&amp;from={}\">new view</a>",
                enc(&free_view_path(l, path)?),
                enc(path)
            )
        } else if l.view_specs && viewspec::is_design(&bytes) {
            // E606: the design's tokens and the views drawn with it.
            format!(" · <a href=\"design?path={}\">design</a>", enc(path))
        } else {
            String::new()
        };
        let (edit, actions) = if may_write() {
            (
                format!(" · <a href=\"edit?path={}\">edit</a>", enc(path)),
                format!(
                    " <button onclick='mv({j})'>move</button> <button onclick='rm({j})'>delete</button>",
                    j = js(path)
                ),
            )
        } else {
            (String::new(), String::new())
        };
        body += &format!(
            "<p class=bar>{} bytes · <a href=\"dav/{p}\">download</a>{edit}{draw}{actions}</p>",
            bytes.len(),
            p = enc(path),
        );
    }
    body += &serve::storage(&l.repo, &id)?;
    if let Some(path) = path {
        let versions = l.versions(path)?;
        if versions.len() > 1 || l.pending() > 0 {
            body += "<details><summary>Versions</summary><table>";
            for (commit, msg, at) in versions {
                let what = match at {
                    Some(v) => format!(
                        "<a href=\"file/{v}\"><code>{}</code></a>",
                        &v.to_hex()[..10]
                    ),
                    None => "deleted".into(),
                };
                body += &format!(
                    "<tr><td><code>{}</code></td><td>{what}</td><td>{}</td></tr>",
                    &commit.to_hex()[..10],
                    esc(&msg)
                );
            }
            body += "</table></details>";
        }
    }
    match std::str::from_utf8(&bytes[..bytes.len().min(PREVIEW)]) {
        Ok(t) => body += &format!("<pre>{}</pre>", esc(t)),
        Err(_) => match l.extracted_text(&id) {
            Some(t) if !t.is_empty() => {
                body += &format!(
                    "<p class=s>Binary file; the text search and questions read:</p><pre>{}</pre>",
                    esc(&t[..floor(&t, PREVIEW)])
                )
            }
            _ => body += "<p>Binary file.</p>",
        },
    }
    let title = path.map_or_else(|| id.to_hex()[..12].to_string(), str::to_string);
    Ok(html(&title, &body))
}

fn floor(s: &str, n: usize) -> usize {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    n
}

fn edit_page(l: &mut Live, path: &str) -> Result<Response, String> {
    let path = norm(path);
    // E587: the page keeps the version it shows, and its save is refused
    // if the file has changed since (someone else's save is not lost).
    let (text, tag) = match l.stat(&path)? {
        Some((Kind::File, id)) => {
            let b = l.read(&id)?;
            let t = String::from_utf8(b.to_vec()).map_err(|_| format!("{path} is not text"))?;
            (t, id.to_hex())
        }
        _ => (String::new(), String::new()),
    };
    Ok(html(
        &format!("edit {path}"),
        &if may_write() {
            format!(
                "<textarea id=body rows=30>{}</textarea><p><button onclick='save({}, {}{})'>Save</button></p>",
                esc(&text),
                js(&path),
                js(&tag),
                patched(l)
            )
        } else {
            format!(
                "{READ_ONLY}<textarea id=body rows=30 readonly>{}</textarea>",
                esc(&text)
            )
        },
    ))
}

fn search_page(l: &Live, q: &str) -> Result<Response, String> {
    let t = Instant::now();
    let (hits, total) = text::search(&l.docs, q, 200);
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let mut body = format!(
        "<p>{total} file(s) or archive member(s) contain “{}” ({ms:.1} ms over {} files).</p>",
        esc(q),
        l.docs.len()
    );
    for h in hits {
        let member = if h.part.is_empty() {
            String::new()
        } else {
            format!(" <span class=s>({})</span>", esc(&h.part))
        };
        body += &format!(
            "<p><a href=\"file?path={}\">{}</a>{member}</p>",
            enc(&h.path),
            esc(&h.path)
        );
        if !h.lines.is_empty() {
            let lines: Vec<String> = h
                .lines
                .iter()
                .map(|(n, s)| format!("{n}: {}", esc(s)))
                .collect();
            body += &format!("<pre>{}</pre>", lines.join("\n"));
        }
    }
    Ok(html(&format!("search {q}"), &body))
}

fn ask_page(live: &Mutex<Live>, q: &str, llm: bool) -> Result<Response, String> {
    let t = Instant::now();
    let (passages, allowed) = {
        let l = live.lock().unwrap();
        (l.retrieve(q, 8), l.llm)
    };
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let mut body = String::new();
    if llm && allowed {
        // The lock is not held while the model writes.
        match ask::answer(q, &passages) {
            Ok(a) => body += &format!("<h2>Answer</h2><pre>{}</pre>", esc(&a)),
            Err(e) => body += &format!("<p>No answer: {}</p>", esc(&e)),
        }
    } else if allowed {
        body += &format!(
            "<p><a href=\"ask?q={}&llm=1\">Write an answer from these sources with Claude</a></p>",
            enc(q)
        );
    }
    body += &format!(
        "<h2>Sources</h2><p class=s>{} passage(s), {ms:.1} ms.</p>",
        passages.len()
    );
    for (i, p) in passages.iter().enumerate() {
        body += &format!(
            "<p><a href=\"file?path={}\">{}</a> <span class=s>score {:.2}</span></p><pre>{}</pre>",
            enc(&p.path),
            esc(&ask::source_label(i + 1, p)),
            p.score,
            esc(&p.text)
        );
    }
    Ok(html(&format!("ask: {q}"), &body))
}

fn log_page(l: &mut Live) -> Result<Response, String> {
    let mut body = format!("<p>{} change(s) not yet committed.</p>", l.pending());
    for (id, msg, changes) in l.history(50)? {
        // E590: the callers a commit names show under its message.
        let by: Vec<&str> = msg
            .lines()
            .filter_map(|x| x.strip_prefix(live::CHANGED_BY))
            .map(str::trim)
            .collect();
        let (head, by) = if l.attribute && !by.is_empty() {
            let head = msg.lines().next().unwrap_or("");
            (head, format!("<p>changed by {}</p>", esc(&by.join(", "))))
        } else {
            (msg.as_str(), String::new())
        };
        body += &format!(
            "<h3><code>{}</code> {}</h3>{by}<pre>",
            &id.to_hex()[..12],
            esc(head)
        );
        for c in changes.iter().take(100) {
            body += &esc(c);
            body.push('\n');
        }
        if changes.len() > 100 {
            body += &format!("… and {} more\n", changes.len() - 100);
        }
        body += "</pre>";
    }
    Ok(html("changes", &body))
}

fn stats_page(l: &Live) -> Result<Response, String> {
    let s =
        corpus::stats(&l.repo, l.head().as_ref(), &mut Default::default()).map_err(corpus::err)?;
    let mut body = format!(
        "<p>{} files ({} distinct-content bytes) at the last commit; {} bytes stored in all ({:.1}%).</p><table>",
        s.files,
        s.input,
        s.stored,
        100.0 * s.stored as f64 / s.input.max(1) as f64
    );
    for (k, (n, b)) in &s.kinds {
        body += &format!("<tr><td>{k}</td><td class=n>{n}</td><td class=n>{b}</td></tr>");
    }
    Ok(html("store", &(body + "</table>")))
}

fn json(v: Json) -> Response {
    Response::new(200).body("application/json", v.encode())
}

fn num(x: f64) -> Json {
    Json::Num(x)
}

/// E360: the agent tools (`ikam mcp`) over HTTP, on the served `Live`.
/// Tools that change nothing answer GET with their arguments in the query;
/// the rest take POST, with a JSON object of arguments as the body (or the
/// query). The answer is `{"text": ..., "error": false}`, or status 400
/// with `"error": true`. Drafts move the whole served session onto the
/// draft until it is promoted or discarded.
fn tool(live: &Mutex<Live>, name: &str, req: &Request) -> Response {
    let known = mcp::tool_list(&live.lock().unwrap());
    let known = known
        .as_arr()
        .iter()
        .any(|t| t.get("name").and_then(Json::as_str) == Some(name));
    if !known {
        return Response::text(404, format!("no tool {name}"));
    }
    let reads = mcp::READ_TOOLS.contains(&name);
    if req.method != "POST" && !reads {
        return Response::text(405, format!("{name} changes the store: send it with POST"));
    }
    let args = if req.method == "POST" && !req.body.is_empty() {
        match std::str::from_utf8(&req.body)
            .map_err(|e| e.to_string())
            .and_then(jsonfmt::parse)
        {
            Ok(a @ Json::Obj(_)) => a,
            Ok(_) => return Response::text(400, "the body must be a JSON object"),
            Err(e) => return Response::text(400, format!("bad JSON: {e}")),
        }
    } else {
        let keys: Vec<&str> = req
            .query
            .split('&')
            .filter_map(|kv| kv.split_once('=').map(|(k, _)| k).or(Some(kv)))
            .filter(|k| !k.is_empty())
            .collect();
        Json::Obj(
            keys.into_iter()
                .filter_map(|k| Some((k.to_string(), Json::Str(req.param(k)?))))
                .collect(),
        )
    };
    let mut session = mcp::Session {
        live: live.lock().unwrap(),
        skills: None,
    };
    let (status, text, error) = match session.call(name, &args) {
        Ok(t) => (200, t, false),
        Err(e) => (400, e, true),
    };
    let body = Json::Obj(vec![
        ("text".into(), Json::Str(mcp::capped(text))),
        ("error".into(), Json::Bool(error)),
    ]);
    Response::new(status).body("application/json", body.encode())
}

fn api(live: &Mutex<Live>, name: &str, req: &Request) -> Response {
    if req.method == "POST" && req.header("x-ikam").is_none() {
        return Response::text(403, "missing X-Ikam header");
    }
    let r = (|| -> Result<Response, String> {
        Ok(match (req.method.as_str(), name) {
            ("GET", "status") => {
                let l = live.lock().unwrap();
                json(Json::Obj(vec![
                    ("files".into(), num(l.files.len() as f64)),
                    ("pending".into(), num(l.pending() as f64)),
                    (
                        "head".into(),
                        l.head().map_or(Json::Null, |h| Json::Str(h.to_hex())),
                    ),
                    ("store_bytes".into(), num(l.store_bytes() as f64)),
                    (
                        "text_bytes".into(),
                        num(l.docs.values().map(|d| d.bytes()).sum::<usize>() as f64),
                    ),
                ]))
            }
            ("GET", "docs") => {
                // Extracted text per file, largest first.
                let l = live.lock().unwrap();
                let mut v: Vec<(&String, usize)> =
                    l.docs.iter().map(|(p, d)| (p, d.bytes())).collect();
                v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                json(Json::Arr(
                    v.into_iter()
                        .map(|(p, n)| Json::Arr(vec![Json::Str(p.clone()), num(n as f64)]))
                        .collect(),
                ))
            }
            ("GET", "search") => {
                let q = req.param("q").unwrap_or_default();
                let l = live.lock().unwrap();
                let t = Instant::now();
                let (hits, total) = text::search(&l.docs, &q, 1000);
                let ms = t.elapsed().as_secs_f64() * 1e3;
                json(Json::Obj(vec![
                    ("total".into(), num(total as f64)),
                    ("ms".into(), num(ms)),
                    (
                        "hits".into(),
                        Json::Arr(
                            hits.into_iter()
                                .map(|h| {
                                    Json::Obj(vec![
                                        ("path".into(), Json::Str(h.path)),
                                        ("part".into(), Json::Str(h.part)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ]))
            }
            ("GET", "ask") => {
                let q = req.param("q").unwrap_or_default();
                let (passages, ms) = {
                    let l = live.lock().unwrap();
                    let t = Instant::now();
                    let p = l.retrieve(&q, 8);
                    (p, t.elapsed().as_secs_f64() * 1e3)
                };
                let answer = if req.param("llm").is_some() && live.lock().unwrap().llm {
                    Some(ask::answer(&q, &passages))
                } else {
                    None
                };
                let mut fields = vec![
                    ("ms".into(), num(ms)),
                    (
                        "sources".into(),
                        Json::Arr(
                            passages
                                .iter()
                                .map(|p| {
                                    Json::Obj(vec![
                                        ("path".into(), Json::Str(p.path.clone())),
                                        ("part".into(), Json::Str(p.part.clone())),
                                        ("line".into(), num(p.first_line as f64)),
                                        ("score".into(), num(p.score)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ];
                match answer {
                    Some(Ok(a)) => fields.push(("answer".into(), Json::Str(a))),
                    Some(Err(e)) => fields.push(("error".into(), Json::Str(e))),
                    None => {}
                }
                json(Json::Obj(fields))
            }
            ("GET", "tools") => json(mcp::tool_list(&live.lock().unwrap())),
            (_, t) if t.starts_with("tool/") => tool(live, &t["tool/".len()..], req),
            (_, t) if t.starts_with("studio/") => {
                return Ok(crate::studio::api(live, &t["studio/".len()..], req));
            }
            ("POST", "commit") => {
                // E360: `?message=` names the commit.
                let mut l = live.lock().unwrap();
                match l.flush_with(true, req.param("message").as_deref())? {
                    Some(c) => Response::text(200, format!("committed {}", &c.to_hex()[..12])),
                    None => Response::text(200, "nothing to commit"),
                }
            }
            ("POST", "view") => return Ok(view_api(live, req)),
            ("POST", "patch") => return Ok(patch_api(live, req)),
            ("POST", "design") => return Ok(design_api(live, req)),
            ("POST", "repack") => Response::text(200, live.lock().unwrap().repack()?),
            ("POST", "gc") => Response::text(200, live.lock().unwrap().gc()?),
            ("POST", "fsck") => {
                let mut l = live.lock().unwrap();
                l.flush(true)?;
                let failures = l.repo.fsck_deep().map_err(corpus::err)?;
                Response::text(200, format!("fsck failures={}", failures.len()))
            }
            _ => Response::text(404, "no such call"),
        })
    })();
    r.unwrap_or_else(|e| Response::text(500, e))
}

const VIEWS_OFF: &str = "view specs are off; start ikam live with --view-specs (E560)";

/// `set.KEY=VALUE` pairs of a query (a page's sliders), and `frame=N`.
pub(crate) fn view_query(req: &Request) -> (Vec<(String, String)>, Option<usize>) {
    let mut set = Vec::new();
    for kv in req.query.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let k = crate::http::decode(k, true);
        if let Some(key) = k.strip_prefix("set.") {
            set.push((key.to_string(), crate::http::decode(v, true)));
        }
    }
    let frame = req.param("frame").and_then(|f| f.parse().ok());
    (set, frame)
}

/// A View file's text and its version (the id its WebDAV ETag gives).
pub(crate) fn view_text(l: &mut Live, path: &str) -> Result<(String, String), String> {
    match l.stat(path)? {
        Some((Kind::File, id)) => String::from_utf8(l.read(&id)?.to_vec())
            .map(|t| (t, id.to_hex()))
            .map_err(|_| format!("{path} is not text")),
        _ => Err(format!("no file {path}")),
    }
}

fn svg_response(d: &viewspec::Drawn) -> Response {
    Response::new(200)
        .body("image/svg+xml", d.svg.clone())
        .with("ETag", format!("\"{}\"", d.key.to_hex()))
        .with(
            "Content-Security-Policy",
            "default-src 'none'; style-src 'unsafe-inline'",
        )
}

/// `GET view?path=P[&as=svg|vega-lite|spec][&frame=N][&set.KEY=V]...`: a
/// View file drawn (E560). The page has the drawing, a slider per replay
/// frame and per knob, and the spec in an editor whose Preview draws the
/// unsaved text and whose Save writes it back.
fn view_route(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.view_specs {
        return Response::text(404, VIEWS_OFF);
    }
    let path = norm(&req.param("path").unwrap_or_default());
    let (set, frame) = view_query(req);
    let r = (|| -> Result<Response, String> {
        // E604: `from=DATA` on a view that does not exist yet starts one
        // over that file (a new file: no version); an existing view is shown
        // as it is.
        let from = req
            .param("from")
            .filter(|_| matches!(l.stat(&path), Ok(None)));
        let (text, version) = match &from {
            Some(data) => (new_view(&mut l, &path, &norm(data))?, String::new()),
            None => view_text(&mut l, &path)?,
        };
        Ok(match req.param("as").as_deref() {
            Some("svg") => svg_response(&viewspec::draw(&mut l, &text, &set, frame)?),
            Some("vega-lite") => Response::new(200).body(
                "application/json",
                viewspec::vega_lite(&mut l, &text, &set, frame)?,
            ),
            Some("spec") => Response::new(200).body(
                "text/yaml; charset=utf-8",
                viewspec::with_values(&text, &set)?,
            ),
            Some(other) => return Err(format!("as={other}: svg, vega-lite or spec")),
            None => view_page(
                &mut l,
                &path,
                (&text, &version),
                &set,
                frame,
                from.is_some(),
            ),
        })
    })();
    r.unwrap_or_else(|e| Response::text(422, e))
}

/// E910: `linked?path=A&path=B...[&frame=N][&set.KEY=V]...[&sel.S.VIEW=C]...`:
/// views drawn side by side, sharing the selections they name; a drag or a
/// click on one redraws the views it reaches through `views`.
fn linked_page(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.view_specs {
        return Response::text(404, VIEWS_OFF);
    }
    let r = (|| -> Result<Response, String> {
        let paths = crate::linked::paths_of(req)?;
        let clauses = viewspec::clauses_from(&req.query)?;
        let (set, frame) = view_query(req);
        let views: Vec<(String, String)> = paths.iter().map(|p| (p.clone(), p.clone())).collect();
        let body = crate::linked::grid(
            &mut l,
            "",
            &views,
            &set,
            frame,
            &clauses,
            "Drag across a chart to select a range, or click a legend entry; the views that read the selection are drawn again.",
        );
        Ok(html("Linked views", &body))
    })();
    r.unwrap_or_else(|e| Response::text(422, e))
}

/// E604: the first spec of a new view at `path` over the data file `data`.
fn new_view(l: &mut Live, path: &str, data: &str) -> Result<String, String> {
    // E609: or over a file another project shares, as the host read it.
    let bytes = if data.starts_with("share:") {
        match viewspec::shared_bytes(data) {
            Some(Some(b)) => std::sync::Arc::new(b),
            Some(None) => {
                return Err(format!(
                    "{data}: not readable through this project's shares"
                ));
            }
            None => return Err(format!("{data}: shared files are read only on a host")),
        }
    } else {
        match l.stat(data)? {
            Some((Kind::File, id)) => l.read(&id)?,
            _ => return Err(format!("no file {data}")),
        }
    };
    let file = path.rsplit('/').next().unwrap_or(path);
    let name = file.split('.').next().unwrap_or(file);
    viewspec::starter(name, data, &bytes)
}

/// E604: where a new view over `data` goes: next to it (the folder exists),
/// `NAME.view.yaml`, or `NAME-2.view.yaml` and on when that is taken.
fn free_view_path(l: &mut Live, data: &str) -> Result<String, String> {
    let (dir, file) = data.rsplit_once('/').unwrap_or(("", data));
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    for n in 1..100 {
        let name = if n == 1 {
            format!("{stem}.view.yaml")
        } else {
            format!("{stem}-{n}.view.yaml")
        };
        let p = join(dir, &name);
        if l.stat(&p)?.is_none() {
            return Ok(p);
        }
    }
    Err(format!("no free name for a view of {data}"))
}

fn view_page(
    l: &mut Live,
    path: &str,
    (text, version): (&str, &str),
    set: &[(String, String)],
    frame: Option<usize>,
    fresh: bool,
) -> Response {
    let (chart, controls, title) = match viewspec::draw(l, text, set, frame) {
        Ok(d) => {
            let mut c = String::new();
            if !d.frames.is_empty() {
                let labels = Json::Arr(d.frames.iter().map(|f| Json::Str(f.clone())).collect());
                c += &format!(
                    "<label>replay <input type=range id=frame min=0 max={} value={} data-labels=\"{}\" oninput='redraw()'> \
<span id=framelabel>{}</span></label> <button type=button id=play onclick='play()'>Play</button>",
                    d.frames.len() - 1,
                    d.frame,
                    esc(&labels.encode()),
                    esc(&d.frames[d.frame]),
                );
            }
            for k in &d.knobs {
                c += &format!(
                    "<label>{} <input type=range class=knob data-key=\"{}\" min={} max={} step={} value={} oninput='this.dataset.moved=1;redraw()'> \
<output>{}</output></label>",
                    esc(&k.label),
                    esc(&k.key),
                    k.min,
                    k.max,
                    k.step,
                    k.value,
                    if k.set {
                        k.value.to_string()
                    } else {
                        "auto".into()
                    },
                );
            }
            for (source, flow, folded, segments) in &d.flows {
                c += &format!(
                    "<span class=ev>{}: {flow}, folded {folded} of {segments} log segment(s)</span>",
                    esc(source)
                );
            }
            (d.svg, c, d.title)
        }
        Err(e) => (
            format!("<p>{}</p>", esc(&e)),
            String::new(),
            path.to_string(),
        ),
    };
    // E604: a new view says where Save will write it, with its spec open.
    let (head, open) = if fresh && !may_write() {
        ("<p class=bar>New view, not saved.</p>".to_string(), " open")
    } else if fresh {
        (
            format!(
                "<p class=bar>New view, not saved: Save writes {name}. Change the spec, Preview, then Save.</p>",
                name = esc(path)
            ),
            " open",
        )
    } else {
        (
            format!(
                "<p class=bar><a href=\"file?path={p}\">{name}</a> · <a href=\"view?path={p}&amp;as=svg\">svg</a> · \
<a href=\"view?path={p}&amp;as=vega-lite\">vega-lite</a></p>",
                p = enc(path),
                name = esc(path)
            ),
            "",
        )
    };
    let body = format!(
        "{head}<div id=chart>{chart}</div><div class=bar id=controls>{controls}</div>\
<details{open}><summary>spec</summary>{spec}<pre class=ev>{help}</pre></details>\
<script>const VIEW={s};{VIEW_SCRIPT}</script>",
        spec = if may_write() {
            format!(
                "<textarea id=body rows=24>{src}</textarea>\
<p class=bar><button onclick='preview()'>Preview</button> <button onclick='knobsIn()'>Write the sliders into the spec</button> \
<button onclick='save({j}, {v}{p})'>Save</button></p>",
                src = esc(text),
                j = js(path),
                v = js(version),
                p = patched(l),
            )
        } else {
            format!(
                "<p class=ev>You may move the sliders but not change or save the spec.</p><textarea id=body rows=24 readonly>{}</textarea>",
                esc(text)
            )
        },
        s = js_in_script(path),
        help = esc(&viewspec::keys_help()),
    );
    html(&title, &body)
}

const VIEW_SCRIPT: &str = r#"
function sets() {
  const q = [];
  for (const k of document.querySelectorAll('.knob')) {
    if (k.nextElementSibling.value == 'auto' && !k.dataset.moved) continue;
    k.nextElementSibling.value = k.value;
    q.push('set.' + encodeURIComponent(k.dataset.key) + '=' + encodeURIComponent(k.value));
  }
  const f = document.getElementById('frame');
  if (f) {
    document.getElementById('framelabel').textContent = JSON.parse(f.dataset.labels)[f.value];
    q.push('frame=' + f.value);
  }
  return q.join('&');
}
async function redraw() {
  const r = await fetch('view?path=' + encodeURIComponent(VIEW) + '&as=svg&' + sets());
  document.getElementById('chart').innerHTML = r.ok ? await r.text() : '<p>' + r.status + '</p>';
}
// E890: step the replay slider through its frames, one drawing at a time.
let playing = false;
async function play() {
  const f = document.getElementById('frame'), b = document.getElementById('play');
  if (playing) { playing = false; return; }
  playing = true; b.textContent = 'Pause';
  if (+f.value >= +f.max) f.value = 0;
  while (playing) {
    await redraw();
    await new Promise(r => setTimeout(r, 100));
    if (+f.value >= +f.max) break;
    f.value = +f.value + 1;
  }
  playing = false; b.textContent = 'Play';
}
async function preview() {
  const r = await fetch('api/view?path=' + encodeURIComponent(VIEW) + '&' + sets(),
    {method: 'POST', body: document.getElementById('body').value, headers: {'X-Ikam': '1'}});
  const t = await r.text();
  const c = document.getElementById('chart');
  if (r.ok) c.innerHTML = t; else { c.textContent = t; }
}
async function knobsIn() {
  const r = await fetch('api/view?canon=1&' + sets(),
    {method: 'POST', body: document.getElementById('body').value, headers: {'X-Ikam': '1'}});
  const t = await r.text();
  if (r.ok) document.getElementById('body').value = t; else alert(t);
}
"#;

/// `POST api/view[?canon=1][&frame=N][&set.KEY=V]...` with a View spec as
/// the body: the spec drawn against the served tree without saving it, or
/// with `canon=1` its text with the values written in.
/// E606: views a design page draws; the others are listed by name.
const DESIGN_DRAWN: usize = 8;

/// E606: the views in this tree that draw with the design at `path`.
fn design_views(l: &mut Live, path: &str) -> Vec<(String, String)> {
    let yaml: Vec<(String, Id)> = l
        .files
        .iter()
        .filter(|(p, _)| p.ends_with(".yaml") || p.ends_with(".yml"))
        .map(|(p, id)| (p.clone(), *id))
        .collect();
    let mut out = Vec::new();
    for (p, id) in yaml {
        let Ok(b) = l.read(&id) else { continue };
        if !viewspec::is_view(&b) {
            continue;
        }
        let Ok(text) = String::from_utf8(b.to_vec()) else {
            continue;
        };
        if viewspec::uses_design(l, &text, path) {
            out.push((p, text));
        }
    }
    out
}

/// E606: the texts of the views a design page draws (for a host to read
/// their shares first).
pub fn design_drawn(l: &mut Live, path: &str) -> Vec<String> {
    let mut v = design_views(l, path);
    v.truncate(DESIGN_DRAWN);
    v.into_iter().map(|(_, t)| t).collect()
}

/// E606: a design's tokens, with swatches, and the views of this tree
/// drawn with it (as it is saved, or as `with_draft` gives it).
fn design_effect(l: &mut Live, path: &str) -> String {
    let mut out = String::new();
    match viewspec::design_tokens(l, path) {
        Ok(tokens) => {
            out += "<table id=tokens>";
            for t in &tokens {
                let swatches: String = t
                    .colors
                    .iter()
                    .map(|c| {
                        format!(
                            "<span title=\"{c}\" style=\"display:inline-block;width:1.1em;height:1.1em;margin-right:2px;border:1px solid #8888;vertical-align:middle;background:{c}\"></span>",
                            c = esc(c)
                        )
                    })
                    .collect();
                out += &format!(
                    "<tr><td><code>{}</code></td><td>{swatches}{}</td><td class=s>{}</td></tr>",
                    esc(&t.key),
                    esc(&t.value),
                    if t.set { "set" } else { "default" }
                );
            }
            out += "</table>";
        }
        Err(e) => {
            out += &format!(
                "<p><strong>This design does not load:</strong> {}</p>",
                esc(&e)
            )
        }
    }
    let views = design_views(l, path);
    out += &format!("<h2>Views that use it ({})</h2>", views.len());
    if views.is_empty() {
        out += "<p class=s>No view in this project uses it yet.</p>";
    }
    let mut broken = 0;
    for (i, (v, text)) in views.iter().enumerate() {
        let drawn = if i < DESIGN_DRAWN {
            match viewspec::draw(l, text, &[], None) {
                Ok(d) => d.svg,
                Err(e) => {
                    broken += 1;
                    format!("<p>{}</p>", esc(&e))
                }
            }
        } else {
            String::new()
        };
        out += &format!(
            "<figure><figcaption><a href=\"view?path={}\">{}</a></figcaption>{drawn}</figure>",
            enc(v),
            esc(v)
        );
    }
    if views.len() > DESIGN_DRAWN {
        out +=
            &format!("<p class=s>The first {DESIGN_DRAWN} are drawn; open the others by name.</p>");
    }
    if broken > 0 {
        out = format!(
            "<p><strong>{broken} of the views drawn do not draw with this design.</strong></p>{out}"
        );
    }
    out
}

fn design_route(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.view_specs {
        return Response::text(404, VIEWS_OFF);
    }
    let path = norm(&req.param("path").unwrap_or_default());
    let (text, version) = match l.stat(&path) {
        Ok(Some((Kind::File, id))) => match l.read(&id) {
            Ok(b) => (String::from_utf8_lossy(&b).into_owned(), id.to_hex()),
            Err(e) => return Response::text(500, e),
        },
        _ => return Response::text(404, format!("no file {path}")),
    };
    if !viewspec::is_design(text.as_bytes()) {
        return Response::text(422, format!("{path} is not a Design"));
    }
    let effect = design_effect(&mut l, &path);
    // E611: a reader sees the design and its views, not the controls.
    let body = if may_write() {
        format!(
            "<p class=bar><a href=\"file?path={p}\">{name}</a> · <a href=\"edit?path={p}\">edit as text</a></p>\
<div id=effect>{effect}</div>\
<details><summary>Change it</summary><p class=s>Preview draws the views above with your text; nothing is saved until Save.</p>\
<textarea id=body rows=18 data-path=\"{name}\" data-version=\"{version}\"{patched}>{src}</textarea>\
<p class=bar><button onclick='previewDesign()'>Preview</button> <button onclick='saveDesign()'>Save</button></p></details>\
<script>{DESIGN_SCRIPT}</script>",
            p = enc(&path),
            name = esc(&path),
            src = esc(&text),
            patched = if l.spec_patches { " data-patched" } else { "" },
        )
    } else {
        format!(
            "<p class=bar><a href=\"file?path={p}\">{name}</a></p><div id=effect>{effect}</div>{READ_ONLY}\
<details><summary>Text</summary><textarea id=body rows=18 readonly>{src}</textarea></details>",
            p = enc(&path),
            name = esc(&path),
            src = esc(&text),
        )
    };
    html(&format!("design {path}"), &body)
}

/// E606: the posted text of the design at `path`, drawn in this tree's
/// views that use it; nothing is written.
fn design_api(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.view_specs {
        return Response::text(404, VIEWS_OFF);
    }
    let path = norm(&req.param("path").unwrap_or_default());
    if path.is_empty() {
        return Response::text(422, "name the design: ?path=PATH");
    }
    if !viewspec::is_design(&req.body) {
        return Response::text(
            422,
            "this is not a Design (apiVersion: ikam/v1, kind: Design)",
        );
    }
    let html = viewspec::with_draft(&path, req.body.clone(), || design_effect(&mut l, &path));
    Response::new(200).body("text/html; charset=utf-8", html.into_bytes())
}

const DESIGN_SCRIPT: &str = r#"
async function previewDesign() {
  const t = document.getElementById('body');
  const r = await fetch('api/design?path=' + encodeURIComponent(t.dataset.path),
    {method: 'POST', body: t.value, headers: {'X-Ikam': '1'}});
  const out = await r.text();
  if (r.ok) document.getElementById('effect').innerHTML = out;
  else alert(out);
}
async function saveDesign() {
  const t = document.getElementById('body');
  if (t.dataset.patched !== undefined) {
    if (await patchSave(t.dataset.path, t.value, t.dataset.version, t)) location.reload();
    return;
  }
  const r = await dav('PUT', t.dataset.path, t.value, {'If-Match': '"' + t.dataset.version + '"'}, [412]);
  if (r.status == 412) {
    alert(t.dataset.path + ' changed after you opened it, so your text was not saved. It is still in the box: copy it, then open the design again to see the other change.');
    return;
  }
  location.reload();
}
"#;

/// E911: an edit to a spec as a JSON Patch (or its whole text), checked,
/// drawn and written as its next version. The body is a JSON object
/// (`patch` or `text`, `expect`, `message`, `dry_run`, `graph`) or a bare
/// JSON Patch array with those in the query; `path` names the spec. The
/// answer is JSON: what was written, or the issues that stopped it.
fn patch_api(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.spec_patches {
        return Response::text(404, crate::specpatch::OFF);
    }
    let body = match std::str::from_utf8(&req.body)
        .map_err(|e| e.to_string())
        .and_then(jsonfmt::parse)
    {
        Ok(j @ (Json::Obj(_) | Json::Arr(_))) => j,
        Ok(_) => return Response::text(400, "the body is a JSON object, or a JSON Patch array"),
        Err(e) => return Response::text(400, format!("bad JSON: {e}")),
    };
    let query: Vec<(&str, Option<String>)> = ["expect", "message", "dry_run", "graph"]
        .into_iter()
        .map(|k| (k, req.param(k)))
        .collect();
    let ask = match crate::specpatch::Ask::from_json(req.param("path"), &body, &query) {
        Ok(a) => a,
        Err(e) => return Response::text(400, e),
    };
    let done = crate::specpatch::run(&mut l, &ask);
    Response::new(done.status).body("application/json", done.json().encode())
}

fn view_api(live: &Mutex<Live>, req: &Request) -> Response {
    let mut l = live.lock().unwrap();
    if !l.view_specs {
        return Response::text(404, VIEWS_OFF);
    }
    let Ok(text) = std::str::from_utf8(&req.body) else {
        return Response::text(422, "a View spec is UTF-8 text");
    };
    let (set, frame) = view_query(req);
    if req.param("canon").is_some() {
        return match viewspec::with_values(text, &set) {
            Ok(t) => Response::new(200).body("text/yaml; charset=utf-8", t),
            Err(e) => Response::text(422, e),
        };
    }
    match viewspec::draw(&mut l, text, &set, frame) {
        Ok(d) => svg_response(&d),
        Err(e) => Response::text(422, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::Op;

    fn call(live: &Mutex<Live>, method: &str, target: &str, body: &str) -> (u16, Json) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let req = Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: vec![("X-Ikam".into(), "1".into())],
            body: body.as_bytes().to_vec(),
        };
        let r = handle(live, &req);
        let j = jsonfmt::parse(&String::from_utf8_lossy(&r.body))
            .unwrap_or_else(|_| Json::Str(String::from_utf8_lossy(&r.body).into()));
        (r.status, j)
    }

    fn text(j: &Json) -> String {
        j.get("text")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn send(live: &Mutex<Live>, method: &str, target: &str, body: &str, header: bool) -> Response {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let req = Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: if header {
                vec![("X-Ikam".into(), "1".into())]
            } else {
                Vec::new()
            },
            body: body.as_bytes().to_vec(),
        };
        handle(live, &req)
    }

    /// E587: the edit page carries the version it shows, its save sends it
    /// as `If-Match`, and a save over a version changed since is refused.
    #[test]
    fn the_edit_page_saves_only_over_the_version_it_showed() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.apply(vec![Op::Put("notes/a.md".into(), b"one".to_vec())])
            .unwrap();
        let Some((_, id)) = l.stat("notes/a.md").unwrap() else {
            unreachable!()
        };
        let live = Mutex::new(l);
        let page =
            String::from_utf8(send(&live, "GET", "/edit?path=notes/a.md", "", false).body).unwrap();
        let tag = id.to_hex();
        assert!(
            page.contains(&format!("save(&quot;notes/a.md&quot;, &quot;{tag}&quot;)")),
            "{page}"
        );
        assert!(page.contains("'If-Match': '\"' + tag + '\"'"));
        assert!(page.contains("{'If-None-Match': '*'}") && page.contains("Overwrite: 'F'"));
        let put = |body: &str, tag: &str| {
            let mut r = Request {
                method: "PUT".into(),
                path: "/dav/notes/a.md".into(),
                query: String::new(),
                headers: vec![("If-Match".into(), format!("\"{tag}\""))],
                body: body.as_bytes().to_vec(),
            };
            r.headers.push(("X-Ikam".into(), "1".into()));
            crate::dav::handle(&mut live.lock().unwrap(), &r).status
        };
        // Someone saves first; the page's save from "one" is then refused.
        assert_eq!(put("two", &tag), 204);
        assert_eq!(put("mine", &tag), 412);
        let mut l = live.lock().unwrap();
        let Some((_, now)) = l.stat("notes/a.md").unwrap() else {
            unreachable!()
        };
        assert_eq!(&l.read(&now).unwrap()[..], b"two");
        // A file that is not there yet opens with no version.
        drop(l);
        let page = String::from_utf8(send(&live, "GET", "/edit?path=notes/new.md", "", false).body)
            .unwrap();
        assert!(page.contains("save(&quot;notes/new.md&quot;, &quot;&quot;)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E602: no text in a string put inside a `<script>` element can end
    /// the element or the string, and it reads back as it was.
    #[test]
    fn script_strings_cannot_leave_the_script() {
        for s in [
            "views/a.yaml",
            "a</script><script>alert(1)</script>",
            "x & y \u{2028} \"q\" <!--",
        ] {
            let j = js_in_script(s);
            assert!(!j.contains(['<', '>', '&', '\u{2028}']), "{j}");
            assert_eq!(crate::json::parse(&j).unwrap().as_str(), Some(s));
        }
    }

    /// E604: a data file's page links to a new view next to it; the page
    /// draws a first spec and saves nothing until Save writes the file.
    #[test]
    fn a_new_view_starts_from_a_data_file() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-newview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.index_all(false).unwrap();
        l.apply(vec![
            Op::Put("data/s.csv".into(), b"month,units\njan,4\nfeb,9\n".to_vec()),
            Op::Put("notes/a.md".into(), b"# a\n".to_vec()),
        ])
        .unwrap();
        let live = Mutex::new(l);
        let page = |t: &str| String::from_utf8(send(&live, "GET", t, "", false).body).unwrap();
        assert!(!page("/file?path=data/s.csv").contains("new view"));
        live.lock().unwrap().view_specs = true;
        let f = page("/file?path=data/s.csv");
        assert!(
            f.contains("view?path=data/s.view.yaml&amp;from=data/s.csv\">new view<"),
            "{f}"
        );
        assert!(!page("/file?path=notes/a.md").contains("new view"));
        let p = page("/view?path=data/s.view.yaml&from=data/s.csv");
        assert!(
            p.contains("New view, not saved: Save writes data/s.view.yaml"),
            "{p}"
        );
        assert!(
            p.contains("<details open>") && p.contains(">units by month<"),
            "{p}"
        );
        assert!(p.contains("from: file:data/s.csv"), "{p}");
        assert!(
            live.lock()
                .unwrap()
                .stat("data/s.view.yaml")
                .unwrap()
                .is_none()
        );
        // Saved (as the page's Save does), the file is drawn, and the next
        // new view over the same data gets the next free name.
        let text = page("/view?path=data/s.view.yaml&from=data/s.csv&as=spec");
        live.lock()
            .unwrap()
            .apply(vec![Op::Put("data/s.view.yaml".into(), text.into_bytes())])
            .unwrap();
        let f = page("/file?path=data/s.view.yaml");
        assert!(f.contains(">draw<"), "{f}");
        assert!(page("/file?path=data/s.csv").contains("view?path=data/s-2.view.yaml&amp;from="));
        // An existing view is shown as it is, `from` or not.
        let p = page("/view?path=data/s.view.yaml&from=notes/a.md");
        assert!(
            !p.contains("New view") && p.contains(">units by month<"),
            "{p}"
        );
        let r = send(
            &live,
            "GET",
            "/view?path=data/t.view.yaml&from=notes/a.md",
            "",
            false,
        );
        assert_eq!(r.status, 422);
        assert!(String::from_utf8_lossy(&r.body).contains(".csv, .tsv or .jsonl"));
        let r = send(
            &live,
            "GET",
            "/view?path=data/t.view.yaml&from=data/none.csv",
            "",
            false,
        );
        assert_eq!(r.status, 422);
    }

    /// E614: when the host refuses an edit, the page's alert gives the
    /// host's reason with the status, not the status alone.
    #[test]
    fn refused_edits_show_the_hosts_reason() {
        let dav = SCRIPT
            .split("async function dav(")
            .nth(1)
            .and_then(|f| f.split("\n}\n").next())
            .unwrap();
        let refused = dav.split("if (!r.ok").nth(1).unwrap();
        assert!(
            refused.contains("await r.text()")
                && refused.contains("r.status + (why ? ' ' + why : '')")
                && refused.contains("slice(0, 300)"),
            "{dav}"
        );
    }

    /// E560: View files are drawn only with `--view-specs`; the page, the
    /// SVG, the Vega-Lite form, slider values and an unsaved preview.
    #[test]
    fn view_specs_over_http() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-views-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.index_all(false).unwrap();
        let view = "apiVersion: ikam/v1\nkind: View\nmetadata:\n  name: sales\nspec:\n  title: Units by month\n  \
            source:\n    s:\n      from: file:data/s.csv\n  mark: bar\n  x: {field: month}\n  y: {field: units}\n  \
            knob:\n    top: {key: y.max, min: 10, max: 100}\n";
        l.apply(vec![
            Op::Put("data/s.csv".into(), b"month,units\njan,4\nfeb,9\n".to_vec()),
            Op::Put("views/sales.yaml".into(), view.as_bytes().to_vec()),
            Op::Put(
                "views/steps.yaml".into(),
                view.replace(
                    "  knob:\n    top: {key: y.max, min: 10, max: 100}\n",
                    "  replay: {field: month}\n",
                )
                .into_bytes(),
            ),
        ])
        .unwrap();
        let live = Mutex::new(l);
        let page = |t: &str| String::from_utf8(send(&live, "GET", t, "", false).body).unwrap();
        // Off: no page, and no draw link on the file.
        let r = send(&live, "GET", "/view", "", false);
        assert_eq!(r.status, 404);
        assert!(String::from_utf8_lossy(&r.body).contains("--view-specs"));
        assert!(!page("/file?path=views/sales.yaml").contains(">draw<"));
        live.lock().unwrap().view_specs = true;
        assert!(page("/file?path=views/sales.yaml").contains("view?path=views/sales.yaml\">draw<"));
        let p = page("/view?path=views/sales.yaml");
        assert!(
            p.contains("<svg")
                && p.contains("class=knob")
                && p.contains("<title>Units by month</title>")
                && !p.contains("id=play")
        );
        // E890: a replay has a Play button beside its slider.
        let steps = page("/view?path=views/steps.yaml");
        assert!(
            steps.contains("id=frame") && steps.contains("id=play"),
            "{steps}"
        );
        // E602: the page's script names the file as JavaScript, not as an
        // attribute (where `&quot;` would end the script before it starts),
        // and Save sends the version the page shows.
        let script = p.split("<script>").nth(1).unwrap();
        assert!(
            script.starts_with("const VIEW=\"views/sales.yaml\";"),
            "{script}"
        );
        let version = match live.lock().unwrap().stat("views/sales.yaml").unwrap() {
            Some((_, id)) => id.to_hex(),
            None => unreachable!(),
        };
        assert!(p.contains(&format!(
            "save(&quot;views/sales.yaml&quot;, &quot;{version}&quot;)"
        )));
        let svg = send(
            &live,
            "GET",
            "/view?path=views/sales.yaml&as=svg&set.y.max=50",
            "",
            false,
        );
        assert_eq!(svg.status, 200);
        let body = String::from_utf8(svg.body).unwrap();
        assert!(body.starts_with("<svg") && body.contains(">50<"));
        assert!(svg.headers.iter().any(|(k, _)| k == "ETag"));
        let vl = page("/view?path=views/sales.yaml&as=vega-lite");
        assert!(
            vl.contains("vega-lite/v6.json") && vl.contains("\"field\":\"units\""),
            "{vl}"
        );
        let spec = page("/view?path=views/sales.yaml&as=spec&set.y.max=50");
        assert!(spec.contains("y.max: 50"));
        // A preview draws the posted text, which needs X-Ikam; nothing is saved.
        let edited = view.replace("Units by month", "Units, edited");
        assert_eq!(send(&live, "POST", "/api/view", &edited, false).status, 403);
        let pre = send(&live, "POST", "/api/view", &edited, true);
        assert_eq!(pre.status, 200);
        assert!(
            String::from_utf8(pre.body)
                .unwrap()
                .contains(">Units, edited<")
        );
        assert!(page("/view?path=views/sales.yaml&as=svg").contains(">Units by month<"));
        let bad = send(
            &live,
            "POST",
            "/api/view",
            &view.replace("mark: bar", "mark: pie"),
            true,
        );
        assert_eq!(bad.status, 422);
    }

    /// E606: a Design's page shows its tokens and the views drawn with it,
    /// and previews unsaved text in them without writing it.
    #[test]
    fn a_design_page_shows_its_tokens_and_views() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-design-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.index_all(false).unwrap();
        let brand = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: brand\nspec:\n  \
            css.from: file:designs/tokens.css\n  css.palette: [\"--chart-1\", \"--chart-2\"]\n";
        let report = "apiVersion: ikam/v1\nkind: Design\nspec:\n  use: file:designs/brand.yaml\n  font.size: 15\n";
        let view = |d: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Units\n  {d}source:\n    s:\n      \
                 from: file:data/s.csv\n  mark: line\n  x: {{field: step}}\n  y: {{field: units}}\n  \
                 color: {{field: team}}\n"
            )
        };
        let put = |p: &str, b: &str| Op::Put(p.into(), b.as_bytes().to_vec());
        l.apply(vec![
            put(
                "data/s.csv",
                "step,units,team\n1,4,x\n2,9,x\n1,3,y\n2,5,y\n",
            ),
            put("designs/brand.yaml", brand),
            put("designs/report.yaml", report),
            put(
                "designs/tokens.css",
                ":root { --chart-1: #0b6e4f; --chart-2: #c2410c; }\n",
            ),
            put("views/a.yaml", &view("design: file:designs/brand.yaml\n  ")),
            put(
                "views/b.yaml",
                &view("design: file:designs/report.yaml\n  "),
            ),
            put("views/c.yaml", &view("")),
            put("notes/x.yaml", "design: file:designs/brand.yaml\n"),
        ])
        .unwrap();
        let live = Mutex::new(l);
        let page = |t: &str| String::from_utf8(send(&live, "GET", t, "", false).body).unwrap();
        let link = "design?path=designs/brand.yaml\">design<";
        assert!(!page("/file?path=designs/brand.yaml").contains(link));
        assert_eq!(
            send(&live, "GET", "/design?path=designs/brand.yaml", "", false).status,
            404
        );
        live.lock().unwrap().view_specs = true;
        assert!(page("/file?path=designs/brand.yaml").contains(link));
        assert!(!page("/file?path=views/a.yaml").contains(">design<"));
        let p = page("/design?path=designs/brand.yaml");
        assert!(p.contains("Views that use it (2)"), "{p}");
        assert!(p.contains(">views/a.yaml<") && p.contains(">views/b.yaml<"));
        assert!(!p.contains("views/c.yaml") && !p.contains("notes/x.yaml"));
        assert!(p.contains("background:#0b6e4f") && p.matches("<svg").count() == 2);
        let id = {
            let mut l = live.lock().unwrap();
            l.stat("designs/brand.yaml").unwrap().unwrap().1
        };
        assert!(p.contains(&format!("data-version=\"{}\"", id.to_hex())));
        for (t, st) in [
            ("/design?path=views/a.yaml", 422),
            ("/design?path=designs/none.yaml", 404),
        ] {
            assert_eq!(send(&live, "GET", t, "", false).status, st, "{t}");
        }
        // Preview: needs X-Ikam, draws the text in both views, writes nothing.
        let pre = "/api/design?path=designs/brand.yaml";
        let blue = brand.replace(
            "css.palette: [\"--chart-1\", \"--chart-2\"]",
            "palette: [\"#1d4ed8\", \"#c2410c\"]",
        );
        assert_eq!(send(&live, "POST", pre, &blue, false).status, 403);
        let r = send(&live, "POST", pre, &blue, true);
        let out = String::from_utf8(r.body).unwrap();
        assert!(
            r.status == 200 && out.matches("stroke=\"#1d4ed8\"").count() == 2,
            "{out}"
        );
        let typo = brand.replace("--chart-2", "--chart-9");
        let out = String::from_utf8(send(&live, "POST", pre, &typo, true).body).unwrap();
        assert!(
            out.contains("does not load") && out.contains("2 of the views drawn do not draw"),
            "{out}"
        );
        assert_eq!(send(&live, "POST", pre, &view(""), true).status, 422);
        assert!(page("/design?path=designs/brand.yaml").contains("background:#0b6e4f"));
        assert!(page("/view?path=views/a.yaml&as=svg").contains("#0b6e4f"));
    }

    /// E360: drafts, commit messages, history and reads at a commit over
    /// HTTP, through the same handlers as `ikam mcp`.
    #[test]
    fn agent_tools_over_http() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.index_all(false).unwrap();
        let live = Mutex::new(l);
        let (st, j) = call(&live, "GET", "/api/tools", "");
        assert_eq!(st, 200);
        assert!(j.as_arr().len() >= 16);
        // Writes go by POST; a GET of one is refused, unknown tools are 404.
        let w = r#"{"path":"notes/a.md","content":"one\ntwo\n"}"#;
        assert_eq!(call(&live, "GET", "/api/tool/write?path=x", "").0, 405);
        assert_eq!(call(&live, "GET", "/api/tool/nope", "").0, 404);
        assert_eq!(call(&live, "POST", "/api/tool/write", w).0, 200);
        // The server's timed commit leaves tool edits for their own commit.
        {
            let mut l = live.lock().unwrap();
            l.commit_after = std::time::Duration::ZERO;
            assert_eq!(l.flush(false).unwrap(), None);
            assert_eq!(l.pending(), 1);
        }
        let (st, j) = call(&live, "POST", "/api/tool/commit", r#"{"message":"first"}"#);
        assert_eq!(st, 200, "{}", text(&j));
        // `/api/commit` takes a message too.
        let e = r#"{"path":"notes/a.md","old":"two","new":"three"}"#;
        assert_eq!(call(&live, "POST", "/api/tool/edit", e).0, 200);
        let (st, _) = call(&live, "POST", "/api/commit?message=second%20edit", "");
        assert_eq!(st, 200);
        let (st, j) = call(&live, "GET", "/api/tool/history?limit=5", "");
        assert_eq!(st, 200);
        let h = text(&j);
        assert!(h.contains("first") && h.contains("second edit"), "{h}");
        // Read at the first commit: the text before the edit.
        let first = h
            .lines()
            .find(|l| l.contains("first"))
            .and_then(|l| l.split_whitespace().next())
            .unwrap()
            .to_string();
        let (st, j) = call(
            &live,
            "GET",
            &format!("/api/tool/read?path=notes/a.md&at={first}"),
            "",
        );
        assert_eq!(st, 200, "{}", text(&j));
        assert!(text(&j).contains("two") && !text(&j).contains("three"));
        // A draft keeps its commits off main until promoted.
        assert_eq!(
            call(&live, "POST", "/api/tool/draft_open", r#"{"name":"try"}"#).0,
            200
        );
        let w2 = r#"{"path":"notes/b.md","content":"draft\n"}"#;
        assert_eq!(call(&live, "POST", "/api/tool/write", w2).0, 200);
        assert_eq!(
            call(
                &live,
                "POST",
                "/api/tool/commit",
                r#"{"message":"on draft"}"#
            )
            .0,
            200
        );
        let main_has_b = |live: &Mutex<Live>| {
            call(live, "GET", "/api/tool/read?path=notes/b.md&at=main", "").0 == 200
        };
        assert!(!main_has_b(&live));
        let (st, j) = call(&live, "POST", "/api/tool/draft_promote", "");
        assert_eq!(st, 200, "{}", text(&j));
        assert!(main_has_b(&live));
        assert_eq!(live.lock().unwrap().refname, "main");
        // A tool error is a 400 with `error: true`.
        let (st, j) = call(&live, "POST", "/api/tool/draft_discard", "");
        assert_eq!((st, j.get("error")), (400, Some(&Json::Bool(true))));
        // POSTs without the header a cross-site form cannot send are refused.
        let req = Request {
            method: "POST".into(),
            path: "/api/tool/write".into(),
            query: String::new(),
            headers: Vec::new(),
            body: w.as_bytes().to_vec(),
        };
        assert_eq!(handle(&live, &req).status, 403);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// E911: `POST /api/patch` takes a checked edit to a spec when turned
    /// on, and the edit page's Save goes through it.
    #[test]
    fn the_patch_route_checks_an_edit_before_it_is_written() {
        let dir = std::env::temp_dir().join(format!("ikam-ui-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Curves\n  \
            source.run.from: file:data/c.csv\n  mark: line\n  x.field: d\n  y.field: f\n";
        l.apply(vec![
            Op::Put("data/c.csv".into(), b"d,f\n0,0\n1,2\n2,3\n".to_vec()),
            Op::Put("v.yaml".into(), view.as_bytes().to_vec()),
        ])
        .unwrap();
        let (_, id) = l.stat("v.yaml").unwrap().unwrap();
        let live = Mutex::new(l);
        let edit = r#"[{"op":"replace","path":"/spec/title","value":"Load"}]"#;
        let (st, _) = call(&live, "POST", "/api/patch?path=v.yaml", edit);
        assert_eq!(st, 404);
        let page = |live: &Mutex<Live>| {
            String::from_utf8(send(live, "GET", "/edit?path=v.yaml", "", false).body).unwrap()
        };
        assert!(!page(&live).contains(", 1)'>Save"));
        live.lock().unwrap().spec_patches = true;
        assert!(page(&live).contains(", 1)'>Save"), "{}", page(&live));
        let stale = format!("/api/patch?path=v.yaml&expect={}", "0".repeat(12));
        assert_eq!(call(&live, "POST", &stale, edit).0, 409);
        let (st, j) = call(
            &live,
            "POST",
            &format!("/api/patch?path=v.yaml&expect={}", &id.to_hex()[..12]),
            edit,
        );
        assert_eq!(st, 200, "{j:?}");
        assert_eq!(j.get("written"), Some(&Json::Bool(true)));
        assert_eq!(j.get("form").and_then(Json::as_str), Some("in-place"));
        let (st, j) = call(
            &live,
            "POST",
            "/api/patch",
            r#"{"path":"v.yaml","patch":[{"op":"add","path":"/spec/x/feild","value":"f"}]}"#,
        );
        assert_eq!(st, 422);
        let issue = &j.get("issues").unwrap().as_arr()[0];
        assert_eq!(
            issue.get("code").and_then(Json::as_str),
            Some("unknown-key")
        );
        assert_eq!(
            issue.get("path").and_then(Json::as_str),
            Some("/spec/x/feild")
        );
        assert_eq!(
            call(&live, "POST", "/api/patch?path=v.yaml", "\"text\"").0,
            400
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
