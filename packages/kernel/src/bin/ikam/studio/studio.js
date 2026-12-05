// E615: the studio, one editor for a project's artifacts, the fragments they
// are drawn from and the graphs that hold them. Served by `ikam live
// --studio` at /studio; every change goes through WebDAV, /api/tool/render*
// or /api/studio/graph, so the server's roles and checks apply.
'use strict';
(function () {
  const BOOTED = typeof BOOT === 'object' && BOOT ? BOOT : { open: '', write: false, render: false };
  const DEVICES = { desktop: 1280, tablet: 820, phone: 390 };
  const FONTS = [
    ['Sans', 'Inter, ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif'],
    ['Humanist', '"Avenir Next", Avenir, "Helvetica Neue", Helvetica, Arial, sans-serif'],
    ['Serif', '"Iowan Old Style", Charter, "Bitstream Charter", Georgia, serif'],
    ['Mono', 'ui-monospace, "SF Mono", Menlo, Consolas, monospace'],
  ];
  const S = {
    write: !!BOOTED.write, render: !!BOOTED.render,
    project: null, open: '', kind: '', model: null, byLabel: new Map(), readers: new Map(),
    fileText: '', fileEtag: '', page: '', view: 'canvas', device: 'desktop',
    canvas: null, sel: null, hover: null, ltab: 'project', rtab: 'inspect', find: '',
    undo: [], redo: [], busy: '', pending: 0, check: null, tokens: null, tokenSrc: 0,
    dataSrc: '', srcOf: '', error: '', committing: false, gsel: '',
    lastPage: new Map(), // the page last shown of each chain, to come back to it
  };
  // The canvas: the frame, its marks and what the pointer is over.
  const C = { holder: null, box: null, sheet: null, overlay: null, frame: null, doc: null, scale: 1, w: 1280, h: 900,
    runText: new Map(), textRun: new Map(), regs: new Map(), traces: new Map(), editing: null, thumbs: new Map(), preview: {} };

  // ---------- small helpers ----------
  const SVGNS = 'http://www.w3.org/2000/svg';
  const SVG_TAGS = new Set(['svg', 'path', 'rect', 'g', 'text', 'circle', 'line', 'title', 'tspan', 'defs', 'marker']);
  function h(tag, a, ...kids) {
    const svg = SVG_TAGS.has(tag);
    const el = svg ? document.createElementNS(SVGNS, tag) : document.createElement(tag);
    if (a) for (const k of Object.keys(a)) {
      const v = a[k];
      if (v == null || v === false) continue;
      if (k === 'class') el.setAttribute('class', v);
      else if (k === 'style' && typeof v === 'object') Object.assign(el.style, v);
      else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (k === 'text') el.textContent = v;
      else if (!svg && (k === 'value' || k === 'checked' || k === 'disabled' || k === 'title' || k === 'placeholder' || k === 'type' || k === 'spellcheck')) el[k] = v;
      else el.setAttribute(k, v === true ? '' : String(v));
    }
    for (const c of kids.flat(Infinity)) if (c != null && c !== false) el.append(c.nodeType ? c : String(c));
    return el;
  }
  const ICONS = {
    undo: ['M9 14 4 9l5-5', 'M4 9h10.5a5.5 5.5 0 0 1 0 11H11'],
    redo: ['m15 14 5-5-5-5', 'M20 9H9.5a5.5 5.5 0 0 0 0 11H13'],
    desktop: ['M3 4h18v12H3z', 'M8 20h8', 'M12 16v4'],
    tablet: ['M6 2h12v20H6z', 'M11 18h2'],
    phone: ['M8 3h8v18H8z', 'M11 18h2'],
    canvas: ['M3 3h18v18H3z', 'M3 9h18', 'M9 21V9'],
    graph: ['M3 5h6v4H3z', 'M15 15h6v4h-6z', 'M15 5h6v4h-6z', 'M9 7h6', 'M9 7c3 0 3 10 6 10'],
    table: ['M3 4h18v16H3z', 'M3 10h18', 'M3 15h18', 'M9 4v16'],
    code: ['m8 8-4 4 4 4', 'm16 8 4 4-4 4', 'm14 5-4 14'],
    search: ['M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14z', 'm20 20-3.5-3.5'],
    file: ['M14 3H6v18h12V7z', 'M14 3v4h4'],
    page: ['M14 3H6v18h12V7z', 'M14 3v4h4', 'M9 12h6', 'M9 16h6'],
    data: ['M4 6c0-1.7 3.6-3 8-3s8 1.3 8 3-3.6 3-8 3-8-1.3-8-3z', 'M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6', 'M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3'],
    palette: ['M12 3a9 9 0 1 0 0 18c1 0 1.6-.7 1.6-1.6 0-1.1-.9-1.4-.9-2.4 0-.9.8-1.6 1.7-1.6H17a4 4 0 0 0 4-4C21 6.9 17 3 12 3z', 'M7.5 11.5h.01', 'M10 7.5h.01', 'M15 7.5h.01'],
    check: ['m5 12 5 5L20 7'],
    x: ['M6 6l12 12', 'M18 6 6 18'],
    layers: ['m12 3 9 5-9 5-9-5z', 'm3 13 9 5 9-5'],
    save: ['M5 3h11l3 3v15H5z', 'M8 3v5h7', 'M8 14h8v7H8z'],
    edit: ['M4 20h4L19 9l-4-4L4 16z', 'm13.5 6.5 4 4'],
    arrow: ['M5 12h14', 'm13 6 6 6-6 6'],
    plus: ['M12 5v14', 'M5 12h14'],
    trash: ['M4 7h16', 'M10 11v6', 'M14 11v6', 'M6 7l1 13h10l1-13', 'M9 7V4h6v3'],
    cursor: ['M5 3l14 7-6 2-2 6z'],
    type: ['M5 7V5h14v2', 'M12 5v14', 'M9 19h6'],
    spark: ['M12 3v5', 'M12 16v5', 'M3 12h5', 'M16 12h5'],
    grid: ['M4 4h7v7H4z', 'M13 4h7v7h-7z', 'M4 13h7v7H4z', 'M13 13h7v7h-7z'],
  };
  function icon(name) {
    return h('svg', { class: 'i', viewBox: '0 0 24 24', 'aria-hidden': 'true' }, (ICONS[name] || []).map((d) => h('path', { d })));
  }
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  function sliceBytes(t, a, b) { return dec.decode(enc.encode(t).subarray(a, b)); }
  function spliceBytes(t, a, b, ins) {
    const u = enc.encode(t), i = enc.encode(ins);
    const out = new Uint8Array(u.length - (b - a) + i.length);
    out.set(u.subarray(0, a)); out.set(i, a); out.set(u.subarray(b), a + i.length);
    return dec.decode(out);
  }
  function esc(s) { return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'); }
  function unesc(s) {
    if (!/&/.test(s)) return s;
    const d = new DOMParser().parseFromString('<!doctype html><body>' + s.replace(/</g, '&lt;'), 'text/html');
    return d.body.textContent;
  }
  function reEsc(s) { return s.replace(/[.*+?^${}()|[\]\\\/]/g, '\\$&'); }
  function short(s, n) { s = String(s).replace(/\s+/g, ' ').trim(); n = n || 42; return s.length > n ? s.slice(0, n - 1) + '…' : s; }
  function first(t) { return String(t || '').split('\n')[0]; }
  function role(label) {
    for (const r of ['src', 'op', 'wasm', 'join', 'out']) if (label.startsWith(r + '/')) return r;
    if (/^p\//.test(label)) return 'src';
    if (/^t\//.test(label)) return 'op';
    if (label === 'net') return 'out';
    return 'join';
  }
  function bare(label) { return label.replace(/^(src|op|wasm|join|out|p|t)\//, ''); }
  function count(n, one, many) { return n + ' ' + (n === 1 ? one : (many || one + 's')); }
  function davUrl(p) { return 'dav/' + p.split('/').map(encodeURIComponent).join('/'); }
  function dirOf(p) { const i = p.lastIndexOf('/'); return i < 0 ? '' : p.slice(0, i + 1); }
  function ext(p) { const m = /\.([A-Za-z0-9]+)$/.exec(p || ''); return m ? m[1].toLowerCase() : ''; }
  function replaceOnce(text, old, nw, where) {
    if (!old) throw new Error('nothing to find in ' + where);
    const at = text.indexOf(old);
    if (at < 0) throw new Error(where + ' no longer holds this fragment; open Source to edit it');
    if (text.indexOf(old, at + 1) >= 0) throw new Error(where + ' holds this fragment more than once; open Source to edit it');
    return text.slice(0, at) + nw + text.slice(at + old.length);
  }

  // ---------- the server ----------
  async function getJSON(u) {
    const r = await fetch(u, { cache: 'no-store' });
    if (!r.ok) throw new Error((await r.text()).trim().slice(0, 300) || u + ': ' + r.status);
    return r.json();
  }
  async function tool(name, args) {
    const r = await fetch('api/tool/' + name, {
      method: 'POST', headers: { 'X-Ikam': '1', 'Content-Type': 'application/json' }, body: JSON.stringify(args),
    });
    let j = null;
    try { j = await r.json(); } catch (e) { /* not JSON */ }
    if (!j) throw new Error(name + ': ' + r.status);
    if (!r.ok || j.error) throw new Error(j.text || name + ': ' + r.status);
    return j.text || '';
  }
  async function postGraph(body) {
    const r = await fetch('api/studio/graph', {
      method: 'POST', headers: { 'X-Ikam': '1', 'Content-Type': 'application/json' }, body: JSON.stringify(body),
    });
    const t = (await r.text()).trim();
    if (!r.ok) throw new Error(t || 'edit refused: ' + r.status);
    return t;
  }
  async function davGet(path) {
    const r = await fetch(davUrl(path), { cache: 'no-store' });
    if (!r.ok) throw new Error(path + ': ' + r.status);
    return { text: await r.text(), etag: r.headers.get('ETag') || '' };
  }
  async function davPut(path, text, etag) {
    const hd = { 'X-Ikam': '1', 'Content-Type': 'text/plain; charset=utf-8' };
    if (etag) hd['If-Match'] = etag;
    const r = await fetch(davUrl(path), { method: 'PUT', headers: hd, body: text });
    if (r.status === 412) throw new Error(path + ' changed since it was opened here; nothing was written');
    if (!r.ok) throw new Error(path + ': ' + r.status + ' ' + (await r.text()).trim().slice(0, 200));
  }

  // ---------- writes, undo and redo ----------
  function nodeOf(label) { return S.byLabel.get(label); }
  function chainWritable() { return S.write && (S.kind !== 'chain' || S.render); }
  function whyReadOnly() {
    if (!S.write) return 'You can read this project. Editing needs write access.';
    if (S.kind === 'chain' && !S.render) return 'The render tools are off here (--render-tools), so chains are read-only.';
    return '';
  }
  function targetFor(label) {
    const n = nodeOf(label);
    if (S.kind === 'chain') {
      if (n && n.file && S.model.spec) return { kind: 'file', path: n.file, select: n.select, spec: S.model.spec, graph: S.open };
      return { kind: 'node', graph: S.open, node: label };
    }
    return { kind: 'gnode', path: S.open, node: label };
  }
  function whereOf(label) {
    const n = nodeOf(label);
    return n && n.file ? n.file : bare(label);
  }
  async function editFragment(label, change, what) {
    const ro = whyReadOnly();
    if (ro) throw new Error(ro);
    const n = nodeOf(label);
    if (!n || typeof n.text !== 'string') throw new Error(label + ': its fragment is not text');
    const old = n.text, nt = change(old);
    if (nt === old) return;
    const tg = targetFor(label);
    if (tg.kind === 'file') {
      const f = await davGet(tg.path);
      let ft;
      if (tg.select === 'whole') {
        if (f.text !== old) throw new Error(tg.path + ' changed since this view was drawn; nothing was written');
        ft = nt;
      } else ft = replaceOnce(f.text, old, nt, tg.path);
      return apply({ kind: 'file', path: tg.path, spec: tg.spec, graph: tg.graph }, f.text, ft, what, f.etag);
    }
    return apply(tg, old, nt, what);
  }
  async function editFile(path, change, what, version) {
    const ro = whyReadOnly();
    if (ro) throw new Error(ro);
    const f = await davGet(path);
    if (version && f.etag && f.etag.replace(/"/g, '') !== version) throw new Error(path + ' changed since this view was drawn; nothing was written');
    const nt = change(f.text);
    if (nt === f.text) return;
    return apply({ kind: 'file', path }, f.text, nt, what, f.etag);
  }
  async function writeTarget(tg, text, etag) {
    if (tg.kind === 'node') return tool('render_edit', { graph: tg.graph, node: tg.node, text });
    if (tg.kind === 'gnode') return postGraph({ path: tg.path, node: tg.node, text });
    if (etag === undefined) etag = (await davGet(tg.path)).etag;
    await davPut(tg.path, text, etag);
    if (tg.spec) return tool('render', { spec: tg.spec, graph: tg.graph });
    return 'saved ' + tg.path;
  }
  async function current(tg) {
    if (tg.kind === 'file') return davGet(tg.path);
    await loadModel();
    const n = nodeOf(tg.node);
    return { text: n ? n.text : undefined, etag: undefined };
  }
  async function apply(tg, before, after, what, etag) {
    const t0 = now();
    setBusy('Drawing');
    try {
      const answer = await writeTarget(tg, after, etag);
      S.undo.push({ tg, before, after, what });
      S.redo.length = 0;
      await afterWrite(answer, what, now() - t0);
    } finally { setBusy(''); }
  }
  async function step(back) {
    const from = back ? S.undo : S.redo, to = back ? S.redo : S.undo;
    const e = from.pop();
    if (!e) return;
    const t0 = now();
    setBusy(back ? 'Undoing' : 'Redoing');
    try {
      const cur = await current(e.tg);
      if (cur.text !== (back ? e.after : e.before)) throw new Error(whereLabel(e.tg) + ' changed since; nothing was ' + (back ? 'undone' : 'redone'));
      const answer = await writeTarget(e.tg, back ? e.before : e.after, cur.etag);
      to.push(e);
      await afterWrite(answer, (back ? 'Undid: ' : 'Redid: ') + e.what, now() - t0);
    } catch (err) { from.push(e); fail(err); } finally { setBusy(''); }
  }
  function whereLabel(tg) { return tg.kind === 'file' ? tg.path : bare(tg.node); }
  function now() { return typeof performance === 'object' ? performance.now() : Date.now(); }
  async function afterWrite(answer, what, ms) {
    const wrote = [];
    for (const l of String(answer || '').split('\n')) {
      const m = /^wrote (.+) \(([^)]+)\)$/.exec(l.trim());
      if (m) wrote.push(m[2]);
    }
    const head = first(answer);
    const ran = /(\d+) steps? run/.exec(head);
    const bits = [];
    if (wrote.length) bits.push('redrew ' + count(wrote.length, 'page'));
    else if (/nothing changed|unchanged/.test(answer || '')) bits.push('no page changed');
    else if (/^saved /.test(answer || '')) bits.push('saved');
    if (ran) bits.push(count(+ran[1], 'step') + ' run');
    bits.push(Math.max(1, Math.round(ms)) + ' ms');
    await reload();
    toast(what, bits.join(' · '));
    flash(wrote);
  }

  // ---------- loading ----------
  async function loadProject() { S.project = await getJSON('api/studio/project'); }
  function graphInfo(path) { return S.project && S.project.graphs.find((g) => g.path === path); }
  async function loadModel() {
    if (!S.open || S.kind === 'file') return;
    const g = graphInfo(S.open);
    const spec = g && g.spec ? '&spec=' + encodeURIComponent(g.spec) : '';
    S.model = await getJSON('api/studio/graph?path=' + encodeURIComponent(S.open) + spec);
    S.kind = S.model.kind;
    S.byLabel = new Map(S.model.nodes.map((n) => [n.label, n]));
    S.readers = new Map();
    for (const n of S.model.nodes) for (const e of n.edges || []) if (e.to) {
      if (!S.readers.has(e.to)) S.readers.set(e.to, []);
      S.readers.get(e.to).push(n.label);
    }
  }
  async function loadFile() {
    const f = await davGet(S.open);
    S.fileText = f.text; S.fileEtag = f.etag;
  }
  function pages() { return (S.model && S.model.pages) || []; }
  function pagePath(name) { const p = pages().find((x) => x.name === name); return p ? p.path : ''; }
  function canvasable() {
    if (S.kind === 'chain') return pages().length > 0;
    if (S.kind === 'file') return /^(html?|svg|xhtml)$/.test(ext(S.open));
    return false;
  }
  function tableSources() {
    if (S.kind === 'chain') return S.model.nodes.filter((n) => role(n.label) === 'src' && looksTable(n.text)).map((n) => n.label);
    if (S.kind === 'file' && looksTable(S.fileText)) return [S.open];
    return [];
  }
  function looksTable(t) {
    if (typeof t !== 'string') return false;
    const lines = t.split('\n').map((l) => l.replace(/\r$/, '')).filter((l) => l !== '');
    if (lines.length < 2) return false;
    const sep = lines[0].includes('\t') ? '\t' : ',';
    const n = lines[0].split(sep).length;
    return n >= 2 && lines.every((l) => l.split(sep).length === n);
  }
  async function open(path, page, quiet) {
    if (S.kind === 'chain' && S.page) S.lastPage.set(S.open, S.page);
    page = page || S.lastPage.get(path);
    S.open = path; S.sel = null; S.hover = null; S.error = ''; S.tokens = null; S.check = null; S.page = '';
    S.model = null; S.byLabel = new Map(); S.canvas = null; S.srcOf = ''; S.dataSrc = '';
    const g = graphInfo(path);
    S.kind = g ? g.kind : 'file';
    try {
      if (S.kind === 'file') await loadFile(); else await loadModel();
      if (S.kind === 'chain') S.page = page && pages().some((p) => p.name === page) ? page : (pages()[0] || {}).name || '';
      if (canvasable()) S.view = 'canvas';
      else if (S.kind !== 'file') S.view = 'graph';
      else if (looksTable(S.fileText)) S.view = 'data';
      else S.view = 'source';
      if (S.view === 'canvas') await loadCanvas();
    } catch (e) { S.error = e.message || String(e); }
    syncUrl();
    if (!quiet) renderAll();
  }
  async function reload() {
    try {
      await loadProject();
      if (S.kind === 'file') await loadFile(); else await loadModel();
      if (S.view === 'canvas' && canvasable()) { await loadCanvas(true); await refreshThumbs(); }
    } catch (e) { S.error = e.message || String(e); }
    await refreshPending();
    renderAll(true);
  }
  async function refreshPending() {
    try { const st = await getJSON('api/status'); S.pending = st.pending || 0; } catch (e) { /* not shown */ }
  }
  function syncUrl() {
    try {
      const q = S.open ? '?open=' + encodeURIComponent(S.open) + (S.page ? '&page=' + encodeURIComponent(S.page) : '') : '';
      history.replaceState(null, '', 'studio' + q);
    } catch (e) { /* not where history works */ }
  }

  // ---------- the layout ----------
  const app = document.getElementById('app');
  const top = h('header', { class: 'top' });
  const left = h('aside', { class: 'left' });
  const stage = h('main', { class: 'stage' });
  const right = h('aside', { class: 'right' });
  app.append(top, left, stage, right);
  let toastEl = null, toastTimer = 0;

  function renderAll(keepStage) {
    renderTop();
    renderLeft();
    if (!(keepStage && S.view === 'canvas' && C.holder && stage.contains(C.holder))) renderStage();
    else renderPageBar();
    renderRight();
  }
  function setBusy(what) { S.busy = what; renderTop(); }
  function toast(what, sub, bad) {
    if (toastEl) toastEl.remove();
    toastEl = h('div', { class: 'toast' + (bad ? ' bad' : ''), role: 'status' }, icon(bad ? 'x' : 'check'), h('span', null, what), sub ? h('span', { class: 't2' }, sub) : null);
    document.body.append(toastEl);
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { if (toastEl) { toastEl.remove(); toastEl = null; } }, bad ? 7000 : 4200);
  }
  function fail(e) { toast(e && e.message ? e.message : String(e), '', true); }
  function flash(names) {
    for (const n of names) {
      for (const el of document.querySelectorAll('[data-page="' + CSS_escape(n) + '"]')) {
        el.classList.remove('flash'); void el.offsetWidth; el.classList.add('flash');
      }
    }
  }
  function CSS_escape(s) { return String(s).replace(/["\\]/g, '\\$&'); }

  function renderTop() {
    const views = [
      ['canvas', 'Canvas', 'canvas', canvasable()],
      ['graph', 'Graph', 'graph', S.kind && S.kind !== 'file'],
      ['data', 'Data', 'table', tableSources().length > 0],
      ['source', 'Source', 'code', !!S.open],
    ];
    const crumbs = [h('span', null, 'project')];
    if (S.open) crumbs.push(' / ', h('b', null, S.open));
    if (S.page) crumbs.push(' / ', h('span', null, S.page));
    const kids = [
      h('div', { class: 'logo' }, h('span', { class: 'mk' }), 'Studio'),
      h('div', { class: 'vsep' }),
      h('div', { class: 'crumb', title: S.open }, crumbs),
      h('div', { class: 'grow' }),
    ];
    if (S.busy) kids.push(h('span', { class: 'chip' }, h('span', { class: 'dot' }), S.busy + '…'));
    if (S.view === 'canvas' && S.check) {
      const bad = S.check.fails.length;
      kids.push(h('button', { class: 'chip link ' + (bad ? 'warn' : 'ok'), onclick: () => { S.rtab = 'design'; renderRight(); }, title: 'Text contrast against its background (WCAG AA)' },
        h('span', { class: 'dot' }), bad ? count(bad, 'text') + ' below AA' : 'Contrast AA'));
    }
    kids.push(h('div', { class: 'seg', role: 'tablist' }, views.map(([v, label, ic, ok]) =>
      h('button', { class: S.view === v ? 'on' : '', disabled: !ok, title: label, onclick: () => setView(v) }, icon(ic), label))));
    if (S.view === 'canvas') {
      kids.push(h('div', { class: 'seg' }, Object.keys(DEVICES).map((d) =>
        h('button', { class: S.device === d ? 'on' : '', title: d[0].toUpperCase() + d.slice(1) + ' · ' + DEVICES[d] + ' px', onclick: () => setDevice(d) }, icon(d)))));
    }
    kids.push(h('div', { class: 'vsep' }),
      h('button', { class: 'ibtn', title: 'Undo (Ctrl+Z)', disabled: !S.undo.length || !!S.busy, onclick: () => step(true) }, icon('undo')),
      h('button', { class: 'ibtn', title: 'Redo (Shift+Ctrl+Z)', disabled: !S.redo.length || !!S.busy, onclick: () => step(false) }, icon('redo')));
    if (S.write) {
      if (S.committing) {
        const inp = h('input', { class: 'txt', style: { width: '220px', height: '32px', padding: '0 10px' }, value: 'Edits from the studio', 'aria-label': 'Version message' });
        const go = async () => {
          try {
            const r = await fetch('api/commit?message=' + encodeURIComponent(inp.value.trim() || 'Edits from the studio'), { method: 'POST', headers: { 'X-Ikam': '1' } });
            const t = (await r.text()).trim();
            if (!r.ok) throw new Error(t);
            S.committing = false; await refreshPending(); renderTop(); toast(t[0].toUpperCase() + t.slice(1));
          } catch (e) { fail(e); }
        };
        inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); if (e.key === 'Escape') { S.committing = false; renderTop(); } });
        kids.push(inp, h('button', { class: 'btn primary', onclick: go }, icon('save'), 'Save version'));
        setTimeout(() => inp.focus(), 0);
      } else {
        kids.push(h('button', { class: 'btn' + (S.pending ? ' primary' : ''), disabled: !S.pending, title: 'Save the changes as a version of the project',
          onclick: () => { S.committing = true; renderTop(); } }, icon('save'), S.pending ? 'Save version · ' + S.pending : 'Saved'));
      }
    }
    top.replaceChildren(...kids);
  }
  async function setView(v) {
    if (v === S.view) return;
    finishEdit(false);
    S.view = v; S.hover = null;
    if (v === 'canvas' && !S.canvas) { try { await loadCanvas(); } catch (e) { S.error = e.message; } }
    renderAll();
  }
  async function setDevice(d) {
    S.device = d; C.w = DEVICES[d];
    renderTop();
    if (C.frame) { C.frame.style.width = C.w + 'px'; measure(); fit(); drawBoxes(); runCheck(); }
    renderPageBar();
  }

  // ---------- left: the project and the layers of what is open ----------
  function renderLeft() {
    const tabs = [['project', 'Project']];
    if (S.kind && S.kind !== 'file') tabs.push(['layers', 'Layers']);
    if (!tabs.some((t) => t[0] === S.ltab)) S.ltab = 'project';
    const find = h('input', { placeholder: 'Find a page, file or fragment', value: S.find, 'aria-label': 'Find' });
    find.addEventListener('input', () => { S.find = find.value; renderList(body); });
    const body = h('div');
    left.replaceChildren(
      h('div', { class: 'tabs' }, tabs.map(([t, l]) => h('button', { class: S.ltab === t ? 'on' : '', onclick: () => { S.ltab = t; renderLeft(); } }, l))),
      h('div', { class: 'find' }, icon('search'), find),
      body);
    renderList(body);
  }
  function renderList(body) {
    const q = S.find.trim().toLowerCase();
    const hit = (s) => !q || String(s).toLowerCase().includes(q);
    const groups = [];
    if (S.ltab === 'layers' && S.model) {
      const by = { out: [], op: [], src: [], lines: new Map() };
      for (const n of S.model.nodes) {
        if (!hit(n.label)) continue;
        const r = role(n.label);
        const m = /^src\/(.+)_t\d{4,}$/.exec(n.label);
        if (m && S.kind === 'chain') { if (!by.lines.has(m[1])) by.lines.set(m[1], []); by.lines.get(m[1]).push(n); }
        else if (r === 'out') by.out.push(n);
        else if (r === 'src') by.src.push(n);
        else by.op.push(n);
      }
      const item = (n, sub) => h('button', { class: 'item' + (selLabel() === n.label ? ' on' : ''), onclick: () => selectNode(n.label) },
        h('span', { class: 'role ' + role(n.label) }), h('span', { class: 'nm' }, bare(n.label)), sub ? h('span', { class: 'sub' }, sub) : null);
      if (S.kind === 'chain') {
        groups.push(['Pages', by.out.map((n) => item(n, first(n.text)))]);
        groups.push(['Fragments', by.src.map((n) => item(n, n.file ? n.file.split('/').pop() : (n.size != null ? fmtSize(n.size) : '')))
          .concat([...by.lines].map(([name, ns]) => h('details', null, h('summary', { class: 'item' }, h('span', { class: 'role src' }), h('span', { class: 'nm' }, name + ' text'), h('span', { class: 'sub' }, count(ns.length, 'line'))),
            ns.map((n) => item(n, short(n.text || '', 22)))))) ]);
        groups.push(['Steps', by.op.map((n) => item(n, first(n.text)))]);
      } else {
        groups.push([S.kind === 'net' ? 'Places' : 'Nodes', by.src.concat(by.out).map((n) => item(n, n.size != null ? fmtSize(n.size) : ''))]);
        groups.push([S.kind === 'net' ? 'Transitions' : 'Other', by.op.map((n) => item(n, short(first(n.text), 20)))]);
      }
    } else if (S.project) {
      const P = S.project;
      const pg = [];
      for (const g of P.graphs) for (const p of g.pages || []) if (hit(p.name) || hit(p.path)) {
        pg.push(h('button', { class: 'item' + (S.open === g.path && S.page === p.name ? ' on' : ''), onclick: () => open(g.path, p.name) },
          icon('page'), h('span', { class: 'nm' }, p.name), h('span', { class: 'sub' }, p.path.split('/').pop())));
      }
      groups.push(['Pages', pg]);
      groups.push(['Graphs', P.graphs.filter((g) => hit(g.path)).map((g) => h('button', { class: 'item' + (S.open === g.path && !S.page ? ' on' : ''), onclick: () => open(g.path) },
        icon('graph'), h('span', { class: 'nm' }, g.path), h('span', { class: 'badge' }, g.kind === 'chain' ? count((g.pages || []).length, 'page') : g.kind)))]);
      const kinds = { Data: [], Notes: [], Design: [], Specs: [], Other: [] };
      for (const f of P.files) {
        if (!hit(f.path) || f.drawn_by) continue;
        const e = ext(f.path);
        const k = f.spec ? 'Specs' : /^(csv|tsv|json)$/.test(e) ? 'Data' : /^(md|txt)$/.test(e) ? 'Notes' : /^(css|html?|svg)$/.test(e) ? 'Design' : 'Other';
        kinds[k].push(h('button', { class: 'item' + (S.open === f.path ? ' on' : ''), onclick: () => open(f.path) },
          icon(k === 'Data' ? 'table' : k === 'Design' ? 'palette' : k === 'Specs' ? 'code' : 'file'), h('span', { class: 'nm', title: f.path }, f.path)));
      }
      for (const k of Object.keys(kinds)) groups.push([k, kinds[k]]);
      if (!P.listed_all) groups.push(['', [h('div', { class: 'empty' }, 'Only the first files are listed; use Find.')]]);
    }
    body.replaceChildren(...groups.filter(([, xs]) => xs.length).map(([t, xs]) => h('div', { class: 'group' }, t ? h('h4', null, t, h('span', null, String(xs.length))) : null, xs)));
    if (!body.childNodes.length) body.append(h('div', { class: 'empty' }, q ? 'Nothing matches.' : 'Nothing here yet.'));
  }
  function fmtSize(n) { return n < 1024 ? n + ' B' : n < 1048576 ? (n / 1024).toFixed(1) + ' KB' : (n / 1048576).toFixed(1) + ' MB'; }

  // ---------- the stage ----------
  function renderStage() {
    finishEdit(false);
    C.holder = null;
    if (!S.open) {
      stage.replaceChildren(h('div', { class: 'sheetpad' }, h('div', { class: 'card', style: { padding: '28px 32px', maxWidth: '560px' } },
        h('h2', { style: { margin: '0 0 6px', fontSize: '18px' } }, 'Open something to edit'),
        h('p', { class: 'muted', style: { margin: '0 0 16px' } }, 'Pages, the fragments they are drawn from and the graphs that hold them all open here. Pick one on the left.'),
        hints())));
      return;
    }
    if (S.error) {
      stage.replaceChildren(h('div', { class: 'sheetpad' }, h('div', { class: 'card', style: { padding: '22px 26px', maxWidth: '620px' } },
        h('span', { class: 'chip bad' }, h('span', { class: 'dot' }), 'Could not open ' + S.open), h('p', { class: 'mono', style: { whiteSpace: 'pre-wrap' } }, S.error))));
      return;
    }
    if (S.view === 'canvas') return stageCanvas();
    if (S.view === 'graph') return stageGraph();
    if (S.view === 'data') return stageData();
    return stageSource();
  }

  // ---------- canvas ----------
  async function loadCanvas() {
    let c;
    if (S.kind === 'chain') {
      if (!S.page) throw new Error('this chain draws no pages');
      c = await getJSON('api/studio/canvas?graph=' + encodeURIComponent(S.open) + '&page=' + encodeURIComponent(S.page));
      c.dir = dirOf(pagePath(S.page));
    } else {
      c = await getJSON('api/studio/canvas?path=' + encodeURIComponent(S.open));
      c.dir = dirOf(S.open);
    }
    S.canvas = c;
    C.traces = new Map();
    if (C.holder && stage.contains(C.holder)) await showHtml(c.html, c.dir);
  }
  function withBase(html, dir) {
    let base = '';
    try { base = new URL(davUrl(dir || '') + (dir ? '' : ''), document.baseURI).href; } catch (e) { base = ''; }
    if (base && !base.endsWith('/')) base += '/';
    const tag = base ? '<base href="' + base.replace(/"/g, '%22') + '">' : '';
    return html.includes('<!--ikam head-->') ? html.replace('<!--ikam head-->', () => tag) : tag + html;
  }
  function stageCanvas() {
    C.w = DEVICES[S.device];
    C.holder = h('div', { style: { position: 'relative' } });
    C.box = h('div', { class: 'frame' });
    C.sheet = h('div', { class: 'sheet' });
    C.overlay = h('div', { class: 'overlay' });
    C.box.append(C.sheet);
    C.holder.append(C.box, C.overlay);
    C.frame = null; C.doc = null;
    const bar = h('div', { class: 'pages' });
    const strip = h('div', { class: 'strip' });
    stage.replaceChildren(bar, h('div', { class: 'board' }, C.holder), strip);
    renderPageBar();
    if (S.canvas) showHtml(S.canvas.html, S.canvas.dir).then(() => renderThumbs());
  }
  function renderPageBar() {
    const bar = stage.querySelector('.pages');
    if (!bar || S.view !== 'canvas') return; // the other views draw their own bar
    const kids = [];
    if (S.kind === 'chain') {
      for (const p of pages()) kids.push(h('button', { class: 'ptab' + (p.name === S.page ? ' on' : ''), 'data-page': p.name, title: p.path, onclick: () => switchPage(p.name) }, icon('page'), p.name));
    } else kids.push(h('span', { class: 'ptab on' }, icon('page'), S.open.split('/').pop()));
    kids.push(h('span', { class: 'devlabel' }, C.w + ' px · ' + Math.round(C.scale * 100) + '%'));
    bar.replaceChildren(...kids);
  }
  async function switchPage(name) {
    if (name === S.page) return;
    finishEdit(false);
    S.page = name; S.sel = null; S.hover = null;
    syncUrl();
    try { await loadCanvas(); } catch (e) { fail(e); }
    renderPageBar(); renderThumbsOn(); renderRight(); renderTop();
  }
  function showHtml(html, dir) {
    return new Promise((done) => {
      if (!C.sheet) return done();
      const f = h('iframe', { title: 'Page', class: C.frame ? 'next' : '' });
      f.style.width = C.w + 'px';
      f.style.height = (C.h || 900) + 'px';
      let fired = false;
      const ready = () => {
        if (fired) return;
        fired = true;
        const old = C.frame;
        C.frame = f; f.className = '';
        if (old && old !== f) old.remove();
        wire(f);
        measure(); fit(); drawBoxes(); runCheck(); applyPreview(C.doc);
        done();
      };
      // srcdoc before the frame is in the page, so its first load is the page,
      // not the blank document a frame starts with.
      f.srcdoc = withBase(html, dir);
      f.addEventListener('load', ready);
      C.sheet.append(f);
    });
  }
  function measure() {
    if (!C.frame || !C.doc) return;
    const de = C.doc.documentElement;
    const hgt = Math.max(de ? de.scrollHeight : 0, C.doc.body ? C.doc.body.scrollHeight : 0);
    C.h = hgt > 40 ? hgt : 900;
    C.frame.style.height = C.h + 'px';
  }
  function fit() {
    if (!C.holder) return;
    const avail = (stage.clientWidth || 1300) - 80;
    C.scale = Math.min(1, avail / C.w);
    // The page keeps its device width and is scaled down to fit; without the
    // width the sheet takes the holder's and cuts the page off.
    C.box.style.width = C.w + 'px';
    C.box.style.transform = 'scale(' + C.scale + ')';
    C.holder.style.width = C.w * C.scale + 'px';
    C.holder.style.height = C.h * C.scale + 'px';
    const dl = stage.querySelector('.devlabel');
    if (dl) dl.textContent = C.w + ' px · ' + Math.round(C.scale * 100) + '%';
  }
  function wire(f) {
    const doc = f.contentDocument;
    C.doc = doc;
    C.runText = new Map(); C.textRun = new Map(); C.regs = new Map();
    if (!doc) return;
    const tw = doc.createTreeWalker(doc, 128 /* comments */);
    let n;
    while ((n = tw.nextNode())) {
      const m = /^ikam ([rbe])=(\d+)$/.exec(n.data);
      if (!m) continue;
      const k = +m[2];
      if (m[1] === 'r') {
        const t = n.nextSibling;
        if (t && t.nodeType === 3) { C.runText.set(k, t); C.textRun.set(t, k); }
      } else {
        if (!C.regs.has(k)) C.regs.set(k, {});
        C.regs.get(k)[m[1]] = n;
      }
    }
    doc.addEventListener('mousemove', (e) => {
      if (C.editing) return;
      const t = thingAt(e);
      if (!same(t, S.hover)) { S.hover = t; drawBoxes(); }
    });
    // The pointer leaving the frame is a mouseleave on its root element.
    doc.documentElement.addEventListener('mouseleave', () => { if (S.hover) { S.hover = null; drawBoxes(); } });
    doc.addEventListener('click', (e) => {
      const a = e.target && e.target.closest ? e.target.closest('a') : null;
      if (a) e.preventDefault();
      if (C.editing) { if (!C.editing.span.contains(e.target)) finishEdit(true); return; }
      select(thingAt(e));
    });
    doc.addEventListener('dblclick', (e) => {
      const t = thingAt(e);
      if (t && t.type === 'run') { e.preventDefault(); select(t); startEdit(t.i); }
    });
    doc.addEventListener('keydown', onKey);
  }
  function same(a, b) { return (!a && !b) || (a && b && a.type === b.type && a.i === b.i && a.k === b.k && a.label === b.label && a.el === b.el); }
  function overText(t, e) {
    if (!C.doc.createRange) return true;
    const r = C.doc.createRange();
    r.selectNodeContents(t);
    if (!r.getClientRects) return true;
    for (const b of r.getClientRects()) if (e.clientX >= b.left - 2 && e.clientX <= b.right + 2 && e.clientY >= b.top - 2 && e.clientY <= b.bottom + 2) return true;
    return false;
  }
  function thingAt(e) {
    const doc = C.doc;
    let t = null;
    if (doc.caretRangeFromPoint) { const r = doc.caretRangeFromPoint(e.clientX, e.clientY); t = r && r.startContainer; }
    else if (doc.caretPositionFromPoint) { const p = doc.caretPositionFromPoint(e.clientX, e.clientY); t = p && p.offsetNode; }
    if (t && t.nodeType === 3 && C.textRun.has(t) && overText(t, e)) return { type: 'run', i: C.textRun.get(t) };
    let el = e.target;
    if (el && el.nodeType !== 1) el = el.parentElement;
    if (!el) return null;
    for (const c of el.childNodes) if (c.nodeType === 3 && C.textRun.has(c) && overText(c, e)) return { type: 'run', i: C.textRun.get(c) };
    const k = regionOf(el);
    if (k != null) return { type: 'region', k, el: el.localName === 'rect' ? 'bar' : undefined };
    return null;
  }
  function regionOf(node) {
    let best = null, bestB = null;
    for (const [k, r] of C.regs) {
      if (!r.b || !r.e) continue;
      const after = r.b.compareDocumentPosition(node) & 4; // node follows b
      const before = node.compareDocumentPosition(r.e) & 4; // e follows node
      if (after && before && (!bestB || bestB.compareDocumentPosition(r.b) & 4)) { best = k; bestB = r.b; }
    }
    return best;
  }
  function runRegion(i) { const t = C.runText.get(i); return t ? regionOf(t) : null; }
  function rectOf(thing) {
    if (!C.doc || !thing) return null;
    const r = C.doc.createRange();
    if (thing.type === 'run') {
      if (C.editing && C.editing.i === thing.i) { const b = C.editing.span.getBoundingClientRect(); return { x: b.left, y: b.top, w: b.width, h: b.height }; }
      const t = C.runText.get(thing.i);
      if (!t || !t.parentNode) return null;
      r.selectNodeContents(t);
    } else if (thing.type === 'region') {
      const g = C.regs.get(thing.k);
      if (!g || !g.b || !g.e) return null;
      r.setStartAfter(g.b); r.setEndBefore(g.e);
    } else if (thing.type === 'el') {
      const b = thing.node.getBoundingClientRect();
      return { x: b.left, y: b.top, w: b.width, h: b.height };
    } else return null;
    if (!r.getBoundingClientRect) return null;
    const b = r.getBoundingClientRect();
    if (!b || (!b.width && !b.height)) return null;
    return { x: b.left, y: b.top, w: b.width, h: b.height };
  }
  function drawBoxes() {
    if (!C.overlay) return;
    const boxes = [];
    const add = (thing, cls, tag) => {
      const r = rectOf(thing);
      if (!r) return;
      const s = C.scale, pad = 3;
      const b = h('div', { class: 'box ' + cls, style: { left: (r.x * s - pad) + 'px', top: (r.y * s - pad) + 'px', width: (r.w * s + pad * 2) + 'px', height: (r.h * s + pad * 2) + 'px' } });
      if (tag) { if (r.y * s < 28) b.classList.add('under'); b.append(h('span', { class: 'tag' }, tag)); }
      boxes.push(b);
    };
    const lab = selLabel();
    if (S.sel && S.sel.type === 'node' && lab) {
      for (const t of placesOf(lab)) add(t, t.type === 'region' ? 'region sel' : 'sel', null);
    }
    if (S.sel && (S.sel.type === 'run' || S.sel.type === 'region')) {
      if (S.sel.type === 'run') { const k = runRegion(S.sel.i); if (k != null) add({ type: 'region', k }, 'region', null); }
      add(S.sel, (S.sel.type === 'region' ? 'region ' : '') + 'sel', tagOf(S.sel));
    }
    if (S.hover && !same(S.hover, S.sel)) add(S.hover, (S.hover.type === 'region' ? 'region ' : '') + 'hover', tagOf(S.hover));
    C.overlay.replaceChildren(...boxes);
  }
  function tagOf(thing) {
    const tr = trace(thing);
    if (!tr) return '';
    return tr.tag || '';
  }
  // Every run and part on the page that shows a node, for the Layers list.
  function placesOf(label) {
    const out = [];
    if (!S.canvas) return out;
    for (const i of C.runText.keys()) { const tr = trace({ type: 'run', i }); if (tr && tr.chain.includes(label) && tr.chain.indexOf(label) > 1) out.push({ type: 'run', i }); }
    for (const k of C.regs.keys()) { const tr = trace({ type: 'region', k }); if (tr && tr.chain.includes(label) && tr.chain.indexOf(label) > 1) out.push({ type: 'region', k }); }
    return out;
  }
  function select(thing) {
    finishEdit(true);
    S.sel = thing;
    S.rtab = 'inspect';
    drawBoxes(); renderRight(); renderList(left.lastChild);
  }
  function selectNode(label) {
    S.sel = { type: 'node', label };
    S.rtab = 'inspect';
    if (S.view === 'graph') renderStage();
    drawBoxes(); renderRight(); renderList(left.lastChild);
  }
  function selLabel() {
    if (!S.sel) return '';
    if (S.sel.type === 'node') return S.sel.label;
    const tr = trace(S.sel);
    return tr && tr.src ? tr.src : '';
  }

  // ---------- tracing a word or a part back to the fragment it came from ----------
  function opText(label) { const n = nodeOf(label); return n && typeof n.text === 'string' ? n.text : ''; }
  function opParse(t) {
    const lines = String(t).split('\n');
    const w = {};
    for (const l of lines.slice(1)) { const i = l.indexOf('='); if (i > 0 && l.slice(0, i) !== 'in') w[l.slice(0, i)] = l.slice(i + 1); }
    return { name: lines[0], with: w };
  }
  function inputsOf(label) { const n = nodeOf(label); return n ? (n.edges || []).map((e) => e.to).filter(Boolean) : []; }
  function sepOf(op, text) {
    if (op.with.sep === 'tab') return '\t';
    if (op.with.sep === 'comma') return ',';
    return first(text).includes('\t') ? '\t' : ',';
  }
  function tableLines(text) {
    const out = [];
    String(text).split('\n').forEach((l, j) => { if (l.replace(/\r$/, '') !== '') out.push(j); });
    return out;
  }
  function header(text, sep) { return first(text).replace(/\r$/, '').split(sep).map((c) => c.trim()); }
  function setField(text, line, col, v, sep) {
    if (/[\r\n]/.test(v) || v.includes(sep)) throw new Error('a cell here cannot hold ' + (sep === '\t' ? 'a tab' : 'a comma') + ' or a line break');
    const lines = String(text).split('\n');
    if (line == null || line >= lines.length) throw new Error('that row is not there any more');
    const cr = lines[line].endsWith('\r');
    const f = (cr ? lines[line].slice(0, -1) : lines[line]).split(sep);
    if (col >= f.length) throw new Error('that column is not there any more');
    const m = /^(\s*)([\s\S]*?)(\s*)$/.exec(f[col]);
    f[col] = m[1] + v + m[3];
    lines[line] = f.join(sep) + (cr ? '\r' : '');
    return lines.join('\n');
  }
  function mdReplace(md, tag, old, nw, k) {
    if (/[\r\n]/.test(nw)) throw new Error('one line here; open Source to add lines');
    const lines = md.split('\n');
    const hits = [];
    lines.forEach((l, j) => {
      const s = l.replace(/\r$/, '');
      if (/^H[1-3]$/.test(tag)) {
        const m = /^(#{1,3}) +(.*)$/.exec(s);
        if (m && m[1].length === +tag[1] && m[2].trim() === old) hits.push([j, m[1] + ' ' + nw]);
      } else if (tag === 'LI') {
        if (s.startsWith('- ') && s.slice(2) === old) hits.push([j, '- ' + nw]);
      } else if (s.trim() === old && !/^(#{1,3} |- )/.test(s)) {
        const at = s.indexOf(old);
        hits.push([j, s.slice(0, at) + nw + s.slice(at + old.length)]);
      }
    });
    const hit = hits[k] || (hits.length === 1 ? hits[0] : null);
    if (!hit) throw new Error('this line is not in the notes as written; open Source to edit them');
    lines[hit[0]] = hit[1] + (lines[hit[0]].endsWith('\r') ? '\r' : '');
    return lines.join('\n');
  }
  function stepOf(label, sub) {
    const n = nodeOf(label);
    const r = role(label);
    let title = bare(label), s = sub || '';
    if (!s && n) {
      if (r === 'src') s = n.file ? n.file + (n.select && n.select !== 'whole' ? ' · ' + n.select.replace(':', ' ') : '') : short(n.text || '', 40);
      else if (r === 'out') s = first(n.text);
      else if (r === 'op') { const o = opParse(n.text); s = o.name + Object.keys(o.with).map((k) => ' · ' + k + ' ' + o.with[k]).join(''); }
      else s = first(n.text);
    }
    return { label, role: r, title, sub: s };
  }
  function trace(thing) {
    if (!thing || !S.canvas) return null;
    const key = thing.type + ':' + (thing.i != null ? thing.i : thing.k);
    if (C.traces.has(key) && thing.type !== 'el') return C.traces.get(key);
    let tr;
    try { tr = thing.type === 'run' ? traceRun(thing.i) : thing.type === 'region' ? traceRegion(thing.k) : null; } catch (e) { tr = { chain: [], steps: [], why: e.message }; }
    if (tr) C.traces.set(key, tr);
    return tr;
  }
  function pageSteps() {
    const out = 'out/' + S.page, top = S.canvas.top;
    return { chain: [out, top], steps: [stepOf(out, pagePath(S.page)), stepOf(top)] };
  }
  function traceRun(i) {
    const c = S.canvas.runs[i];
    const t = C.runText.get(i);
    const text = t ? t.data : '';
    const tag = t && t.parentElement ? t.parentElement.localName.toUpperCase() : '';
    const what = (v) => '“' + short(text, 28) + '” → “' + short(v, 28) + '”';
    if (S.kind === 'file') {
      const v0 = S.canvas.version;
      return { text, chain: [S.open], steps: [{ label: S.open, role: 'src', title: S.open.split('/').pop(), sub: S.open + ' · bytes ' + c.at[0] + '–' + c.at[1] }], tag: S.open.split('/').pop(),
        edit: (v) => editFile(S.open, (ft) => {
          if (unesc(sliceBytes(ft, c.at[0], c.at[1])) !== text) throw new Error(S.open + ' changed since this view was drawn');
          return spliceBytes(ft, c.at[0], c.at[1], esc(v));
        }, what(v), v0) };
    }
    const base = pageSteps();
    base.text = text;
    if (c.node && c.tpl) {
      const n = c.node;
      base.chain.push(n); base.steps.push(stepOf(n));
      base.src = n; base.tag = bare(n) + ' · ' + whereOf(n);
      base.edit = (v) => editFragment(n, (old) => {
        if (unesc(sliceBytes(old, c.tpl[0], c.tpl[1])) !== text) throw new Error(whereOf(n) + ' changed since this view was drawn');
        return spliceBytes(old, c.tpl[0], c.tpl[1], esc(v));
      }, what(v));
      return base;
    }
    if (c.node) {
      const ins = inputsOf(base.chain[1]);
      if (ins[1]) { base.chain.push(ins[1]); base.steps.push(stepOf(ins[1], 'the page’s lines of words, in order')); }
      base.chain.push(c.node); base.steps.push(stepOf(c.node));
      base.src = c.node; base.tag = bare(c.node);
      base.edit = (v) => editFragment(c.node, (old) => {
        if (unesc(old) !== text) throw new Error(bare(c.node) + ' changed since this view was drawn');
        return esc(v);
      }, what(v));
      return base;
    }
    if (!c.in) { base.why = 'This text is not traced to one fragment.'; base.tag = 'text'; return base; }
    const via = c.in;
    base.chain.push(via); base.steps.push(stepOf(via));
    if (role(via) === 'src') {
      base.src = via; base.tag = bare(via) + ' · ' + whereOf(via);
      base.edit = (v) => editFragment(via, (old) => {
        const e1 = old.split(esc(text)).length - 1, e0 = old.split(text).length - 1;
        if (e1 === 1) return replaceOnce(old, esc(text), esc(v), whereOf(via));
        if (e0 === 1) return replaceOnce(old, text, v, whereOf(via));
        throw new Error(whereOf(via) + ' holds these words more than once; open Source to edit it');
      }, what(v));
      return base;
    }
    const op = opParse(opText(via));
    const ins = inputsOf(via);
    const src = ins.length === 1 && role(ins[0]) === 'src' ? ins[0] : null;
    const srcText = src ? opText(src) : '';
    if (src) { base.chain.push(src); base.steps.push(stepOf(src)); base.src = src; }
    const need = (cond) => { if (!cond) throw new Error('drawn from other steps, not straight from a fragment'); };
    switch (op.name) {
      case 'md-html': {
        need(src);
        let k = 0;
        for (const [j, tt] of C.runText) {
          if (j >= i) break;
          const cj = S.canvas.runs[j];
          if (cj && cj.in === via && tt.data === text && tt.parentElement && tt.parentElement.localName.toUpperCase() === tag) k++;
        }
        base.tag = bare(src) + ' · ' + whereOf(src);
        base.edit = (v) => editFragment(src, (md) => mdReplace(md, tag, text, v, k), what(v));
        return base;
      }
      case 'table-html': {
        need(src);
        const sep = sepOf(op, srcText), hd = header(srcText, sep);
        const cell = t.parentElement.closest('td,th');
        const tr = cell && cell.parentElement;
        need(cell && tr);
        const ci = Array.prototype.indexOf.call(tr.children, cell);
        const cols = op.with.cols ? op.with.cols.split(',').map((x) => hd.indexOf(x.trim())) : hd.map((_, j) => j);
        const col = cols[ci];
        let row = 0;
        if (cell.localName === 'td') {
          const body = tr.parentElement;
          row = Array.prototype.filter.call(body.children, (x) => x.localName === 'tr').indexOf(tr) + 1;
        }
        const lines = tableLines(srcText);
        const key = row ? srcText.split('\n')[lines[row]].split(sep)[0].trim() : 'header';
        base.cell = { row, col, name: hd[col], key };
        base.tag = whereOf(src).split('/').pop() + ' · ' + (row ? key + ', ' + hd[col] : 'header');
        base.edit = (v) => editFragment(src, (tx) => setField(tx, tableLines(tx)[row], col, v, sep), hd[col] + (row ? ' for ' + key : ' heading') + ': ' + what(v));
        return base;
      }
      case 'field': {
        const texts = ins.map(opText);
        const all = texts.join('');
        const sep = sepOf(op, all), hd = header(all, sep);
        const col = hd.indexOf(op.with.name);
        need(col >= 0);
        let g = 0, at = null;
        texts.forEach((tx, j) => tx.split('\n').forEach((l, L) => { if (l.replace(/\r$/, '') !== '') { if (g === 1 && !at) at = [j, L]; g++; } }));
        need(at);
        const inp = ins[at[0]];
        if (!src) { base.chain.push(inp); base.steps.push(stepOf(inp)); base.src = inp; }
        const key = texts[at[0]].split('\n')[at[1]].split(sep)[0].trim();
        base.cell = { row: 1, col, name: op.with.name, key };
        base.tag = whereOf(inp).split('/').pop() + ' · ' + key + ', ' + op.with.name;
        base.edit = (v) => editFragment(inp, (tx) => setField(tx, at[1], col, v, sep), op.with.name + ' for ' + key + ': ' + what(v));
        return base;
      }
      case 'svg-bars': {
        need(src);
        const sep = sepOf(op, srcText), hd = header(srcText, sep);
        const lc = hd.indexOf(op.with.label), vc = hd.indexOf(op.with.value);
        const svg = t.parentElement.closest('svg');
        const texts = svg ? Array.from(svg.querySelectorAll('text')) : [];
        const ti = texts.indexOf(t.parentElement);
        need(ti >= 0 && lc >= 0 && vc >= 0);
        const row = Math.floor(ti / 2) + 1, col = ti % 2 ? vc : lc;
        const lines = tableLines(srcText);
        const key = srcText.split('\n')[lines[row]].split(sep)[lc].trim();
        base.cell = { row, col, name: hd[col], key };
        base.chart = via;
        base.tag = whereOf(src).split('/').pop() + ' · ' + key + ', ' + hd[col];
        base.edit = (v) => {
          if (col === vc && !/^-?\d+(\.\d+)?$/.test(v.trim())) return Promise.reject(new Error(hd[col] + ' is drawn as a bar, so it takes a number'));
          return editFragment(src, (tx) => setField(tx, tableLines(tx)[row], col, v.trim(), sep), hd[col] + ' for ' + key + ': ' + what(v));
        };
        return base;
      }
      case 'escape-html': {
        need(src);
        base.tag = bare(src) + ' · ' + whereOf(src);
        base.edit = (v) => editFragment(src, (old) => replaceOnce(old, text, v, whereOf(src)), what(v));
        return base;
      }
      case 'sum':
        base.why = 'This is the sum of ' + (op.with.col || 'a column') + '. Change the rows it adds up.';
        base.tag = 'sum of ' + (op.with.col || '');
        base.data = src;
        return base;
      case 'slots':
        base.why = 'A filled template inside this page. Open it in the graph to edit what fills it.';
        base.tag = bare(via);
        return base;
      default:
        base.why = 'Drawn by the step ' + (op.name || bare(via)) + '. Its inputs are edited in the graph.';
        base.tag = bare(via);
        return base;
    }
  }
  function traceRegion(k) {
    const g = S.canvas.regions[k];
    if (!g) return null;
    const base = pageSteps();
    base.chain.push(g.node);
    base.steps.push(stepOf(g.node, 'fills {{' + g.slot + '}}'));
    base.slot = g.slot;
    const r = role(g.node);
    if (r === 'src') { base.src = g.node; base.tag = '{{' + g.slot + '}} · ' + whereOf(g.node); return base; }
    const op = opParse(opText(g.node));
    base.op = op.name;
    base.opLabel = g.node;
    const ins = inputsOf(g.node);
    for (const x of ins) if (role(x) === 'src') { base.chain.push(x); base.steps.push(stepOf(x)); }
    const src = ins.length === 1 && role(ins[0]) === 'src' ? ins[0] : null;
    if (src) base.src = src;
    if (op.name === 'svg-bars') base.chart = g.node;
    if ((op.name === 'table-html' || op.name === 'svg-bars' || op.name === 'sum' || op.name === 'field') && src && looksTable(opText(src))) base.data = src;
    base.tag = '{{' + g.slot + '}} · ' + op.name;
    return base;
  }
  async function runEdit(i, v) {
    const tr = trace({ type: 'run', i });
    if (!tr || !tr.edit) throw new Error((tr && tr.why) || 'This text cannot be edited here.');
    await tr.edit(v);
  }

  // ---------- editing in place ----------
  function startEdit(i) {
    if (C.editing) finishEdit(true);
    const ro = whyReadOnly();
    if (ro) return fail(ro);
    const tr = trace({ type: 'run', i });
    if (!tr || !tr.edit) return fail((tr && tr.why) || 'This text cannot be edited here.');
    const t = C.runText.get(i);
    if (!t) return;
    const doc = C.doc;
    const span = doc.createElement('span');
    try { span.contentEditable = 'plaintext-only'; } catch (e) { span.contentEditable = 'true'; }
    if (span.contentEditable !== 'plaintext-only') span.setAttribute('contenteditable', 'true');
    Object.assign(span.style, { outline: '2px solid #3b5bdb', outlineOffset: '3px', borderRadius: '2px', background: 'rgba(59,91,219,.07)', caretColor: '#3b5bdb' });
    t.replaceWith(span);
    span.append(t);
    C.editing = { i, span, before: t.data };
    span.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); finishEdit(true); }
      else if (e.key === 'Escape') { e.preventDefault(); finishEdit(false); }
      e.stopPropagation();
    });
    span.addEventListener('input', () => { measure(); fit(); drawBoxes(); });
    span.addEventListener('blur', () => setTimeout(() => finishEdit(true), 0));
    if (span.focus) span.focus();
    try {
      const r = doc.createRange(); r.selectNodeContents(span);
      const s = doc.defaultView.getSelection(); s.removeAllRanges(); s.addRange(r);
    } catch (e) { /* no selection here */ }
    S.hover = null;
    drawBoxes(); renderRight();
  }
  function finishEdit(save) {
    const ed = C.editing;
    if (!ed) return;
    C.editing = null;
    const text = ed.span.textContent.replace(/[\r\n]+/g, ' ');
    const t = C.doc.createTextNode(save ? text : ed.before);
    if (ed.span.parentNode) ed.span.replaceWith(t);
    C.runText.set(ed.i, t); C.textRun.set(t, ed.i);
    C.traces.delete('run:' + ed.i);
    if (save && text !== ed.before) {
      if (t.parentElement) t.parentElement.style.opacity = '.55';
      const back = () => { t.data = ed.before; if (t.parentElement) t.parentElement.style.opacity = ''; measure(); fit(); drawBoxes(); };
      // The trace reads the run's text as it was drawn.
      t.data = ed.before;
      const tr = trace({ type: 'run', i: ed.i });
      t.data = text;
      if (!tr || !tr.edit) { back(); fail((tr && tr.why) || 'This text cannot be edited here.'); return; }
      tr.edit(text).catch((e) => { back(); fail(e); });
    }
    drawBoxes();
  }

  // ---------- design: tokens, preview and the contrast check ----------
  function cssSources() {
    if (S.kind === 'chain' && S.model) {
      return S.model.nodes.filter((n) => role(n.label) === 'src' && typeof n.text === 'string' && looksCss(n))
        .map((n) => ({ kind: 'node', label: n.label, name: n.file || bare(n.label), text: n.text }));
    }
    if (S.kind === 'file' && /^(html?|svg|css)$/.test(ext(S.open))) return [{ kind: 'file', path: S.open, name: S.open, text: S.fileText }];
    return [];
  }
  function looksCss(n) {
    const t = n.text;
    if (/\.css$/i.test(n.file || '')) return true;
    return /--[A-Za-z0-9_-]+\s*:/.test(t) && /[{}]/.test(t) && !/\{\{/.test(t);
  }
  function tokType(name, v) {
    if (/^#([0-9a-f]{3}|[0-9a-f]{4}|[0-9a-f]{6}|[0-9a-f]{8})$/i.test(v) || /^(rgb|hsl)a?\(/i.test(v)) return 'color';
    if (/^-?\d*\.?\d+(px|rem|em)$/.test(v)) return 'length';
    if (/font|family/i.test(name) || (/,/.test(v) && /sans|serif|mono|system/i.test(v))) return 'font';
    return 'other';
  }
  function tokensOf(text) {
    const out = [];
    const re = /(--[A-Za-z0-9_-]+)\s*:\s*([^;}{]+?)\s*(?=[;}])/g;
    let m;
    while ((m = re.exec(text))) if (!out.some((t) => t.name === m[1])) out.push({ name: m[1], value: m[2].trim(), type: tokType(m[1], m[2].trim()) });
    if (!out.length) {
      const seen = new Set();
      const hx = /#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{3})\b/g;
      while ((m = hx.exec(text))) { const v = m[0].toLowerCase(); if (!seen.has(v)) { seen.add(v); out.push({ name: v, value: v, type: 'color', hex: true }); } }
    }
    return out;
  }
  function setDecl(text, tok, value) {
    if (tok.hex) return text.replace(new RegExp(reEsc(tok.name) + '\\b', 'gi'), () => value);
    const re = new RegExp('(' + reEsc(tok.name) + '\\s*:\\s*)([^;}{]+?)(\\s*[;}])');
    if (!re.test(text)) throw new Error(tok.name + ' is not set in this style any more');
    return text.replace(re, (all, a, b, c) => a + value + c);
  }
  function docs() { const out = []; if (C.doc) out.push(C.doc); for (const f of C.thumbs.values()) if (f.contentDocument) out.push(f.contentDocument); return out; }
  function preview(tok, value) {
    if (tok.hex) return;
    C.preview[tok.name] = value;
    for (const d of docs()) applyPreview(d);
    measure(); fit(); drawBoxes();
  }
  function applyPreview(d) {
    if (!d || !d.documentElement) return;
    for (const k of Object.keys(C.preview)) d.documentElement.style.setProperty(k, C.preview[k]);
  }
  async function commitToken(src, tok, value) {
    try {
      const what = (tok.hex ? 'Colour ' + tok.name : tok.name) + ' → ' + short(value, 24);
      if (src.kind === 'node') await editFragment(src.label, (t) => setDecl(t, tok, value), what);
      else await editFile(src.path, (t) => setDecl(t, tok, value), what);
    } catch (e) { fail(e); }
    C.preview = {};
    renderRight();
  }
  function parseColor(s) {
    s = String(s || '').trim();
    let m = /^#([0-9a-f]{3,8})$/i.exec(s);
    if (m) {
      let x = m[1];
      if (x.length <= 4) x = x.split('').map((c) => c + c).join('');
      return [parseInt(x.slice(0, 2), 16), parseInt(x.slice(2, 4), 16), parseInt(x.slice(4, 6), 16), x.length === 8 ? parseInt(x.slice(6, 8), 16) / 255 : 1];
    }
    m = /^rgba?\(\s*([\d.]+)[\s,]+([\d.]+)[\s,]+([\d.]+)(?:[\s,/]+([\d.]+%?))?\s*\)$/i.exec(s);
    if (m) return [+m[1], +m[2], +m[3], m[4] == null ? 1 : m[4].endsWith('%') ? parseFloat(m[4]) / 100 : +m[4]];
    if (s === 'transparent') return [0, 0, 0, 0];
    if (s === 'white') return [255, 255, 255, 1];
    if (s === 'black') return [0, 0, 0, 1];
    return null;
  }
  function lum(c) {
    const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); };
    return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2]);
  }
  function over(top, under) { const a = top[3]; return [0, 1, 2].map((i) => top[i] * a + under[i] * (1 - a)).concat(1); }
  function ratio(a, b) { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); }
  function toHex(c) { return '#' + c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, '0')).join(''); }
  function runCheck() {
    S.check = null;
    const doc = C.doc;
    if (!doc || !doc.body || !doc.defaultView) return;
    const win = doc.defaultView;
    const fails = [];
    let n = 0, min = 21, minPair = null;
    const tw = doc.createTreeWalker(doc.body, 4 /* text */);
    const seen = new Set();
    let t;
    while ((t = tw.nextNode())) {
      if (!t.data.trim()) continue;
      const el = t.parentElement;
      if (!el || seen.has(el) || /^(style|script|title|textarea)$/.test(el.localName)) continue;
      seen.add(el);
      const cs = win.getComputedStyle(el);
      if (cs.display === 'none' || cs.visibility === 'hidden') continue;
      let fg = parseColor(cs.color);
      if (!fg) continue;
      let bg = [255, 255, 255, 1];
      const layers = [];
      for (let p = el; p && p.nodeType === 1; p = p.parentElement) {
        const b = parseColor(win.getComputedStyle(p).backgroundColor);
        if (b && b[3] > 0) { layers.push(b); if (b[3] >= 1) break; }
      }
      for (let j = layers.length - 1; j >= 0; j--) bg = over(layers[j], bg);
      fg = over(fg, bg);
      const size = parseFloat(cs.fontSize) || 16, weight = parseInt(cs.fontWeight, 10) || 400;
      const large = size >= 24 || (size >= 18.66 && weight >= 700);
      const need = large ? 3 : 4.5;
      const r = ratio(fg, bg);
      n++;
      if (r < min) { min = r; minPair = [toHex(fg), toHex(bg)]; }
      if (r < need) fails.push({ el, text: t, ratio: r, need, fg: toHex(fg), bg: toHex(bg) });
    }
    S.check = { n, min, minPair, fails };
    renderTop();
    if (S.rtab === 'design') renderRight();
  }

  // ---------- thumbnails of the chain's other pages ----------
  async function renderThumbs() {
    const strip = stage.querySelector('.strip');
    C.thumbs = new Map();
    if (!strip || S.kind !== 'chain' || pages().length < 2) { if (strip) strip.replaceChildren(); return; }
    const inner = h('div', { class: 'in' });
    strip.replaceChildren(inner);
    for (const p of pages().slice(0, 8)) {
      const f = h('iframe', { title: p.name, tabindex: '-1' });
      const b = h('button', { class: 'thumb' + (p.name === S.page ? ' on' : ''), 'data-page': p.name, title: p.path, onclick: () => switchPage(p.name) },
        h('div', { class: 'tv' }, f), h('span', { class: 'tn' }, p.name));
      inner.append(b);
      C.thumbs.set(p.name, f);
      f.addEventListener('load', () => applyPreview(f.contentDocument));
      try {
        const c = p.name === S.page ? S.canvas : await getJSON('api/studio/canvas?graph=' + encodeURIComponent(S.open) + '&page=' + encodeURIComponent(p.name));
        f.srcdoc = withBase(c.html, dirOf(p.path));
      } catch (e) { /* the tab still opens it */ }
    }
  }
  // After a write: every page the change reached shows it in its thumbnail.
  async function refreshThumbs() {
    if (!C.thumbs || S.kind !== 'chain') return;
    for (const [name, f] of C.thumbs) {
      if (!f.isConnected) continue;
      const p = pages().find((x) => x.name === name);
      if (!p) continue;
      try {
        const c = name === S.page ? S.canvas : await getJSON('api/studio/canvas?graph=' + encodeURIComponent(S.open) + '&page=' + encodeURIComponent(name));
        const html = withBase(c.html, dirOf(p.path));
        if (f.srcdoc !== html) f.srcdoc = html;
      } catch (e) { /* the thumbnail keeps what it showed */ }
    }
  }
  function renderThumbsOn() {
    for (const b of stage.querySelectorAll('.thumb')) b.classList.toggle('on', b.getAttribute('data-page') === S.page);
  }

  // ---------- graph view ----------
  function layout(model) {
    const lines = new Map();
    const vid = (label) => lines.get(label) || label;
    if (model.kind === 'chain') for (const n of model.nodes) { const m = /^src\/(.+)_t\d{4,}$/.exec(n.label); if (m) lines.set(n.label, 'lines:' + m[1]); }
    const vis = new Map();
    for (const n of model.nodes) {
      const id = vid(n.label);
      if (!vis.has(id)) vis.set(id, { id, label: n.label, members: [], ins: new Set(), outs: new Set() });
      vis.get(id).members.push(n.label);
    }
    for (const n of model.nodes) for (const e of n.edges || []) if (e.to && vis.has(vid(e.to))) {
      const a = vid(e.to), b = vid(n.label);
      if (a === b) continue;
      vis.get(b).ins.add(a); vis.get(a).outs.add(b);
    }
    const depth = new Map(), state = new Map();
    const d = (id) => {
      if (depth.has(id)) return depth.get(id);
      if (state.get(id) === 1) return 0;
      state.set(id, 1);
      let v = 0;
      for (const i of vis.get(id).ins) v = Math.max(v, d(i) + 1);
      state.set(id, 2); depth.set(id, v);
      return v;
    };
    for (const id of vis.keys()) d(id);
    const cols = [];
    for (const [id, v] of vis) { const k = depth.get(id); (cols[k] = cols[k] || []).push(v); }
    const pos = new Map();
    const W = 200, H = 46, GX = 70, GY = 16;
    cols.forEach((col, x) => col.forEach((v, y) => pos.set(v.id, y)));
    for (let pass = 0; pass < 3; pass++) {
      cols.forEach((col) => {
        col.sort((a, b) => bary(a) - bary(b));
        col.forEach((v, y) => pos.set(v.id, y));
      });
    }
    function bary(v) {
      const ns = [...v.ins, ...v.outs].map((i) => pos.get(i)).filter((x) => x != null);
      return ns.length ? ns.reduce((a, b) => a + b, 0) / ns.length : pos.get(v.id);
    }
    const tallest = Math.max(1, ...cols.map((c) => (c ? c.length : 0)));
    const boxes = new Map();
    cols.forEach((col, x) => {
      const off = (tallest - col.length) * (H + GY) / 2;
      col.forEach((v, y) => boxes.set(v.id, { v, x: 20 + x * (W + GX), y: 20 + off + y * (H + GY), w: W, h: H }));
    });
    return { boxes, width: 40 + cols.length * (W + GX) - GX, height: 40 + tallest * (H + GY) - GY };
  }
  function lineage(boxes, id) {
    const up = new Set([id]), down = new Set([id]);
    const walk = (set, dir) => { const q = [id]; while (q.length) { const x = q.pop(); const b = boxes.get(x); if (!b) continue; for (const y of b.v[dir]) if (!set.has(y)) { set.add(y); q.push(y); } } };
    walk(up, 'ins'); walk(down, 'outs');
    return new Set([...up, ...down]);
  }
  function stageGraph() {
    if (!S.model) return stage.replaceChildren(h('div', { class: 'empty' }, 'No graph is open.'));
    const L = layout(S.model);
    const lab = selLabel();
    let selId = '';
    for (const [id, b] of L.boxes) if (b.v.members.includes(lab)) selId = id;
    const lit = selId ? lineage(L.boxes, selId) : null;
    const svg = h('svg', { width: L.width, height: L.height, viewBox: '0 0 ' + L.width + ' ' + L.height, role: 'img', 'aria-label': 'Graph of ' + S.open });
    for (const [id, b] of L.boxes) for (const i of b.v.ins) {
      const a = L.boxes.get(i);
      if (!a) continue;
      const x1 = a.x + a.w, y1 = a.y + a.h / 2, x2 = b.x, y2 = b.y + b.h / 2, mx = (x1 + x2) / 2;
      const on = lit && lit.has(id) && lit.has(i);
      svg.append(h('path', { class: 'gedge' + (on ? ' lit' : lit ? ' dim' : ''), d: x2 > x1 ? 'M' + x1 + ' ' + y1 + ' C' + mx + ' ' + y1 + ' ' + mx + ' ' + y2 + ' ' + x2 + ' ' + y2 : 'M' + (a.x + a.w / 2) + ' ' + a.y + ' C' + (a.x + a.w / 2) + ' ' + (a.y - 40) + ' ' + (b.x + b.w / 2) + ' ' + (b.y - 40) + ' ' + (b.x + b.w / 2) + ' ' + b.y }));
    }
    const COL = { src: '#2f6fde', op: '#7c4ddb', join: '#6b7280', out: '#148a5b', wasm: '#c2620c' };
    for (const [id, b] of L.boxes) {
      const many = b.v.members.length > 1;
      const n = nodeOf(b.v.label);
      const r = role(b.v.label);
      const name = many ? id.slice(6) + ' text' : bare(b.v.label);
      const sub = many ? count(b.v.members.length, 'line') : r === 'op' ? first(n && n.text) : r === 'out' ? first(n && n.text) : n && n.file ? n.file : r === 'join' ? count((n.edges || []).length, 'input') : n && n.size != null ? fmtSize(n.size) : '';
      const g = h('g', { class: 'gnode' + (id === selId ? ' sel' : lit ? (lit.has(id) ? ' lit' : ' dim') : ''), transform: 'translate(' + b.x + ' ' + b.y + ')',
        onclick: () => selectNode(many ? b.v.members[0] : b.v.label) },
      h('rect', { width: b.w, height: b.h, rx: 9 }),
      h('rect', { x: 0, y: 0, width: 4, height: b.h, rx: 2, style: { fill: COL[r] || COL.join, stroke: 'none' } }),
      h('text', { x: 14, y: 19 }, short(name, 26)),
      h('text', { x: 14, y: 35, class: 'k' }, short(sub, 30)),
      h('title', null, b.v.label));
      svg.append(g);
    }
    const head = h('div', { class: 'pages' }, h('span', { class: 'ptab on' }, icon('graph'), S.open),
      h('span', { class: 'chip' }, S.kind === 'chain' ? 'render chain' : S.kind === 'net' ? 'net' : 'graph'),
      h('span', { class: 'chip' }, count(S.model.nodes.length, 'node')),
      S.kind !== 'chain' && chainWritable() ? h('button', { class: 'btn small', onclick: () => { S.sel = { type: 'node', label: '', adding: true }; renderRight(); } }, icon('plus'), 'Add node') : null,
      h('span', { class: 'devlabel' }, 'Inputs on the left, what reads them on the right'));
    stage.replaceChildren(head, h('div', { class: 'graphwrap' }, svg));
  }

  // ---------- data view ----------
  function stageData() {
    const srcs = tableSources();
    if (!srcs.includes(S.dataSrc)) S.dataSrc = srcs[0] || '';
    const label = S.dataSrc;
    const text = S.kind === 'file' ? S.fileText : opText(label);
    const n = S.kind === 'file' ? null : nodeOf(label);
    const sep = first(text).includes('\t') ? '\t' : ',';
    const lines = tableLines(text);
    const rows = lines.map((j) => text.split('\n')[j].replace(/\r$/, '').split(sep).map((c) => c.trim()));
    const ro = whyReadOnly();
    const table = h('table', { class: 'grid' });
    rows.forEach((r, ri) => {
      const tr = h('tr');
      r.forEach((v, ci) => {
        const num = ri > 0 && /^-?\d+(\.\d+)?$/.test(v);
        const cell = h(ri ? 'td' : 'th', { class: num ? 'n' : '' }, v);
        if (!ro) {
          cell.setAttribute('contenteditable', 'true');
          cell.setAttribute('spellcheck', 'false');
          cell.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); cell.blur(); } if (e.key === 'Escape') { cell.textContent = v; cell.blur(); } });
          cell.addEventListener('blur', () => {
            const nv = cell.textContent.trim();
            if (nv === v) return;
            cell.classList.add('changed');
            const what = (rows[0][ci] || 'cell') + (ri ? ' for ' + r[0] : ' heading') + ': “' + short(v, 20) + '” → “' + short(nv, 20) + '”';
            const p = S.kind === 'file'
              ? editFile(S.open, (t) => setField(t, tableLines(t)[ri], ci, nv, sep), what)
              : editFragment(label, (t) => setField(t, tableLines(t)[ri], ci, nv, sep), what);
            p.catch((e) => { cell.textContent = v; cell.classList.remove('changed'); fail(e); });
          });
        }
        tr.append(cell);
      });
      table.append(tr);
    });
    const reach = n && n.reach ? n.reach : [];
    const head = h('div', { class: 'pages' }, srcs.map((s) => h('button', { class: 'ptab' + (s === label ? ' on' : ''), onclick: () => { S.dataSrc = s; renderStage(); } }, icon('table'), S.kind === 'file' ? s : whereOf(s))),
      h('span', { class: 'devlabel' }, ro || 'Click a cell to change it; every page that reads it is drawn again'));
    stage.replaceChildren(head, h('div', { class: 'sheetpad' }, h('div', { class: 'card datacard' },
      h('div', { class: 'cardhead' }, icon('table'), h('b', null, S.kind === 'file' ? S.open : whereOf(label)),
        n && n.select && n.select !== 'whole' ? h('span', { class: 'chip' }, n.select) : null,
        h('span', { class: 'grow' }),
        reach.length ? h('span', { class: 'muted' }, 'Feeds ') : null,
        reach.map((p) => h('button', { class: 'chip link', 'data-page': p, onclick: () => { S.view = 'canvas'; switchToPage(p); } }, p))),
      table)));
  }
  async function switchToPage(p) {
    S.page = ''; S.canvas = null;
    S.view = 'canvas';
    renderAll();
    await switchPage(p);
    renderStage();
  }

  // ---------- source view ----------
  async function stageSource() {
    const ro = whyReadOnly();
    let title = S.open, text = '', save = null, note = '';
    const lab = S.srcOf || selLabel();
    if (S.kind === 'file') {
      text = S.fileText;
      save = (v) => editFile(S.open, () => v, 'Edited ' + S.open);
    } else if (lab && nodeOf(lab) && typeof nodeOf(lab).text === 'string') {
      const n = nodeOf(lab);
      title = lab;
      text = n.text;
      note = n.file ? 'From ' + n.file + (n.select !== 'whole' ? ' (' + n.select + ')' : '') + '; saving writes it there and draws again.' : 'A fragment held in the graph.';
      if (S.kind === 'chain' && role(lab) !== 'src' && S.model.spec) { note = 'Written in the spec ' + S.model.spec + '; edit it there.'; save = null; }
      else save = (v) => editFragment(lab, () => v, 'Edited ' + bare(lab));
    } else if (S.kind === 'chain' && S.model.spec) {
      title = S.model.spec;
      const f = await davGet(S.model.spec);
      text = f.text;
      note = 'The chain’s spec. Saving lowers it again and draws what changed.';
      save = (v) => editFile(S.model.spec, () => v, 'Edited the spec').then(() => tool('render', { spec: S.model.spec, graph: S.open })).then((a) => afterWrite(a, 'Drew the spec again', 0));
    } else {
      text = S.model ? S.model.nodes.map((n) => n.label + (n.edges && n.edges.length ? '  ← ' + n.edges.map((e) => e.to).join(', ') : '')).join('\n') : '';
      note = 'Pick a node to edit its fragment.';
    }
    const ta = h('textarea', { spellcheck: false, value: text, 'aria-label': title });
    if (ro || !save) ta.readOnly = true;
    const btn = h('button', { class: 'btn primary small', disabled: !!ro || !save, onclick: () => save(ta.value).catch(fail) }, icon('save'), 'Save');
    ta.addEventListener('keydown', (e) => { if ((e.ctrlKey || e.metaKey) && e.key === 's') { e.preventDefault(); if (save && !ro) save(ta.value).catch(fail); } });
    stage.replaceChildren(h('div', { class: 'sheetpad' }, h('div', { class: 'card srccard' },
      h('div', { class: 'cardhead' }, icon('code'), h('b', null, title), h('span', { class: 'grow' }), h('span', { class: 'muted' }, ro || note), btn), ta)));
  }

  // ---------- right: inspector and design ----------
  function renderRight() {
    const tabs = [['inspect', 'Inspect']];
    if (S.view === 'canvas') tabs.push(['design', 'Design']);
    if (!tabs.some((t) => t[0] === S.rtab)) S.rtab = 'inspect';
    const body = h('div', { class: 'insp' });
    const ro = whyReadOnly();
    if (ro && S.open) body.append(h('div', { class: 'ro-banner' }, ro));
    try {
      if (S.rtab === 'design') body.append(...designPanel());
      else body.append(...inspector());
    } catch (e) { body.append(h('div', { class: 'empty' }, e.message)); }
    right.replaceChildren(h('div', { class: 'tabs' }, tabs.map(([t, l]) => h('button', { class: S.rtab === t ? 'on' : '', onclick: () => { S.rtab = t; renderRight(); } }, l))), body);
  }
  function hints() {
    return h('div', { class: 'hint' },
      h('div', null, icon('cursor'), h('span', null, 'Click any words on a page to see the fragment they come from, through every step.')),
      h('div', null, icon('edit'), h('span', null, 'Double-click to change them in place. Every page that reads the fragment is drawn again, and only those.')),
      h('div', null, icon('palette'), h('span', null, 'Design holds the colours, type and spacing the pages share, with a contrast check.')),
      h('div', null, icon('graph'), h('span', null, 'Graph shows the nodes behind it all; any graph or net opens there too.')),
      h('div', null, icon('undo'), h('span', null, h('span', { class: 'kbd' }, 'Ctrl Z'), ' undoes, ', h('span', { class: 'kbd' }, 'Esc'), ' clears the selection.')));
  }
  function sec(title, ...kids) { return h('div', { class: 'sec' }, title ? h('h3', null, title) : null, kids); }
  function trail(steps) {
    return h('div', { class: 'trail' }, steps.map((s) => h('div', { class: 'step' }, h('span', { class: 'role ' + s.role }),
      h('div', { class: 'what' }, h('button', { onclick: () => { selectNode(s.label); } }, h('b', null, s.title)), h('span', null, s.sub)))));
  }
  function pageChips(list) {
    return h('div', { class: 'pagechips' }, list.map((p) => h('button', { class: 'chip link' + (p === S.page ? ' ok' : ''), onclick: () => (S.view === 'canvas' ? switchPage(p) : switchToPage(p)) }, icon('page'), p)));
  }
  function inspector() {
    if (!S.open) return [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, 'Studio'), h('h2', null, 'Nothing open yet')), sec('', hints())];
    const s = S.sel;
    if (!s) return emptyInspector();
    if (s.type === 'node') return s.adding ? addNodePanel() : nodePanel(s.label);
    const tr = trace(s);
    if (!tr) return emptyInspector();
    if (s.type === 'run') return runPanel(s, tr);
    return regionPanel(s, tr);
  }
  function emptyInspector() {
    const out = [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, icon(S.kind === 'file' ? 'file' : 'page'), S.kind === 'chain' ? 'Page' : S.kind === 'file' ? 'File' : S.kind),
      h('h2', null, S.page || S.open), h('p', null, S.page ? pagePath(S.page) : S.kind === 'file' ? fmtSize(enc.encode(S.fileText).length) : count(S.model ? S.model.nodes.length : 0, 'node')))];
    if (S.kind === 'chain' && S.model) {
      const srcs = S.model.nodes.filter((n) => role(n.label) === 'src' && !/_t\d{4,}$/.test(n.label));
      const lines = S.model.nodes.filter((n) => /_t\d{4,}$/.test(n.label)).length;
      out.push(sec('This chain', h('div', { class: 'field' }, h('label', null, 'Pages'), h('div', { class: 'v' }, String(pages().length))),
        h('div', { class: 'field' }, h('label', null, 'Fragments'), h('div', { class: 'v' }, String(srcs.length) + (lines ? ' + ' + count(lines, 'line') + ' of words' : ''))),
        h('div', { class: 'field' }, h('label', null, 'Steps'), h('div', { class: 'v' }, String(S.model.nodes.filter((n) => role(n.label) === 'op').length))),
        S.model.spec ? h('div', { class: 'field' }, h('label', null, 'Spec'), h('div', { class: 'v mono' }, S.model.spec)) : null));
    }
    out.push(sec('How it works', hints()));
    return out;
  }
  function editBox(text, tr, multi) {
    const ro = whyReadOnly() || (tr.edit ? '' : tr.why || 'This cannot be edited here.');
    const ta = h(multi ? 'textarea' : 'textarea', { class: 'txt', value: text, rows: Math.min(6, Math.max(2, Math.ceil(text.length / 34))), 'aria-label': 'Text', spellcheck: true });
    if (ro) ta.readOnly = true;
    const go = () => { if (ta.value !== text) tr.edit(ta.value.replace(/[\r\n]+/g, ' ')).catch(fail); };
    ta.addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); go(); } });
    return [ta, ro ? h('p', { class: 'note' }, ro) : h('div', { class: 'row end' }, h('span', { class: 'muted', style: { marginRight: 'auto', fontSize: '12px' } }, 'or double-click it on the page'), h('button', { class: 'btn primary small', onclick: go }, 'Apply'))];
  }
  function runPanel(s, tr) {
    const text = tr.text;
    const src = tr.src ? nodeOf(tr.src) : null;
    const out = [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, h('span', { class: 'role ' + (tr.src ? role(tr.src) : 'join') }), tr.cell ? 'Cell' : 'Text'),
      h('h2', null, '“' + short(text, 60) + '”'), h('p', null, tr.tag || ''))];
    if (tr.cell) out.push(sec('In the data', h('div', { class: 'field' }, h('label', null, 'Row'), h('div', { class: 'v' }, tr.cell.row ? tr.cell.key : 'header')),
      h('div', { class: 'field' }, h('label', null, 'Column'), h('div', { class: 'v' }, tr.cell.name)),
      tr.src ? h('div', { class: 'row', style: { marginTop: '6px' } }, h('button', { class: 'btn small', onclick: () => { S.dataSrc = tr.src; setView('data'); } }, icon('table'), 'Open the table')) : null));
    out.push(sec(C.editing ? 'Editing on the page' : 'Text', ...(C.editing ? [h('p', { class: 'note', style: { marginTop: 0 } }, h('span', { class: 'kbd' }, 'Enter'), ' saves, ', h('span', { class: 'kbd' }, 'Esc'), ' cancels.')] : editBox(text, tr))));
    out.push(sec('Where it comes from', trail(tr.steps)));
    if (src && src.reach && src.reach.length) out.push(sec('Pages that show it', pageChips(src.reach), src.reach.length > 1 ? h('p', { class: 'note' }, 'One fragment, ' + count(src.reach.length, 'page') + ': an edit here changes all of them.') : null));
    if (tr.chart) out.push(...chartSecs(tr.chart));
    return out;
  }
  function regionPanel(s, tr) {
    const out = [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, h('span', { class: 'role op' }), 'Part of the page'),
      h('h2', null, '{{' + tr.slot + '}}'), h('p', null, tr.op ? 'drawn by ' + tr.op : 'a fragment'))];
    out.push(sec('Where it comes from', trail(tr.steps)));
    if (tr.chart) out.push(...chartSecs(tr.chart));
    const row = [];
    if (tr.data) row.push(h('button', { class: 'btn small', onclick: () => { S.dataSrc = tr.data; setView('data'); } }, icon('table'), 'Edit its data'));
    if (tr.src && !tr.data) row.push(h('button', { class: 'btn small', onclick: () => { S.srcOf = tr.src; setView('source'); } }, icon('code'), 'Edit ' + whereOf(tr.src)));
    if (row.length) out.push(sec('', h('div', { class: 'row' }, row)));
    const src = tr.src ? nodeOf(tr.src) : null;
    if (src && src.reach && src.reach.length) out.push(sec('Pages that show it', pageChips(src.reach)));
    return out;
  }
  function chartSecs(label) {
    const op = opParse(opText(label));
    const ins = inputsOf(label);
    const data = ins[0] ? opText(ins[0]) : '';
    const hd = data ? header(data, sepOf(op, data)) : [];
    const ro = whyReadOnly();
    const set = (k, v) => setOpParam(label, k, String(v)).catch(fail);
    const num = (k, d, min, max, stp, unit) => knob(k[0].toUpperCase() + k.slice(1), +(op.with[k] || d), min, max, stp, unit || 'px', null, (v) => set(k, v), !!ro);
    const pick = (k) => h('select', { class: 'txt', style: { height: '30px', padding: '0 8px' }, disabled: !!ro, onchange: (e) => set(k, e.target.value) },
      hd.map((c) => h('option', { value: c, selected: c === op.with[k] ? true : null }, c)));
    return [sec('Chart', h('div', { class: 'field' }, h('label', null, 'Labels'), pick('label')), h('div', { class: 'field' }, h('label', null, 'Values'), pick('value')),
      num('width', 480, 240, 1100, 10), num('bar', 18, 8, 48, 1), num('gap', 4, 0, 24, 1),
      h('p', { class: 'note' }, 'These are the step’s settings' + (S.model.spec ? ', kept in ' + S.model.spec : '') + '.'))];
  }
  async function setOpParam(label, key, value) {
    const ro = whyReadOnly();
    if (ro) throw new Error(ro);
    const name = bare(label);
    if (S.kind === 'chain' && S.model.spec) {
      const f = await davGet(S.model.spec);
      const nt = specSetWith(f.text, name, key, value, S.model.spec);
      if (nt === f.text) return;
      return apply({ kind: 'file', path: S.model.spec, spec: S.model.spec, graph: S.open }, f.text, nt, name + ': ' + key + ' ' + value, f.etag);
    }
    return editFragment(label, (t) => {
      const lines = t.split('\n');
      const at = lines.findIndex((l, j) => j > 0 && l.startsWith(key + '='));
      if (at > 0) lines[at] = key + '=' + value; else lines.splice(1, 0, key + '=' + value);
      return lines.join('\n');
    }, name + ': ' + key + ' ' + value);
  }
  function specSetWith(spec, name, key, value, where) {
    const lines = spec.split('\n');
    const re = new RegExp('^(\\s*)' + reEsc(name) + '(\\s*:\\s*)\\{(.*)\\}(\\s*)$');
    const hits = lines.map((l, j) => (re.test(l) ? j : -1)).filter((j) => j >= 0);
    if (hits.length !== 1) throw new Error('the step ' + name + ' is not written on one line in ' + where + '; change it in Source');
    const m = re.exec(lines[hits[0]]);
    let body = m[3];
    const val = /^[A-Za-z0-9_#.\-]+$/.test(value) ? value : JSON.stringify(value);
    const w = /\bwith\s*:\s*\{([^}]*)\}/.exec(body);
    if (w) {
      let found = false;
      const items = w[1].split(',').map((x) => x.trim()).filter(Boolean).map((it) => {
        const kv = /^([\w-]+)\s*:/.exec(it);
        if (kv && kv[1] === key) { found = true; return key + ': ' + val; }
        return it;
      });
      if (!found) items.push(key + ': ' + val);
      body = body.slice(0, w.index) + 'with: {' + items.join(', ') + '}' + body.slice(w.index + w[0].length);
    } else {
      const o = /\bop\s*:\s*[\w-]+/.exec(body);
      if (!o) throw new Error('the step ' + name + ' has no op in ' + where);
      const at = o.index + o[0].length;
      body = body.slice(0, at) + ', with: {' + key + ': ' + val + '}' + body.slice(at);
    }
    lines[hits[0]] = m[1] + name + m[2] + '{' + body + '}' + m[4];
    return lines.join('\n');
  }
  function nodePanel(label) {
    const n = nodeOf(label);
    if (!n) return emptyInspector();
    const r = role(label);
    const ro = whyReadOnly();
    const names = { src: 'Fragment', op: 'Step', out: 'Page', join: 'Join', wasm: 'Step (WASM)' };
    const out = [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, h('span', { class: 'role ' + r }), S.kind === 'chain' ? names[r] : S.kind === 'net' ? (r === 'op' ? 'Transition' : r === 'out' ? 'Net' : 'Place') : 'Node'),
      h('h2', null, bare(label)), h('p', null, n.file ? n.file + (n.select && n.select !== 'whole' ? ' · ' + n.select : '') : n.size != null ? fmtSize(n.size) : 'no fragment'))];
    if (S.view === 'canvas') {
      const places = placesOf(label);
      out.push(sec('On this page', h('p', { class: 'note', style: { marginTop: 0 } }, places.length ? count(places.length, 'place') + ' outlined on the page.' : 'Not shown on this page.')));
    }
    if (typeof n.text === 'string') {
      const specStep = S.kind === 'chain' && S.model.spec && r !== 'src';
      const ta = h('textarea', { class: 'txt' + (n.text.length > 80 || n.text.includes('\n') ? ' code' : ''), value: n.text, spellcheck: false, 'aria-label': 'Fragment' });
      const why = ro || (specStep ? 'Written in the spec ' + S.model.spec + '; change it in Source' + (opParse(n.text).name === 'svg-bars' ? ' or with the chart settings' : '') + '.' : '');
      if (why) ta.readOnly = true;
      out.push(sec(r === 'op' ? 'Step' : 'Fragment', ta, why ? h('p', { class: 'note' }, why) : h('div', { class: 'row end' },
        h('button', { class: 'btn small', onclick: () => { S.srcOf = label; setView('source'); } }, icon('code'), 'Open large'),
        h('button', { class: 'btn primary small', onclick: () => editFragment(label, () => ta.value, 'Edited ' + bare(label)).catch(fail) }, 'Save'))));
    } else if (n.cut) out.push(sec('Fragment', h('p', { class: 'note' }, 'Too large to show here (' + fmtSize(n.size) + ').')));
    else if (n.binary) out.push(sec('Fragment', h('p', { class: 'note' }, 'Not text (' + fmtSize(n.size) + ').')));
    if (opParse(n.text || '').name === 'svg-bars' && S.kind === 'chain') out.push(...chartSecs(label));
    if (n.reach && n.reach.length) out.push(sec('Pages that read it', pageChips(n.reach)));
    const ins = (n.edges || []);
    const rd = S.readers.get(label) || [];
    if (ins.length) out.push(sec(S.kind === 'chain' ? 'Inputs' : 'Edges', h('div', { class: 'trail' }, ins.map((e) => h('div', { class: 'step' }, h('span', { class: 'role ' + role(e.to || '') }),
      h('div', { class: 'what' }, h('button', { onclick: () => e.to && selectNode(e.to) }, h('b', null, e.to ? bare(e.to) : '(missing)')), h('span', null, e.label)))))));
    if (rd.length) out.push(sec('Read by', h('div', { class: 'trail' }, rd.map((x) => h('div', { class: 'step' }, h('span', { class: 'role ' + role(x) }), h('div', { class: 'what' }, h('button', { onclick: () => selectNode(x) }, h('b', null, bare(x))), h('span', null, first(opText(x)))))))));
    if (S.kind !== 'chain' && !ro) {
      const eg = h('textarea', { class: 'txt code', style: { minHeight: '90px' }, value: ins.map((e) => e.label + ' -> ' + (e.to || '')).join('\n'), spellcheck: false, 'aria-label': 'Edges' });
      let armed = false;
      const del = h('button', { class: 'btn small', onclick: () => {
        if (!armed) { armed = true; del.textContent = 'Click again to remove'; return; }
        postGraph({ path: S.open, node: label, remove: true }).then((t) => afterWrite(t, 'Removed ' + bare(label), 0)).then(() => { S.sel = null; renderAll(); }).catch(fail);
      } }, icon('trash'), 'Remove node');
      out.push(sec('Edit edges', eg, h('p', { class: 'note' }, 'One per line: label -> node.'), h('div', { class: 'row end' }, del,
        h('button', { class: 'btn primary small', onclick: () => {
          const edges = eg.value.split('\n').map((l) => l.trim()).filter(Boolean).map((l) => { const m = /^(.*?)\s*->\s*(.+)$/.exec(l); if (!m) throw new Error('“' + l + '” is not label -> node'); return [m[1], m[2]]; });
          postGraph({ path: S.open, node: label, edges }).then((t) => afterWrite(t, 'Edges of ' + bare(label), 0)).catch(fail);
        } }, 'Save edges'))));
    }
    return out;
  }
  function addNodePanel() {
    const lab = h('input', { class: 'txt', placeholder: S.kind === 'net' ? 'p/ready or t/start' : 'label', 'aria-label': 'Label' });
    const tx = h('textarea', { class: 'txt code', style: { minHeight: '90px' }, placeholder: 'its fragment (optional)', 'aria-label': 'Fragment' });
    const eg = h('textarea', { class: 'txt code', style: { minHeight: '70px' }, placeholder: 'in -> p/ready', 'aria-label': 'Edges' });
    return [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, icon('plus'), 'New node'), h('h2', null, 'Add a node to ' + S.open)),
      sec('Node', h('div', { class: 'field' }, h('label', null, 'Label'), lab), tx, h('p', { class: 'note' }, 'Edges, one per line: label -> node.'), eg,
        h('div', { class: 'row end' }, h('button', { class: 'btn small', onclick: () => { S.sel = null; renderRight(); } }, 'Cancel'),
          h('button', { class: 'btn primary small', onclick: () => {
            const edges = eg.value.split('\n').map((l) => l.trim()).filter(Boolean).map((l) => { const m = /^(.*?)\s*->\s*(.+)$/.exec(l); return m ? [m[1], m[2]] : null; }).filter(Boolean);
            const body = { path: S.open, node: lab.value.trim(), edges };
            if (tx.value) body.text = tx.value;
            postGraph(body).then((t) => afterWrite(t, 'Added ' + body.node, 0)).then(() => selectNode(body.node)).catch(fail);
          } }, 'Add')))];
  }
  function knob(name, value, min, max, stp, unit, onInput, onCommit, disabled) {
    const lab = h('b', null, fmtNum(value) + unit);
    const fl = h('div', { class: 'fl' }), th = h('div', { class: 'th' });
    const el = h('div', { class: 'slider', role: 'slider', tabindex: disabled ? '-1' : '0', 'aria-label': name, 'aria-valuemin': min, 'aria-valuemax': max, 'aria-valuenow': value }, h('div', { class: 'tr' }), fl, th);
    let v = value;
    const show = () => { const p = Math.max(0, Math.min(1, (v - min) / (max - min || 1))) * 100; fl.style.width = p + '%'; th.style.left = p + '%'; lab.textContent = fmtNum(v) + unit; el.setAttribute('aria-valuenow', v); };
    const at = (x) => { const b = el.getBoundingClientRect(); const p = b.width ? (x - b.left) / b.width : 0; return Math.round((min + Math.max(0, Math.min(1, p)) * (max - min)) / stp) * stp; };
    show();
    if (!disabled) {
      let dragging = false;
      el.addEventListener('pointerdown', (e) => { dragging = true; if (el.setPointerCapture) el.setPointerCapture(e.pointerId); v = at(e.clientX); show(); if (onInput) onInput(v); });
      el.addEventListener('pointermove', (e) => { if (!dragging) return; const nv = at(e.clientX); if (nv !== v) { v = nv; show(); if (onInput) onInput(v); } });
      el.addEventListener('pointerup', () => { if (!dragging) return; dragging = false; if (v !== value) onCommit(v); });
      el.addEventListener('keydown', (e) => {
        if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
          e.preventDefault(); v = Math.max(min, Math.min(max, +(v + (e.key === 'ArrowRight' ? stp : -stp)).toFixed(4))); show(); if (onInput) onInput(v);
          clearTimeout(el._t); el._t = setTimeout(() => onCommit(v), 450);
        }
      });
    }
    el._set = (nv) => { v = nv; show(); if (onInput) onInput(v); };
    el._commit = () => onCommit(v);
    return h('div', { class: 'knob' }, h('div', { class: 'kl' }, h('span', null, name), lab), el);
  }
  function fmtNum(v) { return Math.abs(v - Math.round(v)) < 1e-9 ? String(Math.round(v)) : String(+v.toFixed(3)); }
  function designPanel() {
    const srcs = cssSources();
    const out = [h('div', { class: 'ihead' }, h('div', { class: 'kind' }, icon('palette'), 'Design'), h('h2', null, srcs.length ? 'Shared styles' : 'No shared styles'),
      h('p', null, srcs.length ? 'Changes preview on every page as you move them, and save to the style they live in.' : 'Nothing here defines colours or sizes the pages share.'))];
    if (srcs.length) {
      if (S.tokenSrc >= srcs.length) S.tokenSrc = 0;
      const src = srcs[S.tokenSrc];
      if (srcs.length > 1) out.push(sec('Style', h('select', { class: 'txt', style: { height: '30px', padding: '0 8px' }, onchange: (e) => { S.tokenSrc = +e.target.value; renderRight(); } },
        srcs.map((s, i) => h('option', { value: i, selected: i === S.tokenSrc ? true : null }, s.name)))));
      const toks = tokensOf(src.text);
      const ro = whyReadOnly();
      const reach = src.kind === 'node' && nodeOf(src.label) ? nodeOf(src.label).reach || [] : [];
      const colours = toks.filter((t) => t.type === 'color');
      const lengths = toks.filter((t) => t.type === 'length');
      const fonts = toks.filter((t) => t.type === 'font');
      if (colours.length) out.push(sec('Colours', h('div', { class: 'swatches' }, colours.map((t) => {
        const c = parseColor(t.value);
        const hex = c ? toHex(c) : '#000000';
        const inp = h('input', { type: 'color', value: hex, disabled: !!ro, 'aria-label': t.name });
        const sw = h('label', { class: 'sw', title: t.name + ': ' + t.value }, h('span', { class: 'c', style: { background: t.value } }), h('span', { class: 'tx' }, h('span', { class: 'n' }, t.name.replace(/^--/, '')), h('span', { class: 'h' }, t.value)), inp);
        inp.addEventListener('input', () => { sw.querySelector('.c').style.background = inp.value; sw.querySelector('.h').textContent = inp.value; preview(t, inp.value); });
        inp.addEventListener('change', () => commitToken(src, t, inp.value));
        return sw;
      }))));
      if (fonts.length) out.push(sec('Type', fonts.map((t) => h('div', { class: 'fonts' }, h('div', { class: 'muted', style: { fontSize: '12px' } }, t.name.replace(/^--/, '')),
        FONTS.map(([nm, stack]) => h('button', { class: 'fontopt' + (norm(stack) === norm(t.value) ? ' on' : ''), disabled: !!ro, style: { fontFamily: stack },
          onmouseenter: () => preview(t, stack), onmouseleave: () => { delete C.preview[t.name]; for (const d of docs()) d.documentElement.style.removeProperty(t.name); measure(); fit(); drawBoxes(); },
          onclick: () => commitToken(src, t, stack) }, nm, h('span', null, 'Aa Bb 123'))),
        FONTS.some(([, s]) => norm(s) === norm(t.value)) ? null : h('div', { class: 'fontopt on', style: { fontFamily: t.value } }, 'Current', h('span', null, short(t.value, 26)))))));
      if (lengths.length) out.push(sec('Size and spacing', lengths.map((t) => {
        const m = /^(-?\d*\.?\d+)(px|rem|em)$/.exec(t.value);
        const v = +m[1], unit = m[2];
        const max = unit === 'px' ? Math.max(48, Math.ceil(v * 3)) : Math.max(4, Math.ceil(v * 3));
        const stp = unit === 'px' ? 1 : 0.05;
        return knob(t.name.replace(/^--/, ''), v, 0, max, stp, unit, (x) => preview(t, fmtNum(x) + unit), (x) => commitToken(src, t, fmtNum(x) + unit), !!ro);
      })));
      if (!colours.length && !fonts.length && !lengths.length) out.push(sec('', h('p', { class: 'note', style: { marginTop: 0 } }, 'No colours or sizes found in ' + src.name + '.')));
      if (reach.length) out.push(sec('Used by', pageChips(reach), reach.length > 1 ? h('p', { class: 'note' }, 'All ' + count(reach.length, 'page') + ' change together.') : null));
    }
    out.push(contrastSec());
    return out;
  }
  function norm(s) { return String(s).replace(/\s+/g, '').replace(/'/g, '"').toLowerCase(); }
  function contrastSec() {
    const c = S.check;
    if (!c) return sec('Contrast', h('p', { class: 'note', style: { marginTop: 0 } }, 'Open a page to check it.'));
    const ok = !c.fails.length;
    const tile = h('div', { class: 'aa', style: { background: ok ? 'var(--ok-bg)' : 'var(--warn-bg)', color: ok ? 'var(--ok)' : 'var(--warn)' } }, ok ? 'AA' : String(c.fails.length));
    const rows = c.fails.slice(0, 8).map((f) => h('button', { class: 'check', onclick: () => { const i = C.textRun.get(f.text); if (i != null) select({ type: 'run', i }); else { S.sel = null; S.hover = { type: 'el', node: f.el }; drawBoxes(); } } },
      h('span', { class: 'sw', style: { padding: 0, border: 0 } }, h('span', { class: 'c', style: { background: f.bg, color: f.fg, display: 'flex', alignItems: 'center', justifyContent: 'center', fontWeight: 700, fontSize: '12px' } }, 'A')),
      h('span', { class: 'q' }, short(f.text.data, 34)), h('span', { class: 'mono muted' }, f.ratio.toFixed(2))));
    return sec('Contrast', h('div', { class: 'contrast' }, tile, h('div', null, h('b', null, ok ? 'All text passes AA' : count(c.fails.length, 'text') + ' below AA'),
      h('div', { class: 'muted', style: { fontSize: '12px' } }, count(c.n, 'text') + ' checked at ' + C.w + ' px; lowest ' + c.min.toFixed(2) + ':1'))),
    rows.length ? h('div', { class: 'checks', style: { marginTop: '10px' } }, rows) : null);
  }

  // ---------- keys ----------
  function onKey(e) {
    const t = e.target;
    const typing = t && (t.localName === 'input' || t.localName === 'textarea' || t.localName === 'select' || t.isContentEditable);
    const mod = e.ctrlKey || e.metaKey;
    if (mod && (e.key === 'z' || e.key === 'Z') && !typing) { e.preventDefault(); step(!e.shiftKey); return; }
    if (mod && e.key === 'y' && !typing) { e.preventDefault(); step(false); return; }
    if (typing) return;
    if (e.key === 'Escape') { S.sel = null; S.hover = null; drawBoxes(); renderRight(); if (S.view === 'graph') renderStage(); }
    if (e.key === 'Enter' && S.sel && S.sel.type === 'run' && S.view === 'canvas') { e.preventDefault(); startEdit(S.sel.i); }
  }
  document.addEventListener('keydown', onKey);
  window.addEventListener('resize', () => { if (S.view === 'canvas') { fit(); drawBoxes(); } });

  // For tests and recordings: the same calls the page makes.
  function relayout() { measure(); fit(); drawBoxes(); runCheck(); renderPageBar(); }
  window.ikamStudio = { S, C, relayout, open, select, selectNode, startEdit, finishEdit, setView, setDevice, switchPage, step, preview, commitToken, tokensOf, cssSources, trace, setOpParam, specSetWith, mdReplace, setField, runCheck, ready: null };

  async function boot() {
    try {
      await loadProject();
      await refreshPending();
      let path = BOOTED.open || '';
      let page = '';
      try { const q = new URLSearchParams(location.search); path = q.get('open') || path; page = q.get('page') || ''; } catch (e) { /* none */ }
      if (!path && S.project.graphs.length) {
        const g = S.project.graphs.find((x) => x.pages && x.pages.length) || S.project.graphs[0];
        path = g.path;
      }
      if (path) await open(path, page, true);
    } catch (e) { S.error = e.message || String(e); }
    renderAll();
  }
  window.ikamStudio.ready = boot();
})();
