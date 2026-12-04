# Graph editor for every artifact and fragment (E616 to E623)

Status: E616 to E623 built on exp/616-graph-editor, off by default (the studio's graph view: `ikam live --studio`, or `studio NAME` in an `ikam host` config; running a graph as one computation also needs `studio.flow.on`). The rest of this plan is not built.

## Why

E615 gave a project one editor for its pages. Its graph view drew a whole graph at once, which works at the demo's 23 nodes and not at E569's 2,009 or a corpus of 200,000. The owner asked:

- "Keep working on ikam interface building toolset (based on the initial work for visual editing). The goal is to basically make the best most useful most efficient graph editor and decide what changes for artifact creation/rendering for all types of artifacts and fragments internal to the knowledge model"
- "But it's for more than just visuals remember that"
- Earlier: "I want to see it work as well as Claude design", and "it's an artifact editor or knowledge editor or fragment editor or graph editor or whatever you want to call it"

So the editor is for every kind of thing the store keeps as a graph or a fragment: text, tables, code, specs, nets, computation graphs, embedders, logs, semantic definitions, claims, as well as pages.

## What makes a graph editor good

From a survey of node editors (Houdini, Blender, Unreal, TouchDesigner, ComfyUI, Node-RED, Grasshopper), canvas tools (tldraw, Figma, Excalidraw, React Flow, yEd), knowledge-graph tools (Neo4j Bloom, Kumu, Gephi, Obsidian, Tana) and the research on layout and measuring editors. The full note, with sources, is kept outside the repo; the ten mechanisms it found most worth taking, and where they stand here:

| Mechanism | Who does it | Here |
|---|---|---|
| Add from a dragged wire: let go on the canvas, pick, and the new node is wired | Blender, Unreal, Node-RED | built |
| One searchable list of every command, by keyboard | Houdini Tab, TouchDesigner, Node-RED, Bloom | built (Tab, Ctrl+K) |
| Collapse a selection into a subgraph, with breadcrumbs | Blender, ComfyUI, Node-RED, Unreal | breadcrumbs built; collapse is a choice below |
| Search first, then grow the view from what was found | van Ham and Perer, Bloom, Kumu, Obsidian | built (find, open a group, readers) |
| Draw only what is on screen, with less detail when far | tldraw, Pad++, yFiles | built at the server: a view is grouped and capped |
| Pick the renderer by graph size | Cytoscape WebGL, sigma.js, cosmos.gl | not needed yet: a view holds at most `items` boxes |
| Stable layered layout that moves little on an edit | ELK, yFiles "from sketch" | built: columns by depth, bands, positions kept |
| Badges for state on each node | Houdini, TouchDesigner, Node-RED | built for changed, added and dangling |
| Cheap structural edits: drop on a wire, delete and reconnect, slice | Houdini, Blender, Node-RED, ComfyUI | built (on a wire, remove and reconnect) |
| Merge per property, with fractional order keys | Figma, Excalidraw | a choice below |

Two findings set the targets. Edge crossings are the aesthetic that matters most for reading a graph (Purchase 1997), and keeping a layout stable across edits speeds finding your place again (Archambault and Purchase 2012). Most studies test graphs of 100 nodes or fewer, and about 200 nodes is where detailed tasks stop working (Yoghourdjian et al. 2018). So the editor never shows more than a few hundred boxes at once: a big graph is shown as groups, opened on request.

## One model for every type

Every artifact and fragment in the store is either a graph (a `put_graph` tree of labelled nodes with labelled edges) or a fragment that is a node of one. The editor needs three things to work on any of them, and all three are YAML (E619), read from `studio/studio.yaml` in the binary with a project's own `studio.yaml` over it:

1. **A kind of graph** says how to recognise it (a head node, label prefixes for roles, whether every label must have a role), how to group its labels (`split`), what an edit must keep true (`check`), what happens after a write (`write`: `render` draws a chain's pages again, `graph` only commits), how input order is kept (`order`), and where the arrows come from (`links`: the stored edges, or the arcs of the net the graph holds).
2. **A lens** says how a fragment is shown and edited: by its file extension, its role, its graph's kind, its first bytes, or whether it is binary. Views and editors: text, code, grid, markup, spec, net, json, image, hex.
3. **One write path.** Every edit, from a person or a tool, is a batch of operations (`set`, `remove`, `rename`, `connect`, `disconnect`, `put`, `delete`) against the version the editor last saw. If a node it touches was changed since by someone else, the batch is refused with 409 and the node's name; edits to other nodes go through. The kind's check runs before anything is committed, so a net that no longer reads as a net, or a chain that no longer draws, is refused with the reason, and nothing changes. Each batch answers with the operations that undo it.

Nothing about a type is in the code except the checks and the viewers they name. A project adds a kind (the demo adds `flow`) or a lens, or drops one with `off: true`, without a build.

## One graph, many types (E620 to E623)

The owner, on the first version of this plan:

- "What do you mean “graph kinds”?"
- "Graphs are mixed-type, though"
- "And everything should have some type of semantic link, even if it’s not explicitly called that in the graph. Semantics is like a general term. A mixed-type graph should be able to be packed efficiently and made into an efficient computational graph in the monadic sense"
- "Semantics is essentially the compression mechanism. Most compression algorithms seem to have one fixed way of breaking things down, but we should have the option to do many and ad-hoc including re-evaluating or inventing new ones"

In E616 to E619 a "kind" described a whole graph: a graph was a net, or a chain, or plain. That was the wrong unit. A graph holds many types at once, so a kind now describes a **part** of a graph, and everything else follows from that.

1. **Parts (E620).** A part is a label folder whose labels fit a kind: `orders/` holding `net`, `p/…` and `t/…` is a net, `report/` holding `op/…` and `out/…` is a chain, `claims/` holding `c/…` is semantic links. Kinds are tried by rank, a folder is taken whole, and parts are never nested; nodes in no part read as the fallback kind. An edit runs the check of every part it touches (a net must still read as a net, a chain must still draw), and a chain that reads a node outside its part reads it as `src/^LABEL`. A graph that is one part behaves as before.
2. **A meaning on every node and edge (E621).** Nothing is left without a semantic link, whether or not the graph names one. Every node is `part_of` its part. Each edge's relation comes from its part's kind (a chain's `in/000` is `reads`, a net's order edges are `then` and `has`, and its arcs read as `consumes` and `produced_by` between a place and a transition), and an edge whose label the part's kind does not own is a free link that keeps its own name. `studio.semantics` in YAML sorts relations into two groups that the computation uses: `bind` (`reads`, `consumes`, `produced_by`: the target is an input) and `watch` (`evidence`, `depends`, `stated_in`, `describes`: the source goes stale when the target changes). The editor shows each node's meanings in a "Means" section, and each edge as its label and relation.
3. **Many ways to break a graph down (E622).** A decomposition is a list of rules in YAML (`studio.decompose`), each cutting the groups the ones before made: `whole`, `node`, `part`, `type`, `ext`, `folder[:N]`, `component[:REL|REL]` (nodes joined by those relations), or `store` (as the store keeps a graph today), with `max` bytes a group, `cut: ir` (fragments split into line templates and cells first) and a zstd `level`. Any number sit side by side; each is scored on packed bytes, bytes repacked for one edit, and bytes unpacked to read one part; `choose` picks one by name or `auto` takes the best by `weights`. A new way of breaking things down is a new YAML entry, and every one is checked to unpack to the graph byte for byte. The editor's "Compare ways to pack this graph" shows the scores.
4. **The graph as one computation (E623).** A mixed graph lowers to steps, one per part: a chain is drawn, a net fires its pure transitions until none is enabled, anything else is a value. A `bind` link to another part's node makes that part an input and passes its value along: a chain that reads a net's place reads its tokens as a table (`token,count`), both when the graph runs and when the chain is checked on a write. Steps run in dependency order; a failure stops only the steps that depend on it. What a step does to the world is returned as data, not done: `fired`, `waits` (a transition that needs a command, an agent or a person), `drew`, `stale` (a `watch` link whose target changed), `failed`, `skipped`. Each step is keyed by its nodes and inputs, so a run after an edit keeps every step whose part and inputs are unchanged and redraws a chain from its last drawing. This is the monadic sense: composable steps with their effects carried through as values. `studio.flow` (`on`, `fires`, `memo`) sets it; off, the plan is shown and not run. The editor's "Run the graph as one computation" shows the steps, what values came to, and the effects.

Measured on a made-up mixed graph of 18,000 nodes (100 nets, 2,000 tables, 100 chains each reading a table and a net's place, 10,000 claims, 5,000 notes; about 996 KB as they are), release build, 4-core cloud container:

| decomposition | groups | packed | repacked for one edit | unpacked to read one part |
|---|---|---|---|---|
| `store` (as the store keeps it today) | 17,241 | 1,431 KB | 4.0 KB | 11.8 KB |
| `parts` (each part alone: the single-type baseline) | 203 | 108 KB | 26.0 KB | 0.5 KB |
| `types` (one group a type of fragment) | 8 | 70 KB | 26.2 KB | 6.3 KB |
| `types_ir` | 8 | 68 KB | 24.6 KB | 7.1 KB |
| `types_64k` (64 KB at most a group) | 21 | 192 KB | 11.3 KB | 6.9 KB |
| `parts_types` | 503 | 131 KB | 26.0 KB | 0.6 KB |
| `linked` (nodes joined by links) | 2,100 | 505 KB | 0.3 KB | 5.6 KB |
| `whole` | 1 | 65 KB | 65 KB | 65 KB |

No one decomposition wins on all three: `whole` and `types` pack smallest, `linked` repacks least on an edit, `parts` reads one part cheapest. That is why the choice is a setting and the scores are shown.

As one computation, the same graph lowered in 12 to 18 ms to 203 steps and 15,000 watches; the first run took 0.5 to 0.6 s. After one edit to one table, running every part again on its own (the single-type baseline) took 26 to 33 ms and marked nothing stale; the flow took 6 to 9 ms, ran 2 of the 203 steps, kept 201, and marked the 55 claims and notes that rest on what changed as stale.

## Decisions by type

"Arrows" is what the diagram draws. "Edit" is what a person can change in place. "Built" means in E616 to E619; everything else in this table is the plan.

| Type | Stored as | Kind, arrows | Check before a write | Lens, edit | Status |
|---|---|---|---|---|---|
| Plain graph | `put_graph` | `graph`, stored edges | none | by fragment | built |
| Render chain (E566) | graph: `src/`, `op/`, `wasm/`, `join/`, `out/` | `chain`, stored edges, inputs ordered `in/{i:03}` | the chain still draws | `op/` code, `out/` text, `wasm/` hex; sources by extension | built; writes draw again |
| Decomposed page (E567, E569) | runs and slots inside a chain | `chain` | the chain still draws | markup, with the page's own canvas in E615 | built |
| Net as fragments (E446) | `p/NAME`, `t/NAME` place and transition lines under a head `net` | `net`, drawn by its arcs: transition to input place, output place to transition, weights on the arrow | still reads as a net | `net` text per line | built; a wire drawn adds an arc, removing an arrow takes it away |
| Net as a graph (`put_net`) | `place/`, `transition/`, arcs in each transition's content and as `in`/`out` edges | `net_graph`, by its arcs | still reads as a net | the node's content as text | built: drawn by its arcs and checked; drawing a wire to add an arc is not built for this layout and says so |
| Net in one blob, or a `.net` file | `put_net_inline`, `put_net_fragment_file` | a file | parses as a net | `net` text | built as a lens |
| Specs: View, Design, Output, Build, Load (E510 to E565) | YAML files | files; a spec that names files gets arrows to them | parses as its kind | `spec`: shows `apiVersion` and `kind`, flags a missing one | lens built; a per-kind parse check and arrows to named files planned |
| Tables, JSON, code, text, markup, pictures | files and fragments | files | none, or JSON parses | grid (cells edited in place), json, code, text, markup, image | built; the image lens shows the first bytes, not the picture (planned) |
| Semantic definitions (E419) | graph: `f/` fragments, `d/` datasets, `c/` columns, `names` edges | `semantic_links`, stored edges | none yet | YAML spans as code | built (view and edit); a check that `_order` still lists every span planned |
| Embedder (E464) | graph of stages `00 tokenize`, `01 lookup`, ... each reading the one before | planned kind `embedder`, stored edges in order | the stages still chain (each one's output fits the next one's input) | stage parameters as text | planned; needs a label pattern as well as prefixes in the kind |
| Op graph (E430, the math engine) | graph object of tensor ops, inputs in order | planned kind `ops`, stored edges | the graph still evaluates (shapes fit) | op parameters as code | planned; a gradient or HVP graph made from it is derived, so read only |
| Graph computation results (E450, E452) | a graph per result, one node per key | `graph`, read only | not editable | values as text | planned: an edit is refused with "edit the inputs", and the panel names them |
| Lowered kernel (E468) | not stored: built from an op graph when it runs | a diagram made on request, read only | not editable | read only | planned |
| Database log and views (E118) | graph with zero-padded sequence labels; `ids` and `kv` view graphs | planned kind `log`, drawn as a list newest first | append only: a write may add at the end and change nothing earlier | events as JSON | planned; the views are read only |
| Claims (`claims.rs`) | their own object, `subject predicate object` with a measured weight | arrows over the fragments they relate, from a planned `links: claims` | the weight is measured, never typed | the claim's text; weight read only | planned |
| Search indexes, sketches, packs | ordinary content under `meta/` | not a graph | not editable | hex, with what it is | built as `binary`; nothing to edit by design |

What changes for creation and rendering, beyond how things look:

- **One way to create anything.** A new artifact of any type is a batch against an empty graph (`create: true`), with the kind's check run before the first commit. The demo builds four kinds this way (`experiments/graph-editor/build_demo.py`). Tools and people use the same call, so an agent's edit and a person's edit are checked alike and undo alike.
- **Checks belong to kinds, not to the editor.** Today a kind can say `draw`, `net`, `net_graph` or `none`. The plan adds `spec` (parses as its spec kind), `lowers` (a Build spec still lowers to an OpGraph), `stages` (an embedder still chains), `append` (a log only grows at the end) and `order` (semantic `_order` still lists every span). Each is a few lines that call code the kernel already has.
- **Derived things are read only, and say where to edit.** A compute result, a lowered OpGraph, a search index or a database view is shown, never changed in place: its panel names the spec or the inputs it was made from. This keeps one source of truth, which the owner asked for: "information editing is efficient/consistent".
- **Rendering stays a kind's `write`.** `render` draws a chain's pages again after each write (about 3.5 ms on E615's demo). The same field can name other follow-ups later: rebuild a view, re-run a compute step through its lineage (E429), re-embed changed fragments. Each would be an option, off unless a kind names it.
- **Arrows can come from meaning, not storage.** `links` already lets a net be drawn by its arcs instead of the edges that only keep its order. The same switch, with new values, draws claims over fragments and a spec's arrows to the files it names.

## What is built (E616 to E623)

- **E616, the server.** `/api/studio/view` returns a graph grouped by label (`split`), each group cut into at most `fan` boxes, the whole capped at `items` boxes and `edges` edges, with groups opened on request (`open`) or closed (`shut`). `node` returns one fragment with its lens and its readers. `find` searches labels and text. `changes` lists what changed since a version. `batch` writes, as above. The index of a graph is cached and, after an edit, patched from a pruned diff of the two versions rather than rebuilt.
- **E617, pruned diffs.** The diff skips the chunks two versions share, so a view after an edit costs about the same as before it.
- **E618, the client** (`studio/graph.js`, `studio/graph.css`, built into the binary, no outside loads). Boxes in columns by depth, wrapping into bands so a long chain reads in lines; groups shown as stacks with a count; a small graph opens fully by itself and any group closes again from a chip; the minimap appears only when the graph is bigger than the screen; on a dense graph only the chosen box's edges are drawn strongly; a side panel with the fragment in its lens, its readers, its edges, and the groups it is in. Editing: add (N, double-click, or let go of a wire on the canvas), connect by dragging from a box's port, put a node on a wire, remove (with or without the edges that read it), remove and reconnect its readers, rename, copy and paste, move, reorder inputs, undo and redo, and every command in one list (Tab, Ctrl+K).
- **E619, kinds and lenses as YAML.** As above, with `open_below`, `rows`, `wrap` and `readable` for the layout and `links` for where arrows come from.
- **E620 to E623, one graph of many types.** As in the section above. The demo adds `mixed/q3.graph`: the orders net, a table, a chain summing the table and the net's `paid` place, specs, claims and a note, run in the editor (`experiments/graph-editor`).

Measured, release build, 4-core cloud container, through the server's own handler (no network):

| call | 2,000 nodes | 20,000 | 200,000 |
|---|---|---|---|
| view, first (index built) | 5.0 ms | 30 ms | 372 ms |
| view, index held | 0.27 ms | 1.9 ms | 36 ms |
| one fragment | 0.04 ms | 0.04 ms | 0.05 ms |
| find | 0.16 ms | 0.95 ms | 14 ms |
| batch of two edits | 5.4 ms | 8.5 ms | 6.0 ms |
| view after the batch (index patched) | 0.54 ms | 2.2 ms | 44 ms (339 ms when rebuilt) |
| E615's whole graph, for comparison | 10.5 ms, 317 KB | 127 ms, 3.2 MB | 1,339 ms, 32 MB |

In the browser, on the demo's 20,000-node corpus over loopback, a view answered in about 8 to 17 ms and a fragment in 1 to 5 ms; a batch of 10,000 operations (the import) took about 4 s.

## Choices that are the owner's

1. **Where box positions live.** Now they are kept in the viewer's browser. Kept in the project instead, everyone sees the same picture, and a moved box is a commit.
2. **Decompose every type by default.** Decomposed, every artifact is editable in pieces and shares its pieces with other artifacts. It costs space: E569's 24 pages added 1.21 times their own bytes to the store when decomposed (a content and a graph node per line of words), and in return one edit wrote about 6 KB and redrew in 40 ms.
3. **Where kinds and lenses are declared.** Now in a Build spec under `studio.*` keys. A spec kind of its own (`kind: Studio`) would make them easier to find and check.
4. **Several people editing one graph at once.** Now a write that touches a node someone else changed since is refused, and the editor offers to reload. Live merging would follow Figma: last write wins per field, order kept by fractional keys.
5. **Order keys.** Inputs are ordered by numbered labels (`in/000`, `in/001`), so inserting one renumbers the rest. Fractional keys (as Figma uses) insert without touching neighbours, at the cost of longer labels.
6. **Collapse a selection into a subgraph.** A node that points at another graph, with the edges crossing the cut as its inputs and outputs. It changes the stored shape of a graph, so it waits on the owner.
7. **Checks for kinds that have none** (semantic definitions, plain graphs), and whether a missing check should block writes or only warn.
8. **Editing inside nested graphs.** Opening a graph inside a graph is read only now.
9. **Bundled edges for dense graphs.** A citation-style graph still tangles when opened wide; bundling edges that run together would calm it, at some cost in drawing time.
10. **How a part is marked.** Now a part is a label folder that fits a kind. The other way is an explicit pin (a node that says "this folder is a net"), which costs a node and is never guessed wrong. Parts are never nested now; a net inside a chain's folder would need nesting.
11. **How a part reads outside itself.** A chain names an outside node as `src/^LABEL`. Edges whose label a part's kind does not own are kept as free links with their own name; the other way is to refuse them.
12. **Which decomposition to use, and whether to store graphs by it.** The store keeps a graph as `store` does, which for many small fragments is larger than the fragments themselves (1.43 MB for 996 KB above). Storing by a chosen decomposition (for example `types` for size, `linked` for edits) would change the store's format, so it waits on the owner.
13. **How a net runs inside a graph.** Now only pure, uncoloured transitions fire, the first enabled by name each time, up to `fires`; a place is read by a chain as a table of tokens. Other schedulers (random, by priority) and reading colours are options not built.
14. **Turning the computation on.** `studio.flow.on` is off by default; the demo turns it on in its own YAML.

## Next

- The planned kinds and checks above, one experiment each: `embedder`, `log`, claims as `links`, spec parse checks, read-only derived results.
- Draw a mixed graph's parts as regions on the board, so a net and a chain in one graph are seen as two things.
- Run a `cmd` or `agent` transition that waits, on the owner's yes, as a further effect.
- Score decompositions on real stores, not only made-up graphs, and add ones invented from what the scores show.
- The image lens showing the picture.
- `project` reads every graph's nodes to list them; it should read only the heads.
- Measured editing tasks, scored with the keystroke-level model (insert, rewire, group, find), not only timings.
- The owner's review of the walkthrough, which is the measure that counts.
