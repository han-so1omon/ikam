# Research note: formal mathematics at scale (Axiom Math, its Lean Stacks Project and AXLE) and the Stacks Project, E540 (2026-11-29)

**[read]** means the text was read in this session at its own page or in its own repository. **[part]** means only part of it came back. **[inf]** means my own inference. OpenResearch (`orx`) is not available in this environment, so sources were found with web search and read at their own pages or by `git` at a pinned commit.

## Question

The owner asked to look into Axiom Math, the Stacks Project it formalized, and AXLE. For ikam as a mathematical engine (`docs/plans/2026-11-26-math-engine.md`) and as a semantic store, what can it take from them, and in what order?

The gaps they bear on:

1. **No mathematical corpus with known structure.** The benchmark has text, office files, tables, code and a repository graph, but nothing whose dependency graph is written down by its authors and checked by a machine.
2. **Search without a labeled cross-language task.** OfficeQA (E500, E501) gives questions over pages. There is no task that pairs one text with its counterpart in another notation, where the right answer is known for every row.
3. **Checks are not stored facts.** `ikam-compute` stores evaluations keyed by graph and input ids. Nothing stores the verdict of an external checker, or reruns only the checks a change reaches.

## ikam today (read in code at main c3f305d)

- **Graphs** (`graph.rs`): prolly trees of chunks, versioned, sliceable and shared between versions.
- **Fragments** (`fragment.rs`, E155): a file stored as `render(f1, ..., fn)` over its fragments, so one edit reaches every file that renders it.
- **Claims** (`claims.rs`): unverified relations between two selections, weighted by measured information, never asserted.
- **Lineage** (`lineage.rs`, E429, an option): an output remembers its inputs, so a change reruns only what it reaches.
- **Search** (`bm25.rs`, `vectors.rs`, `clusters.rs`, `fusion.rs`): BM25 with exact pruning (E530) and blocked postings (E531), a cluster vector index (E532), convex and RRF fusion, all set by a search spec (E501).
- **Build specs** (`docs/plans/2026-11-29-build-specs.md`, E510 on): YAML that says where data loads from and how, with linked specs lowered into the graph.
- **Compute** (`packages/compute`): stored evaluation in a database keyed by the graph and input ids, with idempotency keys catching a different answer for the same key.

## Sources read

**1. Axiom, "The Stacks Project, Formalized in Lean" (axiommath.ai/research/the-stacks-project-formalized, 2026-11-04) [read].**
- "Today, Axiom is releasing our Lean formalization of the entire Stacks Project", about 16 million lines over the roughly 7,500-page text.
- Made by "coordinated swarms of AI agents capable of translating, proving, and integrating thousands of theorems in parallel"; statement faithfulness is checked "through multi-agent auditing, semantic cross-checks against the source text", with targeted human audits of foundational definitions and landmark theorems.
- It reports "dozens of statements in the Stacks Project that required local refinement", with counterexamples formalized.
- Johan de Jong asked that AI-generated comments and pull requests not be sent to the upstream Stacks repository.

**2. stacks.axiommath.ai [part].** The page's counters did not render; its metadata gives 62,975 Lean files, 663,090 declarations and 15.8M lines. Per tag it shows the Lean source, the statement, Lean references, "Used in Lean by", natural-language citations and "Cited by". The graph view colors edges by kind: Lean, natural language, or both. Tags already in Mathlib are green; tags judged not to apply to Lean are red. Libraries built on it: the Weil conjectures, Faltings' theorem and the minimal model program, each in its own repository.

