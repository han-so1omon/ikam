# Research note: graph structures for storage, and how ikam could choose among them (2026-12-05)

## Question

Which ways of laying out a graph for storage are good, which are bad, and for which workloads: the long-standing ones (adjacency lists, CSR, edge lists, B-trees, triple indexes), the newer ones (compressed, dynamic, versioned, learned) and hybrids. ikam's aim is to be an ad-hoc compression and dataflow system that picks the best method for each graph. So the second question is what ikam should borrow, and how picking a layout becomes a configuration (or a planner choice) rather than code.

This note builds on `graph-storage.md` (2026-10-04), which compared graph stores and set out hypotheses G1 to G4. E740 measured the layouts below on two of ikam's own graphs.

## What ikam does today

- A graph is a prolly tree of `G` chunks (`src/graph.rs`, E011): nodes sorted by label, cut where a hash of the label meets a size-aware boundary (4 to 32 KiB), parents listing (first label, child id). Diffs, slices, ranges and prefixes walk the tree.
- An edge names its target by an 8-byte hash of the target's label (`node_key`), so cycles are allowed and no target needs storing first. Chunks are encoded compactly (E045: varints, front-coded labels).
- There is no reverse index. "What points at this node" scans every node (E125: 113k reads and 340 ms on a store; a reverse view answered in 8 reads).
- Graph chunks are planned like other objects. At the heavy read weight they are stored as they are (E093). A cache keeps decoded chunks (`graph_cache`).
- One graph is one layout. Versions share chunks they have in common, nothing else.

## Sources read

Three readers went through the papers in parallel. Each source says whether the full text was read. Numbers are the sources' own. `[c]` marks arithmetic on a source's numbers; `[inf]` marks inference.

### Static and compressed layouts

- **Besta and Hoefler, "Survey and Taxonomy of Lossless Graph Compression and Space-Efficient Graph Representations"**, arXiv:1806.01799 (full text). The taxonomy (codes, relabeling, reference, gap and interval coding; static against dynamic). The lower bound is ⌈log C(C(n,2), m)⌉ bits, and finding the best relabeling for compression is NP-hard. Labels are "a simple array" in most schemes. Used as the index of options, not for numbers.
- **CSR, adjacency lists and matrices** (Besta and Hoefler §2.2; GAP benchmark, Beamer, Asanović and Patterson, arXiv:1508.03619; full text). CSR is O(n log m + m log n) bits, about 32 bits an edge uncompressed (Ligra); neighbours in O(1) + O(degree); no cheap insertion. A matrix bitmap is |V|²/8 bytes and pays only above a density of 1/64.
- **Ligra+** (Shun, Dhulipala and Blelloch, DCC 2015; full text). Sorted neighbour lists difference coded with byte, run-length byte or nibble codes: 49 to 56% of uncompressed CSR on average, at most 19 bits an edge, at most 1.1 times slower and up to 2.2 times faster in parallel traversals. Static; no labels or versions.
- **Zuckerli** (Versari, Comsa, Conte and Grossi, arXiv:2009.01353; full text). WebGraph-style reference copying plus context-modelled entropy coding: 10 to 29% smaller than WebGraph (uk-2002 1.72 against 2.24 bits an edge), 0.9 to 3.4 µs to read one list against 0.04 to 0.28 µs for plain arrays, 0.4 to 1.6 million edges a second to compress. Static.
- **Recursive graph bisection** (Dhulipala et al., KDD 2016, arXiv:1602.08820; full text) and **shingle ordering** (Chierichetti et al., KDD 2009; full text). Reordering nodes so neighbours get near numbers: Twitter 21.56 to 11.62 bits an edge, web-Google 20.08 to 4.68; 149 minutes for Twitter on 32 cores. A random order costs about ten times a good one (IndoChina 2.0 against 21.4 bits an edge). URL (lexicographic) order is already a good "natural" order for web graphs.
- **Re-Pair on adjacency lists** (Claude and Navarro, ACM TWEB 2010; full text): 2.5 to 4.5 bits an edge, faster than WebGraph at equal space, offline builds of up to 17 hours. **gRePair** (Maneth and Peternek, arXiv:1704.05254; full text): a hyperedge-replacement grammar with native edge labels. On unions of versions it reaches 0.12 bits an edge where k²-trees take 9.62 (Tic-Tac-Toe); over 90% of its output is usually the leftover start graph; a prototype without timings.
- **MDL summarization**: Navlakha et al. (SIGMOD 2008), VoG (SDM 2014: "Compression is *not* our goal") and SWeG (WWW 2019; full texts). Supernodes plus corrections win on dense, repetitive neighbourhoods (SWeG under 0.7 bits an edge on a large web graph) and gain little on sparse ones (Facebook stays at 80% or more of the original).
- **k²-trees** (Brisaboa, Ladra and Navarro, Information Systems 2014; full text): a quadtree of the adjacency matrix as two bitmaps navigated by rank. 1.2 to 3.2 bits an edge on web graphs, out- and in-neighbours from one structure (2 to 8 µs a neighbour), single-edge tests in 0.11 µs; building a large web graph took 16 to 20 GB of memory. **k²-triples** (Álvarez-García et al., arXiv:1310.4954; full text): one k²-tree per predicate, DBpedia in 931 MB against RDF-3X's 9,758 MB, dictionary excluded.
- **HDT** (Fernández et al., J. Web Semantics 2013; preprint, full text): dictionary plus bitmap triples. The dictionary "takes five times more space than the Bitmap Triples" (68 to 84% of the file [c]).
- **Log(Graph)** (Besta et al., PACT 2018, arXiv:2010.15879; full text): every field in ⌈log⌉ bits, Elias–Fano offsets, local ids per neighbourhood. 20 to 35% smaller than a tuned CSR and faster.
- **GraphZIP** (Rossi and Zhou, J. Big Data 2018; full text): clique extraction; at least 20% saved on clique-rich graphs, nothing to gain on sparse path-like ones [inf].

