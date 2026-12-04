# E616 to E619 graph editor demo

Graphs of several kinds for trying the studio's graph editor
(`ikam live --studio`). Every name and number in them is made up.

- `demo/studio.yaml`: the project's own studio spec (E619). It adds a kind
  of graph, `flow` (steps reading data, inputs in order), and a lens for
  its steps, to the studio's defaults, with no code.
- `demo/nets/orders.net`: a small order-handling net, read by
  `build_demo.py` to make the net graph.
- `build_demo.py`: makes four graphs through the editor's own batch call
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
`render/q3.graph`) in a
browser. Tab or Ctrl+K lists every command; the side panel lists the keys.

## Timings

The server's calls on graphs of 2,000, 20,000 and 200,000 nodes, through
its own handler:

```sh
cargo test --release --bin ikam bench_editor -- --ignored --nocapture
```

The results are in `docs/experiments/log.md` under E616.
