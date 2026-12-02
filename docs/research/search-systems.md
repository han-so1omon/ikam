# Research note: search on object storage (Kosha, turbopuffer, Quickwit, Lance) and hybrid ranking (OpenSearch, Qdrant, Vespa, Milvus), E529 (2026-11-29)

**[read]** means the text was read in this session at its own page or in its own repository. **[part]** means only part of it came back. **[inf]** means my own inference. OpenResearch (`orx`) is not available in this environment, so sources were found with web search and read at their own pages.

The earlier note on `exp/259-fusion-tune` (`docs/research/search-engines.md` there; that branch shares no root with main) already covers Tantivy 0.24's postings, skip data and block-max WAND, HNSW, FreshDiskANN, the SPFresh abstract, Bruch et al. on fusion functions and ACORN on filters, with E251 to E259's results. This note builds on it and does not repeat it.

## Question

What do Kosha, turbopuffer, OpenSearch and similar engines do that ikam's search should borrow? The gaps they bear on, from the log:

1. **Keyword cost grows with list length.** BM25 scores every posting of every query term (E324; E338 made the sum dense). That is 0.15 ms a query at 11,384 READMEs, but it has not been measured at millions of rows or on long questions such as OfficeQA's 90 over 115,329 pages (E500, unmerged).
2. **Vector memory.** `db serve` holds every row's vector or code in memory: 1.7 GB exact and 1.9 GB with HNSW at 1M rows of 384 dimensions, and HNSW takes 400 to 797 s to build (E389).
3. **Scopes.** A search is scoped by key prefix only. Any other condition is applied to the results, which loses rows when the condition is tight (E254, synthetic).
4. **Fusion settings.** Fusion is convex min-max or RRF (`fusion.rs`), and the best alpha moves with the kind of query (E259).
5. **Cold reads.** A stored content is read whole to check its id (E124), so a cold query reads every list it touches in full. This matters if the store moves to object storage (`store-backends.md`, S6 and S9).

## ikam today (read in code at main 437aef6)