### Dynamic and versioned layouts

- **Aspen, C-trees** (Dhulipala, Blelloch and Shun, PLDI 2019, arXiv:1904.08380; full text). A node is a chunk head when hash(element) mod b = 0, so chunk boundaries depend only on the contents (the prolly-tree idea at element level); chunks difference coded; purely functional trees, so a snapshot is a root pointer. Twitter 9.42 GB (about 3.9 bytes an edge [c]), a 225.8-billion-edge graph in 702 GB on one machine; batches of 10⁷ edges at 18 to 156 million a second, single edges at 63 to 83 thousand a second; 1.8 to 2.3 times the size of static Ligra+.
- **PaC-trees** (Dhulipala, Blelloch, Gu and Sun, PLDI 2022, arXiv:2204.06077; full text). Blocks of 128 to 256 entries cut by size, pluggable block encoders, path copying: about 2 to 3 bytes an edge, 1.3 to 2.6 times smaller than Aspen.
- **LLAMA** (Macko et al., ICDE 2015; full text): copy-on-write paged CSR snapshots. Twitter takes 12 GB at one snapshot, 22 GB at 11 and 187 GB at 201 (14.5 GB when only the latest vertex table is kept): long version chains need compaction.
- **LiveGraph** (Zhu et al., PVLDB 13, arXiv:1910.05773; full text): a per-node append-only edge log with two 64-bit timestamps an edge; about twice CSR's memory, scans still about 40% slower than CSR.
- **Terrace** (Pandey et al., SIGMOD 2021; full text): tiers by degree (up to 13 neighbours inline, a shared packed array to 1,024, a B-tree above). Up to 48 million inserts a second; Twitter 43.78 GB against Aspen's 20.85 GB; no versions.
- **Sortledton** (Fuchs, Margan and Giceva, PVLDB 15; full text) and **Teseo** (De Leo and Boncz, PVLDB 14; full text): transactional single-edge updates at 2 to 5 million a second, analytics 1.0 to 1.4 times CSR's time, 1.6 to 2.1 times CSR's memory.
- **GraphOne** (Kumar and Huang, FAST 2019; full text): a circular edge log archived every 2¹⁶ edges into adjacency lists; 52 million edges a second ingest; both directions stored.
- **Packed-memory arrays**: PCSR (HPEC 2018), PPCSR (ALENEX 2021) and CPMA/F-Graph (PPoPP 2024, arXiv:2305.05055; full texts). F-Graph keeps one delta-coded sorted set of (source, target) pairs: Friendster in 13.21 GB (about 3.7 bytes an edge [c]) against Aspen's 22.76 GB; no snapshots.
- **LSMGraph** (Yu et al., 2024, arXiv:2411.06392; full text): an in-memory graph flushed into on-disk CSR levels; reads touch up to one run per level.
- **Su et al., "Revisiting the Design of In-Memory Dynamic Graph Storage"**, arXiv:2502.10959 (full text). Re-implements the dynamic structures in one framework: CSR answers queries 2.4 to 11 times faster than any of them; version checks per element slow scans 2 to 5.7 times; Aspen wins for batches above 2⁸. It recommends coarse version management and contiguous layouts. Its measurements of other systems are well below their papers' own, so cross-paper throughput figures above are rough.
- **AeonG** (PVLDB 17, 2024; full text): old versions as anchors (full copies) plus deltas, with an anchor interval chosen per object. Moving the interval from 1 to 1,000 cuts storage 2.69 times and raises query latency 2.15 times. **DeltaGraph** (Khurana and Deshpande, ICDE 2013, arXiv:1207.5777; full text): a hierarchy of snapshots and deltas, retrieval planned as a shortest path; 100 snapshots in about 600 MB of overlays against about 50 GB stored apart.

### Disk, columnar, triple, learned and content-addressed layouts

These were read through a fetch tool that summarises pages, so the reader did not see the raw PDFs.

