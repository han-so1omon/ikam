# Build specs: methods and parameters given at run time

The owner, Nov 28: options "should be config options not coded into the
system". "One should be able to say 'build this with these parameters', even
referencing other data files and having that sort into ikam format, rather
than a hardcoded option that can be turned on or off but is in the git
history." The same applies across the repo, and a shared host is the place to
keep specs and the files, corpora, business cases and templates they name.
Nov 29: "Not just benchmarks but general data loaded into ikam", and "Like
'load from here like this' instead of 'here's the hardcoded path of what to
load'. Like a weights file or csv file or sql file or computational graph or
word doc or whatever really." So every load of data into ikam reads a spec,
and a spec names each input as a source: where it is and the loader that
reads it.

This note is the design (E510). `packages/kernel/src/spec.rs` is a small
library prototype of the format, the lock and local resolution (E511).
`docs/research/2026-11-29-xet-and-similar.md` and
`docs/research/2026-11-29-univer-and-similar.md` are the prior art; E512
measures chunk dedup in the style of Xet against ikam on ikam's corpora.
Nothing here changes what ikam builds today: no component reads a spec yet.

## What the review found

`packages/kernel/experiments/build-specs/inventory.tsv` lists 705 compiled-in choices on
main 437aef6 (393) and open PRs 80 to 149 (312; PR 97 not read), one row
each with its file and line, what it chooses, today's default, a sketch of
its spec entry and the experiment that set it. Classes:

| class | rows | what it is | becomes |
| --- | --- | --- | --- |
| PARAM | 245 | a number or flag that changes results | a spec key |
| METHOD | 168 | a choice among implementations | a word naming a variant; later a function artifact |
| DATA | 74 | an input kept in code or read from a path (stop lists, models, rule tables, workloads) | a reference |
| OPS | 93 | where and how a process runs (store dir, ports, users, limits) | run configuration, not a build spec |
| KEEP | 124 | stored formats, gates, identity | stays in code |

What matters most:

