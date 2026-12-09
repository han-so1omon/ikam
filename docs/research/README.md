# Research notes

Literature that informs the kernel, read before experiments are designed (`docs/experiments/README.md`, step 2).

## How to read

- **Find:** `orx discover keyword "<query>"` and `orx discover embedding "<query>"` search arXiv full text through alphaXiv. `orx discover openalex "<query>"` covers all venues, but is rate-limited, so use it sparingly.
- **Read:** `orx paper <arxiv-id> [--full]`, `https://arxiv.org/html/<id>`, or the venue's page or PDF.
- **Cache** anything fetched locally rather than re-querying.

## Note format (`<topic>.md`)

- The question, tied to a benchmark gap or a design decision.
- **Papers read.** For each: citation and id/URL; whether you read the abstract only or the full text; the specific claim or technique, with the paper's numbers; how it maps onto the kernel.
- **Hypotheses.** Each names its source paper, the code change, the expected effect per corpus, and its status: `open`, `confirmed by E<nnn>`, `refuted by E<nnn>`, or `not applicable`.
- **Unknowns**, with inferences marked as such.

A paper's claim stays *unverified for this kernel* until an experiment reproduces it on our benchmark.

## Notes

- `office-gap.md`: why office, md and repo-history lose to zstd+dict (framing, dictionary sizing, deltas, solid regions, accounting).
- `kernel-direction.md`: library learning, program-synthesis compression and e-graph extraction, mapped onto templates, claims and repack.
- `tree-metadata.md`: how git, Mercurial and dedup systems (Meister et al., FAST 2013) store versioned listings and fingerprint lists compactly.
- `graph-storage.md`: graph stores compared (HugeGraph, Rama, TerminusDB, Dolt/Noms prolly trees, Datomic/XTDB, HDT, k²-trees, WebGraph, Kùzu, Neo4j) for a versioned, sliceable, deduplicating graph layer.
- `graph-structures.md`: graph layouts for storage surveyed (CSR and compressed static layouts, k²-trees, WebGraph and Zuckerli, reordering, grammars and summaries; dynamic and versioned structures such as Aspen, PaC-trees, LLAMA, Terrace and AeonG; columnar, triple, learned and content-addressed layouts), measured on ikam's own graphs (E740), with a ranked map, what to borrow, layouts as config and planned experiments E741 to E748; then fragments and projections (each node and edge its own fragment, chunk-like jobs as projections, abstract fragments as generators: fractal, grammars, MDL summaries, motifs), measured in E749 and E750, with E751 to E755 planned.
- `semantic-grouping.md`: which signal (byte order, MinHash/seeds, NCD, embeddings, LLM) should decide which small contents are compressed together.
- `search-systems.md`: search engines on object storage (Kosha, turbopuffer, Quickwit, Lance) and hybrid ranking (OpenSearch, Qdrant, Vespa, Milvus) against ikam's BM25, vectors and fusion, for E529 to E535.
- `formal-math.md`: Axiom Math's Lean formalization of the Stacks Project, its AXLE Lean service, and the Stacks Project's tags and references, as a mathematical corpus, a labeled search task and stored checks, for E540 to E545.
- `store-backends.md`: store backends (git packs, Dolt, LSM and key/value separation, COW B-trees, SQLite, journaling, R2) and access paths (sections, queries, permissions) for E122 to E127.
- `latent-reasoning.md`: latent chain-of-thought (Coconut, CODI, CoLaR, VQ reasoning codes, looped depth) and where it can act as a proposer for grouping, claims, program writing and filtering. It is never stored truth.
- `experiment-loop.md`: running the experiment loop with little input on IKAM itself: a gap queue from the records, ranking, a Petri net of experiment states, and execution modes for it (E275 on).
- `mcp-2026-07-28.md`: MCP's 2026-07-28 revision (stateless requests, `server/discover`) and its skills, tasks and elicitation extensions, for `ikam mcp` (E406 on).
- `2026-12-03-eval-engines.md`: eval harnesses and optimizers (Harbor, RELAI, Inspect, `verifiers`, `continuous-eval`, promptfoo, GEPA, Maestro, OpenEvolve, Agent Lightning) against the experiment loop and the self-loop, for an eval layer on IKAM (E660 to E667).
- `reduction-orders.md`: orders for adding up floats (pairwise, fixed lanes, Kahan and Neumaier, a wider accumulator, binned and exact sums, integer accumulation) and what XLA, PyTorch, oneDNN and oneMKL promise, for the graph's reference order (E469).
- `web-ingest.md`: techniques from Firecrawl Local, Firecrawl's Alexandria, alexandria.org, spider, Trafilatura and similar to build into ikam as spec options: main text, cross-page boilerplate, markdown as a render, crawl state in the store, fetch safety, document structure, heading passages and a template catalog (E690 to E698).
- `mcpfs.md`: OpenAI's mcpfs (MCP servers as a read-only FUSE or virtio-fs mount) and tools like it (other mcpfs projects, files served over MCP, AgentFS, SurrealDB's file view, AGFS, Airstore, mcp2cli, YoloFS and LSFS), mapped onto `ikam mcp`, the I/O bindings and the fragment graph, for E860 to E868.
- `2026-12-09-agent-boards.md`: message boards for people and agents (Vercel Board, read down to its spec and code; MCP Agent Mail; Beads; Claude Code agent teams; Vibe Kanban; GitHub Agent HQ), mapped onto ikam's messaging design, for E940 to E947.
