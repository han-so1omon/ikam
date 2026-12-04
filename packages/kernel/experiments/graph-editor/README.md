# E616 to E623 graph editor demo

Graphs of several kinds for trying the studio's graph editor
(`ikam live --studio`). Every name and number in them is made up.

- `demo/studio.yaml`: the project's own studio spec (E619). It adds a kind
  of graph, `flow` (steps reading data, inputs in order), and a lens for
  its steps, to the studio's defaults, with no code, and turns on running
  a graph as one computation (`flow: on: true`, E623).
- `demo/nets/orders.net`: a small order-handling net, read by
  `build_demo.py` to make the net graph.
- `build_demo.py`: makes five graphs through the editor's own batch call
  (`POST /api/studio/batch`), the same call the editor uses:
  - `knowledge/links.graph`: fragments (a table, text, a page, a spec, JSON,
    a picture's bytes), the documents they make up and the claims they
    support (the `semantic_links` kind).
  - `flows/intake.graph`: the `flow` kind above.
  - `nets/orders.graph`: a net kept as fragments, one place or transition
    line each (the `net` kind). It is drawn by its arcs, and every edit
    must leave it reading as a net.
  - `corpus/big.graph`: paragraphs in volumes of 1,000, each reading the
    one before and citing an earlier one (20,000 if not told otherwise).
  - `mixed/q3.graph` (E620 to E623): one graph of many types. The orders
    net under `orders/`, a table under `data/`, a render chain under
    `report/` that sums the table's Q3 column and the tokens in the net's
    `paid` place, specs, claims resting on the table and on the chain's
    outputs, and a note reading one output. Each folder is a part of its
    own kind. In the editor, Tab lists "Run the graph as one computation"
    (the steps, what values came to, the effects) and "Compare ways to
    pack this graph" (the decompositions side by side).

## Run it

From `packages/kernel`, with a release build (`cargo build --release --bin ikam`):

```sh
D=$(mktemp -d)
cp -r experiments/studio/demo/. experiments/graph-editor/demo/. "$D"/
S=$(mktemp -d)/store
target/release/ikam --store "$S" ingest "$D" -m "Graph editor demo"
target/release/ikam --store "$S" live --render-tools --studio 8820 &
python3 -I experiments/graph-editor/build_demo.py 8820 20000
# the render chain from the E615 demo, as a fifth graph
curl -s -X POST -H 'X-Ikam: 1' -H 'Content-Type: application/json' \
  -d '{"spec":"render/q3.yaml","graph":"render/q3.graph"}' \
  http://127.0.0.1:8820/api/tool/render
```

Then open `http://127.0.0.1:8820/studio?open=corpus/big.graph` (or
`knowledge/links.graph`, `flows/intake.graph`, `nets/orders.graph`,
`mixed/q3.graph`, `render/q3.graph`) in a
browser. Tab or Ctrl+K lists every command; the side panel lists the keys.

## Timings

The server's calls on graphs of 2,000, 20,000 and 200,000 nodes, through
its own handler:

```sh
cargo test --release --bin ikam bench_editor -- --ignored --nocapture
```

The results are in `docs/experiments/log.md` under E616.

Packing and running an 18,000-node mixed graph (100 nets, 2,000 tables,
100 chains, 10,000 claims, 5,000 notes), every decomposition against the
others and the flow against running every part on its own:

```sh
cargo test --release --bin ikam bench_mixed -- --ignored --nocapture
```

The results are in `docs/experiments/log.md` under E622 and E623.
