# View specs and data outputs (E560 to E565)

Status: E560 built (off by default, `ikam live --view-specs`, or `view-specs NAME` in an `ikam host` config). E890 (shapes and playback) and E891 (explorer folders) built. E561 to E565 planned.

## Why

A project stored in ikam is seen today as a list of files: a CSV of results, a JSON-lines log of a run, a folder of segments. A project that wants a chart writes a web app of its own, outside the store, and that app does not know the store's history, its dedup or its specs. The owner asked for better visual interfaces for the projects kept on ikam, and then, on Nov 30:

- "view specs should incorporate something like claude design"
- graph and history pages, the same views inside Claude, and spreadsheet view and edit: yes
- replay of robotics and simulation runs "should be in ikam (can make use of dedup, database capabilities, etc)"
- "Not just robotics, but generic and configurable data outputs (remember our Rama inspirations)"
- "by 'rama inspiration' i mean 'efficient dataflow model for streaming / batch storage / scalable storage / fast storage'"

So a view is a spec, like a build spec (E510 to E516): a file in the tree that says what to read and how to draw it, with no code of its own. Data outputs of any kind are specs too: a log and the projections kept over it, folded as a dataflow.

## E560: what is built

Three spec kinds in `src/spec.rs`, read by `src/bin/ikam/viewspec.rs`. Each is YAML in the E514 layout (`apiVersion: ikam/v1`, `kind`, `metadata`, `spec`). None is locked: `spec::lock` refuses them ("a View is read where it is drawn").

### View

```yaml
apiVersion: ikam/v1
kind: View
metadata:
  name: beam-load
spec:
  title: Load against deflection
  design: file:designs/lab.yaml
  source:
    run:
      from: file:runs/beam.tsv      # or corpus:FOLDER, or an Output spec
      as: tsv                       # csv | tsv | jsonl | output (default from the extension)
      where: {sample: [a, b]}
  mark: line                        # line | point | bar | area | table
  x: {field: deflection, title: Deflection (mm)}
  y: {field: load, title: Load (N)}
  color: {field: sample}
  knob:
    top: {key: y.max, min: 100, max: 2000, step: 50, label: Load axis top}
  replay: {field: step}             # or {over: versions}: the data file's commits
```

- Every key is in a registry with its type and a line of help; an unknown key or a wrong type is refused and named, and the page lists every key.
- `layer.<name>.*` draws more marks over the same axes, from the same or another source. `y.aggregate` (sum, mean, count, min, max) folds rows with the same x and series. `table.columns` and `table.rows` draw a table.
- `replay.field` draws the rows up to (or, `mode: at`, at) each value of a field; `replay.over: versions` draws each committed version of the data file, oldest first, then the uncommitted one. Axes and series colors are fixed over all frames, so a frame changes only what changed.
- Drawing is in Rust, to SVG, with no script: the same spec, input bytes and frame give the same bytes. The render key is the content id of the spec's canonical text, every input's content id and the frame; the server sends it as the ETag.
- `as=vega-lite` gives the same view as a Vega-Lite v6 spec with its data inlined and its design as `config`, for any reader of Vega-Lite (notebooks, chat clients).

### Design ("something like Claude Design")

Claude Design (Anthropic, 2026) designs by conversation, inline comments, direct edits and sliders that Claude makes for the values worth tuning; it builds a design system from a codebase or from design files and keeps designs to it; it exports to HTML, PDF and slides and hands a bundle to Claude Code. What a view spec takes from it:

| Claude Design | View specs |
|---|---|
| A design system that every design follows | A `Design` spec of tokens (colors, palette, type, spacing, line and point sizes, grid). A view names one with `design:`; a design can `use:` others (8 deep); `style.<token>` overrides one token for one view. |
| Design systems made from code or design files | `css.from: file:PATH` and `css.<token>: "--property"` take tokens from the CSS custom properties of an exported design system (`var(--x)` is followed). |
| Sliders for the values worth tuning | `knob.<name>` declares a slider bound to any numeric key (an axis bound, a width, `style.line.width`). Moving it redraws; "Write the sliders into the spec" puts the values in the spec's text. |
| Direct edits with a live canvas | The page's spec editor previews unsaved text (`POST api/view`) and saves through WebDAV like any edit, so every version of a view is a commit. |
| Conversation | An agent edits the View file through `ikam mcp` like any file today; E562 adds a tool that draws it, so the agent sees what it changed. |
| Export | SVG and Vega-Lite now; the page itself is the HTML. |

Every token is checked before it is drawn: colors are a hex, a name or a color function; a font list holds only plain characters; all text is escaped.

### Output (the dataflow)

