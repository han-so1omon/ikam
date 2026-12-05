# Render chains: visual artifacts drawn from shared fragments

The owner, Nov 30: a system "like Claude design ... that can be used for
visual artifacts". "Versioned artifacts are likely part of existing projects,
not their own projects. The tools in ikam computational graphs and/or mcp
should be able to support design and edit of visual artifacts." "Projects
represent corpuses of information, remember, potentially interlinked with
other projects." "All decomposed into fragments that can be part of multiple
render chains for artifacts", "So that information editing is
efficient/consistent". And on what a fact is: "a data point or a
computational process or anything that can be behind a node or edge (ie
fragments and the graph structure that holds them)".

This note is the design behind E566 and E567
(`packages/kernel/src/artifacts.rs`, tests in
`packages/kernel/tests/artifacts.rs`, bench in
`packages/kernel/examples/e566_render_chains.rs`) and the plan for E568 and
E569. It is off by default: nothing runs unless a caller lowers a Render spec
or draws a chain graph.

## An artifact is a render chain

An artifact (a page, a card, a chart, a deck) is a file in its project, at a
path, versioned with the project's commits like any other file. What makes
it is a render chain: a graph of steps over fragments of the project's
corpus, and of linked projects in the scope they grant (`share.rs`). A chain
is written as a `kind: Render` spec in the build-spec format (E510) and
lowered to a stored ikam graph, so the chain itself is versioned, diffed and
edited like any other graph.

```yaml
apiVersion: ikam/v1
kind: Render
metadata:
  name: quarter
spec:
  node:
    sales: {from: file:data/sales.csv}
    north: {from: file:data/sales.csv, select: "row:north"}
    header: {from: file:data/sales.csv, select: header}
    intro_md: {from: file:notes/summary.md, select: "block:2"}
    page_design: {from: file:design/page.html}
    card_design: {from: file:design/card.html}
    intro: {op: md-html, in: [intro_md]}
    table: {op: table-html, in: [sales]}
    chart: {op: svg-bars, with: {label: region, value: q2}, in: [sales]}
    north_q2: {op: field, with: {name: q2}, in: [header, north]}
    page: {op: slots, in: [template=page_design, intro, table, chart]}
    card: {op: slots, in: [template=card_design, q2=north_q2]}
  artifact:
    report: {node: page, to: out/report.html}
    north_card: {node: card, to: out/north.html}
```

Every fact an artifact shows sits behind one node or edge:

| fact | where it sits | example |
| --- | --- | --- |
| a data point, a paragraph, a picture | a `src/` node: the fragment its source selects (`whole`, `block:N`, `lines:A-B`, `header`, `row:KEY`) | one sales row |
| a process | an `op/` node's text (the op's name, its parameters, its slot names), a template (itself a source), a `wasm/` node's module | the chart's width |
| the structure | the graph's edges (`in/000`, `in/001`, ...) and nodes | which row a card reads |
| an artifact | an `out/` node: its path; its input is what it shows | `out/report.html` |

One fragment feeds every chain that names it, so a fact is edited once. Every
step's output is a derivation in the ledger, keyed by the step and its inputs,
so a step drawn once is reused by every chain and every option that has the
same inputs. A `join/` node is its inputs rendered in order, a fact (E155), so
a deck of cards stores no second copy of the cards.

## What an edit does

After any edit (to a file the chain reads, to the spec, or to the stored graph
directly with `graph_edit`), `redraw` reads only the graph chunks that changed
(`graph_diff`), finds the nodes downstream of them, recomputes those in
dependency order, and stops wherever an output comes out the same as before.
`place` then writes the changed artifacts into the project tree and removes
the ones that are gone. The laws, checked after every edit in the tests:

- the redraw equals a cold draw of the same chain in a fresh store, byte for
  byte (the same graph root, the same artifact ids);
- exactly the artifacts that read the edited fact change, and no other;
- only nodes the edit reaches are looked at.