**3. AxiomMath/Stacks at ea58435 (2026-11-29) [read: README, LICENSE, CONTRIBUTING listing, `formalization.yaml`, `lakefile.toml`, `lean-toolchain`, the file list, all of StacksCore, one StacksFrontier file].**
- **License:** Apache-2.0. The README notes that the Stacks Project itself is under the GNU FDL.
- **Toolchain:** Lean v4.36.0 on Mathlib 6c9a0a0. `lake exe cache get` then `lake build`; "about 64,000 modules, so a full build takes a long time and a lot of memory".
- **Two tiers:** `StacksCore` (441 files, 37,158 lines, 1.8 MB) is human-reviewed. `StacksFrontier` (63,769 files) "builds and is axiom-clean" and each statement "was checked against its Stacks tag, but it has not yet had human review". Measured here: Core holds about 0.2% of the claimed 15.8M lines.
- **Tags in code:** `@[stacks TAG]` on a declaration, `add_to_stacks TAG` on a Mathlib declaration, a comment when a declaration covers only part of a tag, and `#stacks_tags` to list them. Also `@[ega "IV 7.8.3"]` and `@[sga ...]`. StacksCore carries 205 distinct tags in `@[stacks]` attributes and 693 `add_to_stacks` registrations over 361 distinct tags (E541 counted the registrations; E540 gave the distinct count as the number of registrations).
- **Metadata:** `formalization.yaml`, schema v0.4 of mathlib-initiative's `formalization.yaml` (a YAML description of a formalization project): sources with the Stacks commit formalized (a5811b2), scope, `sorry_count: 0`, axioms `[propext, Classical.choice, Quot.sound]`, automation (`AxiomProver`, autonomous and manual), review status "self-assessed", and alignment entries (source tag, Lean name, module, status).
- **Frontier layout:** by subject, mostly `AlgebraicGeometry` (44,627 files), then `CategoryTheory` (5,511), `RingTheory` (4,284), `Algebra` (3,311).