- **BM25** (`bm25.rs`): Lucene's idf, `K1` 0.9 and `B` 0.4, or other weights per query (E349; search specs, E501, unmerged). The whole index stores postings as row-number deltas and tf. `Bm25View` keeps one graph node per term whose postings content is `{ key tf dl }` sorted by key. `Bm25Live` adds a delta graph folded into the base past `merge_rows` (E329). Every posting of every query term is scored; there is no WAND or MaxScore.
- **Vectors** (`vectors.rs`, `hnsw.rs`): an IVF view with int8 codes, exact rescoring of the best `rescore`, and centroids that stay as trained (E253, E325); HNSW in memory with optional int8 codes (E332, E334); exact scoring below about 20,000 rows. Embeddings are cached by content id (E255).
- **Fusion** (`fusion.rs`): `convex` (min-max, alpha) and `rrf` (k). The served fused route takes the top 100 of each list (`FUSE_DEPTH` in `dbsearch.rs`; since E535 a spec's `search.fusion.depth`, 100 by default).
- **Storage:** content-addressed objects and refs moved by compare-and-swap, on files, packs or key-value engines (`backends.rs`).

## Sources read

**1. Kosha (github.com/decover-tech/kosha at a08a4fb: README, DESIGN.md, CHANGELOG, `kosha-vector-spfresh` and `kosha-segment` sources, `kosha-query/src/two_tier.rs`) [read].**
- **Which Kosha:** this one is a Rust search engine on object storage (BM25, kNN and hybrid), Apache-2.0 (LICENSE [read]), version 0.2.0 released 2026-11-28 with a post titled "Introducing Kosha: Open source search for AI agents". The other projects of that name found (a Python package and an ML data store) are not search engines [inf: the one meant].
- **Storage:** immutable segments on object storage (doc store, inverted index, vector index with offsets, doc vectors, columnar filters, a JSON footer) and a namespace manifest replaced by compare-and-swap. The write-ahead log is local, or on S3 through conditional PUTs with group commit.
- **BM25:** block-max WAND. Each block keeps the Pareto frontier of (max tf, min field length) pairs over its postings, and the bound is computed at query time from it, so it holds for any k1 and b. Statistics are namespace-wide. Segments are visited by their ceiling, with one top-k floor shared across them. Document reordering by recursive graph bisection (BP) exists, off by default. A two-tier head/tail impact index is research.
- **Vectors:** a SPANN/SPFresh cluster index per segment. Lists are split by balanced 2-means and kept balanced by split, merge and reassign (LIRE). Triangle-inequality radii skip clusters that cannot hold a better row. Entries are i8, rescored with f32. A RaBitQ module rotates vectors with a randomized Hadamard transform before 1-bit coding.
- **Filtered kNN:** filters become a document set per segment first. When at most 50,000 documents pass namespace-wide, or at most 1% in a segment, scoring is exact; otherwise the probe budget widens by 1/selectivity, capped at 8x.
- **Filters** are columnar: a dictionary plus a roaring bitmap per value, and zone maps per 4,096 rows.
- **Cold BM25 query:** 3 round trips (scaffolding, posting spans, a page of documents), with a span cache and warming driven by use.
- **Hybrid:** RRF (k 60) over global ranks, a rescore window, and a rerank hook.
- **Its benchmarks** (README): 10M MS MARCO passages, BM25 warm p50 29 ms with its cache off; kNN over 10M vectors of 1,024 dimensions, p50 88 ms at recall@10 0.90. No matched comparison with another engine.

**2. turbopuffer (turbopuffer.com: architecture, vector, query (about half) and full-text docs; posts on ANN v3, native filtering and full-text search v2) [read; query doc part].**
- **A hosted, closed service** (a customer-cloud deployment is offered). Only the ideas in its public pages are usable.
- **Storage:** per namespace, a write-ahead log and an index (centroids, cluster files, a filter index) on object storage, cached on NVMe and in memory. The log takes about one group-committed entry a second per namespace. Rows not yet indexed are searched exhaustively, so reads are strongly consistent by default.
- **Cold queries:** 3 to 4 round trips, about 400 ms; an S3 GET's p50 is 63 ms. Vector queries: warm p50 14 ms, cold 874 ms (its pages give this for both 1M and 10M rows).
- **ANN:** an SPFresh-based centroid tree with a branching factor of about 100, RaBitQ 1-bit codes (16 to 32x smaller), and under 1% of candidates rescored at full precision. ANN v3: 100 billion 1,024-dimension vectors at 200 ms p99 and 1,000 queries a second.
- **Native filtering:** an attribute index keyed by (value, cluster) to a bitmap of rows in that cluster, so a query visits the nearest clusters that hold at least one passing row.
- **Full-text v2:** postings in blocks of about 256 (128 to 512) per key-value pair of an LSM on object storage, bitpacked in frames of 128 (741M postings a second a core), each posting carrying its BM25 weight, block-max scores, and a vectorized MAXSCORE. MS MARCO v1 (40M) went from 51.6 GiB to 5.22 GiB. On 5M Wikipedia pages at k 100, "lord of the rings" fell from 75 to 6 ms and a long query from 174 to 20 ms. BM25 k1 1.2, b 0.75.
- **Query:** `rank_by` vectors, BM25, sparse vectors or attributes; up to 16 subqueries in one atomic multi-query; RRF and model reranking on the server.

**3. OpenSearch (opensearch.org neural sparse post, first published 2023, updated 2025 [read]; Geng et al., arXiv 2411.04403v2 [part, to section 5.4]).**
- **Document-only sparse retrieval:** documents are expanded by a learned sparse encoder at index time; queries are only tokenized, with no model at search time. On 13 BEIR sets plus Amazon ESCI, avg NDCG@10 is BM25 0.419, dense TAS-B 0.41, hybrid 0.45, bi-encoder sparse 0.492 and document-only 0.462 (the table's columns are misaligned on the page, so the mapping is inferred). P50 on 1M MS MARCO v2 passages: BM25 8 ms, TAS-B 56.6, bi-encoder 176.3, document-only 10.2 ms. Index size on 8.8M passages: BM25 1 GB, TAS-B 65.4 GB, document-only 6.8 GB.
- **Geng et al.:** an IDF-aware penalty and ensemble distillation lift an inference-free sparse retriever to BEIR avg NDCG@10 50.35 (BM25 44.48, SPLADE++ 50.56), at "client-side latency only 1.1x that of BM25".
- **Not read:** the disk-based vector search, binary quantization, normalization processor and RRF pages returned only the site's navigation. The site's footer calls OpenSearch Apache 2.0.

**4. Qdrant (hybrid queries, vector search filtering) and Vespa (phased ranking) docs [read].**
- **Qdrant:** a query prefetches lists and fuses or rescores them. RRF's default k is 2 (zero-based ranks); weighted RRF since 1.17. DBSF maps each list's scores by (s − (μ − 3σ)) / 6σ over its top results. Its guide: weighted RRF when there is an evaluation set, DBSF when the scores are trusted, plain RRF otherwise. Multi-stage: prefetch 1,000 by cheap vectors, rescore 10 by full ones.
- **Qdrant filters:** filterable HNSW adds edges per indexed payload value; the planner scores exactly below `full_scan_threshold` (10,000 KB); ACORN is an option (`max_selectivity` 0.4).
- **Vespa:** a cheap first phase on every hit, a second phase on the top 100 per node, a global phase on the top 100 after merging; `normalize_linear` and `reciprocal_rank` (k 60).

**5. Milvus (sparse inverted index docs) and Zilliz (BM25 function, full-text search) [read].** `inverted_index_algo`: DAAT_MAXSCORE (the BM25 default), DAAT_WAND, TAAT_NAIVE, BLOCK_MAX_MAXSCORE, BLOCK_MAX_WAND and SINDI. MaxScore is advised for large k or many terms, WAND for small k and short queries. `drop_ratio_search` skips the smallest values (approximate). TF and length normalization are stored at ingest and idf is applied at query time.

**6. Tantivy 0.26.1 `postings/skip.rs` [read]; Dimopoulos, Nepomnyachiy and Suel, "Optimizing Top-k Document Retrieval Strategies for Block-Max Indexes", WSDM 2013 [part].**
- **Tantivy** keeps one block-max pair per full block, (fieldnorm id, tf capped at 255), and scores it with the query's BM25 weight. The last, varint-coded block has none.
- **The paper** (GOV2, 25.2M pages, top 10, 64 postings a block, one core): WAND 75.43 ms against MaxScore 34.17; block-max WAND 27.44, block-max MaxScore 32.77, their optimized variant 25.95, hierarchical block maxima 24.47.

**7. Lance (its file-format paper, arXiv 2504.15247 [part, first half]; its README [read]) and Quickwit (architecture docs 0.9; "Quickwit 101", 2023 [read]).**
- **Lance:** small values in mini-block chunks of 4 to 8 KiB (at most 4,096 values); values of 128 bytes or more full-zipped with a repetition index, for at most 2 IOPS a random read. S3 is "generally limited to tens of thousands of IOPS" and reads under about 100 KB gain nothing. Versions, tags and branches; IVF_PQ and BM25 indexes.
- **Quickwit:** splits on object storage, each with a hotcache under 0.1% of its size (about 10 MB for 15 GB) at a footer byte range recorded in the metastore, so a searcher opens a split in under 60 ms. A cold search reads the metastore, then per split the hotcache, the posting ranges and the postings. Splits go from Staged to Published. Its docs now say "Quickwit joins Datadog".

## Already the same in ikam

- **The unindexed tail searched exhaustively** (turbopuffer, Kosha's WAL) is `Bm25Live`'s delta (E329) and the deferred kv fold (E368).
- **Immutable segments and a manifest moved by CAS** (Kosha, Quickwit, Lance) are content objects and refs.
- **Staged then published** (Quickwit) is objects first, the ref last.
- **The analysis chain recorded with the index** (Kosha's footer) is E344's analyzer byte and E501's spec.

## Hypotheses

Each would be a search-spec field (E501), off by default with today's results bit for bit, so it is set per build or per query and not coded into the kernel.

**H1. Exact pruning for BM25 (sources 1, 2, 5, 6).** Measured in **E530**.
- Change: `Pruning { None, MaxScore, BlockMax }` on the loaded index and the served view, and `search.bm25.pruning: none | maxscore | block-max` in a search spec. Per term and per block of 128 postings, bounds from (max tf, min row length), so they hold for any k1 above 0 and b in [0, 1]. Document at a time over today's lists, sorted by key. `block-max` is block-max MaxScore, not block-max WAND.
- Result: every result the same, keys and score bits. MaxScore at 1M rows and k=10 is 6 to 9 times faster (3.2 to 0.5 ms for two words, 8.5 to 1.2 ms for eight); on the served view at 11k READMEs 1.3 to 1.9 times faster. On a small loaded index at k=100 it is slower than the dense sum. Block-max skipped almost nothing on rows in key order.
- Status: kept as an option, off by default. Block-max waits on H9 (on H2's blocks it skipped no group, E531); with H9's order it still skipped nothing (E538).

**H2. Blocked, bitpacked postings (sources 2, 6; exp/259 note, hypothesis 1).** Measured in **E531**.
- Change: `search.postings.layout: records | blocks`, with `search.postings.block`, `group_bytes` and `row_keys`. Blocks of 128 row gaps, tf and row lengths, bitpacked, behind a header with a skip entry each and the H1 frontier; blocks grouped into contents of about 64 KiB, read only when a query needs one; keys front-coded so a query turns only its k rows back into keys. A live view marks edited base rows and a fold builds afresh.
- Result: every result the same, keys and score bits. 25 to 45% smaller, not several times. Long queries on the served view 2 to 5 times faster at p50 (100k rows, eight words, k=10: 13.7 to 2.7 ms) and their p99 far lower; two-word queries with MaxScore faster on records. Updates 9 to 18% slower, folds 13 to 42 times faster.
- Status: kept as an option, off by default. Block-max skipped no group on blocks either, nor with H9's order (E538).

**H3. A cluster index kept balanced by SPFresh's split, merge and reassign (sources 1, 2).** Measured in **E532**.
- Change: `search.vectors.index: server | clusters`, with `list_rows`, `replicas`, `slack`, `probes`, `rescore`, `reassign`, `fold` and `writes`. Lists by nearest centroid as contents with a log of changes, boundary rows in up to two lists, centroids and the table of lists in memory, lists read when probed and the best candidates rescored exactly. The planned `ivf` and `hnsw` values were left out: the server's flags choose those.
- Result: at 1M of E389's rows through `db serve`, 23.7 ms a query against exact's 168 ms at the same recall, 98 MB live against 1,742 MB (810 MB resident just after the build, freed memory the Linux allocator kept), first query 137 s. At 100k slower than exact. After half the rows drift, recall 0.956 at 16 probes where a trained IVF view gives 0.831.
- Status: kept as an option, off by default. Open: keeping the index across restarts, giving the build's memory back, and real vectors (OfficeQA's pages, on the Mac).

**H4. RaBitQ 1-bit codes with exact rescoring (sources 1, 2).** Measured in **E533**.
- Change: `search.vectors.codes: int8 | rabitq` with `search.vectors.code_seed`, for E532's cluster index: each list keeps 1-bit codes against its centre beside its int8 codes, a query scores the 1-bit codes and rescores the best `rescore` exactly. The planned `f32` value was left out (the index rescores exactly already), and IVF and the server's exact index were not given codes, since only the cluster index reads a list at a time.
- Result: 56 bytes a row at 384. At 16 probes, int8's recall needs 100 rescored on LSA text vectors (0.971 against 0.974, 4.7 against 8.1 ms, 43% of the bytes read) and 200 on E389's rows (0.985 both, 15.4 against 19.3 ms); with int8's 20 rescored, recall falls 0.1 to 0.45. 256-wide vectors lose a little more at 100 rescored, nothing at 200. The store holds 25% more, since the int8 lists stay for splits and merges. The RaBitQ paper itself was not read.
- Status: kept as an option, off by default. Open: keeping only the 1-bit codes (lists a seventh of the bytes; splits would read exact rows), the popcount scorer in the index (3 to 33% faster in flat scans), and real embeddings on the Mac.

**H5. Filters planned per query (sources 1, 2, 4; exp/259 note, hypothesis 6).** Measured in **E534**.
- Change: `search.filter.plan: post | exact | auto` (default `post`), with `exact_below`, `choose: count | bytes`, `widen_cap` and `lists: nearest | passing`; a filter is one or more key prefixes that must all hold, given to `vsearch` and fused `search` as `filter=`. `auto` scores the passing rows exactly when few pass or when their vectors are no more bytes than the codes a search inside would read, else searches E532's cluster index with wider probes, admitting only passing rows. The planned per-list bitmaps were not stored: `lists: passing` finds the lists holding a passing row from the index's graph of rows instead.
- Result: on E389's rows (200,000), recall@10 0.989 to 1.000 from 50% to 0.1% passing, where `post` falls from 0.991 and 0.906 to 0.009; 2.5 times `post`'s time at half the rows, 9.7 times at 10%, 1.6 times at 1% and 5 times faster at 0.1%. On LSA text vectors (11,000) all plans but `post` reach 1.000, faster than `post` below 10%. Wider probes alone fall to 0.90 at 0.1%; a fixed count of 2,000 chose the slower plan at 2,073 rows, while the bytes rule chose the faster plan, or one within 15% of it with full recall, at every share.
- Status: kept as an option, off by default. Open: per-list bitmaps stored with the lists, conditions other than prefixes, 1M rows and real vectors on the Mac.

**H6. More fusion methods and a rescore window (sources 1, 2, 4; exp/259 note, hypothesis 5).** Measured in **E535**.
- Change: `search.fusion.method: convex | rrf | dbsf` (rrf weighted by `alpha`, which replaces the planned `weighted-rrf` and `weights`), with `alpha`, `rrf_k`, `depth` (the old fixed 100) and `window` (in place of `search.rank.rescore_window`). The default fuses as before, byte for byte.
- Expected: one DBSF or weighted-RRF setting lands closer to each task's tuned convex result than one alpha did in E259.
- Result: on 12,000 PyPI READMEs with LSA vectors (weak against BM25), the weight mattered far more than the method: best alpha 0.6 to 0.9, and one convex alpha (0.9) came within 0.009 nDCG@10 of each case's tuned convex, as close as one DBSF setting (0.010) and closer than weighted RRF (0.019). Depth and a window moved means by 0.006 or less.
- Status: kept as an option; with real embeddings (the Mac) still open.

**H7. Fewer round trips on a cold query (sources 1, 2, 7; `store-backends.md` S6, S9).**
- Change: a small footer object per index view (term ranges, list offsets, centroids) named in the view's root, and ranged reads with verified ranges.
- Measure: round trips and bytes per cold query against a store with an R2-like delay.
- Status: open; waits on ranged reads (S9).

**H8. Document-only learned sparse terms (source 3).**
- Change: `search.terms.expand: none | <model>`: rows expanded at index time and scored by the inverted index, queries only tokenized.
- Needs a model's weights on the Mac (never committed) and the owner's choice of model.
- Status: open.

**H9. Row reordering by recursive graph bisection (source 1).** Measured in **E538**.
- Change: `search.postings.order: keys | bisection` on a blocks view, with `bisection_rounds`, `bisection_leaf` and `bisection_min_df` (20, 32 and 2). BP renumbers the rows at each build and fold; the row map stays in key order, and maps from row to rank and back keep ties and results in key order.
- Result: every result the same, keys and score bits. Log-gap bits a posting 15 to 20% fewer at the READMEs and 45% on rows written to have topics, but H2's blocks pack each block at its widest gap and BP makes gaps uneven, so packed gaps grew 1 to 6% and views were 2% smaller to 0.7% larger. Builds and folds 1.5 to 3.3 times as long, queries 1.2 to 2.6 times slower, and block-max still skipped nothing.
- Status: kept as an option, off by default. With H10's patched gaps it pays in bytes everywhere, by 0.9 to 3.5%, for builds 1.4 to 3.3 times as long and queries about 1.3 times slower (E539, each layout timed alone; E538's 1.2 to 2.6 times came from runs that timed key order first). Still off: row lengths, kept with every posting, are the larger share left.

**H10. Patched gaps for blocks (PFor; from E538's finding).** Measured in **E539**.
- Change: `search.postings.gaps: packed | patched` on a blocks view. Each block packs its gaps at the width that takes fewest bytes and keeps the wider gaps' high bits after them with their places, only where the block gets smaller; its skip entry marks it. PFor is Zukowski et al. (ICDE 2006); Yan, Ding and Suel (WWW 2009) paired such codes with reordered documents (neither read in this session).
- Result: every result the same, keys and score bits; queries, builds and folds unchanged within noise. Views 0.3 to 1.0% smaller in key order and 1.1 to 3.5% with H9's order, two thirds to three quarters of E538's estimate, since gaps are a quarter (READMEs) to over half (topic rows) of a posting's bits and postings half or less of a view's bytes.
- Status: kept as an option, off by default; a candidate for the blocks default.

## Not borrowed

- turbopuffer's code is closed; only its published ideas are used.
- Cluster services (Quickwit's metastore on PostgreSQL and its membership protocol, OpenSearch's plugins): ikam is one process over refs.
- Lance's file format as a whole; its IOPS targets inform list and group sizes.
- Approximate keyword pruning (Milvus's `drop_ratio_search`) changes results. At most a later option.

## Unknowns

- OpenSearch's disk-based vector, binary quantization, normalization and RRF pages were not read (they returned navigation only).
- Every number above is its vendor's or authors', on their data and machines. None is reproduced here.
- The licenses of Qdrant, Vespa, Milvus, Tantivy, Lance and Quickwit were not checked in this session.
- Not read: the SPFresh and RaBitQ papers. Read only in part: the last part of Dimopoulos et al. and the second half of the Lance paper.
- Code copied from Kosha, rather than ideas, would carry its Apache-2.0 notice.
