// E618: the studio's graph editor in the browser. It draws what
// /api/studio/view answers (boxes for nodes, groups and ranges, edges
// counted between them), never the whole graph, so it stays quick at any
// size; every edit is a POST /api/studio/batch, undone with the edits the
// server answers. Each fragment is shown and edited by its lens (text,
// code, grid, markup, spec, net, json, image, hex), as the studio spec
// says. Mounted by studio.js in the Graph view: IkamGraph.mount(el, opts).
'use strict';
(function () {
  const SVGNS = 'http://www.w3.org/2000/svg';
  const SVG = new Set(['svg', 'g', 'rect', 'path', 'text', 'circle', 'title', 'line', 'tspan']);
  // Box size and gaps; ROWS, WRAP and READ are used only when the server sends no layout.
  const W = 212, H = 58, GX = 96, GY = 16, ROWS = 18, WRAP = 8, READ = 70, BAND = 72, LIT = 40;
  const ROLE_COLOURS = ['#2f6fde', '#7c4ddb', '#c2620c', '#6b7280', '#148a5b', '#b4235a', '#0f766e', '#a16207'];

  function h(tag, a, ...kids) {
    const el = SVG.has(tag) ? document.createElementNS(SVGNS, tag) : document.createElement(tag);
    if (a) for (const k of Object.keys(a)) {
      const v = a[k];
      if (v == null || v === false) continue;
      if (k === 'class') el.setAttribute('class', v);
      else if (k === 'style' && typeof v === 'object') Object.assign(el.style, v);
      else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (!SVG.has(tag) && (k === 'value' || k === 'checked' || k === 'disabled' || k === 'title' || k === 'placeholder' || k === 'spellcheck' || k === 'readOnly')) el[k] = v;
      else el.setAttribute(k, v === true ? '' : String(v));
    }
    for (const c of kids.flat(Infinity)) if (c != null && c !== false) el.append(c.nodeType ? c : String(c));
    return el;
  }
  // replaceChildren with the nulls and falses of a conditional list left out.
  const setKids = (el, ...kids) => el.replaceChildren(...kids.flat(Infinity).filter((c) => c != null && c !== false));
  const short = (s, n) => { s = String(s == null ? '' : s).replace(/\s+/g, ' ').trim(); return s.length > n ? s.slice(0, n - 1) + '…' : s; };
  const count = (n, one, many) => n + ' ' + (n === 1 ? one : (many || one + 's'));
  const fmtSize = (n) => n == null ? '' : n < 1024 ? n + ' B' : n < 1048576 ? (n / 1024).toFixed(1) + ' KB' : (n / 1048576).toFixed(1) + ' MB';
  const now = () => (typeof performance === 'object' ? performance.now() : Date.now());
  const qs = (o) => Object.keys(o).filter((k) => o[k] != null && o[k] !== '').map((k) => k + '=' + encodeURIComponent(o[k])).join('&');

  // The label an ordered input at position i gets, from the kind's order
  // ("in/{i:03}"), and the position a label stands for.
  function orderLabel(tpl, i) {
    return tpl.replace(/\{i(?::0(\d+))?\}/, (m, w) => String(i).padStart(w ? +w : 0, '0'));
  }
  function orderIndex(tpl, label) {
    if (!tpl) return -1;
    const m = /\{i(?::0\d+)?\}/.exec(tpl);
    if (!m) return -1;
    const pre = tpl.slice(0, m.index), post = tpl.slice(m.index + m[0].length);
    if (!label.startsWith(pre) || !label.endsWith(post)) return -1;
    const mid = label.slice(pre.length, label.length - post.length);
    return /^\d+$/.test(mid) ? +mid : -1;
  }

  function mount(el, opts) {
    const E = {
      el, path: opts.path, write: !!opts.write, spec: opts.spec || '',
      onChange: opts.onChange || (() => {}), onSelect: opts.onSelect || (() => {}),
      trail: [], root: '', view: null, items: new Map(), byLabel: new Map(), links: [],
      open: new Set(), shut: new Set(), pin: new Set(), pos: new Map(), fixed: new Map(), anchor: null,
      sel: new Set(), focus: '', detail: null, wire: null, edge: null,
      t: { x: 40, y: 40, k: 1 }, undo: [], redo: [], base: '', changed: null, flash: new Set(),
      clip: null, ms: {}, palette: null, busy: '', toast: null, dirty: false, editKey: '',
    };
    try { const f = JSON.parse(localStorage.getItem('ikam.graph.pos.' + E.path) || '{}'); for (const k of Object.keys(f)) E.fixed.set(k, f[k]); } catch (e) { /* none kept */ }

    // ---------- the server ----------
    async function call(name, params) {
      const t0 = now();
      const r = await fetch('api/studio/' + name + '?' + qs(Object.assign(E.root ? { root: E.root } : { path: E.path }, params)), { cache: 'no-store' });
      const text = await r.text();
      E.ms[name] = now() - t0;
      if (!r.ok) { const e = new Error(text.trim() || name + ': ' + r.status); e.status = r.status; throw e; }
      return JSON.parse(text);
    }
    async function batch(ops, what) {
      if (E.root) throw new Error('This graph is read here only; open it from its own path to edit it.');
      const t0 = now();
      const r = await fetch('api/studio/batch', {
        method: 'POST', headers: { 'X-Ikam': '1', 'Content-Type': 'application/json' },
        body: JSON.stringify({ path: E.path, version: E.view ? E.view.version : undefined, ops }),
      });
      const text = await r.text();
      E.ms.batch = now() - t0;
      if (!r.ok) { const e = new Error(text.trim() || 'edit refused: ' + r.status); e.status = r.status; throw e; }
      return JSON.parse(text);
    }
    // Edits, then the view again; what undoes them goes on the undo stack.
    async function edit(ops, what, keep) {
      if (!E.write) return toast('Read only here', 'You can look, not change this graph.', true);
      setBusy(what);
      try {
        const a = await batch(ops, what);
        if (a.undo && a.undo.length) {
          const entry = { ops: a.undo, what };
          if (keep === 'redo') E.redo.push(entry); else { E.undo.push(entry); if (keep !== 'undo') E.redo = []; }
        }
        E.flash = new Set(a.changed || []);
        for (const l of a.changed || []) E.pin.add(l);
        await reload();
        if (E.focus) await loadDetail();
        E.onChange(a);
        toast(what, a.summary + (E.ms.batch != null ? ' · ' + E.ms.batch.toFixed(0) + ' ms' : ''));
        return a;
      } catch (e) {
        if (e.status === 409) toast('Changed elsewhere', e.message, true, [['Reload', () => reload()]]);
        else toast('Not done', e.message, true);
        return null;
      } finally { setBusy(''); }
    }
    async function step(back) {
      const from = back ? E.undo : E.redo;
      const entry = from.pop();
      if (!entry) return;
      const a = await edit(entry.ops, (back ? 'Undid ' : 'Redid ') + entry.what.toLowerCase(), back ? 'redo' : 'undo');
      if (!a) from.push(entry);
    }

    async function reload() {
      const v = await call('view', { open: JSON.stringify([...E.open]), shut: JSON.stringify([...E.shut]), pin: JSON.stringify([...E.pin]) });
      E.view = v;
      if (!E.base) E.base = v.version;
      E.items = new Map(v.items.map((it) => [it.id, it]));
      E.byLabel = new Map();
      for (const it of v.items) if (it.kind === 'node') E.byLabel.set(it.name, it.id);
      E.links = v.links;
      for (const id of [...E.sel]) if (!E.items.has(id)) E.sel.delete(id);
      if (E.focus && !E.items.has(E.focus)) { const lab = E.focus.slice(2); E.focus = E.byLabel.get(lab) || ''; }
      if (E.changed) await loadChanges();
      layout();
      draw();
    }
    async function loadDetail() {
      const it = E.items.get(E.focus);
      if (!it || it.kind !== 'node') { E.detail = null; return renderSide(); }
      try { E.detail = await call('node', { label: it.name, spec: E.spec }); } catch (e) { E.detail = { error: e.message, label: it.name }; }
      E.dirty = false;
      renderSide();
    }
    async function loadChanges() {
      try {
        const c = await call('changes', { since: E.base });
        E.changed = { added: new Set(c.added), changed: new Set(c.changed), removed: c.removed, all: [...c.added, ...c.changed].sort() };
      } catch (e) { E.changed = null; toast('Changes', e.message, true); }
    }

    // ---------- layout: inputs on the left, what reads them on the right ----------
    function layout() {
      const ids = [...E.items.keys()];
      const ins = new Map(ids.map((i) => [i, []]));
      for (const l of E.links) if (ins.has(l.from) && ins.has(l.to) && l.from !== l.to) ins.get(l.from).push(l.to);
      const depth = layers(ids, ins);
      const cols = new Map();
      for (const id of ids) { const d = depth.get(id) || 0; if (!cols.has(d)) cols.set(d, []); cols.get(d).push(id); }
      const old = E.pos;
      E.pos = new Map();
      // Columns left to right; past `wrap` columns a new band starts below,
      // so a long chain reads in lines rather than one long strip.
      // A band holds no more columns than fit the board at the `readable` zoom.
      const lay = (E.view && E.view.layout) || {}, rows = lay.rows || ROWS, k = (lay.readable || READ) / 100, sw = size().w;
      const wrap = Math.min(lay.wrap || WRAP, sw > 0 ? Math.max(2, Math.floor((sw - 60) / (k * (W + GX)))) : Infinity);
      let x = 0, y0 = 0, deep = 0, n = 0;
      for (const d of [...cols.keys()].sort((a, b) => a - b)) {
        const col = cols.get(d).map((id, i) => [id, rank(id, i, old, ins)]);
        col.sort((a, b) => a[1] - b[1]);
        const placed = col.filter(([id]) => !E.fixed.has(id));
        const sub = Math.max(1, Math.ceil(placed.length / rows));
        const per = Math.ceil(placed.length / sub);
        if (n && n + sub > wrap) { x = 0; y0 += deep + BAND; deep = 0; n = 0; }
        placed.forEach(([id], i) => E.pos.set(id, { x: x + Math.floor(i / per) * (W + 28), y: y0 + (i % per) * (H + GY) }));
        deep = Math.max(deep, per * (H + GY) - GY);
        x += sub * (W + 28) - 28 + GX;
        n += sub;
      }
      for (const [id, p] of E.fixed) if (E.items.has(id)) E.pos.set(id, p);
      E.anchor = null;
    }
    function layers(ids, ins) {
      const L = new Map(), seen = new Set();
      for (const s of ids) {
        if (seen.has(s)) continue;
        const stack = [[s, 0]];
        seen.add(s);
        while (stack.length) {
          const top = stack[stack.length - 1];
          const kids = ins.get(top[0]);
          if (top[1] < kids.length) {
            const w = kids[top[1]++];
            if (!seen.has(w)) { seen.add(w); stack.push([w, 0]); }
          } else {
            let m = 0;
            for (const w of kids) if (L.has(w)) m = Math.max(m, L.get(w) + 1);
            L.set(top[0], m);
            stack.pop();
          }
        }
      }
      return L;
    }
    // Where a box goes in its column: where it was, where the group it
    // came out of was, by the boxes it reads, or last.
    function rank(id, i, old, ins) {
      if (old.has(id)) return old.get(id).y + i * 1e-6;
      const it = E.items.get(id), a = E.anchor, key = it && (it.first || it.name);
      if (a && key >= a.first && key <= a.last) return a.y + i * 1e-6;
      const ys = ins.get(id).map((x) => E.pos.get(x)).filter(Boolean).map((p) => p.y);
      if (ys.length) return ys.reduce((a, b) => a + b, 0) / ys.length + 0.5;
      return 1e9 + i;
    }

    // ---------- drawing ----------
    const top = h('div', { class: 'ge-top' });
    const svg = h('svg', { class: 'ge-svg', role: 'application', 'aria-label': 'Graph ' + E.path, tabindex: '0' });
    const world = h('g', { class: 'ge-world' });
    const edgesG = h('g', { class: 'ge-edges' }), nodesG = h('g', { class: 'ge-nodes' }), over = h('g', { class: 'ge-over' });
    world.append(edgesG, nodesG, over);
    svg.append(world);
    const mini = h('svg', { class: 'ge-mini', 'aria-hidden': 'true' });
    const board = h('div', { class: 'ge-board' }, svg, mini);
    const side = h('aside', { class: 'ge-side' });
    const foot = h('div', { class: 'ge-foot' });
    const toastEl = h('div', { class: 'ge-toast', hidden: true });
    const root = h('div', { class: 'ge' }, top, h('div', { class: 'ge-main' }, h('div', { class: 'ge-left' }, board, foot), side), toastEl);
    el.replaceChildren(root);

    function size() {
      const r = board.getBoundingClientRect ? board.getBoundingClientRect() : null;
      return { w: (r && r.width) || board.clientWidth || 980, h: (r && r.height) || board.clientHeight || 620 };
    }
    function colour(role) {
      const roles = (E.view && E.view.roles) || [];
      const i = roles.indexOf(role);
      return i < 0 ? '#8a8882' : ROLE_COLOURS[i % ROLE_COLOURS.length];
    }
    function bbox() {
      let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
      for (const p of E.pos.values()) { x0 = Math.min(x0, p.x); y0 = Math.min(y0, p.y); x1 = Math.max(x1, p.x + W); y1 = Math.max(y1, p.y + H); }
      return x0 === Infinity ? { x0: 0, y0: 0, x1: W, y1: H } : { x0, y0, x1, y1 };
    }
    function fit() {
      const b = bbox(), s = size();
      const k = Math.max(0.08, Math.min(1.25, (s.w - 60) / (b.x1 - b.x0 || 1), (s.h - 60) / (b.y1 - b.y0 || 1)));
      E.t = { k, x: (s.w - (b.x1 - b.x0) * k) / 2 - b.x0 * k, y: Math.max(24, (s.h - (b.y1 - b.y0) * k) / 2) - b.y0 * k };
      draw();
    }
    function centre(id) {
      const p = E.pos.get(id);
      if (!p) return;
      const s = size();
      // On the box, but no further than leaves the board's edge empty where
      // the graph would fill it.
      const b = bbox(), k = E.t.k, m = 24;
      const on = (want, lo, hi, room) => hi - lo + 2 * m <= room ? (room - (hi - lo)) / 2 - lo : Math.min(m - lo, Math.max(room - m - hi, want));
      E.t.x = on(s.w / 2 - (p.x + W / 2) * k, b.x0 * k, b.x1 * k, s.w);
      E.t.y = on(s.h / 2 - (p.y + H / 2) * k, b.y0 * k, b.y1 * k, s.h);
      draw();
    }
    function zoom(f, cx, cy) {
      const s = size();
      cx = cx == null ? s.w / 2 : cx; cy = cy == null ? s.h / 2 : cy;
      const k = Math.max(0.05, Math.min(3, E.t.k * f));
      E.t.x = cx - (cx - E.t.x) * (k / E.t.k);
      E.t.y = cy - (cy - E.t.y) * (k / E.t.k);
      E.t.k = k;
      draw();
    }
    // What the focused box reads and what reads it, all the way, lit: the
    // boxes and the edges walked to reach them. The walk stops at a group,
    // whose edges are its members' summed, so it says nothing of this box's
    // lineage beyond that step. Where the walk reaches past LIT boxes either
    // way (a dense corpus), only the boxes one edge away are lit that way.
    // Kept until the links change.
    let lineMemo = { id: '', links: null, lit: null };
    function lineage(id) {
      if (lineMemo.id === id && lineMemo.links === E.links) return lineMemo.lit;
      const up = new Map(), down = new Map();
      for (const l of E.links) {
        if (!up.has(l.from)) up.set(l.from, []); up.get(l.from).push(l.to);
        if (!down.has(l.to)) down.set(l.to, []); down.get(l.to).push(l.from);
      }
      const isNode = (n) => { const it = E.items.get(n); return !!it && it.kind === 'node'; };
      const lit = new Set([id]), walked = new Set();
      for (const [m, key] of [[up, (a, b) => a + '\t' + b], [down, (a, b) => b + '\t' + a]]) {
        const got = new Set(), ways = [], q = [id];
        while (q.length && got.size <= LIT) {
          const x = q.pop();
          for (const n of m.get(x) || []) {
            if (n === id) continue;
            ways.push(key(x, n));
            if (!got.has(n)) { got.add(n); if (isNode(n)) q.push(n); }
          }
        }
        if (got.size > LIT) for (const n of m.get(id) || []) { lit.add(n); walked.add(key(id, n)); }
        else { for (const n of got) lit.add(n); for (const w of ways) walked.add(w); }
      }
      lit.walked = walked;
      lineMemo = { id, links: E.links, lit };
      return lit;
    }
    function changedIn(it) {
      if (!E.changed) return '';
      if (it.kind === 'node') return E.changed.added.has(it.name) ? 'added' : E.changed.changed.has(it.name) ? 'changed' : '';
      const a = E.changed.all;
      let lo = 0, hi = a.length;
      while (lo < hi) { const m = (lo + hi) >> 1; if (a[m] < it.first) lo = m + 1; else hi = m; }
      return lo < a.length && a[lo] <= it.last ? 'changed' : '';
    }
    let frame = 0;
    function draw() {
      if (frame) return;
      frame = (typeof requestAnimationFrame === 'function' ? requestAnimationFrame : (f) => setTimeout(f, 0))(() => { frame = 0; paint(); });
    }
    function paint() {
      const { k, x, y } = E.t;
      world.setAttribute('transform', 'translate(' + x.toFixed(1) + ' ' + y.toFixed(1) + ') scale(' + k.toFixed(4) + ')');
      const s = size(), m = 160 / k;
      const vx0 = -x / k - m, vy0 = -y / k - m, vx1 = (s.w - x) / k + m, vy1 = (s.h - y) / k + m;
      const seen = (p) => p && p.x + W > vx0 && p.x < vx1 && p.y + H > vy0 && p.y < vy1;
      const lit = E.focus ? lineage(E.focus) : null;
      const detail = k >= 0.55 ? 2 : k >= 0.28 ? 1 : 0;
      const edges = [], nodes = [];
      svg.classList.toggle('many', E.links.length > 300);
      for (const l of E.links) {
        const a = E.pos.get(l.to), b = E.pos.get(l.from);
        if (!a || !b || (!seen(a) && !seen(b))) continue;
        edges.push(edgeEl(l, a, b, lit, detail));
      }
      // A lens is named on its box only where the boxes' lenses differ.
      const lenses = new Set();
      for (const it of E.items.values()) if (it.kind === 'node' && it.lens) lenses.add(it.lens);
      E.badge = lenses.size > 1;
      let shown = 0;
      for (const [id, it] of E.items) {
        const p = E.pos.get(id);
        if (!seen(p)) continue;
        shown++;
        nodes.push(boxEl(id, it, p, lit, detail));
      }
      edgesG.replaceChildren(...edges);
      nodesG.replaceChildren(...nodes);
      paintMini(s);
      renderFoot(shown);
    }
    function edgeEl(l, a, b, lit, detail) {
      const x1 = a.x + W, y1 = a.y + H / 2, x2 = b.x, y2 = b.y + H / 2;
      const d = x2 > x1 + 20
        ? 'M' + x1 + ' ' + y1 + ' C' + (x1 + (x2 - x1) / 2) + ' ' + y1 + ' ' + (x1 + (x2 - x1) / 2) + ' ' + y2 + ' ' + x2 + ' ' + y2
        : 'M' + x1 + ' ' + y1 + ' C' + (x1 + 70) + ' ' + y1 + ' ' + (x2 - 70) + ' ' + y2 + ' ' + x2 + ' ' + y2;
      // Lit: an edge of the focused box, or one inside a lineage small
      // enough to read; in a dense one, lighting more lights everything.
      const on = lit && (l.from === E.focus || l.to === E.focus || lit.walked.has(l.from + '\t' + l.to));
      const sel = E.edge && E.edge.from === l.from && E.edge.to === l.to;
      const g = h('g', { class: 'ge-edge' + (sel ? ' sel' : on ? ' lit' : lit ? ' dim' : ''), 'data-from': l.from, 'data-to': l.to },
        h('path', { class: 'hit', d, onclick: (e) => { e.stopPropagation(); pickEdge(l); } }),
        h('path', { class: 'line', d, 'stroke-width': Math.min(6, 1.2 + Math.log2(l.n)).toFixed(2) }),
        h('title', null, (l.label || count(l.n, 'edge')) + ': ' + nameOf(l.from) + ' reads ' + nameOf(l.to)));
      if (detail > 0 && (l.n > 1 || (detail > 1 && l.label))) {
        const mx = (x1 + x2) / 2, my = (y1 + y2) / 2;
        g.append(h('text', { class: 'elabel', x: mx, y: my - 4, 'text-anchor': 'middle' }, l.n > 1 ? '×' + l.n : short(l.label, 14)));
      }
      return g;
    }
    function nameOf(id) { const it = E.items.get(id); return it ? it.name : id; }
    function tail(name) { const i = name.lastIndexOf('/', name.length - 2); return i >= 0 ? name.slice(i + 1) : name; }
    function boxEl(id, it, p, lit, detail) {
      const node = it.kind === 'node';
      const ch = changedIn(it);
      const cls = 'ge-box ' + it.kind + (E.sel.has(id) ? ' sel' : '') + (id === E.focus ? ' focus' : '') +
        (lit ? (lit.has(id) ? ' lit' : ' dim') : '') + (ch ? ' ch-' + ch : '') + (node && E.flash.has(it.name) ? ' flash' : '');
      const g = h('g', { class: cls, transform: 'translate(' + p.x + ' ' + p.y + ')', 'data-id': id });
      if (!node) g.append(h('rect', { class: 'stack', x: 5, y: -5, width: W, height: H, rx: 10 }));
      g.append(h('rect', { class: 'body', width: W, height: H, rx: 10 }));
      g.append(h('rect', { class: 'bar', width: 4, height: H - 16, x: 0, y: 8, rx: 2, style: { fill: node ? colour(it.role) : '#b9b7b0' } }));
      if (detail > 0) {
        const title = node ? tail(it.name) : it.kind === 'range' ? it.name : tail(it.name);
        // Sized to the box: the lens or count takes the right of the first
        // line, and the name the room it leaves (measured: about 8.4 px a
        // letter of a name, 8 of a lens).
        const room = detail < 2 || !node ? 20 : E.badge && it.lens ? Math.max(6, Math.floor((W - 36 - 8 * it.lens.length) / 8.4)) : 22;
        g.append(h('text', { class: 'name', x: 14, y: detail > 1 ? 23 : 34 }, short(title, room)));
      }
      if (detail > 1) g.append(h('text', { class: 'sub', x: 14, y: 42 }, short(subOf(it), 26)));
      if (detail > 1 && node && E.badge && it.lens) g.append(h('text', { class: 'lens', x: W - 10, y: 23, 'text-anchor': 'end' }, it.lens));
      if (detail > 0 && !node) g.append(h('text', { class: 'count', x: W - 10, y: 23, 'text-anchor': 'end' }, String(it.n)));
      if (it.dangling) g.append(h('circle', { class: 'dangle', cx: 2, cy: H / 2, r: 4 }, h('title', null, count(it.dangling, 'edge') + ' to no node')));
      if (ch) g.append(h('circle', { class: 'chdot', cx: W - 6, cy: 6, r: 5 }));
      if (node && E.write && !E.root) g.append(h('circle', { class: 'port', cx: W, cy: H / 2, r: 6, 'data-port': id }));
      g.append(h('title', null, it.kind === 'node' ? it.name + (it.head ? '\n' + it.head : '') : it.name + ' · ' + count(it.n, 'node') + (it.kind === 'range' ? ' (' + it.first + ' to ' + it.last + ')' : '')));
      return g;
    }
    function subOf(it) {
      if (it.kind === 'group') return (it.part ? it.part + ' · ' : '') + count(it.n, 'node') + (it.inner ? ' · ' + count(it.inner, 'edge') + ' inside' : '');
      if (it.kind === 'range') return it.first + ' … ' + it.last;
      if (it.binary) return 'binary · ' + fmtSize(it.size);
      if (it.head) return it.head;
      const t = it.target || {};
      return t.type === 'graph' ? 'a graph · open it' : t.type === 'none' ? 'no fragment' : fmtSize(it.size);
    }
    function paintMini(s) {
      const b = bbox(), mw = 168, mh = 104;
      // Nothing to say when the whole graph is on the screen.
      const { x: tx, y: ty, k: tk } = E.t;
      const all = b.x0 * tk + tx >= 0 && b.y0 * tk + ty >= 0 && b.x1 * tk + tx <= s.w && b.y1 * tk + ty <= s.h;
      mini.style.display = all ? 'none' : '';
      if (all) return;
      const k = Math.min(mw / (b.x1 - b.x0 || 1), mh / (b.y1 - b.y0 || 1));
      const kids = [];
      for (const [id, p] of E.pos) {
        const it = E.items.get(id);
        kids.push(h('rect', { x: ((p.x - b.x0) * k).toFixed(1), y: ((p.y - b.y0) * k).toFixed(1), width: Math.max(1.5, W * k).toFixed(1), height: Math.max(1.5, H * k).toFixed(1),
          class: 'm' + (E.sel.has(id) || id === E.focus ? ' sel' : '') + (it && changedIn(it) ? ' ch' : '') }));
      }
      const { x, y } = E.t;
      kids.push(h('rect', { class: 'vp', x: ((-x / E.t.k - b.x0) * k).toFixed(1), y: ((-y / E.t.k - b.y0) * k).toFixed(1), width: (s.w / E.t.k * k).toFixed(1), height: (s.h / E.t.k * k).toFixed(1) }));
      mini.setAttribute('viewBox', '0 0 ' + mw + ' ' + mh);
      setKids(mini, ...kids);
      mini.onclick = (e) => {
        const r = mini.getBoundingClientRect();
        const wx = (e.clientX - r.left) * (mw / (r.width || mw)) / k + b.x0, wy = (e.clientY - r.top) * (mh / (r.height || mh)) / k + b.y0;
        E.t.x = s.w / 2 - wx * E.t.k; E.t.y = s.h / 2 - wy * E.t.k; draw();
      };
    }
    function renderTop() {
      const v = E.view;
      const crumbs = [h('button', { class: 'ge-crumb', onclick: () => up(E.trail.length) }, E.path)];
      E.trail.forEach((t, i) => crumbs.push(h('span', { class: 'ge-sep' }, '›'), h('button', { class: 'ge-crumb', onclick: () => up(E.trail.length - 1 - i) }, short(t.name, 28))));
      const btn = (label, title, on, f, dis) => h('button', { class: 'ge-btn' + (on ? ' on' : ''), title, disabled: !!dis, onclick: f }, label);
      setKids(top, 
        h('div', { class: 'ge-crumbs' }, crumbs),
        v ? h('span', { class: 'ge-chip' }, v.kind) : null,
        v ? h('span', { class: 'ge-chip' }, count(v.nodes, 'node') + ' · ' + count(v.edges, 'edge')) : null,
        E.root ? h('span', { class: 'ge-chip warn' }, 'read only') : null,
        h('div', { class: 'ge-grow' }),
        btn('Find', 'Find a node (/)', false, () => openPalette('find')),
        E.write && !E.root ? btn('Add', 'Add a node (N)', false, () => openPalette('new')) : null,
        btn('Changes', 'Show what changed since you opened it', !!E.changed, toggleChanges),
        btn('Fit', 'Fit to the screen (F)', false, fit),
        btn('Undo', 'Undo (Ctrl+Z)', false, () => step(true), !E.undo.length || !!E.busy),
        btn('Redo', 'Redo (Shift+Ctrl+Z)', false, () => step(false), !E.redo.length || !!E.busy),
        btn('⌘K', 'Every command (Tab or Ctrl+K)', false, () => openPalette('cmd')));
      const opened = [...E.open].filter((id) => id.startsWith('g:'));
      if (opened.length || (v && v.auto)) {
        top.append(h('div', { class: 'ge-opened' }, h('span', { class: 'muted' }, v && v.auto ? 'Small graph, shown open' : 'Open:'),
          opened.slice(0, 12).map((id) => h('button', { class: 'ge-chip link', title: 'Close ' + id.slice(2), onclick: () => shut(id.slice(2)) }, id.slice(2), ' ×')),
          opened.length > 12 ? h('span', { class: 'muted' }, '+' + (opened.length - 12)) : null));
      }
    }
    function renderFoot(shown) {
      const v = E.view;
      if (!v) return setKids(foot);
      const ms = Object.keys(E.ms).map((k) => k + ' ' + E.ms[k].toFixed(1) + ' ms').join(' · ');
      setKids(foot, 
        h('span', null, count(v.items.length, 'box', 'boxes') + ', ' + shown + ' drawn'),
        v.cut ? h('span', { class: 'ge-warn' }, 'Not every box fits: open fewer groups') : null,
        E.changed ? h('span', { class: 'ge-ch' }, count(E.changed.added.size, 'added', 'added') + ', ' + count(E.changed.changed.size, 'changed', 'changed') + ', ' + count(E.changed.removed.length, 'removed', 'removed')) : null,
        h('span', { class: 'ge-grow' }),
        h('span', { class: 'ge-ms' }, ms),
        h('span', null, Math.round(E.t.k * 100) + '%'));
    }
    function setBusy(what) { E.busy = what; renderTop(); }
    let toastTimer = 0;
    function toast(what, sub, bad, actions) {
      toastEl.hidden = false;
      toastEl.className = 'ge-toast' + (bad ? ' bad' : '');
      setKids(toastEl, h('b', null, what), sub ? h('span', null, short(sub, 220)) : null,
        (actions || []).map(([l, f]) => h('button', { class: 'ge-btn', onclick: () => { toastEl.hidden = true; f(); } }, l)));
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => { toastEl.hidden = true; }, bad ? 9000 : 3500);
    }

    // ---------- choosing and opening ----------
    async function choose(id, add) {
      if (!add) E.sel.clear();
      if (add && E.sel.has(id)) E.sel.delete(id); else E.sel.add(id);
      E.focus = id; E.edge = null;
      draw();
      const it = E.items.get(id);
      if (it && it.kind === 'node') E.onSelect(it.name);
      await loadDetail();
    }
    async function toggle(id) {
      const it = E.items.get(id);
      if (!it || it.kind === 'node') return;
      const p = E.pos.get(id);
      if (E.shut.has(id)) E.shut.delete(id); else E.open.add(id);
      if (p) E.anchor = { first: it.first, last: it.last, y: p.y };
      const before = p ? { x: p.x * E.t.k + E.t.x, y: p.y * E.t.k + E.t.y } : null;
      await reload();
      // Keep what was opened, or closed, where it was on the screen.
      let q = null;
      for (const [k, x] of E.items) {
        const key = x.first || x.name, at = E.pos.get(k);
        if (at && key >= it.first && key <= it.last && (!q || at.y < q.y)) q = at;
      }
      if (before && q) { E.t.x = before.x - q.x * E.t.k; E.t.y = before.y - q.y * E.t.k; draw(); }
    }
    // Close an open group: one the user opened, or one a small graph shows
    // open by itself.
    async function shut(key) {
      const id = 'g:' + key;
      if (E.open.has(id)) E.open.delete(id); else E.shut.add(id);
      for (const o of [...E.open]) if (o.startsWith(id)) E.open.delete(o);
      await reload();
      const g = E.items.get(id);
      if (g) { centre(id); await choose(id); }
    }
    function groupsOf(label) {
      const out = [];
      for (let i = label.indexOf('/'); i >= 0 && i < label.length - 1; i = label.indexOf('/', i + 1)) out.push(label.slice(0, i + 1));
      return out;
    }
    function pickEdge(l) { E.edge = l; E.sel.clear(); E.focus = ''; E.detail = null; draw(); renderSide(); }
    async function goTo(label) {
      E.pin.add(label);
      await reload();
      const id = E.byLabel.get(label);
      if (id) { centre(id); await choose(id); }
    }
    async function into(label, target) {
      E.trail.push({ name: label, root: target.id, back: { root: E.root, open: E.open, pin: E.pin, t: E.t } });
      E.root = target.id; E.open = new Set(); E.pin = new Set(); E.sel.clear(); E.focus = ''; E.detail = null; E.pos = new Map();
      await reload(); fit(); renderTop(); renderSide();
    }
    async function up(n) {
      if (!n) return;
      let back = null;
      for (let i = 0; i < n; i++) back = E.trail.pop().back;
      E.root = back.root; E.open = back.open; E.pin = back.pin; E.sel.clear(); E.focus = ''; E.detail = null; E.pos = new Map();
      await reload(); E.t = back.t; draw(); renderTop(); renderSide();
    }
    async function toggleChanges() {
      if (E.changed) E.changed = null; else await loadChanges();
      renderTop(); draw();
    }

    // ---------- pointer: pan, zoom, drag boxes, draw wires, box select ----------
    function local(e) {
      const r = svg.getBoundingClientRect ? svg.getBoundingClientRect() : { left: 0, top: 0 };
      const sx = e.clientX - (r.left || 0), sy = e.clientY - (r.top || 0);
      return { sx, sy, x: (sx - E.t.x) / E.t.k, y: (sy - E.t.y) / E.t.k };
    }
    function hit(x, y) {
      for (const [id, p] of E.pos) if (x >= p.x && x <= p.x + W && y >= p.y && y <= p.y + H) return id;
      return '';
    }
    let drag = null;
    svg.addEventListener('pointerdown', (e) => {
      if (e.button !== 0) return;
      const at = local(e);
      const port = e.target && e.target.getAttribute && e.target.getAttribute('data-port');
      const id = port || hit(at.x, at.y);
      if (port) drag = { kind: 'wire', from: port, at };
      else if (id) drag = { kind: 'move', id, at, moved: false, start: new Map([...(E.sel.has(id) ? E.sel : [id])].map((x) => [x, Object.assign({}, E.pos.get(x))])) };
      else if (e.shiftKey) drag = { kind: 'select', at };
      else drag = { kind: 'pan', at, t: Object.assign({}, E.t) };
      if (svg.setPointerCapture && e.pointerId != null) try { svg.setPointerCapture(e.pointerId); } catch (x) { /* fine */ }
    });
    svg.addEventListener('pointermove', (e) => {
      if (!drag) return;
      const at = local(e);
      if (drag.kind === 'pan') { E.t.x = drag.t.x + at.sx - drag.at.sx; E.t.y = drag.t.y + at.sy - drag.at.sy; draw(); return; }
      if (drag.kind === 'move') {
        const dx = at.x - drag.at.x, dy = at.y - drag.at.y;
        if (!drag.moved && Math.hypot(dx, dy) < 4 / E.t.k) return;
        drag.moved = true;
        for (const [id, p] of drag.start) E.pos.set(id, { x: p.x + dx, y: p.y + dy });
        draw(); return;
      }
      if (drag.kind === 'wire') {
        const p = E.pos.get(drag.from);
        over.replaceChildren(h('path', { class: 'ge-wire', d: 'M' + (p.x + W) + ' ' + (p.y + H / 2) + ' C' + (p.x + W + 60) + ' ' + (p.y + H / 2) + ' ' + (at.x - 60) + ' ' + at.y + ' ' + at.x + ' ' + at.y }));
        drag.to = at; return;
      }
      const a = drag.at;
      over.replaceChildren(h('rect', { class: 'ge-lasso', x: Math.min(a.x, at.x), y: Math.min(a.y, at.y), width: Math.abs(at.x - a.x), height: Math.abs(at.y - a.y) }));
      drag.to = at;
    });
    svg.addEventListener('pointerup', async (e) => {
      const d = drag; drag = null;
      over.replaceChildren();
      if (!d) return;
      const at = local(e);
      if (d.kind === 'move') {
        if (!d.moved) return choose(d.id, e.shiftKey || e.metaKey || e.ctrlKey);
        for (const id of d.start.keys()) E.fixed.set(id, E.pos.get(id));
        keepPositions();
        return;
      }
      if (d.kind === 'select') {
        const x0 = Math.min(d.at.x, at.x), x1 = Math.max(d.at.x, at.x), y0 = Math.min(d.at.y, at.y), y1 = Math.max(d.at.y, at.y);
        for (const [id, p] of E.pos) if (p.x + W > x0 && p.x < x1 && p.y + H > y0 && p.y < y1) E.sel.add(id);
        draw(); renderSide(); return;
      }
      if (d.kind === 'wire') return dropWire(d.from, at);
      if (d.kind === 'pan' && Math.hypot(at.sx - d.at.sx, at.sy - d.at.sy) < 3) { E.sel.clear(); E.focus = ''; E.edge = null; E.detail = null; draw(); renderSide(); }
    });
    svg.addEventListener('dblclick', (e) => {
      const at = local(e);
      const id = hit(at.x, at.y);
      const it = id && E.items.get(id);
      if (!it) return openPalette('new', { at });
      if (it.kind !== 'node') return toggle(id);
      if (it.target && it.target.type === 'graph') return into(it.name, it.target);
    });
    svg.addEventListener('wheel', (e) => {
      e.preventDefault();
      const at = local(e);
      if (e.ctrlKey || e.metaKey || Math.abs(e.deltaY) > 40) zoom(Math.exp(-e.deltaY * 0.0022), at.sx, at.sy);
      else { E.t.x -= e.deltaX; E.t.y -= e.deltaY; draw(); }
    }, { passive: false });
    function keepPositions() {
      try { localStorage.setItem('ikam.graph.pos.' + E.path, JSON.stringify(Object.fromEntries(E.fixed))); } catch (e) { /* kept for now only */ }
    }
    // A wire let go on a box: that box reads the one it came from. Let go
    // on the canvas: a new node that reads it, named in the palette.
    async function dropWire(from, at) {
      const src = E.items.get(from);
      const to = hit(at.x, at.y);
      if (to && to !== from) {
        const it = E.items.get(to);
        if (it.kind !== 'node') return toast('Open the group first', 'A wire joins two nodes.', true);
        return connect(it.name, src.name);
      }
      if (!to) openPalette('new', { at, from: src.name });
    }
    function connect(reader, input, edge) {
      const net = arcsOf(reader);
      if (net && net === partOf(input)) return arc(reader, input, true, net);
      const op = { op: 'connect', node: reader, to: input };
      if (edge) op.edge = edge; else if (!orderOf(reader)) op.edge = 'link';
      return edit([op], 'Connected ' + tail(reader) + ' to ' + tail(input));
    }

    // ---------- parts (E620): each kind of graph holds a folder ----------
    // A graph may hold a net, a chain and plain data side by side: each
    // node is read as the part it is in (its roles, order and arrows).
    function partOf(label) {
      let best = null;
      for (const p of (E.view && E.view.parts) || []) if (label.startsWith(p.prefix) && (!best || p.prefix.length > best.prefix.length)) best = p;
      return best;
    }
    function orderOf(label) { const p = partOf(label); return p ? p.order : null; }
    // The net part whose arrows are its arcs, if `label` is in one.
    function arcsOf(label) { const p = label ? partOf(label) : null; return p && p.arcs && p.arcs !== 'stored' ? p : null; }

    // ---------- a net's arcs: kept in its transitions' text ----------
    // `transition NAME KIND [CAP]: IN, 2*IN -> OUT`. A wire from a place to
    // a transition is an input arc; from a transition to a place, an output.
    function parseArcs(text) {
      const line = text.split('\n')[0];
      const m = /^(transition\s[^:]*):(.*?)->(.*)$/.exec(line);
      if (!m) return null;
      const side = (x) => x.split(',').map((a) => a.trim()).filter(Boolean).map((a) => { const w = /^(\d+)\s*\*\s*(.+)$/.exec(a); return w ? { w: +w[1], p: w[2].trim() } : { w: 1, p: a }; });
      return { head: m[1].trim(), ins: side(m[2]), outs: side(m[3]), rest: text.split('\n').slice(1).join('\n') };
    }
    function arcsText(t) {
      const side = (l) => l.map((a) => (a.w === 1 ? a.p : a.w + '*' + a.p)).join(', ');
      const i = side(t.ins), o = side(t.outs);
      return t.head + ': ' + (i ? i + ' ' : '') + '->' + (o ? ' ' + o : '') + '\n' + t.rest.replace(/^\n+/, '');
    }
    async function arc(reader, input, add, net) {
      const [pl, tr] = (net || arcsOf(reader) || arcsOf(input)).roles;
      const t = reader.startsWith(tr) && input.startsWith(pl) ? reader : input.startsWith(tr) && reader.startsWith(pl) ? input : null;
      if (!t) return toast('Not an arc', 'An arc joins a place (' + pl + ') and a transition (' + tr + ').', true);
      const place = (t === reader ? input : reader).slice(pl.length), into = t === reader ? 'ins' : 'outs';
      const d = await call('node', { label: t });
      const p = parseArcs(d.text || '');
      if (!p) return toast('Cannot read ' + t, 'Its text is not a transition line.', true);
      const has = p[into].findIndex((a) => a.p === place);
      if (add && has >= 0) p[into][has].w += 1; else if (add) p[into].push({ w: 1, p: place }); else if (has >= 0) p[into].splice(has, 1); else return;
      const what = (add ? 'Arc ' : 'Took away the arc ') + (into === 'ins' ? place + ' to ' + tail(t) : tail(t) + ' to ' + place);
      return edit([{ op: 'set', node: t, text: arcsText(p) }], what);
    }

    // ---------- edits on what is chosen ----------
    function chosenNodes() { return [...E.sel].map((id) => E.items.get(id)).filter((it) => it && it.kind === 'node').map((it) => it.name); }
    async function removeChosen(detach) {
      const labels = chosenNodes();
      if (!labels.length) return;
      const a = await edit(labels.map((node) => ({ op: 'remove', node, detach: !!detach })), 'Removed ' + (labels.length === 1 ? tail(labels[0]) : count(labels.length, 'node')));
      if (!a && !detach) toast('Some are still read', 'Remove them and the edges that read them?', true, [['Remove and detach', () => removeChosen(true)]]);
      else if (a) { E.sel.clear(); E.focus = ''; E.detail = null; renderSide(); }
    }
    async function rename(from, to) {
      if (!to || to === from) return;
      const a = await edit([{ op: 'rename', node: from, to }], 'Renamed ' + tail(from));
      if (a) { E.pin.delete(from); await goTo(to); }
    }
    // The nodes chosen, moved under another group: their labels' common
    // folder changed for another.
    async function moveChosen(prefix) {
      const labels = chosenNodes();
      if (!labels.length) return;
      const common = labels.reduce((a, b) => { let i = 0; while (i < a.length && a[i] === b[i]) i++; return a.slice(0, i); });
      const cut = common.slice(0, common.lastIndexOf('/') + 1);
      if (!prefix.endsWith('/')) prefix += '/';
      await edit(labels.map((l) => ({ op: 'rename', node: l, to: prefix + l.slice(cut.length) })), 'Moved ' + count(labels.length, 'node') + ' to ' + prefix);
    }
    async function free(label) {
      try { await call('node', { label }); return false; } catch (e) { return e.status === 404; }
    }
    async function copyChosen() {
      const labels = chosenNodes().slice(0, 200);
      const out = [];
      for (const label of labels) { const d = await call('node', { label }); out.push(d); }
      E.clip = out;
      toast('Copied', count(out.length, 'node'));
    }
    async function paste() {
      if (!E.clip || !E.clip.length) return toast('Nothing copied', 'Choose nodes and press Ctrl+C first.', true);
      const names = new Map();
      for (const d of E.clip) {
        let n = d.label + '_copy', i = 2;
        while (!(await free(n)) || [...names.values()].includes(n)) n = d.label + '_copy' + i++;
        names.set(d.label, n);
      }
      const ops = E.clip.map((d) => {
        const op = { op: 'set', node: names.get(d.label), edges: (d.edges || []).map((e) => [e.label, e.to ? (names.get(e.to) || e.to) : { key: e.key }]) };
        if (typeof d.text === 'string' && !d.cut) op.text = d.text; else if (d.target && d.target.type !== 'inline' && d.target.type !== 'none') op.target = d.target;
        return op;
      });
      const a = await edit(ops, 'Pasted ' + count(ops.length, 'node'));
      if (a) for (const n of names.values()) E.pin.add(n);
    }
    // A node put on a wire: it reads what the wire's reader read, and the
    // reader reads it, under the same edge label.
    async function insertOnWire(label) {
      const l = E.edge;
      const reader = E.items.get(l.from), input = E.items.get(l.to);
      if (!reader || !input || reader.kind !== 'node' || input.kind !== 'node' || l.n !== 1) return toast('Choose one wire', 'Between two nodes, not groups.', true);
      const d = await call('node', { label: reader.name });
      const edges = d.edges.map((e) => [e.label, e.to === input.name && e.label === l.label ? label : (e.to || { key: e.key })]);
      const a = await edit([{ op: 'set', node: label, text: '', edges: [[l.label, input.name]] }, { op: 'set', node: reader.name, edges }], 'Put ' + tail(label) + ' on the wire');
      if (a) { E.edge = null; await goTo(label); }
    }
    // A node with one input taken away, and what read it reading that input.
    async function bridge() {
      const d = E.detail;
      if (!d || !d.edges) return;
      const ins = d.edges.filter((e) => e.to);
      if (ins.length !== 1) return toast('Not one input', 'Remove and reconnect takes a node that reads exactly one other.', true);
      if (d.readers_total > d.readers.length) return toast('Too many readers', 'Read by ' + d.readers_total + '; reconnect fewer at a time.', true);
      const ops = [];
      for (const r of d.readers) {
        const rd = await call('node', { label: r.node });
        ops.push({ op: 'set', node: r.node, edges: rd.edges.map((e) => [e.label, e.to === d.label ? ins[0].to : (e.to || { key: e.key })]) });
      }
      ops.push({ op: 'remove', node: d.label });
      const a = await edit(ops, 'Removed ' + tail(d.label) + ' and reconnected ' + count(d.readers.length, 'reader'));
      if (a) { E.focus = ''; E.sel.clear(); E.detail = null; renderSide(); }
    }
    async function saveText(text) {
      const d = E.detail;
      const lens = d.lens || {};
      if (lens.edit === 'json') { try { JSON.parse(text); } catch (e) { return toast('Not JSON', e.message, true); } }
      const a = await edit([{ op: 'set', node: d.label, text }], 'Saved ' + tail(d.label));
      if (a) E.dirty = false;
    }
    async function reorder(i, j) {
      const d = E.detail, tpl = d.order;
      const es = d.edges.slice();
      const ord = es.filter((e) => orderIndex(tpl, e.label) >= 0);
      const [m] = ord.splice(i, 1); ord.splice(j, 0, m);
      const rest = es.filter((e) => orderIndex(tpl, e.label) < 0);
      const edges = ord.map((e, k) => [orderLabel(tpl, k), e.to || { key: e.key }]).concat(rest.map((e) => [e.label, e.to || { key: e.key }]));
      await edit([{ op: 'set', node: d.label, edges }], 'Moved input of ' + tail(d.label));
    }

    // ---------- the side: the chosen fragment, by its lens ----------
    function renderSide() {
      renderTop();
      if (E.edge) return side.replaceChildren(edgePanel());
      const many = chosenNodes();
      if (many.length > 1) return side.replaceChildren(manyPanel(many));
      const it = E.items.get(E.focus);
      if (!it) return side.replaceChildren(emptyPanel());
      if (it.kind !== 'node') return side.replaceChildren(groupPanel(it));
      if (!E.detail) return side.replaceChildren(h('div', { class: 'ge-pad muted' }, 'Reading ' + it.name + '…'));
      if (E.detail.error) return side.replaceChildren(h('div', { class: 'ge-pad bad' }, E.detail.error));
      side.replaceChildren(nodePanel(E.detail));
    }
    const sec = (title, ...kids) => h('section', { class: 'ge-sec' }, title ? h('h4', null, title) : null, kids);
    function emptyPanel() {
      const v = E.view;
      return h('div', { class: 'ge-pad' },
        h('h3', null, E.path),
        v ? h('p', { class: 'muted' }, 'A ' + v.kind + ' of ' + count(v.nodes, 'node') + ' and ' + count(v.edges, 'edge') + '. Boxes with a number are groups: double-click to open one.') : null,
        sec('Keys', h('dl', { class: 'ge-keys' },
          [['Tab, Ctrl+K', 'every command'], ['/', 'find a node'], ['N, double-click', 'add a node'], ['drag from ●', 'connect; let go on the canvas to add'],
            ['Shift+drag', 'choose with a box'], ['Del', 'remove (Shift: and its readers\' edges)'], ['F2', 'rename'], ['Ctrl+C, Ctrl+V', 'copy, paste'],
            ['Ctrl+Z', 'undo'], ['F, 0, +, -', 'fit, 100%, zoom'], ['Enter', 'open a group or a graph'], ['Esc', 'clear']].map(([k, v]) => [h('dt', null, k), h('dd', null, v)]))));
    }
    function groupPanel(it) {
      return h('div', { class: 'ge-pad' },
        h('div', { class: 'ge-kicker' }, it.kind === 'range' ? 'Range of labels' : it.part ? 'Part · ' + it.part : 'Group'),
        h('h3', null, it.name),
        h('p', { class: 'muted' }, count(it.n, 'node') + (it.inner ? ', ' + count(it.inner, 'edge') + ' between them' : '') + '. From ' + it.first + ' to ' + it.last + '.'),
        h('button', { class: 'ge-btn primary', onclick: () => toggle(it.id) }, E.open.has(it.id) ? 'Close' : 'Open'));
    }
    function edgePanel() {
      const l = E.edge, net = arcsOf(nameOf(l.from));
      return h('div', { class: 'ge-pad' },
        h('div', { class: 'ge-kicker' }, (l.n > 1 ? count(l.n, 'edge') : 'Edge ' + (l.label || '')) + (l.rel && l.rel !== l.label ? ' · ' + l.rel : '')),
        h('h3', null, net ? nameOf(l.to) + ' → ' + nameOf(l.from) : nameOf(l.from) + ' reads ' + nameOf(l.to)),
        net && l.n === 1 && E.write && !E.root ? h('div', { class: 'ge-row' },
          h('button', { class: 'ge-btn danger', onclick: () => arc(nameOf(l.from), nameOf(l.to), false).then(() => { E.edge = null; renderSide(); }) }, 'Take the arc away')) : null,
        !net && l.n === 1 && E.write && !E.root ? h('div', { class: 'ge-row' },
          h('button', { class: 'ge-btn', onclick: () => openPalette('wire') }, 'Put a node on it'),
          h('button', { class: 'ge-btn danger', onclick: () => edit([{ op: 'disconnect', node: nameOf(l.from), edge: l.label, to: nameOf(l.to) }], 'Took away ' + l.label).then(() => { E.edge = null; renderSide(); }) }, 'Take it away')) : null);
    }
    function manyPanel(labels) {
      const inp = h('input', { class: 'ge-in', placeholder: 'group/, e.g. ' + (labels[0].split('/')[0] || 'new') + '/', 'aria-label': 'Move to group' });
      return h('div', { class: 'ge-pad' },
        h('div', { class: 'ge-kicker' }, 'Chosen'),
        h('h3', null, count(labels.length, 'node')),
        h('ul', { class: 'ge-list' }, labels.slice(0, 12).map((l) => h('li', null, l)), labels.length > 12 ? h('li', { class: 'muted' }, '…and ' + (labels.length - 12) + ' more') : null),
        E.write && !E.root ? [
          sec('Move to a group', h('div', { class: 'ge-row' }, inp, h('button', { class: 'ge-btn', onclick: () => inp.value.trim() && moveChosen(inp.value.trim()) }, 'Move'))),
          h('div', { class: 'ge-row' },
            h('button', { class: 'ge-btn', onclick: copyChosen }, 'Copy'),
            h('button', { class: 'ge-btn danger', onclick: () => removeChosen(true) }, 'Remove all'))] : null);
    }
    function nodePanel(d) {
      const lens = d.lens || { view: 'text', edit: 'none', name: 'text' };
      const ro = !E.write || !!E.root || lens.edit === 'none' || d.cut || d.hex != null;
      const name = h('h3', { class: 'ge-name', title: 'F2 to rename' }, d.label);
      const head = h('div', { class: 'ge-pad ge-head' },
        h('div', { class: 'ge-kicker' }, h('span', { class: 'ge-dot', style: { background: colour(d.role) } }), (d.type || d.role || 'node') + ' · ' + lens.name + ' lens' + (d.bytes != null ? ' · ' + fmtSize(d.bytes) : '')),
        name,
        h('div', { class: 'ge-row' },
          d.target && d.target.type === 'graph' ? h('button', { class: 'ge-btn primary', onclick: () => into(d.label, d.target) }, 'Open this graph') : null,
          E.write && !E.root ? h('button', { class: 'ge-btn', onclick: () => startRename(name, d.label) }, 'Rename') : null,
          E.write && !E.root ? h('button', { class: 'ge-btn', onclick: bridge, disabled: d.edges.filter((e) => e.to).length !== 1 }, 'Remove, reconnect') : null,
          E.write && !E.root ? h('button', { class: 'ge-btn danger', onclick: () => removeChosen(d.readers_total > 0) }, 'Remove') : null));
      return h('div', { class: 'ge-node' }, head,
        sec('Fragment', lensView(d, lens, ro)),
        arcsOf(d.label) ? arcsSec(d) : null,
        edgesSec(d), arcsOf(d.label) ? null : readersSec(d), meansSec(d),
        d.reach ? sec('Pages that read it', h('ul', { class: 'ge-list' }, d.reach.map((p) => h('li', null, p)))) : null,
        groupsOf(d.label).length ? sec('In', h('div', { class: 'ge-row' }, groupsOf(d.label).map((g) => h('button', { class: 'ge-chip link', title: 'Close this group', onclick: () => shut(g) }, g, ' ×')))) : null,
        d.file ? sec('Loaded from', h('div', { class: 'mono' }, d.file + (d.select && d.select !== 'whole' ? ' · ' + d.select : ''))) : null);
    }
    function startRename(nameEl, label) {
      const inp = h('input', { class: 'ge-in big', value: label, 'aria-label': 'New label' });
      inp.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') { e.preventDefault(); rename(label, inp.value.trim()); }
        if (e.key === 'Escape') { e.stopPropagation(); renderSide(); }
      });
      nameEl.replaceWith(inp);
      setTimeout(() => { inp.focus(); inp.select && inp.select(); }, 0);
    }
    function lensView(d, lens, ro) {
      if (d.target && d.target.type === 'none') return h('p', { class: 'muted' }, 'No fragment: this node only joins others.');
      if (d.hex != null) return hexView(d);
      const text = d.text || '';
      const view = lens.view;
      const tools = [];
      let body;
      if (view === 'grid') body = gridView(text, ro, tools);
      else if (view === 'markup') body = markupView(text, ro, tools);
      else body = textView(text, view, lens, ro, tools);
      const note = d.cut ? h('p', { class: 'ge-warn' }, 'Only the first ' + fmtSize(d.bytes) + ' is shown, so it is read only here.') : null;
      return [note, body, tools.length ? h('div', { class: 'ge-row' }, tools) : null];
    }
    function textView(text, view, lens, ro, tools) {
      const ta = h('textarea', { class: 'ge-text ' + view, spellcheck: view === 'text', readOnly: ro, 'aria-label': 'Fragment' });
      ta.value = text;
      const status = h('span', { class: 'muted' }, '');
      const check = () => {
        if (view === 'json') { try { JSON.parse(ta.value); status.textContent = 'valid JSON'; status.className = 'ok'; } catch (e) { status.textContent = e.message; status.className = 'bad'; } }
        if (view === 'spec') { const m = /^\s*apiVersion:\s*(\S+)[\s\S]*?^kind:\s*(\S+)/m.exec(ta.value); status.textContent = m ? m[1] + ' · ' + m[2] : 'not a spec: apiVersion and kind are missing'; status.className = m ? 'ok' : 'bad'; }
        if (view === 'net') status.textContent = count(ta.value.split('\n').filter((x) => x.trim()).length, 'line');
      };
      check();
      ta.addEventListener('input', () => { E.dirty = true; check(); });
      ta.addEventListener('keydown', (e) => { if ((e.ctrlKey || e.metaKey) && e.key === 's') { e.preventDefault(); if (!ro) saveText(ta.value); } });
      if (!ro) tools.push(h('button', { class: 'ge-btn primary', onclick: () => saveText(ta.value) }, 'Save'), h('span', { class: 'muted' }, 'Ctrl+S'));
      tools.push(status);
      if (lens.language) tools.push(h('span', { class: 'ge-chip' }, lens.language));
      return ta;
    }
    function splitRow(line, sep) {
      const out = []; let cur = '', q = false;
      for (let i = 0; i < line.length; i++) {
        const c = line[i];
        if (q) { if (c === '"' && line[i + 1] === '"') { cur += '"'; i++; } else if (c === '"') q = false; else cur += c; }
        else if (c === '"') q = true; else if (c === sep) { out.push(cur); cur = ''; } else cur += c;
      }
      out.push(cur);
      return out;
    }
    function joinRow(cells, sep) { return cells.map((c) => /["\n]/.test(c) || c.includes(sep) ? '"' + c.replace(/"/g, '""') + '"' : c).join(sep); }
    function gridView(text, ro, tools) {
      const sep = text.split('\n')[0].includes('\t') ? '\t' : ',';
      const end = text.endsWith('\n') ? '\n' : '';
      const rows = text.replace(/\n$/, '').split('\n').map((l) => splitRow(l.replace(/\r$/, ''), sep));
      const table = h('table', { class: 'ge-grid' }, rows.slice(0, 500).map((r, i) => h('tr', null, r.map((c, j) => {
        const cell = h(i ? 'td' : 'th', { contenteditable: ro ? null : 'true', 'data-r': i, 'data-c': j }, c);
        cell.addEventListener('input', () => { rows[i][j] = cell.textContent; E.dirty = true; });
        return cell;
      }))));
      if (rows.length > 500) tools.push(h('span', { class: 'ge-warn' }, 'First 500 of ' + rows.length + ' rows'));
      if (!ro) tools.unshift(h('button', { class: 'ge-btn primary', onclick: () => saveText(rows.map((r) => joinRow(r, sep)).join('\n') + end) }, 'Save'),
        h('button', { class: 'ge-btn', onclick: () => { rows.push(rows[0].map(() => '')); E.dirty = true; renderGridAgain(); } }, 'Add a row'));
      function renderGridAgain() { E.detail.text = rows.map((r) => joinRow(r, sep)).join('\n') + end; renderSide(); }
      return h('div', { class: 'ge-gridwrap' }, table);
    }
    function markupView(text, ro, tools) {
      const wrap = h('div', { class: 'ge-markup' });
      let mode = 'preview';
      const show = () => {
        if (mode === 'preview') {
          const policy = '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\'; img-src data:">';
          const f = h('iframe', { class: 'ge-frame', sandbox: '', title: 'Preview' });
          f.setAttribute('srcdoc', policy + text);
          wrap.replaceChildren(f);
        } else {
          const t = [];
          wrap.replaceChildren(textView(text, 'markup', { name: 'markup' }, ro, t), h('div', { class: 'ge-row' }, t));
        }
      };
      tools.push(h('button', { class: 'ge-btn', onclick: () => { mode = mode === 'preview' ? 'source' : 'preview'; show(); } }, 'Preview or source'));
      show();
      return wrap;
    }
    function hexView(d) {
      const b = d.hex.match(/../g) || [];
      const lines = [];
      for (let i = 0; i < Math.min(b.length, 1024); i += 16) {
        const row = b.slice(i, i + 16);
        lines.push(i.toString(16).padStart(6, '0') + '  ' + row.join(' ').padEnd(47) + '  ' + row.map((x) => { const c = parseInt(x, 16); return c >= 32 && c < 127 ? String.fromCharCode(c) : '.'; }).join(''));
      }
      return [h('p', { class: 'muted' }, 'Binary, ' + fmtSize(d.bytes) + (d.lens && d.lens.view === 'image' ? ' (an image)' : '') + '. Its first bytes:'), h('pre', { class: 'ge-hex' }, lines.join('\n'))];
    }
    function edgesSec(d) {
      const tpl = d.order;
      const ord = d.edges.filter((e) => orderIndex(tpl, e.label) >= 0);
      const rows = d.edges.map((e) => {
        const i = ord.indexOf(e);
        const can = E.write && !E.root;
        return h('li', { class: 'ge-edgerow' },
          h('span', { class: 'ge-elabel', title: e.own === false ? 'A free link: the part\'s check does not read it' : (e.flow && e.flow !== 'none' ? e.rel + ' ' + e.flow + 's' : '') }, relText(e)),
          e.to ? h('button', { class: 'ge-link', onclick: () => goTo(e.to) }, e.to) : h('span', { class: 'ge-warn' }, 'no node (' + e.key.slice(0, 8) + ')'),
          can && i > 0 ? h('button', { class: 'ge-mini-btn', title: 'Earlier', onclick: () => reorder(i, i - 1) }, '↑') : null,
          can && i >= 0 && i < ord.length - 1 ? h('button', { class: 'ge-mini-btn', title: 'Later', onclick: () => reorder(i, i + 1) }, '↓') : null,
          can ? h('button', { class: 'ge-mini-btn', title: 'Take away', onclick: () => edit([{ op: 'disconnect', node: d.label, edge: e.label, to: e.to }], 'Took away ' + e.label) }, '×') : null);
      });
      const add = E.write && !E.root ? h('button', { class: 'ge-btn', onclick: () => openPalette('input', { reader: d.label }) }, 'Add an input') : null;
      if (arcsOf(d.label)) return sec('Stored order (' + d.edges.length + ')', h('p', { class: 'muted' }, "A net's arrows are its transitions' arcs. These edges only keep the order it is stored in."), h('ul', { class: 'ge-list' }, rows));
      return sec('Reads (' + d.edges.length + ')', d.edges.length ? h('ul', { class: 'ge-list' }, rows) : h('p', { class: 'muted' }, 'Nothing: it is a source.'), add);
    }
    // E621: an edge as its label and the relation it stands for.
    function relText(e) {
      const r = e.rel && e.rel !== e.label && e.rel !== e.label.split(/[ /]/)[0] ? e.label + ' · ' + e.rel : e.label;
      return e.own === false ? r + ' (link)' : r;
    }
    // E621: what the node means beyond its stored edges: its part, and a
    // net's arcs read as relations.
    function meansSec(d) {
      const rows = (d.semantics || []).map((m) => h('li', { class: 'ge-edgerow' },
        h('span', { class: 'ge-elabel' }, m.rel + (m.flow && m.flow !== 'none' ? ' · ' + m.flow : '')),
        m.how === 'arc' ? [h('button', { class: 'ge-link', onclick: () => goTo(m.from) }, m.from === d.label ? 'this' : m.from), ' → ', h('button', { class: 'ge-link', onclick: () => goTo(m.to) }, m.to === d.label ? 'this' : m.to)]
          : h('span', { class: 'mono' }, m.to || '(the top)')));
      return rows.length ? sec('Means', h('ul', { class: 'ge-list' }, rows)) : null;
    }
    // ---------- E623 and E622: the graph run as one computation, and the
    // ways it can be packed ----------
    async function showFlow() {
      try { side.replaceChildren(flowPanel(await call('flow'))); } catch (e) { toast(e.message, '', true); }
    }
    function flowPanel(f) {
      const run = f.run;
      const how = new Map(run ? run.steps.map((o) => [o.name, o]) : []);
      const cls = { ran: 'ok', failed: 'bad', skipped: 'muted', kept: 'muted' };
      const rows = f.steps.map((st) => {
        const o = how.get(st.name);
        const binds = st.binds.map((b) => b || '(top)').join(', ');
        return h('tr', null, h('td', null, h('div', null, st.name || '(top)'), h('div', { class: 'muted small' }, count(st.nodes, 'node'))),
          h('td', null, h('div', null, st.does + (st.kind ? ' · ' + st.kind : '')), binds ? h('div', { class: 'muted small' }, 'reads ' + binds) : null),
          run ? h('td', { class: o ? cls[o.how] : 'muted' }, o ? o.how : '') : null);
      });
      const said = run ? Object.entries(run.counts).filter(([, n]) => n).map(([k, n]) => n + ' ' + k).join(', ') : '';
      return h('div', { class: 'ge-pad' },
        h('div', { class: 'ge-kicker' }, 'The graph as one computation'),
        h('h3', null, count(f.steps.length, 'step') + ', ' + count(f.watches, 'watch', 'watches')),
        h('p', { class: 'muted' }, run ? 'Ran in ' + run.ms + ' ms: ' + said + '. A step whose nodes and inputs are as they were is kept.'
          : 'Lowered, not run: the project\'s studio spec runs it with studio.flow.on.'),
        h('div', { class: 'ge-gridwrap' }, h('table', { class: 'ge-grid' }, h('tr', null, ['Step', 'Does', run ? 'Last run' : null].filter(Boolean).map((t) => h('th', null, t))), rows)),
        run && run.came_to && run.came_to.length ? sec('What it came to', h('ul', { class: 'ge-list' }, run.came_to.map((c) => h('li', null,
          h('button', { class: 'ge-link', onclick: () => goTo(c.node) }, c.node),
          c.text === 'token,count\n' ? h('span', { class: 'muted' }, ' no tokens') : h('pre', { class: 'ge-came' }, c.text))))) : null,
        run ? sec('Effects (' + (run.effects.length + run.more) + ')', run.effects.length ? h('ul', { class: 'ge-list' }, run.effects.map(effectLine)) : h('p', { class: 'muted' }, 'None: nothing changed since the last run.')) : null,
        run ? h('div', { class: 'ge-row' }, h('button', { class: 'ge-btn primary', onclick: showFlow }, 'Run again')) : null);
    }
    function effectLine(e) {
      const go = (l) => h('button', { class: 'ge-link', onclick: () => goTo(l) }, l);
      const at = (st) => st || '(top)';
      if (e.effect === 'fired') return h('li', null, at(e.step) + ' fired ' + e.transition + ' ' + (e.times === 1 ? 'once' : e.times + ' times'));
      if (e.effect === 'waits') return h('li', null, at(e.step) + ' ' + e.transition + ' is enabled and waits on ' + e.who);
      if (e.effect === 'drew') return h('li', null, at(e.step) + ' drawn: ' + e.ran + ' ran, ' + e.reused + ' reused');
      if (e.effect === 'stale') return h('li', { class: 'ge-line' }, go(e.node), ' is stale: ', go(e.on), ' changed (' + e.rel + ')');
      if (e.effect === 'failed') return h('li', { class: 'bad' }, at(e.step) + ' failed: ' + e.why);
      if (e.effect === 'skipped') return h('li', { class: 'muted' }, at(e.step) + ' skipped: ' + at(e.after) + ' failed');
      return h('li', null, JSON.stringify(e));
    }
    async function showPacking() {
      try { side.replaceChildren(packPanel(await call('decompose'))); } catch (e) { toast(e.message, '', true); }
    }
    function packPanel(d) {
      const rows = d.scores.map((x) => h('tr', null, h('td', null, x.name + (x.name === d.use ? ' (in use)' : '')), h('td', null, String(x.groups)),
        h('td', null, fmtSize(x.packed)), h('td', null, fmtSize(Math.round(x.edit))), h('td', null, fmtSize(Math.round(x.read)))));
      return h('div', { class: 'ge-pad' },
        h('div', { class: 'ge-kicker' }, 'Ways to pack this graph'),
        h('h3', null, count(d.scores.length, 'decomposition')),
        h('p', { class: 'muted' }, count(d.nodes, 'node') + ', ' + fmtSize(d.scores.length ? d.scores[0].raw : 0) + ' as they are. Packed: every group compressed. Edit: repacked when one node changes, on average. Read: unpacked to load one part. studio.decompose sets them and picks the one in use'
          + (d.round_trip === true ? ', which unpacks to the graph byte for byte.' : '.')),
        h('div', { class: 'ge-gridwrap' }, h('table', { class: 'ge-grid' }, h('tr', null, ['Decomposition', 'Groups', 'Packed', 'Edit', 'Read'].map((t) => h('th', null, t))), rows)));
    }
    // A net node's arcs, from the arrows drawn: what flows in, what flows out.
    function arcsSec(d) {
      const id = E.byLabel.get(d.label);
      const can = E.write && !E.root;
      const row = (other, reader, input, label) => h('li', { class: 'ge-edgerow' },
        h('span', { class: 'ge-elabel' }, label || ''), h('button', { class: 'ge-link', onclick: () => goTo(nameOf(other)) }, nameOf(other)),
        can ? h('button', { class: 'ge-mini-btn', title: 'Take the arc away', onclick: () => arc(nameOf(reader), nameOf(input), false) }, '×') : null);
      const ins = E.links.filter((l) => l.from === id).map((l) => row(l.to, l.from, l.to, l.label));
      const outs = E.links.filter((l) => l.to === id).map((l) => row(l.from, l.from, l.to, l.label));
      return h('div', null,
        sec('Flows in from (' + ins.length + ')', ins.length ? h('ul', { class: 'ge-list' }, ins) : h('p', { class: 'muted' }, 'Nothing.'),
          can ? h('p', { class: 'muted' }, 'Drag from a box\'s dot to this one to add an arc.') : null),
        sec('Flows out to (' + outs.length + ')', outs.length ? h('ul', { class: 'ge-list' }, outs) : h('p', { class: 'muted' }, 'Nothing.')));
    }
    function readersSec(d) {
      if (!d.readers_total) return sec('Read by', h('p', { class: 'muted' }, 'Nothing reads it.'));
      return sec('Read by (' + d.readers_total + ')', h('ul', { class: 'ge-list' }, d.readers.map((r) => h('li', null, h('button', { class: 'ge-link', onclick: () => goTo(r.node) }, r.node), h('span', { class: 'muted' }, ' · ' + (r.rel && r.rel !== r.edge ? r.edge + ' · ' + r.rel : r.edge)))),
        d.readers_total > d.readers.length ? h('li', { class: 'muted' }, '…and ' + (d.readers_total - d.readers.length) + ' more') : null));
    }

    // ---------- the palette: commands, find, add ----------
    const COMMANDS = [
      ['Add a node', 'N', () => openPalette('new'), () => E.write && !E.root],
      ['Find a node', '/', () => openPalette('find')],
      ['Fit to the screen', 'F', fit],
      ['Zoom to 100%', '0', () => zoom(1 / E.t.k)],
      ['Undo', 'Ctrl+Z', () => step(true), () => E.undo.length],
      ['Redo', 'Shift+Ctrl+Z', () => step(false), () => E.redo.length],
      ['Show what changed since opening', '', toggleChanges],
      ['Close every group', '', async () => { E.open.clear(); for (const [id, it] of E.items) if (it.kind !== 'node') E.shut.add(id); if (E.view.auto) for (const g of new Set([...E.byLabel.keys()].map((l) => groupsOf(l)[0]).filter(Boolean))) E.shut.add('g:' + g); await reload(); fit(); }],
      ['Open the groups on screen', '', async () => { for (const [id, it] of E.items) if (it.kind !== 'node') { E.open.add(id); E.shut.delete(id); } await reload(); }],
      ['Unpin every node', '', async () => { E.pin.clear(); await reload(); }],
      ['Forget where I put boxes', '', async () => { E.fixed.clear(); keepPositions(); layout(); fit(); }],
      ['Remove what is chosen', 'Del', () => removeChosen(false), () => chosenNodes().length],
      ['Remove what is chosen and the edges that read it', 'Shift+Del', () => removeChosen(true), () => chosenNodes().length],
      ['Remove the node and reconnect its readers', '', bridge, () => E.detail && !E.detail.error],
      ['Rename', 'F2', () => { const n = side.querySelector('.ge-name'); if (n && E.detail) startRename(n, E.detail.label); }, () => E.detail && !E.detail.error],
      ['Copy', 'Ctrl+C', copyChosen, () => chosenNodes().length],
      ['Paste', 'Ctrl+V', paste, () => E.clip],
      ['Put a node on the chosen wire', '', () => openPalette('wire'), () => E.edge && E.edge.n === 1],
      ['Go up a graph', 'Alt+↑', () => up(1), () => E.trail.length],
      ['Run the graph as one computation', '', showFlow],
      ['Compare ways to pack this graph', '', showPacking],
    ];
    function openPalette(mode, ctx) {
      ctx = ctx || {};
      if (mode !== 'find' && mode !== 'cmd' && (!E.write || E.root)) return toast('Read only here', '', true);
      const input = h('input', { class: 'ge-in big', 'aria-label': 'Palette', placeholder: { cmd: 'Type a command', find: 'Find a node by its label', new: 'Label of the new node', input: 'Find the node it reads', wire: 'Label of the node to put on the wire' }[mode] });
      const list = h('ul', { class: 'ge-pal-list' });
      const chips = h('div', { class: 'ge-row' });
      const box = h('div', { class: 'ge-pal', role: 'dialog' }, h('div', { class: 'ge-kicker' }, { cmd: 'Commands', find: 'Find', new: ctx.from ? 'New node that reads ' + ctx.from : 'New node', input: 'Add an input to ' + (ctx.reader || ''), wire: 'Put a node on the wire' }[mode]), input, chips, list);
      const shade = h('div', { class: 'ge-shade', onclick: (e) => { if (e.target === shade) closePalette(); } }, box);
      root.append(shade);
      E.palette = { mode, ctx, input, list, shade, rows: [], at: 0 };
      if (mode === 'new' || mode === 'wire') {
        // The roles of the part it is made from, or of every part.
        const from = ctx.from && partOf(ctx.from);
        const roles = from ? from.roles : (E.view && E.view.roles) || [];
        const strip = (v) => { const r = roles.filter((x) => v.startsWith(x)).sort((a, b) => b.length - a.length)[0]; return r ? v.slice(r.length) : v.replace(/^[^/]*\//, ''); };
        setKids(chips, roles.map((r) => h('button', { class: 'ge-chip link', onclick: () => { input.value = r + strip(input.value); input.focus(); } }, r)));
        if (roles.length && (from || (E.view.kind !== 'graph' && E.view.kind !== 'mixed'))) input.value = roles[0];
      }
      input.addEventListener('input', () => fill());
      input.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); closePalette(); }
        if (e.key === 'ArrowDown') { e.preventDefault(); move(1); }
        if (e.key === 'ArrowUp') { e.preventDefault(); move(-1); }
        if (e.key === 'Enter') { e.preventDefault(); runPalette(e.altKey); }
      });
      fill();
      setTimeout(() => input.focus(), 0);
    }
    function move(d) { const P = E.palette; P.at = Math.max(0, Math.min(P.rows.length - 1, P.at + d)); paintRows(); }
    function paintRows() {
      const P = E.palette;
      P.list.replaceChildren(...P.rows.map((r, i) => h('li', { class: i === P.at ? 'on' : '', onclick: () => { P.at = i; runPalette(false); } }, h('span', null, r.label), r.key ? h('kbd', null, r.key) : null)));
    }
    let findTimer = 0;
    function fill() {
      const P = E.palette;
      if (!P) return;
      const q = P.input.value.trim().toLowerCase();
      if (P.mode === 'cmd') {
        P.rows = COMMANDS.filter((c) => (!c[3] || c[3]()) && c[0].toLowerCase().includes(q)).map((c) => ({ label: c[0], key: c[1], run: c[2] }));
        P.at = 0; return paintRows();
      }
      if (P.mode === 'find' || P.mode === 'input') {
        clearTimeout(findTimer);
        if (!q) { P.rows = []; return paintRows(); }
        findTimer = setTimeout(async () => {
          try {
            const r = await call('find', { q, limit: 30 });
            if (E.palette !== P) return;
            P.rows = r.hits.map((l) => ({ label: l, run: () => P.mode === 'find' ? goTo(l) : connect(P.ctx.reader, l) }));
            if (r.total > r.hits.length) P.rows.push({ label: 'Pin all ' + r.total + ' (Alt+Enter pins the first 200)', run: () => pinAll(q) });
            P.at = 0; paintRows();
          } catch (e) { P.list.replaceChildren(h('li', { class: 'bad' }, e.message)); }
        }, 90);
        return;
      }
      P.rows = [{ label: (P.mode === 'wire' ? 'Put ' : 'Add ') + (P.input.value.trim() || '…'), run: () => addNode(P.input.value.trim(), P.ctx, P.mode) }];
      P.at = 0; paintRows();
    }
    async function pinAll(q) {
      const r = await call('find', { q, limit: 200 });
      for (const l of r.hits) E.pin.add(l);
      await reload();
      toast('Pinned', count(r.hits.length, 'node') + ' matching ' + q);
    }
    function closePalette() { if (E.palette) E.palette.shade.remove(); E.palette = null; svg.focus && svg.focus(); }
    async function runPalette(alt) {
      const P = E.palette;
      if (!P) return;
      if (alt && P.mode === 'find') { closePalette(); return pinAll(P.input.value.trim().toLowerCase()); }
      const r = P.rows[P.at];
      if (!r) return;
      closePalette();
      await r.run();
    }
    async function addNode(label, ctx, mode) {
      if (!label || label.endsWith('/')) return toast('Give it a label', 'For example ' + (((E.view && E.view.roles) || [])[0] || '') + 'name', true);
      if (mode === 'wire') return insertOnWire(label);
      if (!(await free(label))) return toast('Taken', label + ' is already a node here.', true);
      const ops = [{ op: 'set', node: label, text: '' }];
      if (ctx.from) ops.push(orderOf(label) ? { op: 'connect', node: label, to: ctx.from } : { op: 'connect', node: label, to: ctx.from, edge: 'link' });
      if (ctx.at) { E.fixed.set('n:' + label, { x: ctx.at.x - W / 2, y: ctx.at.y - H / 2 }); keepPositions(); }
      E.pin.add(label);
      const a = await edit(ops, 'Added ' + tail(label));
      if (a) { const id = E.byLabel.get(label); if (id) await choose(id); }
    }

    // ---------- keys ----------
    function onKey(e) {
      if (!root.isConnected) return;
      const t = e.target;
      const typing = t && (t.localName === 'input' || t.localName === 'textarea' || t.isContentEditable);
      const mod = e.ctrlKey || e.metaKey;
      if (E.palette) return;
      if (mod && e.key.toLowerCase() === 'k') { e.preventDefault(); return openPalette('cmd'); }
      if (typing) return;
      const k = e.key;
      const run = (f) => { e.preventDefault(); e.stopPropagation(); f(); };
      if (mod && k.toLowerCase() === 'z') return run(() => step(!e.shiftKey));
      if (mod && k === 'y') return run(() => step(false));
      if (mod && k === 'c') return run(copyChosen);
      if (mod && k === 'v') return run(paste);
      if (mod && k === 'a') return run(() => { for (const [id, it] of E.items) if (it.kind === 'node') E.sel.add(id); draw(); renderSide(); });
      if (mod) return;
      if (k === 'Tab') return run(() => openPalette('cmd'));
      if (k === '/') return run(() => openPalette('find'));
      if (k === 'n' || k === 'N') return run(() => openPalette('new'));
      if (k === 'Delete' || k === 'Backspace') return run(() => removeChosen(e.shiftKey));
      if (k === 'F2') return run(() => { const n = side.querySelector('.ge-name'); if (n && E.detail) startRename(n, E.detail.label); });
      if (k === 'f' || k === 'F') return run(fit);
      if (k === '0') return run(() => zoom(1 / E.t.k));
      if (k === '+' || k === '=') return run(() => zoom(1.25));
      if (k === '-') return run(() => zoom(0.8));
      if (k === 'Escape') return run(() => { E.sel.clear(); E.focus = ''; E.edge = null; E.detail = null; draw(); renderSide(); });
      if (k === 'ArrowUp' && e.altKey) return run(() => up(1));
      if (k === 'Enter' && E.focus) {
        const it = E.items.get(E.focus);
        if (it && it.kind !== 'node') return run(() => toggle(it.id));
        if (it && it.target && it.target.type === 'graph') return run(() => into(it.name, it.target));
      }
    }
    document.addEventListener('keydown', onKey);
    if (typeof window === 'object') window.addEventListener('resize', () => root.isConnected && draw());

    const api = {
      E, reload, fit, choose, toggle, shut, arc, goTo, into, up, step, edit, connect, dropWire, removeChosen, rename, moveChosen,
      copyChosen, paste, insertOnWire, bridge, openPalette, closePalette, runPalette, fill, pickEdge, saveText, reorder, zoom, centre,
      toggleChanges, addNode, layout, paint, renderSide, showFlow, showPacking,
      ready: (async () => { try { await reload(); fit(); renderSide(); } catch (e) { el.replaceChildren(h('div', { class: 'ge-pad bad' }, 'Could not open ' + E.path + ': ' + e.message)); } })(),
    };
    return api;
  }

  window.IkamGraph = { mount, orderLabel, orderIndex };
})();