```yaml
apiVersion: ikam/v1
kind: Output
metadata:
  name: run-7
spec:
  log: corpus:out/run-7/log         # JSON-lines segments, read in name order
  dataflow: stream                  # stream (default) | batch
  projection:
    by_phase: {as: group, by: phase, sum: [energy], mean: [temp]}
    current:  {as: latest, by: sensor, fields: [sensor, step, temp]}
    trace:    {as: series, fields: [step, temp], where: {sensor: s1}}
```

How it maps onto the dataflow model the owner named (Rama's terms in brackets):

- **Streaming.** The log [depot] is append-only: a run, a simulation or a sensor adds a segment, a file in the log's folder. A projection [PState] is a fold over the records: `series` keeps them, `latest` keeps the last per key, `group` keeps running counts, sums and means per key. With `dataflow: stream`, each projection's state is kept by the log prefix it covers (the key after segment *i* is the id of the key after *i - 1* and segment *i*'s content id), so a read after one new segment finds the state before it and folds that segment alone; old segments are not read again.
- **Batch.** `dataflow: batch` folds the whole log on every read. A fold over segments one by one is a fold over them as one, in the same order, so stream and batch answer the same table to the bit (tested).
- **Scalable storage.** Segments are files in the store: content-addressed, deduplicated across runs and versions, kept with the rest of the project, replayed by commit. Partitions are E565.
- **Fast storage.** In E560 the states are held in memory (256 at most). Storing them in the store, so a restart or another reader starts from them, and reading one key without the whole state, is E564.

A view reads an output with `as: output` and `projection: NAME` (`log` for the records themselves).

### Where it runs

- `ikam live --view-specs`: a View file's page shows a "draw" link; `GET view?path=P` is the drawing, a slider per replay frame and knob, a line per output's dataflow ("stream, folded 1 of 201 log segments") and the editor; `&as=svg`, `&as=vega-lite` and `&as=spec` give the drawing, the Vega-Lite form and the spec with slider values written in; `&frame=N` and `&set.KEY=V` pick a frame and set keys. `POST api/view` (with `X-Ikam`) draws a posted spec without saving it.
- `ikam host`: `view-specs NAME` turns it on for one project.
- Off, every view route answers 404 and names the flag.

## Shapes and playback (E890, E891): built

A simulation's state is often a shape that doubles back in x (a rod's centerline traced by arc length), read only at true scale, and a run is read as motion.

```yaml
spec:
  mark: line
  x: {field: x}
  y: {field: y}
  order: {field: s}        # join the points in this field's order, not left to right
  aspect: equal            # one unit across is as long as one unit up
  replay: {field: stage, mode: at}
```

- `order.field` (and `layer.*.order.field`) sets the join order of lines and areas and turns off their x sort; Vega-Lite gets the same `order` encoding.
- `aspect: equal` (default `free`) gives both axes the larger units per pixel, widened about their centres.
- The view page's replay slider has a Play button that steps through the frames.
- `scripts/explorer-demo.sh` takes `PROJECTS="NAME=DIR ..."`: folders of your own (data and view specs written elsewhere), committed again every run and served with views on, beside the demos (E891).

## Planned

| Id | What | Measure |
|---|---|---|
| E561 | Graph and history pages: a stored graph's nodes and edges, and a file's versions with what changed, drawn from the store as SVG (no layout library), linked from the file page. | Draw time and bytes against graph size; whether a 1,000-node graph stays readable (layered layout, collapsed groups). |
| E562 | The same views inside Claude: an MCP tool that draws a View (SVG and Vega-Lite) and one that sets keys, and an MCP App (an MCP UI resource) serving the view page, so a chat shows the chart and its sliders. | Tool round trip; that a chat edit, a preview and a save are three steps. |
| E563 | Spreadsheet view and edit: a View with `mark: sheet` shows a table as cells that can be edited, written back as the CSV or TSV it came from (a commit per save); formulas follow the workbook plan of E510. | Edit to commit time; that a round trip leaves the file byte-for-byte when nothing changed. |
| E564 | The dataflow, continued: an append route (`POST api/append?output=P`, and an MCP tool) that writes a segment; projection states stored as fragments keyed by the prefix chain, so a restart folds nothing old; point reads of one key from a stored state; compaction of small segments. | Append to visible time; read time after a restart; store bytes of states against the log's. |
| E565 | Partitions: `partition: {by: FIELD, count: N}` splits segments and states by a hash of the key, folded in parallel and merged on read. | Fold time against partitions and threads; that the merged table equals the unpartitioned one. |

## Not decided

- Whether a View may read a source at a commit (`file:PATH@REV`) beside `replay.over: versions`.
- Whether the append route writes one segment per call or batches calls into one segment per commit.
