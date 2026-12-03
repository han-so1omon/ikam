# E615 studio demo

A small made-up project for trying the studio (`ikam live --studio`):
Lakeside Bikes, a bike rental business with four sites. Every name and
number in it is synthetic.

- `data/sales.csv`: bikes out per day, by site and quarter.
- `notes/summary.md`: the words the pages show.
- `design/theme.css`: the colours, type and sizes all three pages share.
  `--muted` is a light grey that fails WCAG AA on white on purpose, so the
  contrast check has something to find.
- `design/report.html`, `card.html`, `plan.html`: the page templates.
- `render/q3.yaml`: the Render spec (E566) that draws three pages from them:
  a quarterly review with a chart and a table, a card for one site, and a
  plan.

## Run it

From `packages/kernel`, with a release build:

```sh
S=$(mktemp -d)/store
target/release/ikam --store "$S" ingest experiments/studio/demo -m "Studio demo"
target/release/ikam --store "$S" live --render-tools --studio 8790 &
curl -s -X POST -H 'X-Ikam: 1' -H 'Content-Type: application/json' \
  -d '{"spec":"render/q3.yaml","graph":"render/q3.graph"}' \
  http://127.0.0.1:8790/api/tool/render
```

Then open `http://127.0.0.1:8790/studio?open=render/q3.graph` in a browser.

Things to try:

- Point at a word or a number on the page: the inspector shows the trail
  from the page back to the file it came from. Double-click to edit it in
  place; Enter saves it to that file, and every page that reads it is
  drawn again.
- Design tab: change a colour, a typeface or a size. It previews on the
  page and the thumbnails while you move it and is saved to
  `design/theme.css` when you let go. The contrast check lists text below
  AA.
- The phone and tablet buttons draw the page at those widths, with the
  page's own small-screen CSS.
- Graph shows the chain as a diagram; Data opens `data/sales.csv` as a
  table you can type into; any other file opens in the same editor.
- Undo and redo step through what was saved; Save version commits.

Nothing is committed until you press Save version, so the store's history
keeps the original.

## Timings

With the server above running, `python3 -I experiments/studio/time_studio.py
8790 7` times opening the editor and three saved edits (a line of notes, a
CSV cell, a theme colour), each put back after. The results are in E615 in
`docs/experiments/log.md`.