**4. The Stacks Project: stacks/stacks-project at a04446e (2026-07-28) and stacks.math.columbia.edu (/about, /tags, /contribute, /tag/0001, /recent-changes) [read].**
- An open reference on algebraic stacks and the algebraic geometry they need, maintained by Aise Johan de Jong since 2008, over 7,500 pages (Wikipedia, 2024).
- **License:** GNU Free Documentation License 1.2 (`COPYING`).
- **Tags:** four characters, digits and capital letters, permanent ("we will never change the tag"); `tags/tags` lists `tag,full_label`, where the label is the chapter file and the LaTeX label (`00DV,algebra-lemma-NAK`). Measured: 21,446 tags in 119 chapter files of 27.7 MB of LaTeX.
- **Natural-language dependencies**, measured here by attaching every `\ref` to the most recent `\label` in its file (so a proof's references land on its statement): 53,265 distinct tag-to-tag edges from 58,211 references, 19,135 tags on at least one edge, 507 references not resolved. Most cited: 02QL (229), 00DV, Nakayama's lemma (121). The edge list is 533 KB, 174 KB under zlib -9.
- The site lists an API page (`/api`), not read.

**5. AXLE, the Axiom Lean Engine: Xin et al., arXiv 2606.26442v1 (2026-06-24) [part: first half verbatim, the rest as a summary]; docs at axle.axiommath.ai/v1/docs [read]; AxiomMath/axiom-lean-engine [read: repository page].**
- A hosted service for Lean 4 "proof manipulation, extraction, and verification". Public since 2026-03-05 (v1.0.0); v1.7.0 on 2026-08-12. The paper says it is free and has served over 500 million requests. Anonymous callers get 10 active requests, key holders 20.
- **Clients:** a Python SDK and CLI (`axiom-axle`), an MCP server (`axiom-axle-mcp`), a web console and plain HTTP. The client repository is MIT. No server code was seen [inf: the service is closed].
- **Tools (16):** `verify_proof`, `check`, `extract_decls` (and `extract_theorems`, to be deprecated), `extract_proof_states`, `rename`, `theorem2lemma`, `theorem2sorry`, `merge`, `simplify_theorems`, `repair_proofs`, `have2lemma`, `have2sorry`, `sorry2lemma`, `disprove`, `normalize`.
- **`extract_decls`** returns, per declaration: name, kind, signature, body, source lines, "a stable type hash", whether it contains `sorry`, proof length and tactic counts, messages, and dependencies at three levels: type, value (including constants the elaborator adds) and syntactic.
- **Environments:** each request names a Lean version paired with a Mathlib snapshot. Each request runs in its own sandboxed process, with no network and no writes. `verify_proof` rejects `sorry`, axioms outside `propext`, `Quot.sound` and `Classical.choice`, a type that differs from the stated one, and `unsafe`.
- **Speed (the paper's):** `verify_proof` median 0.97 s against 10.1 s for SafeVerify and 95.7 s for Comparator on 1,000 production requests; about equal to Kimina Lean Server on 5,000 workbook proofs (1.05 s against 0.75 s median, the same verdicts), and five times faster than calling Lean directly.
- A v1.1.0 note dated April 1 says AXLE is moving to Rocq as "AXRE"; the docs and the paper still describe Lean [inf: an April Fools' note].

**6. Axiom Math, the company [read: Reservoir's Putnam2025 page, Axios 2026-05-26, Data Phoenix, axiommath.ai/engineering; part: Sacra, behind a paywall].**
- San Francisco, founded 2025, chief executive Carina Hong; Hugh Leather and Shubho Sengupta in its leadership; Ken Ono its "founding mathematician" (Axios). Funding figures disagree between sources (Sacra: a $64M seed in October 2025 and over $100M at $1.5B in February 2026; Axios: $200M at $1.6B announced in March), so none is used here.
- AxiomProver, its multi-agent Lean prover, is closed. Its Putnam 2025 solutions are public under MIT: 8 of 12 within the exam, all 12 in the days after (Reservoir).
- Also released: a formalization of the classification of finite simple groups (about 43.1M lines, Apache-2.0 per Data Phoenix, not checked in its repository) and Axplorer, an open tool for finding constructions (license not seen).
- Caveat, Data Phoenix: "No independent full rebuild or line-by-line expert audit of either complete repository was identified", so counts, coverage and fidelity "remain company claims"; Lean's kernel does not by itself show that a statement matches the intended mathematics.

## Already the same in ikam

- Permanent identifiers that outlive moves: Stacks tags are to the text what content ids are to ikam's bytes, and both keep a removed item's record.
- A graph with edges of several kinds over one set of nodes: the Axiom site's Lean, natural-language and both edges are the kind of labeled edges `graph.rs` already stores.
- YAML that describes a project's sources at pinned commits: `formalization.yaml` and ikam's build specs have the same shape.

## Hypotheses

Each is planned and would be a build-spec or search-spec field, off by default, with today's results unchanged when it is unset. The Stacks text (GFDL 1.2) and the Lean library (Apache-2.0) are loaded at run time from a source the spec names, at a pinned commit, and never committed here.

**H1. The Stacks Project as one graph (sources 2, 3, 4).** Planned as **E541**.
- Change: a build-spec source kind that loads `tags/tags` and the chapter files of a Stacks checkout, and a second that loads a Lean library's files, both at a commit the spec pins. Nodes: tags, Lean modules and Lean declarations. Edges: natural-language references (tag to tag), Lean imports (module to module), and `formalizes` (declaration to tag, from `@[stacks]` and `add_to_stacks`). Each tag's statement and proof is a fragment; each chapter file is a render over its fragments. A linked `formalization.yaml` is lowered into the same graph: its pinned sources, status and alignment entries become nodes and edges.
- Measure: build time and peak memory; stored bytes against zstd with a trained dictionary for the LaTeX and the Lean text; the time to slice a tag's dependency closure (00DV, 02QL) against reading every chapter; and the stored bytes and time to move from Stacks a5811b2, the commit Axiom formalized, to a04446e.
- Expected: a closure slice in milliseconds; the move between commits writes only the fragments that changed [inf].
- Status: measured in E541 (see the log). One graph from a `Load` spec with two loaders, 53,265 citation and 1,155 formalization edges; a closure in 0.7-150 ms against 140-179 ms for parsing every chapter; the move from a5811b2 to a04446e stores 42.5 KB of new input and names 147 changed tags and 26 Lean declarations to recheck. Not yet: chapters as renders over their spans, `formalization.yaml` in the graph, StacksFrontier.

**H2. A labeled search task: a Stacks statement to its Lean declaration (sources 3, 4).** Planned as **E543**, after E541.
- Change: an example that reads E541's graph and asks, for every tag with a `formalizes` edge, its statement as the query over all Lean declarations, then the reverse. Ground truth is the tag attribute. Tag strings are removed from both sides first, since StacksCore docstrings name their tag ("**Stacks 09I8**"). A second task asks for the tags a statement's proof cites, with E541's reference edges as ground truth.
- Measure: recall at 1, 10 and 100 and MRR, for BM25, vectors (WordLlama and the embedders a spec names), fusion methods (E535) and one step of graph expansion over reference edges.
- Expected: BM25 is weak across the two notations (`IsLocalRing` against "local ring"); vectors and fusion do better; graph expansion helps the citation task most [inf].
- Status: measured in E543 (see the log). BM25 is the strongest single method and WordLlama vectors the weakest, but their convex fusion is best: the true declaration first for half of the 212 statements (0.500, BM25 0.420) and in the first 10 rows for 62%. From a declaration's doc comment and signature, its statement comes first among 21,437 tags for 30% and in the first 10 for 64%; the whole declaration, proof included, does worse (21% and 53%). The graph step adds 1-3 points of recall at 10. For citations the chapter position finds more than any text method, and the two together find 42% of cited tags in 10 rows and 67% in 100. Not yet: other embedders, a reranker, elaborated Lean signatures.

**H3. An AI-written Lean library as a dedup corpus (source 3).** Planned as **E542**, alongside E541.
- Change: none in the kernel. Commit StacksFrontier's 63,769 files as a downstream corpus (not part of the fixed benchmark) and compare with zstd and a trained dictionary, and with `git`'s pack of the same tree.
- Measure: stored bytes, ingest rate and peak memory at about 0.8 GB of text [inf: 15.8M lines at Core's 49 bytes a line]; how many slices the matcher finds repeated across files; how many statements repeat after normalizing names.
- Expected: agent-written code repeats imports, instances and proof scripts, so ikam's dedup gains more over zstd here than on the md corpus [inf].
- Status: open.

**H4. Checks as stored applied functions, rerun only where a change reaches (sources 3, 5).** Planned as **E544**.
- Change: `verify.backend: none | lean | axle`, default `none`. A check is an applied function of an environment (Lean version and Mathlib commit) and a file's content, whose verdict and extracted declarations are stored keyed by both ids, as `ikam-compute` stores evaluations. Lineage (E429) reruns only checks whose transitive imports changed. AXLE's `extract_decls` output, or Lean's own, adds the declaration-to-declaration use edges and a type hash per statement, which finds repeated statements exactly rather than by text.
- Measure: how many modules a Mathlib bump invalidates against one Frontier edit; verdict reuse between Stacks commits; time per module against `lake build`.
- Status: open. `lean` needs a Lean toolchain where it runs; `axle` sends Lean files to a hosted service whose terms were not found. Either waits on the owner.

**H5. Fidelity as claims, for a review queue (sources 1, 3).** Planned as **E545**, after E543.
- Change: a claim `declaration formalizes tag` per alignment, weighted by measured agreement between the tag's text and the declaration's statement (E543's retrieval score). Frontier tags whose own declaration does not rank first come out as a list to review first.
- Expected: useful only if E543 ranks the true declaration first for most tags [inf].
- Status: E543 ranks it first for about half (0.500 with convex fusion), so a review queue would hold about half the tags.
- Status: open. Low priority.

## Not borrowed

- AxiomProver and the agent swarms: closed, and proving is not ikam's job.
- AXLE as a dependency of the kernel: a hosted service. At most the optional backend in H4.
- The Stacks text or the Lean code in this repository: both are loaded at run time only.
- Anything sent upstream to the Stacks Project, given de Jong's request.
- The "Treemap City" graph view: the explorer could draw one later.

## Unknowns

- StacksFrontier's quality: human review covers StacksCore only, and no independent audit was found. Its counts (15.8M lines, 663,090 declarations) were not reproduced here, since only its file list and one file were fetched.
- The reference graph above is approximate: references are attached to the latest label in a file, and Lean use edges need elaboration (H4).
- Not read: the AXLE release post (navigation only), AXLE's terms of use, the second half of the AXLE paper verbatim, the Stacks site's `/api`, de Jong's 2026-10-21 post, the CFSG repository, and two critical pieces (MLQ.ai and a Medium post) whose pages failed.
- Axiom's funding figures conflict between sources.