A graph with a cycle, an input that names a node that is gone, a source
outside the granted scope of a linked project, or a template slot with no
input is refused, so no chain draws an artifact with a hole in it.

## Decompose and compose

`decompose` takes an existing HTML or SVG artifact and splits it with
`markup::split` into a layout skeleton and its text lines, each a fragment, a
join of the lines, and a `markup-build` op that composes them back. A draw
gives back the bytes it was given, byte for byte; a file that is not markup
is split into blocks and joined. Edits to one word or to the layout then
redraw only what reads them, and a text line shared by two artifacts is
stored once.

## Options

An option (a second design for the same page) is another chain node over the
same inputs, or another template. Steps the options share are drawn once: ten
page options over one table and chart run the table and chart once. How a
filled template is kept is an option of its `slots` op: `keep: parts` keeps
the page as a render of the template's literal pieces and its inputs (the same
bytes and id), so a table shown on ten pages is stored once; the default,
`bytes`, stores each filled page.

## Ops in this change

One builtin, `artifact-op/1`, runs an op's text over its inputs: `slots`
(fill `{{name}}` holes), `escape-html`, `md-html` (headings, lists and
paragraphs, all escaped), `table-html` (CSV or TSV), `field` (one field of a
row by its header), `sum` (a column), `svg-bars` (a bar chart; fill checked),
`markup-build` (compose a decomposed page). Any other step is a pure WASM
module (`exec.rs`) on its inputs, so a project brings its own steps as
fragments without changing ikam.

## What is next

- E568 design systems as fragments: tokens and components taken from a repo,
  CSS, files or a linked project, each a fragment every chain can read, with
  ops that apply them and checks (contrast, overflow, colors off the system)
  as nodes. Measure how much of a target look it recovers and how many
  artifacts stay on the system after edits.
- E569 the same ops through `ikam mcp`: lower, draw, redraw, place, decompose
  and edit a fragment as tools, so an agent designs and edits artifacts in a
  conversation; options as drafts. Judged by the owner's blind picks against
  a plain prompt, and time per artifact.
- From the bench: re-lowering the whole spec costs about 4.5 ms an edit, more
  than a redraw; an edit made straight to the chain graph (`graph_edit`)
  skips it. A chain also writes more per edit than plain copies of the
  artifacts do (the graph and the ledger records), since ikam already dedups
  the copies' chunks; what the chain buys is that every copy is right.
- Not here: rendering through a browser (PNG, PDF), which would be an
  optional op; a page that serves the artifacts (E560's view routes can).

## E615: the studio

The owner, Dec 3, on a demo of the chains: "I want to see it work as well as
Claude design", and "it's an artifact editor or knowledge editor or fragment
editor or graph editor or whatever you want to call it". So the studio
(`ikam live --studio`, a host's `studio NAME`; off) is one editor at
`/studio` for everything above, not a page builder beside it:

- A chain opens on a canvas of the pages it draws, at desktop, tablet and
  phone widths. A word or a number on a page is traced back through the ops
  to the fragment it came from, and an edit made on the page goes there: a
  file the spec reads is written and the spec drawn again; a fragment held
  only in the graph is edited with `render_edit`. Either way the pages that
  read it, and only those, are drawn again.
- A page's shared styles are knobs: colours, typefaces and sizes, previewed
  on every page while they move and saved to the fragment that holds them.
  A contrast check lists the texts below WCAG AA.
- Any graph opens as a diagram of its nodes and edges, any CSV as a grid
  and any other file as text, in the same editor.
- Every write goes through a route that already checks roles (WebDAV, the
  render tools, and one new call for plain graphs), so in a host a reader
  sees everything and changes nothing.

Not yet: comments and a conversation in the editor (agents edit through
E569's tools meanwhile), moving and resizing elements by dragging, and
export. A demo project: `packages/kernel/experiments/studio/`.