1. **Search weights are constants in three places.** `bm25.rs` `K1 = 0.9`,
   `B = 0.4` serve the index, every view and `Bm25Mem` (the live and MCP file
   search, line 909) separately; `with_weights` (E349) only reaches a loaded
   index. The question answerer (`bin/ikam/text.rs`) has its own BM25: k1
   1.2, no length normalisation, a 0.2 path boost and a 57-word stop list.
   E500 measured the cost on OfficeQA (page recall@100 0.108 against 0.147
   at Lucene's 1.2/0.75). The analyzer is a byte in the index header; views
   cannot stem; there is no stop list anywhere in the kernel.
2. **Repo knobs are copied by hand.** `Repo` has about 20 public fields on
   main and PRs 80 to 149 add about 26 more, each set by a hand-written flag
   parser (`run()`, `db_flags`, `live_cmd`, `mcp::RankFlags`,
   `host::Config::parse`). `sibling()` copies only some of them (it drops
   `group_size`, `slow_codec_max`, `db_range_drop`, `prune_diff`, `read_memo`,
   `replace_hints`, `seed_index_max` and the search workload); PR 98's re-plan
   forgot `float_planes`; the repack fingerprint (PR 145) hashes the
   non-default settings, so they cannot be read back. Four global flags
   (`--short-records`, `--read-memo`, `--slow-codec-max`, `--group-size`) are
   silently dropped by `db serve`, `host`, `live`, `mcp`, `write`, `search`
   and `ask`, which open a fresh `Repo`.
3. **`--live` is a bundle of eight settings fixed in code** (packs, plain
   events, no object templates, concurrent reads, edit index, kept search,
   `defer_kv` 20000, `seed_index_max` 250000). PRs 83, 84 and 102 each note
   their option is "not part of `--live`"; `options.md` already proposes
   heavy, balanced and archive profiles. A profile is a stored spec.
4. **The self-loop tunes constants by source diffs.** PR 80's `catalog.tsv`
   tries 16 compiled-in constants (`MEASURE_LEVEL`, `GROUP_SIZE`,
   `GAP_DIFF`...) as one-line patches on branches, about 130 s of build per
   candidate; `pilot-runs/drive.py` (E322) string-patches 20 tunables and is
   already broken (`MIN_MATCH` became `= SEED`). With keys, a candidate is a
   spec and no build.
5. **Settings that change stored bytes are not stored with them.** HNSW's
   `ef_build` is hard-coded on load (100) because the build value is not
   kept; graph chunk bounds change a graph's root and E453 finds them again by
   recomputing under each candidate; the search chunk index's `MIN_CHUNK` and
   `SEAM_CTX`, PR 148's table layout and PR 132's PageRank damping (not in the
   function text) are the same case.
6. **Specs already exist, each in its own format.** E464's embedder spec
   (PR 138: a graph of nodes with sorted `key=value` text and files pinned by
   BLAKE3) is the closest to this design; PR 122's sampler
   (`ikam-sample/1 seed= fanout= ...`), PR 132's graph compute text, PR 125's
   train rules, PR 80's `loop.json`, the net text format, `--views FILE` and
   the host config file are others. One format and one lock replace their
   ad-hoc parsing over time; each keeps working meanwhile.
7. **Some switches should not become keys.** Where on and off give the same
   roots or bits (`net_fast_read`, `net_delta_write`, the six `UpdateOptions`,
   `solve::Options.fused`, PR 99's `tensor_cuts` with no measured gain), the
   decision is to make one the default and delete the other, as PR 135 did.
   A key is for a choice someone will want both ways.

## The format

A spec is a YAML file (YAML 1.2), stored in ikam like any other file: on a
branch, in a share, under `specs/` or `templates/`, versioned, merged and
fragmented the same way. The owner, Nov 29: "Spec files could be a
standard ... which could be stored in ikam format as well, since ikam is a
filesystem", and then "Yaml". Asked "Kind of in kubernetes style ?" and
whether specs should take Kubernetes' layout, the owner said "If it's
helpful" (E515). It is: a spec is laid out the way Kubernetes lays out a
resource, four keys at the top.

```yaml
# search for OfficeQA: Lucene's weights, a stop list next to this file
apiVersion: ikam/v1
kind: Build
metadata:
  name: officeqa-search
  labels:
    corpus: officeqa
spec:
  use: template:templates/search.yaml@main
  search:
    bm25:
      k1: 1.2
      b: 0.75
    terms.stem: porter
    query.drop: file:local:officeqa-stop.txt
    corpora: [corpus:officeqa/pages@main]
```

- **`apiVersion`** is the format. This reader reads `ikam/v1` and refuses
  any other, naming the one it reads. A later format is `ikam/v2`; a
  reader of v2 keeps reading v1, so specs already stored on a host still
  read after the format changes (Kubernetes' API versions, which convert
  older objects on read).
- **`kind`** says what the spec is for, and locking holds each kind to it
  (tested):
  - `Build`: a build's parameters, with inputs named as references. It
    has no sources.
  - `Load`: what to load and how, with at least one source (Sources,
    below).
  - `Template`: a spec to start from, with `~` holes. It is used, never
    locked; `use: template:` must name one.
  - `Case`: the spec at a case tree's root, `case.yaml`. It may set
    parameters and name sources; `use: case:` must find one.
  - `Lock`: what locking writes (The lock, below).
- **`metadata`** is a `name` (Kubernetes' rule: lowercase letters, digits,
  `-` and `.`), `labels` to find specs by (`corpus: officeqa`, `tier: "2"`)
  and free-text `annotations`. It is not part of a build's identity: two
  specs that differ only in metadata lock to the same id (tested). It is
  kept beside the lock (below), so a host can list specs by name and label.
- **`spec`** is the body: `use` and the keys. Missing, empty or `{}` is an
  empty body.

Any other top-level key is refused, naming the four. Under `spec`, nested
keys and dotted keys name the same key, so the body above is the same as
`search.bm25.k1: 1.2`, `search.bm25.b: 0.75` and so on, one dotted key a
line (tested). One key a line diffs and merges by line on a share (E417's
line merge); nested is easier to read by hand. Either locks to the same
text.

- **Keys** are dotted lowercase names, `component.part.knob`, written
  nested, dotted or mixed. Every component declares its keys in code
  (`spec::Key`: name, type, default, doc, the experiment that measured it).
  Unknown keys and wrong types are refused, naming the key; a key given
  twice, however it is written, is refused with its line (tested).
- **Values:** a number, `true`/`false`, a word (a method's variant), text
  (quoted, or plain text that is none of the others), a list `[a, b]`, a
  reference, `none`, or `~` (a hole; `null` or nothing is the same).
- **References** are `<kind>:<locator>`. Kinds: `file`, `corpus` (a tree),
  `case` (a tree with `case.yaml` at its root: data plus the spec that
  builds it), `template` (a spec to start from). Locators:
  - `id:<hex>`: a content id, for fixed inputs such as model weights;
  - `path@rev`: a path in this store at a ref or commit (default `main`);
  - `local:path`: a file or folder next to the spec, ingested when the spec
    is locked; allowed only in a spec read from disk, so a spec that arrives
    in a share or from a store cannot make its reader ingest the reader's own
    files;
  - `share:<alias>/<share>/<path>`: a path inside a share on a host. The
    alias maps to a host in local run configuration, so specs carry no host
    names.
  - `url:https://...#id=<hex>`: a download pinned by the content id it
    must have (Sources, below).
- **`use`** takes a reference or a list of them: bases apply in order,
  later values replace earlier ones and the spec's own entries come last. A
  template is a spec with `~` holes; a lock fails until every hole is
  filled, naming the keys. A `use` base applies only its `spec` body; its
  metadata stays its own.
- **Defaults are today's behaviour.** An empty spec builds what the code
  builds now, byte for byte; that is each key's test.
- **Only plain YAML.** One document with a mapping at the top, no anchors
  or aliases (`&a`, `*a`), no tags (`!!str`), nesting at most 64 deep. A
  spec then reads the same in any YAML reader, no part of it stands for
  another, and a small file cannot expand into a large one through aliases
  (tested).
- **No type surprises.** Plain values follow YAML 1.2's core schema, so
  `no`, `yes`, `on` and `off` are words, not booleans as in YAML 1.1. Each
  key checks its value against its type: a bool key takes only `true` or
  `false`, and a text key refuses a number or a bool, so `version: 1.10`
  is an error that says to quote it rather than a silent 1.1. A quoted word
  or reference is read as one where the key takes one, so plain and quoted
  spellings of the same value lock the same (tested).
- **Comments and layout are not identity.** Comments, key order, nesting
  and quoting stay in the authored file and are dropped by the lock.

The reader is yaml-rust2 (pure Rust, MIT or Apache-2.0, YAML 1.2), its
event parser only and without its encoding feature, which adds two crates
to the kernel (yaml-rust2 and arraydeque). `spec.rs` builds its own small
tree from the parse events, so the subset is enforced while reading rather
than after a full YAML load. Against line text, YAML costs that dependency
and more ways to write one thing; the lock answers the second, since every
way of writing a spec locks to one text. It gains a standard that editors
and other tools read, nesting for groups of keys such as a source, and a
path to schema checks in editors (a JSON Schema generated from the
registry; proposed).

## The lock, identity and versions

Locking resolves a spec into canonical text, itself a spec of kind
`Lock`: the same envelope with no metadata, then under `spec` one sorted
`key: value` line for every registry key, defaults filled, references
replaced by `kind:id:<hex>`, text double-quoted with JSON's escapes, and
any word YAML could read as a bool or a null quoted. The lock stays a
separate resolved file, as Kubernetes keeps an object's spec apart from
what the system resolved, and locking a lock gives the same lock (tested).

```yaml
apiVersion: ikam/v1
kind: Lock
spec:
  search.bm25.b: 0.75
  search.bm25.k1: 1.2
  search.corpora: [corpus:id:4be1...]
  search.depth: 100
  search.query.drop: file:id:9c07...
  search.terms.stem: porter
```

- **The lock's content id is the build's identity.** The same parameters and
  the same input bytes give the same id wherever the inputs were read from:
  a stop list named by `local:`, by a store path or by id locks identically
  (tested). Setting a key to its default is the same build.
- **The lock lists every key.** A code version that adds a key changes every
  lock id, which is honest (the code changed) and keeps a lock readable on
  its own after a default moves. The alternative, only non-default keys, was
  choice 2; the owner chose every key.
- **Origins are kept beside the lock, not in it:** one `key=ref` line per
  reference and `use` line as written, so `ikam spec update` knows where to
  look again (DVC's `rev`/`rev_lock`, Nix's `original`/`locked`).
- **Kind and metadata are kept beside the lock, not in it.** The kind that
  was locked and its metadata are stored next to the lock as `metadata`,
  so renaming or relabelling a spec never changes a build's identity.
- **Stored with its inputs.** `Lock::commit` stores a tree `{lock, metadata,
  origins, inputs/<key>}` and commits it on `specs/<name>`, so gc keeps the inputs
  while the ref lives, and the ref's history is the spec's history.
  Committing the same lock again changes nothing.
- **Derivations take the lock id as an argument.** A build recorded in the
  ledger (func, args) memoizes on the lock id, the way Bazel keys an action
  on its command, input tree and salt. A key that changes stored bytes is
  also written into the stored object's own header (or its lock id beside
  it), and readers take it from there, never from the current spec; that is
  the fix for finding 5.
- **Keys say when they act.** E501 keys a search view by the fields that
  change how rows become terms, so a spec that only changes scoring or the
  query reuses the plain view. In general each key declares its stage
  (stored, built or queried), and a derivation is keyed by the lock
  restricted to the stages it reads, so changing a query weight never
  rebuilds an index. (Proposed; not in the prototype.)
- **Shared and merged like any content.** A spec is a file, so a share of
  `specs/` or `templates/` carries it; a lock carries only ids, and a
  receiver resolves an id only within what it was granted.

## Sources: load from here like this

Every load or build of data into ikam reads a spec, not only the bench. A
spec names each input as a **source**: `from` (where it is, any reference),
`as` (the loader that reads it) and that loader's own keys, all under
`source.<name>.`, in a spec of kind `Load` (or `Case`):

```yaml
apiVersion: ikam/v1
kind: Load
metadata:
  name: hotel-inputs
spec:
  source:
    weights:
      from: file:url:https://example.com/models/model.safetensors#id=6f1e...
      as: safetensors
      dtype: f32
    invoices:
      from: file:local:invoices.csv
      as: csv
      delimiter: ";"
    ledger:
      from: file:share:lib/cases/hotel/ledger.sql
      as: sql
      dialect: sqlite
    plan: {from: file:local:plan.docx, as: docx}
    assembly: {from: file:nets/assembly.net@main, as: net}
```

- **Loaders are a run-time list, not code paths per type.** A loader
  (`spec::Loader`) is a name, a doc line and its keys. A source's `as` must
  name one, and only that loader's keys may follow; unknown loaders and keys
  are refused, naming them and the loaders known (tested). The built-ins
  wrap readers the kernel already has (below). Later, `as` may name a
  function artifact (`fn:id:<hex>`, WASM by content id, run under the
  existing fuel and memory limits), so a new format is a stored artifact,
  not a release. (Proposed; the prototype takes words.)
- **The lock covers how, not only what.** The lock lists `as` and every
  loader key with defaults filled, and `from` by content id, so the same
  bytes read the same way are the same build wherever they came from, and
  the same bytes read another way are another build (tested). A template
  can say how (`as` and its keys) and leave `from: ~`: a load profile that
  a library shares and a project fills with its own data (tested).
- **A load commit names its lock.** `Lock::load` runs each source's loader,
  commits what they make onto a ref with a `spec: <lock id>` trailer, and
  keeps the lock with its inputs on `specs/<ref>`; `built_with(commit)`
  reads the trailer back (tested). Long-running writers (`live`, `mcp`,
  `db serve` appends, WebDAV `PUT`, host share imports) read their spec when
  they start and stamp every commit with it, so `ikam log` says how any
  stored data was loaded, and a changed spec shows as a new id.
- **A loader's output is a derivation.** It is memoized in the ledger on the
  source's slice of the lock (loader, its keys, the input id), so loading
  the same bytes the same way twice stores nothing new, and a key that
  changes only how data is queried never reloads it (the stage idea above).
- **URLs are pinned.** `url:https://...#id=<hex>` names a download by the
  content id it must have. It resolves once those bytes are stored; the
  fetching resolver (E516, Links and lowering below) downloads, checks the
  bytes against the pin and stores them. The lock always names the bytes
  by id, so an unpinned url is pinned by locking, and the origins keep the
  link (Nix's `original` and `locked`). Only a spec read from disk or given
  on the command line downloads (choice 7).
- **Plain commands become sources.** `ikam ingest DIR` is
  `source.dir.from: corpus:local:DIR` with `as: files` and today's
  snapshot settings as that loader's keys; the flag form stays as an alias
  (choice 4).

Built-in loaders, first cut:

| loader | reads | keys (sketch) | today's code |
| --- | --- | --- | --- |
| `files` | a file or folder as it is | skip rules, rename | `snapshot.rs`, `ikam ingest`, `commit`, `put` |
| `zip` (`docx`, `xlsx`, `pptx`) | an office file as its members | none | `container.rs` (put already stores them this way) |
| `pdf` | pages and their text layer | text layer on or off | `pdftext.rs` |
| `markup` | XML or HTML as tags and words | none | `markup.rs` |
| `csv`, `tsv` | rows of fields | header, delimiter, column types | none yet |
| `jsonl` | records | schema | `ir.rs` (an opt-in compression form) |
| `sql` | a dump, or a database's tables, as rows | dialect, tables | none yet |
| `events` | appended records | stream name | `db serve` appends |
| `safetensors` | tensors by name | dtype, tile shape | `embed.rs` (reads a model folder from a path), PR 148 tables |
| `tokenizer` | a `tokenizer.json` | none | `embed.rs` |
| `net` | a Petri net in net text | none | `net` |
| `graph` | a computation graph | none | PR 132's compute text, PR 138's embedder spec |
| `json`, `yaml` | a document | none | the CLI's `json.rs`; PR 106's YAML |
| `xml` | records in an XML document, such as a wiki dump | record element | `markup.rs` (tags and words) |
| `onnx` | a model graph | none | `semantic/embed.py` |
| `git` | a repository's commits as trees | revisions | the bench's history corpora |
| `generator` | data a deterministic function makes | fn, seed, size | 33 generators in the bench and examples |

### What loads from a fixed place today

`packages/kernel/experiments/build-specs/load-sources.tsv` lists 161 places
on main 437aef6 (84) and in PRs 80 to 149 (77) where code loads data from a
place fixed in code, one row each with its file and line, what it loads, its
format, how it is found and the source entries that replace it. How each is
found: compiled into the code 52, a hard-coded path 37, generated in code
33, a fixed file name inside a folder the caller passes 24, a commit named
by hash 7, an environment variable 3, and 5 others. What stands out:

1. **Model folders are read by fixed names.** `embed.rs` opens
   `model.safetensors`, `config.json` and `tokenizer.json` inside the folder
   it is given and pins only the weights' BLAKE3. PR 138's and PR 148's
   embedders do the same and compile in the tensor names and the query
   prefix; PR 149 downloads WordLlama weights at run time, pinned by
   nothing. As sources each file is its own entry by content id, so the
   tokenizer is pinned as surely as the weights.
2. **Bench corpora are paths and lists in code.** The north corpora
   (`tests/fixtures/cases` with 10 extensions, `fixtures/multiformat`,
   `fixtures/tables`) are walked again, with copied filters, in other
   examples; `tests/fixtures/cases` is walked in 14 places with at least 7
   different filters. The corpus list, the heavy workload table and the
   query seeds are constants, and the history corpora name commits by hash.
3. **Folders carry an unwritten schema.** The real-text folder (`docs.tsv`,
   `queries.tsv`, `doc_whole.f32`, `frags.*`, dimension 256 fixed) is read
   by name in 9 examples and a script; OfficeQA and the enwik datasets are
   found by an environment variable or a fixed relative path. Each becomes
   one typed source whose loader keys carry its columns and dimension.
4. **External data is rarely pinned.** Only the MiniLM model (a Hugging
   Face revision and an ONNX hash) and the BGE weights are. enwik, OfficeQA,
   an outside clone used by a semantic-layer experiment and the real-text
   folder are not; a `url:` source with its `#id=` pin fixes that.
5. **Copies drift.** The night loop's net is compiled in 17 times (9 on
   main, 8 in PRs), and PR 105 cuts it out of a source file with `sed`; the
   score corpus lists appear 3 times and the 20 ask questions twice. One
   stored source replaces every copy.
6. **A trained model lives in git.** PR 120's planner `model.txt` and its
   training records are committed and passed by flag; as sources the model
   is an artifact by id and its records a corpus.
7. **Prompts and word lists are in the binary:** the ask and MCP
   instructions, PR 88's `SKILL.md` through `include_bytes`, the BGE query
   prefix, the junk file names `live` never stores.
8. **Generated data is deterministic.** One `generator` loader with `fn`
   and `seed` keys covers all 33 generated inputs, so a generated corpus is
   named by its generator's content id and seed.

Left out of the list: required arguments with no default, store paths,
ports and users (run configuration), tool and library paths, and test-only
code.

## Links and lowering

The owner, Nov 29: "I think there should be some feature for like 'spec
points to this behavior/feature/corpus with a link and perhaps some other
parameters, and then the process of lowering brings that into ikam format
integrated with the rest of the graph it is configured to sit within'",
then "Yes, add it" (E516).

This is a source with two more things said about it: what it links to can
be anywhere a link reaches, and where its lowered form sits in the content
it loads into. No new kind: it goes in a `Load` or a `Case`.

```yaml
apiVersion: ikam/v1
kind: Load
metadata:
  name: wordllama-embedder
spec:
  source:
    tokenizer:
      from: file:url:https://example.com/models/tokenizer.json
      as: tokenizer
      graph: pipeline
    table:
      from: file:url:https://example.com/models/l2_supercat_256.safetensors
      as: safetensors
      dtype: f32
      graph: pipeline
      label: embedder
      edges:
        tokenizes_with: tokenizer
      needs: [tokenizer]
    stopwords:
      from: file:share:lib/search/stopwords.txt
      as: lines
      at: search/stopwords
```

- **A link is any reference.** `from` was already any reference; a link is
  one that points outside the store: `url:` (fetched), `share:` (resolved by
  a host within the reader's grants) or a store path at a revision. What it
  points to is a corpus, a feature (weights, a tokenizer, a table) or a
  behavior: code in a form a loader reads, such as a computation graph in
  compute text (PR 132) or, later, a function artifact (`as: fn:id:<hex>`,
  order of work 9). The loader's own keys are the "other parameters".
- **The lock pins what a link resolved to.** `spec::Fetch` is a resolver
  that fetches `url:` references with the host's downloader and resolves
  everything else as `Local` does. The lock names the fetched bytes by
  content id (`file:id:<hex>`) and the origins keep the link, so: locking a
  lock again needs no network; the same bytes are the same build whether
  they were fetched, read from disk or named by id; new bytes at the same
  link are a new build; a pinned link whose bytes are stored is not fetched
  again; and bytes that differ from a pin are refused (tested). The
  downloader is the host's, so the host decides which hosts it may reach.
  Like `local:` files, a spec that arrives in a share or from the store
  never makes its reader download: its links resolve once their bytes are
  stored, pinned, as a shared lock's inputs are, and are refused otherwise
  without calling the downloader (tested; choice 7).
- **Lowering is the loader, run where the spec places it.** `Lock::lower`
  runs each source's loader (after the sources it `needs`, given their
  outputs), then puts what it makes into the tree on the target ref,
  **on top of what that ref already holds**, so lowered sources join the
  content and graphs there rather than replace them (tested). `Lock::load`
  is `lower` for loaders that read no other source.
- **Placement keys**, under `source.<name>.`, are part of the lock, so
  where a source sits is part of the build's identity:
  - `at`: a path in the tree; by default the source's name, or nowhere
    (`""`) when it is a graph node. A file in the way is refused, not
    replaced, and two sources that land on each other are refused when
    locking (tested).
  - `graph`: the path of a graph in the tree; the source becomes a node of
    it, made if the graph is missing (tested). The node stands for a file's
    content (`Target::Content`) or a tree or graph object
    (`Target::Object`), so gc keeps what it stands for (tested).
  - `label`: the node's label, by default the source's name. Two sources
    with one label in one graph are refused when locking (tested).
  - `edges.<edge label>`: the labels of nodes in the same graph that the
    node has edges to, one or a list. An edge to a label the graph does not
    have refuses the whole lowering before anything is committed (tested).
  - `needs`: the sources lowered first, whose output this source's loader
    reads; a need that is not another source and a cycle are refused
    (tested).

  No loader may declare one of these keys (tested).
- **Plugging into a graph that is there.** Edges in ikam name a label, not
  an object, so a spec that places a node at a label other nodes already
  point at plugs into them: a search step whose `embeds_with` edge points
  at `embedder` picks up the embedding table a spec places at that label
  (tested). A spec only adds edges from the nodes it places (choice 8).
- **A graph reference.** `graph:` is a reference kind for a stored graph,
  so a source or a key can name one (tested).
- **What lowering does not do yet.** It does not remove what an earlier
  lock placed and this one no longer names (a removed source's old output
  stays until it is removed by hand); it does not memoize a loader's output
  in the ledger (Sources, above); and no command runs it (`ikam load` is
  order of work 2). The loaders in the example are names from the table
  above; the prototype's tests use toy ones.

## Mapping today's options

1. Each component gets one settings struct built from a lock (`Repo`
   settings first: one value cloned whole by `sibling()` and hashed whole by
   the repack fingerprint, which removes the hand-copy bugs in finding 2).
2. Flags stay as aliases for keys, so no command line breaks; one generic
   `--set key=value` and `--spec FILE` cover everything else. Precedence:
   defaults, then the spec and its `use` lines, then `--set`.
3. `ikam spec defaults COMPONENT` prints every key with its default and doc
   (as a spec that locks to the defaults); `ikam spec lock FILE` prints the
   lock and its id; `ikam spec diff A B` compares two locks by key.
4. Profiles become stored specs: `profiles/live.yaml` holds `--live`'s eight
   values, and `--live` becomes `--spec profiles/live.yaml`.
5. Method choices start as words over the variants already compiled in
   (`search.terms.stem: porter`). Later a `fn:` reference names a function
   artifact (WASM by content id, already listed in `meta/functions`), for
   analyzers, fragmenters, group proposers and view rules; stemmer rule
   tables become data the index records by id instead of a byte.
6. Data in code becomes references: stop lists, the planner model (PR 120's
   `model.txt` and ~2,400 training records now in git), rowpack contexts
   (PR 92), the search workload sample, cost-model weights measured per
   machine (one artifact in place of `XZ_READ`, `DECODE_UNITS`,
   `CHUNK_MARGIN`...).
7. OPS rows (ports, users, store paths, limits) go into run configuration,
   which stays local and is never part of a build's identity.

Stays in code (KEEP): stored formats and their readers, the `BUILTINS`
order, the gates, BLAKE3 identity, pinned compressors and dictionary
formats, WASM fuel and memory limits (part of a function's meaning), graph
chunk bounds that fix a root, auth and privacy. A spec may choose among
write forms every reader already accepts; a new form is code and a
decision.

## Business cases, corpora and templates

- A **case** is a tree: its documents and data, and `case.yaml` at the root
  saying how to build it (which corpora, which views, which search). The 28
  business cases under `tests/fixtures/cases` are the first instances; their
  `*-template.md`, `cs-qbr-template.pptx` and the hotel development model
  workbooks are templates in the business sense.
- A **template** is a spec with `~` holes plus the files it starts from;
  filling it is a spec that `use`s it and sets the holes. Updating a template
  reaches its instances as a merge on the template's own lines; an
  instance's filled-in values are its own lines and are not touched.
  (`template.rs` is unrelated: content templates for dedup.)
- **Workbooks** (from the Univer review): store a workbook as a tree of sheet
  order, sheets in sparse tiles, a deduplicated style registry and formula
  *shapes* (relative-reference forms shared by every filled-down cell);
  computed values are derivations in the ledger, not source, so merges never
  conflict on caches. Every setting that changes a result (date system,
  separators, precision, iteration) is one calc profile, which is a spec;
  the function registry is a list of references with capability flags and a
  version salt; a template's typed inputs and outputs follow SheetPort's
  port manifest, with ports as `~` holes bound to ikam artifacts. IronCalc
  and formualizer (both MIT or Apache-2.0, Rust) are usable as xlsx readers
  and as oracles for formula results; HyperFormula (GPL) and ONLYOFFICE
  (AGPL) are ideas only.

## On a shared host

`ikam host` (docs/plans/2026-11-15-tenant-host.md) already keeps projects
separate, with scoped shares and merges. For specs it needs:

1. **A library project** that holds `templates/`, `cases/`, `profiles/` and
   shared corpora, shared to other projects by path scope with Read, and
   Propose for template changes; Merge stays with the library's owners.
2. **Resolving a share path at its sealed commit** (`share:` locators), with
   import onto `import/<project>/<share>` as today, so the inputs then live in
   the receiver's store.
3. **Search over spec keys and docs** (`ikam spec defaults` output stored per
   code version), so a template's author can see every knob.
4. **Resolution never widens access.** Reads are authorized by reachability
   from a granted scope, never by knowing an id; a lock from another project
   names ids the receiver can only use if its own grants reach them.
5. **Each project keeps a load spec.** A project's `load.yaml` says where
   its data comes from and how it is read; the library shares load profiles
   (templates that set `as` and its keys and leave `from` as a hole).
6. **Dedup stays per project.** Shares never serve storage objects (E126).
   Xet's global chunk dedup admits it leaks whether a chunk exists (draft
   §14.4.4); a shared pool of public corpora, if wanted, is an opt-in domain
   whose dictionaries and delta bases stay inside it.

## What E512 says about chunk dedup

On ikam's corpora, ikam's stored form is smaller than Xet-style chunking
with per-chunk compression everywhere: 5.4x on the business cases and
4.6x on the mixed-format documents, 1.9x on seven versions of the kernel source, 1.4x on
checkpoint versions with 5% of rows rewritten, and about equal where nothing
dedups (every value fine-tuned; PNGs). CDC's value for ikam is in moving
bytes between hosts, not in storing them: what to borrow from Xet is the
reconstruction protocol (ranges of independently decodable chunks) for
transfer, and its caution about cross-tenant dedup.

## Order of work

1. Search keys and a served `--search-spec`: E501 (PR 150) does this for
   BM25 in its own JSON form (`--search-spec NAME=FILE`, queried with
   `spec=NAME`). Its sections are these keys under `search.` (`bm25.k1`,
   `terms.stem`, `terms.split`, `terms.keep_whole`, `query.drop`,
   `query.max_df`, `rows.context`), its `{"file": PATH}` is `local:`, its
   `{"content": ID}` is `id:`, and its ref `specs/search/NAME` is
   `specs/<name>` with the name `search/NAME`. It already refuses unknown
   fields and files in a kept spec, as here. With choices 2 and 3 decided
   (every key, YAML), it moves onto this format: its JSON sections become
   the same keys nested in YAML (`{"bm25": {"k1": 1.2}}` is `search:
   bm25: k1: 1.2`) under the `spec` of a `kind: Build`, and its lock lists
   every key.
2. Sources: `ikam load SPEC` over `Lock::load`, with built-in loaders that
   wrap today's readers (`files`, `zip`, `pdf`, `safetensors`, `net`), then
   `csv`, `sql` and `jsonl`. `ingest`, `put`, `commit` and `apply` take
   `--spec`; the long-running writers read one at start and stamp commits.
   The fixed load paths in `load-sources.tsv` move onto source entries in
   that order.
3. `Repo` settings as one struct from a lock; flags as aliases; `ikam spec`.
4. `--live` and options.md's profiles as stored specs.
5. Host project lines take a spec; projects keep a `load.yaml`.
6. The bench reads `experiments/bench.yaml`; the self-loop's catalog becomes
   spec candidates.
7. Cases as `case:` trees with `case.yaml`; templates in a library project.
8. Workbooks as trees with formula shapes (the Univer note's E-U1 to E-U5).
9. Loaders as function artifacts (`as: fn:id:<hex>`).

## Choices, decided

All eight are decided. The owner, Nov 29: "Not just benchmarks but general
data loaded into ikam" (choice 1), then "Go with your picks" (choices 2 to
5), then "Yaml" for spec files (choice 3, replacing the pick of line
text), then, asked about Kubernetes' layout, "If it's helpful" (choice 6),
then, on links and lowering, "Keep your picks" (choices 7 and 8).

1. **Every load of data reads a spec**, not only the benchmarks. `docs/experiments/README.md` says "Tunables live in code"
   and "never pass extra flags or environment variables"; it changes so the
   bench reads one committed spec, `experiments/bench.yaml`, and prints its
   lock id, and an experiment edits that file instead of constants. The same
   holds for every load and build (Sources, above).
2. **The lock lists every key**, not only non-default keys. E501, which
   keeps only the fields given, moves to every key.
3. **Specs are YAML files** stored in ikam like any other file, read as
   plain YAML (The format, above); nested and dotted keys are one key, and
   the lock is canonical YAML. E501's JSON moves to YAML.
4. **Today's flags stay as aliases** for keys; none is retired.
5. **Dedup stays per project** on a shared host; a shared pool for public
   corpora waits until a case needs it.
6. **Specs take Kubernetes' layout**: `apiVersion`, `kind`, `metadata` and
   `spec` (The format, above). The kinds and their rules (a Build has no
   sources, a Load has at least one, a Template is never locked) are
   picks that can change.
7. **A spec that arrives in a share or from the store never makes its
   reader download**, as with `local:` files. Its links resolve once their
   bytes are stored, pinned (a shared lock carries them in its inputs); a
   link in a spec read from disk or given on the command line is fetched.
   Not taken: fetching for any spec from hosts on an allow list.
8. **A spec adds edges only from the nodes it places**, and plugs into a
   graph by filling a label other nodes already point at. Not taken:
   `edges_in` keys that edit nodes the spec did not make.