- **GraphAr** (Li et al., PVLDB 18(3), 2024): Parquet edge tables sorted by (source, target), an offset table for CSR access and a second table sorted by target for in-edges; delta-coded ids in 32-value miniblocks; labels as run-length interval bitmaps. Topology at 29.2% of plain tables with offsets, labels at 2.5% of string labels, neighbour reads 3.05 times faster than plain tables with offsets. Immutable; label intervals stop paying beyond about 40 labels; Parquet's dictionary encoding was left out because it slows decoding up to ten times.
- **ZipG** (Khandelwal et al., SIGMOD 2017): compressed node and edge files with an append log compacted into new shards, and pointers from a node's old fragment to newer ones. 1.8 to 4 times smaller than Neo4j.
- **RDF-3X** (Neumann and Weikum, VLDB Journal 2010) and **Hexastore** (Weiss, Karras and Bernstein, PVLDB 2008): all six triple orders. RDF-3X compresses each page on its own with byte-wise deltas (1.10 GB, 3.2 s to decode, where gamma codes take 44.7 s); about 44 to 67 bytes a triple with its dictionary [c]. Hexastore's authors found its `ops` order "seldom used" and suggest choosing orders per workload.
- **Neo4j's block format** (Neo4j blog, 2023; operations manual): properties stored with their nodes and relationships, 40 to 70% faster than the record format. No byte layout or sizes published.
- **Dgraph on Badger** (docs and engineers' posts; the paper was not reachable): one posting list per (predicate, subject); lists split into parts of at most ½ MB; `@reverse` writes the reverse edge at mutation time; serialised Roaring bitmaps, the same bytes on disk and in memory. **JanusGraph** (docs): a row per vertex, each edge stored twice, the neighbour coded as a difference from the owner's id.
- **Learned indexes**: RMI (Kraska et al., SIGMOD 2018), the PGM-index (Ferragina and Vinciguerra, PVLDB 13, 2020: a B+-tree's speed in 87 KiB instead of 874 MiB) and ALEX (Ding et al., SIGMOD 2020). Inserts are their weak point. A learned graph coder (arXiv:2605.21510, an unreviewed single-author preprint) reaches 1.175 bits an edge on uk-2002 against WebGraph's 1.770, but reads one list in about 9 ms: an archive codec at most.
- **FastCDC** (Xia et al., USENIX ATC 2016 and IEEE TPDS 2020): a gear hash with a stricter cut mask before the expected chunk size and a looser one after, about ten times faster than Rabin chunking with dedup within a few points.
- **IPLD DAG-CBOR and UnixFS** specs: a CID link costs about 41 bytes [c]; 1 MiB chunks and 1,024 links a node in the 2025 profile. **git's commit-graph**: sorted object ids and 4-byte parent positions, about 56 bytes a commit with SHA-1. **Xet shards**: 48-byte records.

## What E740 measured on ikam's own graphs

`cargo run --release --example e740_graph_layouts -- 40` (probe only, no kernel change). Two graphs, each at 40 commits spread over main's history:

- `links`: the bench's repo-graph (imports, markdown links and Rust `mod`/`use`) over `packages` and `docs`. Path labels, three edge labels, 1.6 edges a node. Edited from version to version.
- `objects`: ikam's own object graph. `packages` at each commit is ingested into one store and every stored object becomes a node: commits, trees, derivations (from unpacked containers) and content. Labels are object ids; edges are links (entry names, `tree`, `parent`, derivation arguments). Append-only, 6.6 edges a node, 25,690 distinct edge labels.

Every layout was decoded back and checked equal to the input. Bytes are stored bytes; each part is compressed with zstd 3 unless named. Times are in memory on a 4-vCPU cloud container, the fastest of at least 3 runs and 200 ms.

**One version (the latest):**

| layout | links (489 nodes, 802 edges) | objects (6,686 nodes, 44,265 edges) |
|---|---|---|
| prolly (ikam today), chunks as encoded | 15,621 B | 1,420,934 B |
| prolly, each chunk zstd 3 | 8,251 B | 844,028 B |
| edge list, zstd 19 | 4,574 B | 479,066 B |
| CSR, dictionary + 4-byte targets | 4,906 B | 467,637 B |
| CSR, gap coded, label order | 4,595 B | 461,446 B |
| the same, BFS order | 4,752 B (+3%) | 446,730 B (−3%) |
| the same, random order | 6,095 B (+33%) | 461,284 B (0%) |
| gap-coded CSR + reverse (CSC) | 5,443 B (+18%) | 567,963 B (+23%) |
| k²-tree + labels, label order | 4,359 B (−5%) | 477,292 B (+3%) |
| k²-tree + labels, BFS order | 4,537 B | 447,351 B (−3%) |

**Where the bytes go** in gap-coded CSR, label order:

| part | links | objects |
|---|---|---|
| node labels (front coded; raw 32-byte ids for `objects`) | 3,559 B (77%) | 213,970 B (46%) |
| edge-label names | 28 B | 142,099 B (31%) |
| edge-label ids, one per edge | 86 B | 74,512 B (16%) |
| adjacency (degrees and gaps) | 922 B (20%) | 30,865 B (7%) |

**Reads** (µs per query):

| query | links: prolly | prolly, decoded chunks cached | CSR | k²-tree | objects: prolly | cached | CSR | k²-tree (BFS) |
|---|---|---|---|---|---|---|---|---|
| out-edges of one node | 27.5 | 0.35 | 0.045 | 0.32 | 67.8 | 0.82 | 0.06 | 1.26 |
| in-edges of one node | 0.88 (scan) | | 0.81 (scan), 0.026 (CSC) | 0.26 | 79 (scan) | | 16.6 (scan), 0.041 (CSC) | 1.27 |

**All 40 versions:**

| scheme | links bytes | read latest | objects bytes | read latest |
|---|---|---|---|---|
| snapshots (gap-coded CSR each) | 187,691 | | 9,187,219 | |
| prolly, chunks shared (ikam today), as encoded | 292,734 | 0.33 ms | 17,800,898 | 29 ms |
| the same, each chunk zstd 3 | 158,299 | | 10,867,179 | |
| delta layers, no rollup | 32,508 | 2.6 ms (40 layers) | 1,012,252 | 27 ms (40 layers) |
| delta layers, rollup every 8 | 56,636 | 0.67 ms (8 layers) | 2,287,268 | 26 ms (8 layers) |
| one zstd 19 long-window frame (lower bound, no random access) | 12,340 | | 521,506 | |

What it says:

1. **Labels, not adjacency, are the bytes.** Node and edge labels are 77% of `links` and 93% of `objects`; adjacency is 7 to 20%. Gap coding, reordering and k²-trees change totals by 3 to 5%. HDT and k²-triples report the same: the dictionary is most of the file.
2. **Today's layout costs about 3 times the compact ones for one version** (1.8 times once each chunk is compressed): labels as text in every chunk, 8-byte target keys on every edge, and per-chunk framing. On `objects`, ids are written as 64 hex characters where 32 bytes would do.
3. **Delta layers beat chunk sharing for versions by 5 to 18 times.** On `links`, an average version writes 3 new chunks and the latest graph has 5, so sharing saves little. On `objects`, labels are hashes, so new nodes land in every chunk: 68 new chunks a version on average, against 195 in the latest graph, and prolly sharing ends up larger than storing every version whole (17.8 MB against 9.2 MB). Rolling up every 8 layers costs 1.7 to 2.3 times the bytes and cuts the chain to 8.
4. **A reverse index costs 18 to 23% and answers in-edges 30 to 400 times faster** than a scan. A k²-tree answers both directions from one structure, at 5 to 30 times CSR's time for out-edges.
5. **The read form matters more than the stored form.** A decoded CSR answers a node's out-edges 8 to 14 times faster than ikam's cache of decoded chunks, and 600 to 1,100 times faster than reading chunks from the store.
6. **Order.** On path labels, BFS order shortens gaps (−22% adjacency) but breaks the dictionary's front coding (+10%), so label order wins. On hash labels, there is no label locality to lose, and BFS saves 3%. A random order costs 33% on `links`, as the reordering literature predicts.

Limits: both graphs are small (at most 6,686 nodes); all reads are in memory; prolly bytes are each chunk alone, while ikam's repack can group chunks and train dictionaries, which would lower them; delta layers are text lines in zstd, not tuned.

## When each structure wins

Ranked by fit to ikam's workloads. "Today" is what ikam has.

| # | structure | wins when | loses when | evidence |
|---|---|---|---|---|
| 1 | **Delta layers over a base, rolled up** (TerminusDB layers; AeonG anchors and deltas; DeltaGraph; LLAMA; log fronts in GraphOne, ZipG, LSMGraph) | many versions with small edits; append-only graphs (object, run and event graphs); history kept cheaply | reading old versions from long chains; graphs mostly rewritten each version | E740: 5 to 18 times smaller than prolly sharing. AeonG: anchor interval trades 2.69 times storage for 2.15 times latency. LLAMA: unrolled chains grow to 187 GB. Today: open as G2. |
| 2 | **Dictionaries and typed label columns** (HDT, k²-triples, GraphAr label bitmaps, Log(Graph) local ids) | always, once labels dominate: long path labels, hash ids, many edge labels | almost never; a dictionary must be shared or front coded to pay on tiny graphs | E740: labels 77 to 93% of bytes. HDT: dictionary 68 to 84%. Today: per-chunk front coding (E045), ids as hex text, edge keys 8 bytes. |
| 3 | **Content-defined chunked trees with structural sharing** (prolly trees, Aspen C-trees, PaC-trees) | point edits to a large sorted graph whose keys have locality; diffs, slices and ranges; dedup across graphs | hash-keyed or append-everywhere graphs; small graphs of a few chunks | E740: worse than snapshots on `objects`. Aspen: 3.1 to 3.9 bytes an edge with dense ids and difference coding, 1.8 to 2.3 times static Ligra+. Today: the only layout. |
| 4 | **Dictionary-coded CSR with gap coding** (CSR, Ligra+, Log(Graph), GraphAr, F-Graph) | reading: whole decodes, scans, point out-edges; read-mostly graphs; a decoded form in memory | edits, which rebuild it | E740: 0.05 µs a lookup, 3 times smaller than prolly per version. Su et al.: CSR 2.4 to 11 times faster than dynamic structures. |
| 5 | **A reverse index** (CSC; RDF-3X's `OPS`; Dgraph `@reverse`; GraphAr's second table) | "what points here": incoming links, impact of a change, garbage collection | write-heavy graphs that never ask | E740: +18 to 23% bytes, 30 to 400 times faster. E125: 8 reads against 113k. Literature: about 2 times the edge bytes. Today: none. |
| 6 | **Type-partitioned columns** (GraphAr property groups; Neo4j's inline properties for whole-record reads) | mixed-type graphs read by type; selective scans | whole-record point reads, where inline wins | PR #218's E622: the `types` decomposition 70 KB against 1.43 MB as stored today on an 18k-node mixed graph. GraphAr: labels at 2.5% of strings. |
| 7 | **k²-trees** (per edge label as k²-triples) | the smallest topology with both directions and edge tests; read-mostly; few labels | build memory; labels kept apart; out-edges slower than CSR | E740: −5% on `links`, both directions in 0.2 to 1.3 µs. Literature: 1.2 to 3.2 bits an edge on web graphs. |
| 8 | **Degree tiers, hub splitting** (Terrace; Dgraph's ½ MB parts; GraphOne's hub pages) | skewed graphs with hub nodes | uniform low-degree graphs | Terrace: 2 times Aspen's speed. Not measured on ikam; E748 probes degrees first. |
| 9 | **Reference and context coding** (WebGraph, Zuckerli) | large, static, cold web or social graphs | small or label-heavy graphs; slow compression (about 1 million edges a second) | E013 refuted reference lists on repo-graph (+0.3 to 1%). Zuckerli: 0.9 to 14 bits an edge. |
| 10 | **Node reordering** (BFS, recursive bisection, shingles) | large community graphs with poor natural order | path-labelled graphs whose label order is already good; versioned graphs, where a global relabel rewrites every id | E740: −3% to +3%. Literature: 1.3 to 4 times on social graphs. |
| 11 | **More permutation indexes** (all six triple orders) | arbitrary join patterns | everything else: up to 5 to 6 times the space, every insert pays | Hexastore: `ops` "seldom used". |
| 12 | **In-memory dynamic structures** (PMA family, Teseo, Sortledton, LiveGraph) | a stream of single-edge transactions in memory | storage; versioning; memory 1.6 to 2.1 times CSR | Su et al.: coarse versions and contiguous layouts are better; ikam's batch commits already are. |
| 13 | **Grammars, MDL summaries, clique codes** (Re-Pair, gRePair, SWeG, GraphZIP) | repeated motifs; dense bicliques; unions of many versions | sparse, path-like graphs; slow offline builds | gRePair: 0.12 bits an edge on a version union. Facebook stays at 80% or more under MDL. E750: on ikam's graphs, Re-Pair loses 6 to 14% to zstd within a version and is 7 to 10 times smaller than versions coded alone; templates save 2 to 14%. |
| 14 | **Learned indexes and coders** (PGM, ALEX; neural graph coders) | read accelerators on sorted keys rebuilt at load; cold archives | inserts; random access (9 ms a list) | PGM: B+-tree speed in 87 KiB. |
| 15 | **Content-addressed links per edge** (IPLD) | between chunks and versions | per edge: about 41 bytes a link | Keep ids between chunks, ordinals inside them. |

## What ikam should borrow, by measured payoff

1. **Code labels once, by type.** Node labels that are ids stored as 32 raw bytes, not 64 hex characters; path labels front coded in one dictionary per graph (or per version, shared across its chunks); edge labels as small ids into a list. Inside a chunk, targets as ordinals into that dictionary instead of 8-byte keys (G4). This is where 77 to 93% of the bytes are.
2. **Delta layers for versioned and append-only graphs (G2), with the rollup interval as a setting.** The interval is the AeonG trade: bytes against chain length.
3. **Keys that follow the write order for append-only graphs.** A graph keyed by hash rewrites most chunks each version; keyed by (commit, id), new nodes land in new chunks [inf: not yet measured].
4. **A reverse index as an option per graph**, written in the same commit: a second sorted set keyed by (target, source), as Teseo, RDF-3X and GraphAr do.
5. **A decoded CSR as the read form** in the graph cache: the stored form stays whatever pays on disk.
6. **A static compact form for read-mostly or archived graphs** (gap-coded CSR or a k²-tree), chosen by the planner at the archive read weight.
7. **Hub splitting**, only if E748 finds hub nodes.
8. **Fragments with their own ids, grouped by a configured index, and projections for the rest** (G9, G10): see "Fragments and projections" below.
9. **Not now**: global reordering, MDL summaries, grammar or clique coding, learned coders and extra triple orders. They pay on large, dense or repetitive graphs that ikam does not hold yet. They stay candidate decompositions for the planner to try ad hoc (E747), not layouts to build in.

## Choosing a layout by configuration

A layout should be a setting on a graph, held in the graph as configuration, not code. If PR #219 merges, that means a config kind in the config graph (`config/<kind>/<name>`, layered over shipped defaults); until then, a YAML spec. A sketch, every field optional and defaulting to today's behaviour:

```yaml
kind: graph-layout
name: links
match: { graph: "links/*" }     # which graphs this applies to
versions: delta                  # prolly (today) | delta | snapshot
rollup: 8                        # delta: a full layer every N versions
keys: label                      # label (today) | write-order
labels: typed                    # text (today) | typed (ids raw, paths front coded, one dictionary)
reverse: false                   # a (target, source) index per version
read_form: csr                   # what the cache keeps decoded: chunks (today) | csr
archive_form: csr-gap            # what repack may store at the archive weight: none | csr-gap | k2
```

Two rules keep this safe:

- **The graph's identity does not depend on its layout** [inf]. Today a graph's id is its prolly root, which depends on chunking constants. Layouts should be stored encodings of the same canonical graph, verified on write the way content plans are verified, so changing a layout, or re-evaluating it later, never changes an id or a commit. The kernel already does this for contents: the id is over canonical bytes, and the stored form is a plan.
- **`auto` means priced, not guessed.** For each candidate layout the planner already has what it needs: stored bytes, plus `read_weight` times decode work for the workload (E069, E093). E740's numbers are what such a price would see. With `auto`, repack prices the candidates per graph, stores the winner and records the choice in the config graph, so it can be read, overridden or re-evaluated. That is "choose and support the best method" as a measured decision. It also lets new decompositions (E622) compete as layouts.

## Fragments and projections (E749, E750)

A later question turned the layout question around. A chunk is not the unit of meaning; a fragment is: one node, one edge, one content fragment, each with its own id. Everything chunk-like is then a **projection** from fragments: a map to another structure that keeps some information and forgets some. Projections compose, and a stored projection is itself a fragment, with an id, so it can be shared, versioned and projected again. Compression is choosing projections whose forgotten part is cheap to recover from a small residual: stored bytes are the projection plus the residual, and a read pays to recover what was forgotten.

Fragments can be concrete (bytes, a node, an edge) or abstract (a rule, model or transform that generates concrete fragments). An abstract fragment is a generator projection read backwards: store the generator and the residual, and the concrete fragments come back on read.

### Kinds of projection

| projection | keeps | forgets | recovered from | in ikam today | measured |
|---|---|---|---|---|---|
| quotient by content (ids, dedup) | which fragments are equal | every copy after the first | the one copy | content ids, `put_content` dedup | every store in E749 |
| computed id | that an id is its content's hash | the id itself | hashing the content on read | object ids | E749 fragments, layers |
| index (sorted, hashed, inverted) | a key to fragments | nothing; it is redundant | rebuilt from fragments | prolly label order | E749 adjacency both ways, segment index |
| grouping by an index (chunk, pack, frame) | members kept together in one record and frame | each fragment's own record | the group's offsets | graph chunks by label, packs | E749 `index=` |
| version slice, change layer | what changed | what did not | the parent version | slices, frames, E740's layers | E740, E749 `layers` |
| coarse-graining (a higher level) | groups and the edges between them | each member's own edges | the level below | none for graphs | E749 `level=group` |
| refinement (a deeper level) | the parts of a fragment and what shares them | the whole as one token | joining the parts | none for graphs | E749 `level=segments` |
| sketch (Bloom, MinHash, counts) | approximate membership or similarity | exactness | a check against fragments | none for graphs | E749 Bloom per group, E750 MinHash bases |
| generator (grammar, template, transform) | a rule or model | each concrete instance | the residual: sequences, targets, corrections | derivations, templates and frames for content | E750 |
| embedding | a position in a semantic space | exact content | not recoverable; it points back to fragments | `embed_graph`, semantic search | not here |
| render, render chain | an artifact | everything not rendered | the fragments it was rendered from | renders and views | not here |
| dataflow computation | a result | the steps | recomputing from the inputs | derivations | not here |
| lens (both ways) | an editable view | the rest of the source | put-back merges a view's edits into fragments | none | not here (E755) |

ikam's content side already works this way: content ids are identity, derivations, slices, templates and frames are abstract fragments, and packs are the grouping (E579 found one file per object costs 3.8 to 5.9 times git). Graphs are the exception: a graph chunk fixes one grouping (label order) for every job.

### Fragments on their own (E749)

Storing each node and edge as its own record costs 4.2x (objects) to 8.8x (links) the bytes of chunks and 14 to 16x the bytes of layers, because a record costs about 84 bytes of framing and index against about 64 bytes of content. So fragments keep their own ids, and records group them. Layers do exactly that (fragments grouped by the version they changed in, ids computed on read) and are the smallest store measured.

Which index groups them decides which job a group does well:

| job a chunk does | best grouping on ikam's graphs | measured |
|---|---|---|
| sharing across versions, transfer | time (first version) | 3.2x (links) and 14x (objects) fewer bytes over 40 versions than label order; 4 to 15x less to send a version |
| one version's bytes | whole graph (links), directory (objects) | 7.7 KB; 718 KB |
| point lookup | directory (links), label (objects, today) | 9.8 µs; 15 µs |
| bulk read and feeding computation | any; the projection is rebuilt from groups | 0.9 to 2.1 ms (links), 52 to 72 ms (objects) |
| none | hash buckets | worst at all of them |

The projection that serves lookups is cheap to keep: adjacency both ways is updated in 0.008 to 0.2 ms a version, checked against a rebuild, and answers out-edges 500 to 3,600 times faster than chunks read from the store. A coarser level (directories, or first versions) answers "what depends on this group" from a 1 to 7 KB summary and prunes in-edge scans by 27 to 50%. A finer level (path or name segments) costs 32 to 65% more bytes and turns segment queries into lookups.

### Abstract fragments (E750, and a survey of generator families)

Read for this section; numbers are as each source states them.

| family | what it stores | wins | costs | fits an exact, versioned store? |
|---|---|---|---|---|
| fractal / IFS (Jacquin 1992; collage theorem) | contractive maps; the data is their fixed point | resolution independence; fast decode; about 10:1 on images (15 to 20:1 with entropy coding) | lossy, no residual; slow encode; a local edit changes many maps | no: keep as a lossy projection [inf] |
| Kronecker graphs (Leskovec et al.) | a 2×2 initiator, four numbers | degree distribution, diameter, densification | edges are sampled, so it matches statistics, not edges | no |
| string grammars: Re-Pair, straight-line programs | rules X → ab and a start sequence | very repetitive collections; access in O(log N) | smallest grammar is NP-hard; never smaller than the LZ77 parse | yes; locally consistent grammars (GCIS) keep rules stable across edits |
| graph Re-Pair on adjacency (Claude, Navarro) | rules shared across adjacency lists | 4.47 bits an edge on EU-2005; navigation 1.5 to 2x faster than WebGraph | out-edges only | yes |
| graph grammars (gRePair; ITR) | hyperedge-replacement rules | RDF 4.85 bits an edge; version graphs compressed together; ITR answers triples 100x faster | rule ids depend on node order | yes, when versions are coded together |
| MDL summaries (Navlakha; SWeG; VoG; MoSSo) | supernodes, superedges and corrections | exact at ε = 0; SWeG+ under 0.7 bits an edge on web graphs; MoSSo updates in under 0.1 ms an edge | corrections are 70 to 80% of the bytes; Facebook stays above 80% | yes: corrections become per-version deltas [inf] |
| motifs (SUBDUE; Bloem and de Rooij) | a substructure replaced by one vertex, repeated | small chemical and CAD graphs at 0.26 to 0.91 of their size | inexact matching is exponential; exact rebuild not shown | as an index, not as storage |

Sources: [collage theorem](https://en.wikipedia.org/wiki/Collage_theorem), [Jacquin 1992](https://uni-konstanz.de/mmsp/fractal2/html/Publi/Jacq92.html), [fractal coding in practice](https://math.uwaterloo.ca/~ervrscay/papers/mathties.pdf), [Kronecker graphs](https://ar5iv.arxiv.org/html/0812.4905), [Re-Pair](https://en.wikipedia.org/wiki/Re-Pair), [smallest grammar bounds](https://arxiv.org/pdf/1908.06428), [grammar random access](https://arxiv.org/abs/1001.1565v3), [repetitive collections](https://arxiv.org/pdf/2004.02781v8), [sensitivity to edits](https://arxiv.org/abs/2107.08615v6), [Re-Pair on web graphs](https://users.dcc.uchile.cl/~gnavarro/ps/tweb10.pdf), [gRePair](https://arxiv.org/pdf/1704.05254), [ITR](https://arxiv.org/html/2306.01028v3), [Navlakha et al.](https://snl.salk.edu/~navlakha/pubs/sigmod2008.pdf), [SWeG](https://www.cs.cmu.edu/~kijungs/papers/swegWWW2019.pdf), [VoG](https://arxiv.org/pdf/1406.3411), [MoSSo](https://ar5iv.labs.arxiv.org/html/2006.09935), [SUBDUE](https://arxiv.org/pdf/cs/9402102), [Bloem and de Rooij](https://arxiv.org/abs/1701.02026).

On ikam's own graphs (E750):

- Within one version, only templates win (a node's label sequence as a shared model, its targets as the residual): 2% on `links`, 14% on `objects`. Re-Pair rules lose 6 to 14% to plain zstd, and edits of a similar node save at most 3%. zstd already is a generator (LZ77 copies earlier bytes), so a rule pays only where it separates structure zstd cannot see.
- Across 40 versions, one grammar with rules shared between versions is 7.4 to 10.5 times smaller than coding each version alone and keeps random access, but one long-window frame over the history is 1.6 to 1.7 times smaller still.
- The strongest generator on these graphs is the history: each version is a small edit of the last, which is what layers store. The second is the computed id, with no residual at all. Labels are 70 to 78% of a version's bytes, and no adjacency generator touches them.

### Projections as configuration

Each choice above is a setting on a graph, not code. Extending the `graph-layout` sketch (fields optional, defaults are today's behaviour):

```yaml
kind: graph-layout
name: objects
match: { graph: "objects/*" }
fragments: items               # chunks (today) | items: each node and edge keeps its own content id
group_by: time                 # how fragments share records: label (today) | time | directory | hash | whole
group_cap: 4096                # fragments a group at most, so one directory cannot take 77%
projections:                   # each one stored as a fragment, rebuilt from groups, updated per version
  - { kind: index, ways: both, keep: stored }            # memory | stored | none
  - { kind: sketch, sketch: bloom, per: group, bits_per_key: 10 }
  - { kind: level, direction: up, by: directory }         # summary of groups and their edges
  - { kind: level, direction: down, split: "/._-" }       # segments and an inverted index
generators:                    # abstract fragments, each with its residual
  - { kind: template, over: edge-labels }
  - { kind: grammar, over: versions, consistent: local }
```

With `auto` (G8), the planner prices each grouping and generator at the caller's read weight; E749 and E750 give the numbers such a price would see.

## Hypotheses

Continuing `graph-storage.md`'s numbering. G2 and G4 are updated there.

**G5. Typed label coding (sources: HDT, k²-triples and GraphAr dictionaries; E740).**
- Change: in graph chunks, ids as 32 raw bytes, path labels front coded against a dictionary shared by the graph's chunks, edge labels as ids, targets as ordinals.
- Expected: graph bytes down by most of the 3-times gap to compact CSR measured in E740; bench repo-graph and objects graphs.
- Status: `open` (E742).

**G6. Write-order keys for append-only graphs (source: E740's 68 rewritten chunks a version; Aspen's content-chosen boundaries assume keys with locality).**
- Change: key nodes of append-only graphs by (commit sequence, id), with an id-to-key index.
- Expected: new chunks a version fall to about the size of the new nodes; prolly sharing approaches delta layers.
- Status: `open` (E744).

**G7. A decoded CSR read form (sources: Su et al. 2025; E740).**
- Change: the graph cache keeps an ordinal CSR per root.
- Expected: point reads 8 to 14 times faster than cached chunks, at the cost of a decode per root.
- Status: `open` (E745).

**G8. The planner picks graph layouts (sources: E069, E093; E740; PR #218's E622).**
- Change: candidate layouts priced at the caller's read weight; the choice recorded as configuration.
- Expected: per graph, the cheaper of today's layout, delta layers, typed labels and a static form, with no loss on any corpus.
- Status: `open` (E747).

**G9. Fragments keep their ids; records group them by a configured index (sources: E749; layers in TerminusDB and E740).**
- Change: a graph's nodes and edges become fragments with content ids, grouped into records by `group_by` (time for versioned and append-only graphs, label for lookup-heavy ones, directory with a cap); a version's membership and its lookups are projections.
- Expected: within 10% of layers' bytes when grouped by time, with per-fragment identity, against today's chunks: 3 to 4x smaller on the objects graph over 40 versions [inf from E749's groups].
- Status: `open` (E751).

**G10. Projections are configured and stored as fragments (sources: E749; RDF-3X and GraphAr reverse tables).**
- Change: adjacency both ways, a Bloom filter per group and levels up and down, each declared in config, stored as a fragment, rebuilt from groups and updated per version.
- Expected: lookups under 1 µs and updates under 1 ms a version. Stored both ways with its labels, the projection is about two thirds of the latest version's bytes (E749), so `keep: memory`, rebuilt in 0.1 to 3 ms, should be the default and `stored` the option.
- Status: `open` (E752).

**G11. Templates as a graph generator (source: E750).**
- Change: each node's edge-label sequence stored once as a template, targets as the residual.
- Expected: about 14% less adjacency on graphs with repeated shapes (objects), nothing on path graphs (links).
- Status: `open` (E753).

**G12. One grammar over a graph's history (sources: E750; gRePair's version graphs; GCIS).**
- Change: a locally consistent grammar over all versions, so rules stay stable and are stored as shared fragments.
- Expected: within 2x of a long-window frame over the history, with random access per node; to be priced against layers (E741).
- Status: `open` (E754).

## Planned experiments

| id | slug | kind | question and change | measure |
|---|---|---|---|---|
| E741 | graph-delta-layers | option | G2 in the kernel: a graph version stored as its parent plus added and removed nodes and edges, a full layer every N; set by `graph-layout` (`versions: delta`, `rollup`); off by default | bench repo-graph and the objects graph: bytes and the cost of reading the latest and an old version, against prolly sharing; exact reads, clean fsck |
| E742 | graph-label-columns | change | G5 | bench score, repo-graph bytes, objects graph bytes; read cost unchanged within tolerance |
| E743 | graph-reverse-view | option | a (target, source) index written with each version (`reverse: true`); off by default | bytes added and incoming-link query reads, against E125's scan |
| E744 | write-order-keys | option | G6 for append-only graphs (`keys: write-order`) | new chunks and bytes a version on the objects graph |
| E745 | graph-csr-cache | option | G7 (`read_form: csr`) | point and scan reads against the chunk cache; memory per cached root |
| E746 | graph-archive-form | option | gap-coded CSR or a k²-tree as the stored form at the archive weight (`archive_form`) | north score and archive bytes of graph objects |
| E747 | graph-layout-auto | capability | G8: `auto` prices the layouts above per graph at the read weight and records the choice | both scores; the choice per graph on repo-graph, the objects graph and E622's mixed graph |
| E748 | graph-degree-probe | measurement | the degree distribution of ikam's graphs (bench, views, fragment and run graphs) | whether any graph has hub nodes that need tiering (Terrace, Dgraph) |
| E749 | graph-fragments | measurement | done: each node and edge its own fragment; chunk-like jobs as projections (indexes, groups, levels, Bloom filters) | in the log |
| E750 | graph-generators | measurement | done: abstract fragments (grammar, templates, edits of similar nodes) on adjacency, one version and 40 | in the log |
| E751 | graph-fragments-option | option | G9 (`fragments: items`, `group_by`, `group_cap`) | bytes over versions and lookup cost against chunks and layers; bench score |
| E752 | graph-projections | option | G10 (`projections:`) | bytes added, update cost a version, query cost; equal to a rebuild |
| E753 | graph-templates | option | G11 (`generators: template`) | adjacency bytes on the objects graph and E622's mixed graph |
| E754 | graph-history-grammar | option | G12 (`generators: grammar over versions`) | bytes and point reads against layers and one long-window frame |
| E755 | projection-lenses | measurement | renders, computations and embeddings declared as projections over fragments, with put-back for editable views | cost of an edit made on a view against one made on its fragments |

## Unknowns

- E740's graphs are small. At millions of edges, compressed-in-place reads and chunk sizes may weigh differently [inf].
- Prolly bytes in E740 are chunks compressed one by one. ikam's repack groups and dictionaries could narrow the gap; E741 and E742 measure through the bench, which includes them.
- Neo4j's block layout, Spruce and the Dgraph paper were not reachable. GraphAr, ZipG and Hexastore give per-dataset sizes only in figures, which the readers could not see.
- Whether learned indexes help ikam's sorted 8-byte keys: plausible (near-uniform keys), not measured.
