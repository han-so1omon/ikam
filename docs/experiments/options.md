# Option space: what each optimization trades

The kernel makes most storage choices itself, by one rule: a plan costs its
stored bytes plus `read_weight` times the decode work its reads take (E036,
E069). Most "optimizations" are therefore not switches but plans the
planner may take when they pay at the caller's read weight. This page lists
what a caller can set, what is built in, and what was measured and could
become a setting. Numbers come from the experiment log; each row names its
entry.

## The one dial: `Repo::read_weight`

Stored bytes worth one decoded byte. It decides between every codec, group,
template, slice, derivation and container plan below.

| Workload | read_weight | Where |
|---|---|---|
| Heavy (1,000 read passes and 100 searches each a month, the cost score) | about 49 | bench `READ_WEIGHT` (E064, E069) |
| Default (`DEFAULT_READ_WEIGHT`) | 0.001 | `repo.rs` |
| Archive (2 reads a month, the north score) | about 0.00097 | bench `ARCHIVE_READ_WEIGHT` (E099) |

Low weights let slow codecs (xz, brotli, PPMd: E031, E033, E038), deep
derivations (programs, quotes, templates) and container rebuilds (E080) win;
high weights favour raw or zstd content that reads fast (E074). A
**profile** (heavy / balanced / archive) that sets the dial and the settings
below together is the simplest interface; today callers set the fields.

## Settings a caller has

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `read_weight` | 0.001 | bytes against decode CPU, for every plan | E069, E099 |
| `search_rate`, `search_sample` | 0 (no index) | a trigram index is stored only if it pays for that many searches per read pass | E065, E089, E094 |
| `proposed_order` | empty | an external content order (embeddings, an LLM) for grouping; used only when it saves bytes | E019; no effect in E051 |
| `slow_codec_max` (new, E109) | off (`usize::MAX`) | contents larger than this many bytes skip brotli when repack picks their encoding: repack time against the few percent brotli wins on large content | pandas repack 130 -> 82 s at 4 MiB, same bytes (brotli lost on its 23.6 MB tar); peak 791 -> 849 MiB; see below |
| `planner`, `plan_log` (new, E425) | off (`None`) | decision trees trained offline on the planner's own records (`experiments/learned-planner/`) skip grouping proposals and codecs they predict lose; every candidate is exact, so a wrong guess costs bytes, never a read; bench `--planner FILE`, `--plan-log FILE` | planning CPU over the 11 corpora 24.9 -> 17.4 s (md repack 1.6 -> 0.2 s, repo-history 8.3 -> 4.0 s), same bytes but 2 B on transcripts, north 0.3060 held, north repack CPU 70.8 -> 59.6 s; cost score 0.2345 / 0.2343 -> 0.2251 / 0.2277 |
| `short_records` (new, E104) | off | derivation records store 8-byte id prefixes and a builtin index: about a third less record bytes; reading resolves prefixes (a two-pass ledger build) | north 0.3035 -> 0.2793 (8%); cost score up about 4.5% on four runs with identical instruction counts (timing, not work); see below |
| `markup_layers` (new, E112) | off | a zip's text-heavy XML parts (docx body, sheets, slides) stored as one skeleton member and one text member, so their words compress with the same text in other formats; repack CPU to split and rebuild them | north 0.3035 -> 0.3005; cases one graph -4.0%, multiformat +1.4%, tables -0.2%; office corpus cost up (0.33-0.35 -> 0.40-0.46); single-type real office corpora -0.1% to +0.9% |
| `plain_db_events` (new, E229) | off | database events (`db_append`) stored as they are, without a slice or template plan search: append time against room a plan could save on similar rows | 2,000-row batches 368 to 140 us an event, same bytes on synthetic rows; with `object_templates` off 79 us; `ikam db serve --plain-events` |
| `db_range_drop` (new, E240) | off | a subtree or range remove drops its key range from the database's `kv` view a chunk at a time, chunks inside the range unread; same roots either way | 1M-row table remove 3,628 -> 93 ms, 54,630 -> 1,604 store reads |
| `put_column_block`, `db_append_block` (new, E241) | not used unless called | an append-only table's rows as one block of compressed columns: about 55 times fewer bytes than row events, one column scanned alone; rows arrive in batches and one row read decodes its block | 200.9 -> 3.65 bytes a row on generated rows; one-column sum over 1M rows 141 s -> 0.16 s |
| `views_build`, `views_update`, `view_rows`; `Mode::{OnRead, Stored, Incremental}` (new, E242) | not used unless called | named derived views with dependencies and row checks; incremental views update from their inputs' changes, at the cost of roots that depend on update history | 100k rows: 10 changes 115 ms incremental vs 46 s rebuilt; stored view read 14 ms vs 14 s on read |
| `joins_build`, `joins_update`, `join_rows`; `Arrangement`, `Join` (new, E243) | not used unless called | joins kept up to date from a batch of changes through indexes by join key, shared between joins; an update can cost more than recomputing when its changes reach many join rows | 20k rows: 10 changes 46 ms vs 372 ms recomputed; 1,000 changes 862 vs 395 ms |
| `JoinOpts { read_once, plain_writes, memo, recompute_above }`; `joins_update_with`, `join_recompute_with`, `join_rows_with` (new, E245) | all off | `read_once` decodes each content once per call; `plain_writes` stores derived join chunks plain, without the slice search; `memo` keeps the read memo for the whole update; `recompute_above` recomputes a join when a batch touches more than that share of its keys. `plain_writes` costs 1.7 to 2.1 times the bytes; the others cost none | 20k rows, 1,000 changes: 312 -> 133 ms with `plain_writes` + `memo`; `memo` alone 19 to 45% faster; `recompute_above` rarely pays with the others on
| `Repo::prune_diff` (new, E249, E250) | off | `graph_diff` walks both graphs a level at a time and skips subtrees both share, instead of listing every leaf; same changes either way | 10-change join update at 100k rows 41.4 -> 11.6 ms (reads 4,151 -> 668); little change at 1,000 changes
| `branch`, `merge_base`, `merge` (new, E265) | not used unless called | merge a branch: files three-way by path, the database by appending the other side's events since the fork; conflicts reported, nothing written; costs what the same append costs, so pair it with `needed_index` | 1M rows, 1,000 changes a side: 528 ms (needed_index) vs 8.2 s rebuilt; 9.0 s with defaults |
| `draft`, `drafts`, `promote_draft`, `discard_draft`; `Store::delete_ref` (new, E266) | not used unless called | a draft is a ref under `drafts/`: invisible to its target, promoted by a merge then deleted, or discarded so gc removes what only it reached; stores other than MemStore, FsStore and SharedStore refuse `delete_ref` | open 0.7 ms; promote 1.5 ms fast-forward, 5.5 ms merge (p50); 100 discarded drafts (1 MB) gone after one gc |
| `integrate::Integrator`, `Policy { min_events, max_lag }` (new, E262) | not used unless started | views kept current by a worker thread on a sibling handle: the writer returns after the append, readers see views a few passes behind or call `wait`; the worker shares the store lock and CPU with the writer, and nothing may gc while it runs | 100k rows, 200 single appends: 2.9 to 3.3 s against 27 to 31 s with views updated per append; lag p99 32 to 66 events |
| `repack_incremental`, `repack_incremental_with(ColdPassOpts { group })`; `Store::sync` (new, E268) | not used unless called; `group` off | a cold pass that re-encodes only what is new since the last pass (its roots kept under `meta/cold-pass`) with the store's dictionary; no new dictionary or templates, so a full repack can still find more; with `group`, new small contents are grouped: fewer bytes, slower reads and appends | 100k rows: first pass 43 s, 3.9 s after 2,000 appends, 1.9 s with nothing new (full repack 149 s at 20k rows); `group`: 13 to 34% fewer bytes, scans 4 to 12 times slower |
| `Repo::temperature_pass(TemperatureOpts { hot_commits, cold_read_weight })` (new, E263) | not used unless called | contents that only commits older than the newest `hot_commits` of each ref reach are re-encoded at `cold_read_weight`; cooled contents that are hot again go back to the repo's weight in the next pass; the cooled set is kept under `meta/cooled` | 200 files, 201 commits, writes at weight 48.8: 10 hot commits 3.76 MB against 7.09 (all heavy) and 3.28 (all archive); newest versions read 2.3 ms against 1.3 and 8.2 |
| `hot::HotRefs` (new, E264) | not used unless made | each open ref keeps its newest database and an E262 integrator for its views; `fork` shares the source's state (a ref and a thread), `merge` does not wait for views; state lives in memory, and nothing may gc while integrators run | 100k rows: fork 0.38 ms p50, 0 bytes; branch edits as fast as main's; merge while views lag 352 ms, same rows as after catching up |
| `Repo::plain_hot_writes` (new, E261) | off | writes skip the container, slice and template search (hints still tried) and store each content compressed as it is; the cold pass or a full repack plans later | 100k rows: batches of 100 p50 152 to 60 ms, single upserts 13.9 to 6.5 ms; after one cold pass 17% more bytes; a full repack does not restore database chunk sharing |
| `Repo::raw_hot_writes` (new, E680) | off | writes store each new content as it is, uncompressed, with no search and no proposed plan, and leave it out of the write-time slice index and sketches, so a later write's search does not find it; the cold pass or a full repack compresses it. For values read back soon or never (compute's cut values, `compute.steps.check_parts_raw`) | a 128 KB value costs its copy into the store, where compressing it cost about 750 us and indexing it about 400 us; a whole graph's cuts filed in about 0.2 ms, from about 1.7 ms |
| `Bm25::with_pruning(Pruning)`, `Repo::bm25_live_search_with` (new, E530) | `none` | a query's top k scores only the postings that can still reach it (`maxscore`: MaxScore; `block-max`: also skips blocks of 128 rows), from bounds on (tf, row length) that hold for any k1 above 0 and b in [0, 1]; the same rows and score bits | 1M rows loaded, k=10: 3.2 to 0.5 ms (2 words), 8.5 to 1.2 ms (8); 11k READMEs served 0.95 to 0.50 ms; loaded k=100 at 11k rows slower (0.16 to 0.28 ms, p99 0.34 to 0.98); block-max no gain on rows in key order; bounds 4 to 7 MB |
| `Bm25Spec::layout`: `Layout::Blocks(Blocks { block, group_bytes, keys })` (new, E531) | `Records` | a view keeps each term's postings as blocks of `block` bitpacked row numbers, tf and row lengths behind a header of skip entries and E530's bounds; blocks are grouped into contents of about `group_bytes`, read only when a query needs one, and keys are kept front-coded, `keys` to a content. A live view marks the base rows edited since its fold, and a fold builds afresh; the same rows and score bits | 11k READMEs 25.2 to 19.0 MB, 100k rows 52.5 to 29.0; served, k=10: READMEs summaries 3.14 to 1.69 ms, 100k rows 8 words 13.7 to 2.7 ms (p99 28.3 to 5.3); two words with maxscore slower (0.48 to 0.59 ms); 2 to 3 times the store reads; updates 9 to 18% slower, folds 101 to 7.9 s and 309 to 7.4 s |
| `Blocks::order`: `Order::Bisection(Bisection { iters, leaf, min_df })`, `bm25::bisection_order` (new, E538) | `Order::Keys` | a blocks view numbers its rows by recursive graph bisection (BP: rows that share terms get near numbers, `iters` rounds of swaps a level, parts of `leaf` rows or fewer left as they are, terms in fewer than `min_df` rows left out of the cost) instead of key order, and keeps two maps beside the row map, row to its key-order rank and back, so ties and results stay in key order; deterministic, the same order on any thread count; the same rows and score bits | 11k READMEs 19.0 to 18.6 MB, 12k PyPI 19.2 to 18.9, 100k topic rows 67.5 to 67.3, 100k synthetic rows 29.0 to 29.2; log-gap bits 15 to 45% fewer but packed gap bits 1 to 6% more; builds and folds 1.5 to 3.3 times as long; queries 1.2 to 2.6 times slower at p50 (E539, each layout timed alone: 0.96 to 2.54, median 1.31); block-max skips no more than maxscore |
| `Blocks::gaps`: `Gaps::Patched` (new, E539) | `Gaps::Packed` | each block of a blocks view packs its row gaps at the width that takes fewest bytes and keeps the wider gaps' high bits after them with their places (PFor), only where that makes the block smaller, so no block grows and packed views stay E531's byte for byte; the same rows and score bits | 11k READMEs 18.99 to 18.92 MB in key order, 18.60 to 18.40 with bisection; 12k PyPI 19.21 to 19.08, 18.92 to 18.70; 100k topic rows 67.48 to 67.30, 67.29 to 64.92; 100k synthetic rows 29.01 to 28.72, 29.22 to 28.47; builds, updates, folds and queries unchanged within noise |
| `Bm25Spec::writes`: `Writes::Slices`, `Writes::Plain` (new, E536) | `Planned` | while a view is built, updated or folded, its chunks are planned as slices only (`Repo::object_templates` off) or stored as they are (`Repo::plain_hot_writes` on), the repository's settings back after; `Planned` keeps the repository's own (`--live` already has no templates). The same graphs, roots and results | on today's defaults, a records fold 101.9 to 3.1 s (11k READMEs) and 317.6 to 8.2 s (100k rows) with slices, updates 16 to 25% faster, bytes +0 to 1%, query time the same; plain +3 to 19% bytes; under `--live`'s settings no change (folds 3.4 and 8.5 s already) |
| `clusters::ClusterSpec`, `Repo::clusters_build`/`clusters_update`, `ClusterIndex::search` (new, E532) | not used unless called (`list_rows` 1000, `replicas` 2, `slack` 0.1, `probes` 16, `rescore` 100, `reassign` 8, `fold` 0.1, `writes` plain) | a vector index of lists by nearest centroid, kept balanced as rows change (SPFresh: a list past twice `list_rows` splits by a balanced 2-means, under a quarter merges, the rows of the `reassign` lists nearest a split are placed again); boundary rows in up to `replicas` lists; each list one content of int8 codes plus a log of changes; a loaded index holds only centroids and the table, a query reads its `probes` lists and rescores `rescore` rows exactly | E389's rows, 1M: index 1.6 to 2.7 MB in memory, recall@10 1.000 at 4 probes, 8 to 10 ms; 100k: 0.92 to 0.96 at 4 probes, 0.99 at 16 (12.8 to 49.3 ms); 1,000 new rows 0.1 s (100k) and 3.1 s (1M) against an IVF view's 11 and 449 s; after drift 0.84 to 0.96 at 4 to 16 probes against IVF's 0.61 to 0.83; builds 5 s (100k), 67 to 141 s (1M) |
| `ClusterSpec.codes: Int8 \| Rabitq { seed }`; `rabitq::{Rotation, Query, Planes, Block}` (new, E533) | `Int8` (the lists' int8 codes, as E532) | 1-bit codes (RaBitQ): a row's residual from a centre, turned by a seeded rotation (random signs and a fast Walsh-Hadamard transform, three rounds, any width), kept as its signs plus two f32s, `⌈D/8⌉ + 8` bytes (56 at 384, 40 at 256). With `Rabitq`, each list written whole gets a second content of 1-bit codes against its centre, which a query scores (a table of 256 sums a code byte) before E532's exact rescoring; splits, merges and reassignment read the int8 codes, so the lists are the same either way, and an int8 index is byte for byte E532's. `Planes` (popcount over the query rounded to a few bits) is measured, not used by the index | 16 probes, at int8's recall: LSA text vectors, rescore 100: 0.971 against 0.974 at 384, 4.7 against 8.1 ms, 885 against 2,052 KB read; E389's rows (200k), rescore 200: 0.985 both, 15.4 against 19.3 ms; with rescore 20, 0.1 to 0.45 lower; stored 25% more, builds 40 to 70% longer |
| `filters::{Filter, FilterSpec, Plan, Choose, Lists}`, `Repo::filter_count`/`vectors_filtered_exact`, `ClusterIndex::search_where` (new, E534) | `Plan::Post` (keep what passes of the top `k` times `widen_cap`), `exact_below` 2000, `Choose::Bytes`, `widen_cap` 8, `Lists::Nearest` | a vector search kept to a filter, one or more key prefixes that must all hold (a row `base + S` passes when `F + S` is set, as marker rows do). `Exact` scores every passing item's vectors; `Auto` counts the passing items and scores them exactly when at most `exact_below` pass or (`Bytes`) when their vectors are no more bytes than the codes the search below would read, else reads `probes` times `rows / passing` lists of E532's index (at most `widen_cap` times) and admits only passing rows to rescoring, the nearest lists asked a batch at a time (`Nearest`) or only lists holding a passing row (`Passing`); no bitmaps are stored, so the index is unchanged | E389's rows (200k): recall@10 0.989 to 1.000 from 50% to 0.1% passing, where `post` falls from 0.991 and 0.906 to 0.009; 77 to 79 ms at 50% (post 31), 284 to 287 at 10% (29), 48 to 50 at 1% (30), 6 at 0.1% (27 to 30); LSA text vectors (11k) faster than `post` below 10%; `widen_cap` 2 and 4 lose recall at 10% and 1% |
| `fusion::FusionSpec { method, alpha, rrf_k, depth, window }`, `Method { Convex, Rrf, Dbsf }`, `dbsf`, `weighted_rrf` (new, E535) | `FusionSpec::default()`: convex, alpha 0.5, rrf_k 60, depth 100, window 0 (as `hybrid` and `db serve` fused before) | how a keyword and a vector list merge: convex (min-max per list), rrf weighted by alpha (0.5 is plain RRF) or DBSF (each list by its mean and three deviations, as Qdrant); `depth` rows read from each list; `fuse_filled` scores the fused top `window` again with the scores a list missed filled in | 12,000 PyPI READMEs, known items, topics and frameworks, LSA vectors at 64 and 384: best alpha 0.6 to 0.9; one convex alpha 0.9 within 0.009 nDCG@10 of each case's tuned convex, DBSF 0.9 within 0.010 (but 0.030 on R@100), weighted RRF k 10 within 0.019; at 0.5 convex loses up to 0.127, DBSF 0.153, plain RRF 0.323; depth 50 to 200 and a window move means by 0.006 or less; real embeddings not measured |

Reading accepts every stored form whatever the settings, so a setting can be
changed on an existing store; the next repack re-plans under it.

## Built in, chosen by the planner

| Optimization | What it buys | What it costs | Log |
|---|---|---|---|
| zstd at level 19 for stored objects | smaller objects | slower repack (plans are measured at level 3, stored at 19) | E030 |
| Shared trained dictionary (one) | small objects compress against common content | dictionary bytes; a 1 MiB cap and two clustered dictionaries did not pay | E003, E078, E079 |
| Small contents grouped (64 KiB solid groups, blocked for range reads) | context across small files | reading a member decodes the group up to it; 4 MiB groups were rejected by read pricing | E016-E020, E037, E082 |
| Related content as zstd context | near-duplicates stored as deltas | decode needs the context | E057, E084 |
| Slices and templates | shared spans and filled templates stored once | search work; skipped when read work alone loses | E092 |
| zlib/deflate streams expanded (zip, docx, xlsx, pptx, PDF, PNG) | inner bytes compress and share; multiformat -38%, -31% more with memLevel 9 | re-deflating on read; ingest CPU | E080, E083 |
| PDF text layer | PDF text stored as UTF-8 next to the other formats' text; multiformat -12% | a skeleton/text rebuild through the font's ToUnicode map on read | E102 |
| Programs (WASM) and quotes | generated or quoted contents derived instead of stored | fsck and read CPU; quotes no longer pay under the heavy workload | E022-E026, E056, E095, E096 |
| Trigram search index (per distinct chunk) | search without decoding everything | index bytes | E058, E089, E094 |
| Checked raw content | hot content read without decoding (CRC-32 on read, BLAKE3 in fsck) | bytes | E074 |

## Measured, not kept, could be a setting

| Candidate | Result | As an option |
|---|---|---|
| Range-read blocks (verified blocks per leaf) | pays only if range reads weigh about 10x whole reads | a `range_read_rate`, like `search_rate` (E047) |
| zstd checksum per frame | neutral on the score | an integrity setting for untrusted media (E076) |
| Dissolve groups where contexts cost less | bytes-neutral, trades bytes for reads | covered by `read_weight` (E091) |
| One record set for csv/json/md/sheet | records would cost more than the bytes saved | no (E103) |

## Not measured yet

- **Graph layouts as settings** (E740 probe; planned E741 to E747, `docs/research/graph-structures.md`): delta layers for versioned graphs with a rollup interval, typed label coding, a reverse index, write-order keys for append-only graphs, a decoded CSR read form and an archive form, each chosen per graph by a `graph-layout` config, or priced by the planner with `auto`.
- **Graph fragments and projections as settings** (E749, E750 probes; planned E751 to E755, `docs/research/graph-structures.md`): each node and edge kept as a fragment with its own id; how fragments share records (`group_by`: time shares 3 to 14 times better over versions than today's label order); which projections are kept (adjacency both ways, Bloom filters per group, coarser and finer levels); which generators are tried (templates, a grammar over versions).
- **Font glyph dedup across PDFs**: fonts are 48 KB of multiformat's 332 KB one-store (E101 roles); subset fonts of the same face share most glyph programs.
- **A profile setting** (heavy / balanced / archive) instead of separate fields.
- **Real-world corpora**: measured in E105-E108 (`packages/kernel/realworld`); the kernel is below the best archiver on 7 of 8 after E106. Scale was the open limit: four pandas releases repacked in 7 minutes at 842 MiB peak (E108); since E109 in 2 minutes 10 s (82 s with `slow_codec_max` at 4 MiB), same bytes, peak 865 -> 791 MiB. Peak memory (about 0.9 GB for 17.6 MB of archives, 112 MB expanded) is the next limit.

## E104 as an option

E104 stored derivation records with short ids. Its bytes win was clear on
every run (tables 135,551 -> 122,678; multiformat 332,403 -> 310,415; cases
391,496 -> 361,242), but the cost score rose about 4.5% on all four runs while
callgrind counted the same instructions for the office ingest as main
(10,039,456,397 against 10,037,569,872). Rather than accept or refuse it on a
timing difference it is now `Repo::short_records`, off by default, and
`bench --short-records` measures with it on. Off, every corpus is
byte-identical to main (two runs; cost 0.2484 and 0.2608, the second with
other work beside it, a 5% spread with identical bytes); on, it is E104
(north 0.2793, cost 0.2646).

**When to turn it on**: archives and cold stores, where bytes are the cost
(north -8%). **When to leave it off**: hot stores, until a run shows the extra work
costs nothing there; building the ledger resolves every short id against
the store's ids (a second pass over the records).

## `slow_codec_max` (E109)

Brotli (the one slow codec still tried) cannot use more than one core, so
on one large content it bounds the whole recompress. On four pandas source
releases it took 44 s of the repack for one 23.6 MB tar and then lost: 3%
smaller than zstd 19, but that tar is read four times over (each later
release is spliced from it), and four times zstd's decode work outweighed
the bytes. On the real-world corpora, the largest content brotli won was
3.3 MB (8% smaller than zstd 19); it lost on the two larger ones it was
tried on (8.0 MB, 23.6 MB). With the cap the pandas peak was 849 MiB
against 791 without it (still below 865 before E109): zstd's work on the
large tars overlaps instead of waiting behind brotli.

**When to set it** (`Repo::slow_codec_max`, `realworld --slow-codec-max`,
`ikam --slow-codec-max`): stores with large contents where repack time
matters; 4 MiB keeps every brotli win measured so far. **When to leave it
off**: archives where every byte counts and repack time does not, since
brotli can win a few percent on a large content read rarely.

## `ikam live` (E110)

The live filesystem stores each edit as it comes and leaves re-planning to
`repack`. Its settings are about when work happens, not what is stored.

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `--commit-after MS` | 1500 | edits are readable at once but reach the ref only after this much quiet: fewer, larger commits (a Finder copy of a folder is one) against edits that a crash in that window leaves out of the tree (their objects stay in the store, unreachable until a later commit or `gc`) | one commit per burst in the live bench |
| when to repack | by hand (page button, `ikam repack`) | stored bytes against minutes of CPU: between repacks, edits are stored as `put_content` plans them; repack re-plans everything | see E110: about 17% more bytes before the first repack on the real-world corpora, repack 92 s |
| `--watch DIR[:PREFIX]` scan interval | 500 ms (fixed) | a change on disk is readable after about this long; each scan stats every file in the folder | lag p50 505 ms in the live bench |
| `--llm` | off | questions get a written answer from Claude (the question and the retrieved passages are sent to the Claude API) against sources only, locally | not scored |

| `--allow-host NAME` (E111) | none | another name the server answers to (a proxy such as Tailscale Serve) against a wider set of pages that could reach it if that name ever pointed somewhere else; it still listens on 127.0.0.1 only | not scored |
| `--log-requests` (E113) | off | a line per request (what a client such as Finder sends) against a log that grows with use | not scored |
| `--public` (E114) | off | anyone without the password can read every file, search and mount read-only; writes, admin calls and Claude answers still need the password; needs `IKAM_AUTH` | not scored |
| `--max-body BYTES` (E114) | none (25M with `--public`) | one upload can't fill memory (the body is held whole) against larger single files refused with 413 | not scored |
| `--max-store BYTES` (E114) | none (1G with `--public`) | the disk can't fill against new content refused with 507 once reached; history is kept, so deletes don't free it | not scored |
| `--max-conns N` (E114) | none (32 with `--public`) | threads stay bounded against a busy client (Finder opens several) waiting on 503 | not scored |
| `--gc-every N` (E116) | off | the store keeps only what commits need (edits leave a working tree per edit and files replaced before a commit) against a pause after every N commits while gc walks the whole store; `POST /api/gc` does it once | test copy: about 70% of each self-test run's bytes freed |
| `--edit-journal` (E398) | off | every edit answered (a WebDAV PUT, a watched change) is synced to `<store>/live-journal` before the answer, and the next start commits what a killed process left there, so a kill or power cut in the `--commit-after` window or under a writer that never pauses loses nothing it answered, against one more sync per edit and a journal read at start; not with `--deferred-sync` (a record names content by id, so every object must be synced when written) | 20 kills each: answered PUTs lost 2,660 of 2,660 (steady writer) and 696 of 1,460 (bursts) without, 0 of 4,048 and 0 of 1,442 with; PUT p50 8.5 to 8.8 ms, p99 15.8 to 16.7 ms; start 0.02 to 0.04 s |
| `--passage-index` (E378; also `ikam mcp`) | off | questions (Ask, `/api/ask`, the `passages` tool) read an index of words kept as files change instead of scanning all text, with the same answers, against memory (about 1.3 MB per MB of text) and a slower start (about 5 s per 100 MB of text) | 98 MB of text: ask p50 38.1 to 5.3 ms, p95 94.8 to 38.0 ms, 310 to 438 MB |
| `--rank-files` (E388; `ikam live` and `ikam mcp`), with `--file-vectors PREFIX` | off | the `rank` tool: files best first by BM25 with their best passages, the same ranks as `db serve` search, fused with caller vectors when given, against memory for a term list per file and a slower start | 1,656 paths: p50 50.7 ms, 424 MB, start 26.5 s; 6,854 READMEs: 300/300 same top 10 as `db serve` |
| `--skills [PATH]` (E407; `ikam mcp`) | off | MCP skills (`io.modelcontextprotocol/skills` with `directoryRead`, on `resources`): the built-in `ikam-store` how-to and, with PATH, each skill folder under PATH at the ref head, with SHA-256 digests; the instructions point to the skill | start answers +47 bytes (initialize 373 to 420, discover 526 to 573); a 2,514-byte how-to read only when loaded |
| `--rank-paths` (E553; `ikam mcp`, spec key `mcp.rank.paths`) | off | the `rank` tool's index reads each file's path as words before its text, so a file is found by its name and folders, against slightly longer documents in the index; `passages` already weighs paths and is unchanged | 24 cases' 813 documents, a file by its name's words: recall@10 0.572 to 0.924, p50 0.29 to 0.31 ms; 3,000 README known items: r@1 0.838 to 0.839 |
| `design: true` on `render_decompose` (E568; `artifacts::decompose_shared`) | off | a page's `<style>` blocks as `src/design_N` fragments shared by every page with the same block, so one edit redraws them all, against three more nodes a page (pieces and a join) and a page's look no longer in one fragment; the `design-check` op lists an artifact's colours off a palette and its text under a contrast floor, run only where a chain names it | 24 business-case pages share one design node; a colour edit 166-184 ms, 24 pages written; store +3% (chunks already shared the bytes) |
| `--render-tools` (E569; `ikam mcp`, `ikam live`, spec key `mcp.render.tools`, host line `render-tools NAME`) | off | the render tools: a Render spec in the project drawn into its tree, a chain's nodes listed, one node edited, added, rewired or removed with only what it reaches redrawn, an html page decomposed into fragments; each call is one live edit and a chain that does not draw changes nothing, against four more tools for an agent to choose among and the old graph drawn again on each call | 24 business-case pages (227 KB): decomposed into 2,009 nodes in 1.77 s, +1.21x their bytes stored; one line of words edited 40 ms, one page written |
| `--render-hand-edits replace\|keep\|absorb` (E583; `ikam mcp`, `ikam live`, spec key `mcp.render.hand_edits`, host line `render-hand-edits NAME MODE`) | replace | what a render tool's draw does with an artifact's file changed since its last draw (a hand edit, an accepted proposal): replace it and name it (E569), keep it (a call that would replace it is refused), or absorb it (a decomposed page's words and layout taken back into its fragments, checked byte for byte, then drawn with the call's edit); keep and absorb refuse calls that keep would block, absorb refuses a call that edits the fragment the hand edit changed; a call's `overwrite: true` replaces | a hand edit carried through a design edit over 24 pages in 197-357 ms, within the run-to-run spread of replace (160-265 ms) |
| `--spec-patches` (E911; `ikam mcp`, `ikam live`, spec key `mcp.spec.patches`, host line `spec-patches NAME`) | off | edits to specs as JSON Patches (RFC 6902) on the version they were made on: checked against their kind's keys (an unknown key named with the nearest one, types checked), read and drawn as their kind is (a Render chain drawn into its graph with `graph` and the render tools), refused all or nothing with issues named by path and code, and written as the file's next version, in place with comments kept where the change can be made line by line; the `spec_patch` tool, `POST /api/patch`, and the explorer's and the studio's Save for a spec; against one more route and a check and a draw on each save | a View over 20,000 rows patched, drawn and written in 27 ms (an unchecked write 2 ms), an unknown key refused in 0.1 ms; over the tree's 63 specs, 854 of 862 value changes in place, 1.01 lines changed per edit, none written wrong |
| `--studio` (E615; `ikam live`, host line `studio NAME`) with its graph editor (E616 to E618), and `--studio-spec PATH` (E619) | off; the project's `studio.yaml` over the built-in defaults | `/studio`: one editor for a project's pages, fragments and graphs; graphs sent in groups opened on request and edited in checked batches with undo; kinds of graph and fragment lenses read from YAML, so a project adds its own with no build; against a held index per open graph in the server's memory | 200,000-node graph: first view 372 ms, then 36 ms, an edit 6 ms and the view after it 44 ms, against 1,339 ms and 32 MB for E615's whole graph |
| `studio.semantics`, `studio.decompose.*` and `studio.flow.*` in the studio spec (E620 to E623) | kinds apply to parts of a graph; `flow.on: false`, `decompose.choose.pick: store` | one graph holds many types: each part checked as its own kind, every node and edge read as a semantic link (`bind`, `watch`), many ways of breaking a graph down scored side by side (packed, edit, read bytes), and with `flow.on` the graph run as one computation with values along links and effects as data | 18,000-node mixed graph: `types` packs 996 KB to 70 KB against 1.43 MB as stored today; after one edit the flow runs 2 of 203 steps in 6 to 9 ms against 26 to 33 ms running every part, and marks 55 claims stale |
| `--spec FILE` (E555; `ikam mcp`) | none | the server's settings (`mcp.index.passages`, `mcp.rank.files`, `mcp.rank.paths`, `mcp.write.frames`, `mcp.render.tools`, `mcp.render.hand_edits`, `mcp.spec.patches`) from a YAML build spec kept with the project, checked before start and named by its lock id in the log, against one more file; a flag still turns its setting on | not scored |
| `IKAM_AUTH` (E111) | unset | a password on every request against one more thing to keep secret; the hash is fast (BLAKE3), so the line belongs in a file only its owner reads | not scored |

**Not yet a setting**: an incremental repack that re-plans only what was
added since the last one (the live drift is in new content; a full repack
re-plans all of it).

## The database layer (E118 to E120)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| Batch size of `db_append` (E118) | the caller's | fewer graph edits and objects per event against waiting to fill a batch | 10,000 events: one at a time 48 s, in batches of 1,000 1.9 s (E120) |
| `Keys::Any` in `put_graph_with` / `graph_edit_with` (E120) | `Keys::Unique` (`put_graph`, `graph_edit`); the db's `ids` and `kv` views use `Any` | labels chosen by clients may share an 8-byte key without refusing the graph or blocking a rebuild, against edges that could name two nodes: only for graphs no edge points into | a real clashing pair is kept, read back and rebuilt (tests) |

**Not yet a setting**: storing new view chunks plain on the append path and
leaving slices to repack or a background integrator (E119, measured with
read weight 1.0: 1,000 single appends 0.9 s and 7.9 MB stored against
3.1 s and 3.3 MB). A key index for the log, so in-place edits check its
label keys across the whole graph (needed only near 100M events: chance
clashes are about 3 in 10,000 there).

## Store backends (E122)

Each backend sits behind the `Store` trait; `FsStore` (one file per object) stays the default until the Mac numbers are in. The others build with the cargo feature named (`stores` for all).

| Backend | Feature | Trade | Measured (Linux, ext4) |
|---|---|---|---|
| `FsStore` | default | simplest, readable by any tool; one file and one 4 KiB block per object, 66 flushes and 25 files changed per commit | 4.1 GB allocated for 1M small objects (288 MB of data); 19.2 ms a single append |
| `PackStore` | default | append-only packs and a checkpointed index; a pack cleaner is not built yet, so deleted objects stay until one is | 769 MB/s writes, 2 flushes and 2 files per commit, 372 MB for 1M objects, open 279 ms and cold read p50 190 us at 10M |
| SQLite (WAL) | `sqlite` | one file, `synchronous` FULL (or NORMAL: 0.3 flushes a commit, may lose the last commits on power loss, never corrupts) | 9 ms open at 10M; cold p50 155 us, warm 92 |
| LMDB | `lmdb` | fastest warm reads (1.6 us at 1M); a fixed map size and 1.6 to 2.8 times the bytes | 6.1 GB at 10M |
| redb | `redb` | pure Rust, one file; the largest on disk at 1M | cold p50 85 us at 10M |
| fjall, with or without key-value separation | `fjall` | LSM; fast writes, slow open (640 ms to 1.8 s) | 330 MB/s writes separated |
| RocksDB, with or without blobs | `rocksdb` | LSM; needs a C++ toolchain to build; 3.7 s open at 10M | cold p50 142 us at 10M |
| PackStore, `lazy_checkpoint` (E171) | default, off | open searches the open pack's checkpoint in place; cold reads one read slower until cached | 1M open 205 ms to 1.1 ms; cold read p50 38 to 79 us |
| PackStore, `ref_log` (E172) | default, off; on in `db serve --live` (E676); a store that logs its refs is opened with the log whatever the option says (E676) | refs as records in the pack: one flush and no rename a commit; a format addition (ref records, `refs.snap`, and from E676 a `REFLOG` marker); a store with ref files opened with it moves its refs into the pack once (records synced before the marker), leaving the files unread | swap p50 495 to 143 us; 100 kills clean; compute's per-node steps on a first run 0.16 to 0.89x the memo with ref files, 1.46 to 2.72x with the log (E674), 1.69 to 4.23x with ref files and the later log (E678) |
| PackStore, `later_log` (E678) | default, off; on in `db serve --packs`, `--no-later-log` turns it off; a store with later records (a `LATERLOG` marker) is opened with them whatever the option says | on a store with ref files, refs moved with `Store::set_refs_later` (compute's step refs) are records in the pack, durable at the store's next sync, in place of a ref file and a folder each; branches and commits stay ref files; a format addition (later records, `later.snap`, `LATERLOG`) that readers before E678 skip, seeing no step refs | compute's per-node steps on a first run 1.69 to 4.23x the memo on `db serve --packs`, from 0.16 to 0.89x with ref files (E674); every phase above 1; with a sync after the first run 2.46 to 4.79x, where ref files alone, waiting in memory since E684, read 0.19 to 3.60x |
| PackStore, `set_waiting_refs` (E684) | 4,096 (`WAITING_REFS`) | on a store with ref files and no later log, how many refs moved with `Store::set_refs_later` wait in memory, seen by lookups and listings, before they are written as files without a sync (they are written at the next sync, durable ref move or close otherwise); a crash before then loses them, never a ref ahead of its objects; 0 writes each call's refs at once, in one round of syncs | compute's per-node first runs 5.31 to 12.2x the memo with ref files (0.16 to 0.50x before); the files cost the same at the next sync: about 55 to 420 us a ref here, so a first run and then a sync is 0.19 to 3.60x (E684) |
| `hybrid::RefsHybrid` (E170) | `store-rocksdb` | objects in packs, refs in RocksDB; still two flushes a commit | 1M open 252 ms; swap p50 189 us |
| `hybrid::IndexHybrid` (E170) | `store-rocksdb` | own packs, object places and refs in RocksDB; one flush for a swap, two for new objects | 1M open 663 ms; 10k batch 7.5 s |
| PackStore, `filters` (E175) | default, off | a Bloom filter beside each pack index (`.flt`, `.cflt`): lookups skip packs that cannot hold the id; derived files, rebuilt when missing or damaged, but a format addition | 10M cold read p50 about 160 to 80 us; missing id about 140 to under 1 us; 0.3% more disk |
| `PackStore::compact` (E176) | not run unless called | rewrites live records into new packs and deletes the old; one writer, so a server runs it between requests | 10M churned store 4.33 to 2.61 GB in 55 s with filters, 124 s without |
| `backends::GroupCommit` (E177) | not used unless wrapped | many threads share one store and one flush covers every waiting commit; needs `ref_log`; p50 latency rises a little as a commit waits for the flush in progress | 16 writers 3x the commits a second, p99 about 80 to 2 ms |

## Where new content looks for repeats (E131)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `Repo::seed_scope` (E131) | `None`: every stored content | `Some(roots)`: the first write reads only those contents and what they are made of, and near-match reuse stays inside them, against missing repeats of content outside them | one-file edit's first write 238 MB / 1.7 s to 0.69 MB / 8.8 ms, same bytes stored; a 36-file folder copy with source and destination folders in scope 8.5 KB written against 21.8 KB on the whole store; an empty scope 1.09 MB against 2.9 KB |
| `Repo::set_seed_scope` (E133) | not called | a new scope for each request (a goal's folders), the seed index rebuilt for it, against that rebuild's reads (2.7 MB for the second goal in E133) | name the trees and view chunks a write replaces too: a view update stored 237 KB with them, 404 KB without |
| What to put in a goal's scope (E137) | (a choice of the caller) | the files the goal reads and edits, plus the trees and view chunks it replaces, against their whole folders: misses repeats of files the goal never touched | E133's first goal 94 MB / 797 ms to 7.7 MB / 318 ms, 250,379 bytes written against 250,630 |

**Not yet a setting**: a ledger cache file (E130: 159 KB and 0.1 ms to load
in one read; since E135 a fresh handle's first lookup reads 192 KB of headers
in 1,906 reads instead of 229 MB). It would save round trips, mainly on R2;
it is an on-disk addition and waits on a decision.

## Reads within one request (E124 to E128)

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `Repo::session(limit)` | plain reads (no session) | memory up to `limit` decoded bytes, against refetching a group, dictionary or container for each read | all text files 7.31 -> 5.30 MB fetched; a goal's windows 257 -> 166 KB ("invoice", files whole 184 KB); 238 Office files 18.9 -> 2.68 MB in one session (E128) |
| Reverse-link view (not built) | none: incoming links by scan | 33.9 MB and a write per link change, against a scan of every object | incoming links 113k reads and 340 ms by scan, 8 reads and about 1 ms by view (E125) |
| Path index (not kept) | tree walk | an index graph, 62 KB here | worse: 4 reads a lookup against 2 by walking trees (E125) |
| Per-tenant stores (not built) | one shared store | isolation of every stored object, against dedup across tenants | 644 MB against 229 MB for the bench corpus's 26 folders (E126) |
| Short-term index for terms under 3 characters (not built) | trigram index only | index bytes, against a scan of every text file for "Q3" (7.3 MB, 68 ms) | E127 |

## What one edit reads (E138)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `Repo::read_memo` (E138; `--read-memo`) | off | each tree, view or content write keeps the stored contents it reads (up to 64 MB) until it returns, so the old chunks a new chunk is matched against are read once, against holding those bytes in memory for the edit; the same bytes are stored either way | E133's first goal (E137's scope) 7.7 MB to 4.5 MB fetched, its view update 3.85 MB / 1,337 reads to 1.01 MB / 446 reads; next goal 5.7 MB to 3.3 MB; identical objects stored |

## Which store, for a goal (E139)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `PackStore` (E122) against `FsStore` | `FsStore` | two syncs per ref move against one per object written, and a writer lock, against one file per object that any tool can list | E133's first goal with the recommended options 735 ms on files, 351 ms on packs (291 ms in memory), the same 4.5 MB fetched and bytes written; the view update syncs 425 objects on files |

## What a goal may touch (E140)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| Section grants (`Grant`, `windows_around`) against file grants (E126) | none in the kernel; the server checks paths | a grant names file versions and byte ranges, so a stale version or a change outside the goal's lines is refused; the server must place the windows (it reads the matched files) and an edit check diffs the old and new bytes | "Q3": 16.7 KB of 347 KB exposed (4.8%); read check 14 to 22 ns, edit check 14 to 33 us, seal or verify 1.5 to 3.2 us; 0 of 70 out-of-window edits allowed against 70 of 70; same bytes fetched as whole files (groups) |

## What a goal's first write indexes (E141)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `replace_hints` | off | with a scope, old trees and chunks an edit reads join the seed index, so the scope can name only the files; repeats of content outside the scope and outside what the edit reads are not found | E133's first goal 4.21 MB to 2.50 MB, next 3.26 MB to 1.23 MB (heads apart); first write 1.78 MB to 189 KB; bytes written 250,171 against 250,379 |

## Search and read in one session (E142)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `ReadSession::search` | `Repo::search` (no shared decodes) | the scan keeps decodes up to the session's limit, so memory is bounded by that limit; reads of the hits then cost nothing | E133's first goal 2.50 MB to 2.04 MB, next 1.23 MB to 1.14 MB (heads apart); read stage to zero |

`read_memo` (E143) also covers template candidates: a similar chunk is read once per edit, not twice. E133's first goal on the recommended setup 2.04 MB to 1.59 MB, next 1.14 MB to 0.78 MB; bytes written unchanged.

## Template plans for trees and view chunks (E144)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `object_templates` | on | off: a tree or view chunk is stored as slices of earlier content or plain, never as a template fill that also rewrites the old chunk; edits only add objects | E133's first goal on the recommended setup writes 250 KB to 86 KB, the store grows 72 KB against 76 KB, 332 ms to 159 ms on packs; the next goal reads 2% more |

## A goal's writes as one batch (E145)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `begin_batch` / `end_batch`, `keep_read` | each write is its own edit | with `read_memo` on, what a goal's writes read (and the files it hands over) is kept until the batch ends, up to the memo's 64 MB | E133's first goal on the recommended setup 1.48 MB to 1.13 MB, edit stage 414 KB to 70 KB; bytes written unchanged |

## Object lengths from the store (E147)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `Store::stored_len` | provided; reads the object | a backend that answers from its index saves one read per old chunk whose bytes a batch already holds; a backend that keeps the default behaves as before | E133's first goal in a batch: edit stage 70 KB to 8 KB, the goal 1.13 MB to 1.07 MB; bytes written unchanged |

## A view's edits kept pending (E148)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `graph_prefix_pending` / `graph_node_pending`, fold with `graph_edit_with` | the caller edits the view in every goal | lookups merge the pending edits in memory; the view on disk lags until the next fold | E133's first goal: view update 405 KB to 22 KB, 150 ms to 37 ms on packs; one fold for two goals 445 KB against 744 KB, same root |

## Short searches from the postings alone (E149)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `exact_short_search` | off | on: patterns of one to three bytes are answered from the trigram postings without decoding the matches, so the answer rests on the index | E133's searches 655 KB to 269 KB and 351 KB to 269 KB (the index alone), same matches; a goal that then reads the files fetches the same total |

## Group size (E151)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `group_size`, `--group-size` | 64 KiB | smaller groups fetch less per member read and store more where small contents share context | 16 KiB: E133's file reads 385 KB to 208 KB and 82 KB to 53 KB; north score 0.3035 to 0.3100 (multiformat +4.6%, tables +1.8%); 8 KiB: 157 KB and 25 KB |

## Held search index (E152)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| a caller holds the decoded `search_index()` between goals (no kernel switch) | each caller loads it | memory for the decoded index against reloading it per goal; contents written since are scanned, so results stay exact | E133's next goal 358 KB to 89 KB (60 KB with 16 KiB groups), same matches and writes |

## Files as renders over fragments (E155 to E159)

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `put_fragmented(bytes, None)`, files as `render/1` over every paragraph block | files stored by `put_content` | one edit to a shared block reaches every file that renders it without re-planning them; +145% stored at rest (+74% with `short_records`) | 343 md files: 169,623 against 69,332 bytes after repack |
| `put_fragmented(bytes, Some(&shared))`, only shared blocks stand alone (render-runs) | off | +24% stored at rest for 26 to 40% fewer bytes per propagated edit, and faster edits at large fan-out | fan-out 256: 85.6 KB and 85 ms against 115.3 KB and 117 ms (index-rewrite); fan-out 64: 22.0 against 30.0 KB |
| `propagate_granted` with a goal's grant | `propagate` (no grant) | the grant is checked from fragment lengths, so a scoped edit costs no more than an unscoped one; the grant lists every file it reaches (about 140 bytes each) | n = 256: 81.9 ms granted against 88.7 ms ungranted; the diff check it replaces would add 17.5 ms |

## Not built, measured as worth building

| Option | Trade | Measured |
| --- | --- | --- |
| a fragment-scoped grant (the goal may change one fragment wherever it is rendered) | constant size against a per-file grant; needs a grant form that names a fragment | about 57 bytes against 35,772 for 256 files (E159) |
| a docx renderer that renumbers document-wide ids, so docx renders splice per fragment like html | a renderer to maintain against re-running pandoc | 206 of 236 blocks local once bookmark and list ids are normalised; 0 of 72 splices exact without it (E158) |
| rows as fragments for large tables | per-row references against one plain file | a one-cell edit of a 10,000-row table writes 12.7 to 16.1 KB today, against 164 to 363 bytes at 100 to 1,000 rows (E161) |
| a typed table IR (TableIR) stored instead of its csv, json and md renders | json and md rendered on read (json 99 ms at 10,000 rows) against storing them | 6,515 against 12,725 bytes for the 24 workbooks, all renders byte-exact (E161) |

## Fragment options built (E162 to E169)

These are the options E158 to E161 listed above as not built; each is now built and measured.

| Setting | Default | Trade | Measured |
| --- | --- | --- | --- |
| `propagate_fragment_granted` with a `FragmentGrant` (the goal may change one fragment wherever it is rendered, under a path prefix) | `propagate_granted` with a per-file grant | constant grant size against one entry per file; a new sealed grant form | 85 bytes at any fan-out against 35,772 for 256 files, same edit time (E162) |
| `put_cut` over groups of 64 rows (optionally as a tree) for very large tables | `put_content` | +45% stored and larger after repack, for faster one-cell edits; plain puts already write about one row | 100,000 rows: edit 60 ms (tree 115 ms) against 353 ms; plain adds about 168 bytes (E164) |
| a typed table IR (csv plus a residual sidecar) stored instead of csv, json and md | store each format | 43% fewer bytes for the text formats, for rendering json and md on every read | 241 ms to render at 10,000 rows against 6 to 11 ms to read (E165) |

Renderers and indexes outside the kernel (scripts and examples; no switch):

| Option | Trade | Measured |
| --- | --- | --- |
| docx renders spliced per edit (`scripts/docx_splice.py`, `scripts/docx_restructure.py`) instead of re-running pandoc | a renderer to keep in step with pandoc's numbering, against a full render per edit | 96/96 same-shape edits and 168/168 inserts and deletes byte-identical; deletes 2.8 ms, inserts 45 to 49 ms, against 65 to 77 ms (E163, E169) |
| an md edit carried to its html and docx by splices, stored as plain files | storing the html as fragments costs more for one file (the render names every piece) | 58 against 134 ms; 2,340 bytes per edit as files, 3,210 with html fragments (E167) |
| a compact fragment trigram index (positions, implied seams, crossing trigrams) | the fragment list must be held to map positions | 185,690 against 280,615 bytes, about the stored index's size, exact for any pattern length (E168) |
| a computed-table IR (cell values, number formats, formulas as shapes) lifted from the workbook (`scripts/formula_ir.py`) | a formula evaluator and format renderer to maintain, against re-running LibreOffice | 24/24 renders and 22/22 input edits exact; 0.12 ms against 872 ms (E180) |
| a shared paragraph's renders made once and spliced into every file that holds it (`scripts/fanout_prep.py`) | the per-file block layout kept from ingest | 64 files' html and docx: 194 ms against 8,477 ms, 128/128 exact (E181) |
| summaries per fragment, with corpus aggregates updated as edits propagate (`examples/fragment_insights.rs`) | a summary cache keyed by fragment id, and a word-to-fragment index | 22 edits 7.5 ms reading 5.7 KB against 481 ms reading 4.8 MB, always exact; goal queries read 4% of the bytes (E182, E183) |
| table aggregates kept fresh from the computed-table IR (`scripts/table_aggregates.py`) | per-workbook aggregates kept, and the IR's evaluator | exact 22/22 from one workbook's evaluation (E184) |
| summaries stored as derivations of a WASM function beside the fragments, in a `summaries` graph committed with the files (`examples/stored_summaries.rs`, `functions/summary.wasm`); off unless an application commits the view | about the text's size again in storage and 2 to 7 ms per edit, for summaries that survive restarts, gc and kills and can be re-verified | exact through 22 edits, gc, restart and 60 kills; no query gain on its own (E186, E188, E189) |
| a word index (postings lists) in the same view | 35 to 60 times the bytes written per edit and 3.5 times the storage, for a fast first query after a restart | 29 ms reading 30 KB against 548 ms reading 5.2 MB at 18,000 fragments (E187, E189); bucketed lists do not write less (E191) |


## IR codec options (E192 to E205)

`ikam_kernel::ir::Options`, all off by default; nothing in put or repack uses the codec. `decode(encode(files, o))` is byte-exact for any bytes and options (`tests/ir.rs`).

| Setting | Trade | Measured (against xz -9 over all files) |
| --- | --- | --- |
| templates (the codec with every option off): cells lexed out, each distinct line skeleton stored once | a full decode to read one file; worse on prose | reports 0.88 to 1.03; md+csv+json exports 0.69; prose 1.25 (E192) |
| `columns`: one cell stream per (line skeleton, slot) | stream overhead on small tables | reports 0.72 to 0.93; real tables 1.08 (E193) |
| `numbers`: numeric cells (`-$1,650,000.50`, `12.5%`) as deltas in their stream | none measured beyond encode time | reports 0.67 to 0.84 (E193) |
| `rows`: streams keyed by the line's first cell, so a report row lines up across runs | more streams; no gain when values do not repeat | reruns on the same data 0.591; random values 0.677 against 0.669 without (E193) |
| `siblings`: a file with the same stem stores its cells as a diff against the first one (canonical form across csv, json, md) | a diff per sibling at encode | exports 0.483; real tables 0.927 (E194) |
| IR parts stored in the kernel (four contents) | one-file reads decode everything (12 ms for 300 reports against 0.03 ms) | drift reports 10,362 B against 27,657 for the files, ingest 15 times faster (E195) |
| `encode_blocks(per)`: blocks of `per` files, one shared skeleton table, each block one kernel content | bytes grow as blocks shrink; a read decodes one block (about 0.03 ms per file in it) | drift, per 20: 1.227 of xz, 0.84 ms read; per 100: 0.756, 3.3 ms (E197) |
| `encode_blocks(.., keyframe)`: blocks after the first go on from the first block's streams | a cold read decodes the first block too | drift per 50: 0.858 against 0.904; exports per 60: 0.630 against 0.729 (E197) |
| `prose`: a file under a tenth of whose bytes are cells is stored as it is (raw part) | none measured | texts 1.000 against 1.249 without; mixed reports and prose 0.826 against 1.013 (E198) |
| `nearest: n`: cells diffed against whichever of the last n files with the extension holds the most of them | encode 2 to 4 times slower at 16; worse at n = 1 | drift blocks of 20 in the kernel 0.759 against 0.984; shuffled reports 0.770 against 0.906 (E199) |
| `predict` (with `columns`): each column learns which of its line's first 4 cells determines it; a right guess is one byte | decode about 2 times slower; no gain in small blocks | drift 0.543 against 0.591; exports 0.448 against 0.483 (E200) |
| `step` (with `predict`): a number column predicts its last value beside a key plus the step it took then | decode about a third slower (28 to 37 ms for 300 reports with xz) | drift 0.505 against 0.543; exports 0.436 against 0.448 (E204) |
| `group`: the streams an encode adds are sorted by key | none measured (encode sorts once) | with row keys 4 to 8% smaller; best overall only on reports-random, 0.638 against 0.654 (E201) |
| `ir::schema` thresholds (E202, read side, not a codec option): `min_rows` and `min_strength` for a dependency; blips on every dependency or only on those holding 97%+ | stricter: fewer columns covered | every dependency: drift 91% of covered errors found, 93% precision; 97%+: 98% and 94%, but covers 42 of 180 errors instead of 154 |
| Query-friendly layout (E203): columns and numbers only (no `siblings`, `nearest`, `predict`), each part one kernel content | drift 0.819 of xz against 0.543 for the smallest IR | one column of 300 reports in 0.6 to 1.1 ms against 18 to 25 ms reading the files; random reports smaller than the solid pack (0.643) |
| Query-friendly layout with `predict` and `step` (E205): siblings and nearest off, each part one kernel content | column queries about 13 ms instead of 1 ms (the predictors learn on every cell) | drift 0.548 of xz against 0.819; random 0.619 against 0.643 |
| `route` (E208): each kind of file (extension and first-line template) goes through the IR or is stored plain, whichever xz -6 judges smaller | encode 0.5 to 1.8 s for a few hundred files, 13 s for a 10.8 MB table (xz over each group twice, then up to three judgments of the whole set) | never worse than xz over the files on any corpus tried (worst 1.000, was 1.115); real cases text 0.995, cases with reports 0.940 |
| `tune` (E209): each stream chooses whether it uses number deltas, predicted cells and stepped numbers, judged by xz -6 per stream; kept only if the whole pack is smaller | encode 2 to 4 times longer (47 s for a 10.8 MB table); tuned on the whole set, so blocks can lose a little (random reports in blocks 0.712 to 0.722) | real registry 0.961 of xz (from 1.000 routed plain, best untuned 0.966); random reports 0.633 |
| `literal` (E210, with `tune`): a stream may write every string out instead of as a dictionary index | tune's encode 1.5 to 1.7 times longer | registry 0.961 to 0.960; nothing else moves (not worth turning on) |
| `sort` (E211): a CSV table's rows sorted by its best key column, that column also kept in file order | encode about 3 s more per 10 MB table; column queries refused on a pack with sorted tables | real registry 0.961 to 0.942 of xz |
| `transpose` (E212, E213): a CSV table stored plain is laid out by column, without the quotes of a column quoted in every row | a table so stored is not in column queries | real registry with `sort` 0.942 to 0.911 of xz; alone 0.961 to 0.954 |
| `sample` (E214): `route` and `tune` judge on large files cut to about this many bytes | a choice could differ from judging everything (none did on 6 corpora at 1 MB or 256 KB) | registry encode with `tune` 43 to 7 s, columns 13 to 5 s |
| `raw_keyframe` (E225, blocks with a keyframe): later blocks' raw parts as zstd frames with the first block's raw part as dictionary | a frame the store cannot compress again | worse in the kernel wherever used (cases blocks of 50 0.819 to 0.869 of the files); not worth turning on |
| `Repo::put_ir`, `put_ir_blocks` (E223, not an option: called explicitly): files stored as members of one IR pack or of blocks | one derivation record per file (30 KB for 549 files with `short_records`); the planner stores the pack with zstd, since it charges a pack decode per member read; first read 1 to 35 ms whole, 0.1 to 4 ms in blocks | north judged 0.914 against 0.920 for `short_records` alone; fixture cases 0.982, reports and exports worse than their files |
| `bases` (E216): `route` also judges per kind of file whether its files diff against a base | encode about 1.5x longer (a third judged way per kind) | with siblings and nearest: reports-drift 0.537 to 0.504, random 0.673 to 0.630, exports and tables kept at 0.458 and 0.936 |

One setting for every corpus tried (E216): `columns`, `numbers`, `siblings`, `nearest: 16`, `predict`, `step`, `prose`, `route`, `sort`, `transpose`, `bases`, `sample: 1 << 20`, no `rows`; `tune` on for the last 0.015. Against xz -9 over the files it is best or tied on all nine corpora and never worse than xz (drift reports 0.504, exports 0.458, real cases text 0.995, real registry 0.911). In the kernel (E217) it stores 0.23 to 0.92 of the files; blocks of 50 with a keyframe keep most of that with 1 to 10 ms reads. With `sample`'s runs (E219) 18 MB of reports encode in about a second untuned. As a per-file storage plan (E223, `Repo::put_ir`, files kept readable as members of the pack) it adds only 0.007 to the north score on top of `short_records`, so it is not a put or repack default; it pays where whole folders are written and read together. Not worth it: `literal` (E210), large tables cut into row groups (E220), block raw parts as their own entries (E221), `raw_keyframe` (E225).


## `ikam db serve` (E229)

| Flag | Default | Trade-off | Measured |
| --- | --- | --- | --- |
| `--packs` | off (FsStore) | many small events in a few pack files (E122) against a store only a pack-aware handle opens | used by every E229 run |
| `--ref-log` (E676) | off; on in `--live`, `--no-ref-log` turns it off there (a store that logs its refs keeps logging them) | the pack store's refs are records in its packs (E172), one sync a commit, in place of a ref file each; moving an existing store reads every ref file once at its first open | E674: compute's per-node steps beat the memo on first runs with it (1.46 to 2.72x) and lost without it (0.16 to 0.89x), before `--later-log` (E678); E676 times the move |
| `--later-log` (E678) | on with `--packs`; `--no-later-log` turns it off (a store with later records keeps them); refused without a pack store | the pack store's step refs are records in its packs, made durable by its next sync, while its other refs stay files | E678: compute's per-node steps beat the memo on first runs with it (1.69 to 4.23x) and lost without it (0.16 to 0.89x, E674); without it they win since E684 (5.31 to 12.2x, step refs waiting in memory), but a first run and then a sync loses on light graphs (0.19 to 0.97x on five of nine workloads), where with it it reads 2.46 to 4.79x |
| `--plain-events` | off | `Repo::plain_db_events`: faster appends against plans that could save room on similar rows | 2,000-row batches 368 to 140 us an event, 79 with the next flag; same bytes |
| `--no-object-templates` | off | `Repo::object_templates` off (E144): view chunks planned only as slices | 368 to 312 us an event |
| `--concurrent-reads` | off | reads on sibling handles of a shared store (E232): appends stop waiting for page reads, at a lock per object read and a handle per concurrent reader | 3 readers and a writer: appends p50 305 to 7.5 ms, reads 10.5 to 31.3 a second |
| `--edit-index` | off | plans each write against the chunks it read (E232), not an index of the whole store built on the first write; cannot slice against contents the edit did not read | first write after a restart 5.1 to 0.5 s, peak resident 172 to 30 MB at 200,000 rows; same bytes on disk |
| `--seed-index-max N` | off; 250000 in `--live` (E385), `--seed-index-max 0` turns it off there | `Repo::seed_index_max` (E383): with `--edit-index` (and so `--live`), the seed index is dropped once it holds N entries and starts again empty, as after a restart; a later write cannot slice against contents written before the drop unless it reads them | E383: 1M-row load 3,095 to 990 MB resident at N = 250,000 and 962 MB at 50,000, load 452 to 439 and 399 s, store 1,125.2 to 1,124.7 and 1,123.9 MB; in a test of 40 view edits bounds of 200 to 4,000 wrote 2 to 4% fewer bytes than unbounded |
| `--lean-ledger` (E391) | off (not in `--live`) | `Repo::lean_ledger`: the ledger keeps, for each output, the ids of the records that derive it, not the decoded derivations; a derivation lookup reads its records from the store | E391: 1M-row `--live` load resident 1,026 to 293 MB (50k seed bound) and 1,036 to 299 MB (250k), growth about 1 to 0.1 MB per 1,000 rows, same store bytes, load 330 to 355 s; point reads unchanged |
| `--plain-writes` | off (not in `--live`) | `Repo::plain_hot_writes` (E261): chunks an append rewrites are stored compressed as they are, not planned as slices of the old ones; the store grows about twice as fast a batch | E357: 2,000-row batches with an index entry a row 1,315 to 273 ms at 1M rows; server load at 200k 2.4x faster than `--live`, store 286.5 to 465.9 MB; reads faster; first write after a restart 1.9 s on that store (not traced) |
| `--defer-kv N` | off; 20000 in `--live` (E372), `--defer-kv 0` turns it off there | `Repo::db_append_deferred` and `db_catch_up` (E368): appends log at once and the kv view folds when N events wait or before a read of the head, so a leaf many batches touch is rewritten once | E368: 200k indexed rows through the server 74-77 s to 20-22 s with N=100k, store 276 to 131 MB; a read after N unfolded events waits for the fold (up to 1.4 s); other kernel writers refuse a store left unfolded until `db serve` folds it |
| `--fold-flush N` (E392) | off (0); needs `--defer-kv` (or `--live`), not part of `--live` | a deferred catch-up writes the kv view (and kept counts) every N folded events instead of once at its end, so it holds at most N events' changes; the same root, but the early writes leave chunks only `gc` removes and the tree is written more than once | 200k rows, 400k events caught up at once: peak 369 to 175 MB at N=100k, store +3% until `gc`, 4.1 to 5.6 s; N=20k: 206 MB, +34%, 17.7 s |
| `--skip-unchanged` (E376) | off | an upsert of a key's current value is dropped before it is logged, so sending the same rows again writes nothing, against a read of the view for every key of every batch (new rows load slower) and an unrecorded idempotency key for each dropped event; nothing is skipped with `--shared-store`, or after a restart until the view next folds | E376: 200k rows sent again 52.2 to 23.1 s, store stays 161 MB (348 MB off); first load 32.7 to 42.5 s |
| `--keep-counts N` | off (0) | keeps the number of keys under each prefix of up to N segments (E233), edited by every append; `count?prefix=` and `span` read it | 200 prefix counts 243 to 0.42 ms, span 170 to 51 ms; appends about 2 ms slower; same bytes |
| `--views FILE` (E361) | none | keeps the groups (count and sum) and indexes FILE defines for every database, built on the first `view` request and brought to the head on each later one; memory for the views, a build under the writer's lock after each restart | 200k rows: a group read 0.7 ms, an index lookup about 2 ms, against a 1.7 s client scan; a 20-row change costs the next view request about 50 ms |
| `--plain-view-writes` (E381) | off; needs `--views` | the served views' chunks are stored as they are (`Repo::plain_hot_writes` while views build or update), not planned as slices of the chunks they replace; the db's own writes are unchanged | 200k indexed rows, 100 rounds of 100 changes and a lookup: lookup p50 127 to 59 ms (neighbouring rows) and 160 to 104 ms (rows from 100 batches), the store grows 14 MB more over the 10,000 changes; first build 3.7 to 2.8 s, same store size after a load |
| `--view-chunk BYTES` (E399) | off; needs `--views`; 1K to 1M | the served views' graphs are cut into chunks of BYTES/8 to BYTES (`Repo::graph_cut` while views build or update) in place of 4 to 32 KiB, so an update rewrites and compresses less; the bounds are part of the views' rules, so kept views built with others are built afresh; the database's own graphs are unchanged | 200k indexed rows, 100 rounds of 100 changes and a lookup, 4K: lookup p50 127 to 62 ms planned and 58 to 37 ms with `--plain-view-writes` (neighbouring rows), 147 to 97 and 82 to 62 ms (rows from 100 batches); the store grows 3 to 11 MB more over the 10,000 changes |
| `--disk-guard` (E404) | off | before `ingest`, `commit DIR` and `repack`, compares the store disk's free space with an estimate (ingest twice its input plus the store, commit its input, repack the store; a block per file at least) and refuses before writing when short; when a guarded command still fills the disk, `gc`s what it wrote. Only while it is the store's sole writer | 48 MB disk: a 58 MB ingest refused with the sizes, against main leaving the disk 100% full; a disk filled mid-way back to 87% with 1,656 objects removed, ref and fsck as before |
| `--keep-views` (E380) | off; needs `--views` | keeps each database's served views on a ref `views/NAME` (the views' roots, the database they are at and the rules), rewritten after each build or update: a restart reads them back and brings them to the head instead of building again; other rules, a missing or unreadable root build afresh; the ref holds the views' roots against gc | 200k indexed rows: first index lookup after a restart 3.3 s to 1.2 ms (no change since the last read), 3.0-3.6 s to 1.0 s (1% of rows changed); 100 rounds of 100 changes and a lookup: lookup p50 202 vs 205 ms, appends 7.8 vs 7.2 ms, same store size |
| `--keep-search` | off; on in `--live` (E372), `--no-keep-search` turns it off there | keeps each BM25 search view (E358) on a ref `search/NAME/p<hex prefix>`, rewritten after each build or update: a restart reads it back instead of building again; the ref keeps the view and the two databases it was built from through `gc` | E369: 48.8 MB of text, first query after a restart 8.4-8.9 s to 3 ms (no change) and 0.29-0.42 s (1% rewritten); store 58.8 to 43.5 MB after that restart; server memory after the first query 1,145 to 12 MB |
| `--search-spec NAME=FILE` (E501), repeatable; `search?...&spec=NAME` | none (search as before) | a YAML spec (E514 and E515's format, `kind: Build`) of how a BM25 view is built and searched: `search.bm25.k1`/`b`, `search.terms.stem`/`split`/`keep_whole`, `search.query.drop`/`max_df`, `search.rows.context`, `search.bm25.pruning` (E530: `none`, `maxscore`, `block-max`; default `none`, the same rows either way), `search.postings.layout`/`block`/`group_bytes`/`row_keys` (E531: `records` or `blocks`, default `records`; 128, 65,536 and 512; the same rows either way); `search.postings.order` (E538: `keys` or `bisection`, default `keys`; blocks only, with `bisection_rounds`, `bisection_leaf` and `bisection_min_df`, 20, 32 and 2; the same rows either way, a view of its own); `search.postings.gaps` (E539: `packed` or `patched`, default `packed`; blocks only; the same rows either way, a view of its own); `search.view.writes` (E536: `planned`, `slices` or `plain`, default `planned`; how the view's chunks are stored, the same view either way); `search.vectors.index` (E532: `server` or `clusters`, default `server`; with `clusters`, `vsearch` (which now takes `spec=`) and fused `search` read a cluster index of the spec's own, built at its first query and kept in memory, not across restarts) with `search.vectors.list_rows`, `replicas`, `slack`, `probes`, `rescore`, `reassign`, `fold` and `writes` (the kernel's defaults), and `search.vectors.codes` (E533: `int8` or `rabitq`, default `int8`; with `rabitq` the index keeps 1-bit codes beside each list's int8 codes and a query scores those, another index of the spec's own) with `search.vectors.code_seed` (default 533, the rotation's seed); `search.filter.plan` (E534: `post`, `exact` or `auto`, default `post`, how `vsearch` and fused `search` with `filter=F`, repeatable, keep to the passing items) with `search.filter.exact_below` (2000), `choose` (`count` or `bytes`, default `bytes`), `widen_cap` (8) and `lists` (`nearest` or `passing`), none of which changes an index; on the server's own index, `exact` and `auto` at most `exact_below` score the passing rows and anything else runs `post`; `search.fusion.method` (E535: `convex`, `rrf` or `dbsf`, default `convex`) with `search.fusion.alpha` (0.5, the keyword list's share; with rrf its weight is 2·alpha), `rrf_k` (60), `depth` (100, rows read from each list, or k when more) and `window` (0; fused rows scored again with the exact vector scores the vector list missed), the request's `fuse=` (now also `dbsf`) and `alpha=` winning over them and the default fusing as before; locked with every key, the files it names stored as contents and the lock with them on `specs/search/NAME`, kept across restarts. A spec that changes rows' terms or the postings layout builds and keeps a view of its own (memory, build time and bytes as the plain view's); one that changes only weights or queries searches the plain view at no build cost | synthetic fixture: weights, drop and max_df specs build nothing, split and context build a view each; OfficeQA Pro V2 (E501): the `all` spec (lucene, split, drop, context) page recall@100 0.297 against plain BM25's 0.147 and the default's 0.108, at 63 against 110 ms; `lucene` alone equals plain BM25; `drop` is the largest single fix |
| `--hnsw-threads N` (E389) | off (1); needs `--hnsw` | the graph's first build links batches of 1,024 rows on N threads: faster builds, against a graph not the same as one linked row by row | 1M rows of 384 dims: build 797 to 400 s on 4 threads, recall@10 0.842 to 0.913, 1,928 to 1,955 MB |
| `--shared-store` | off (refused with `--packs`, `--live`) | for a store other processes write too: `Repo::refresh_ledger` (E298) on every handle, so a miss lists the store and reads what another process stored, and appends commit with `db_commit_at` over the head they read, applying the events again on a conflict | E370: two servers on one store, 40 batches of 50 rows each, concurrently: off, one server fails every request after its first batch (117 failures) and 2,000 of 6,000 rows are lost; on, 0 failures and every row; appends 25-28 to 63-68 ms at the median while both write; with one writer no measurable cost (38-47 against 42 ms) |
| `reload-auth SECS` line in the `ikam host` config (E601) | off (users and tokens change only at a restart) | the host reads its config file every SECS seconds and, when the text changed, gives each project the `user` and `token` lines it now lists: a leaked token or password stops working without a restart and with no request refused; a file that does not parse, or that adds, removes or moves a project, is not used (the old lines stay and the log says why); other lines still take a restart; a token whose line is unchanged keeps its rate, against one small file read every SECS | six projects, a leaked token taken out: refused 0.76 s later with `reload-auth 1`, no request of the other tenants refused, a broken edit left the lines as they were; a restart on main refused 2 reads of each other tenant and 4 writes, and a restart on a broken config does not start |
| `--keep-on-hangup` | off (`db serve`, `live`, `host`) | ignores SIGHUP, as `nohup` would, so a server started from a terminal outlives it; without it SIGHUP stops the server like SIGTERM (a logged stop; `live` and `host` commit pending edits first) | E374: before, SIGHUP ended `db serve` and `live` with no line logged and `live` lost an uncommitted edit; with the switch the server keeps running |
| `--allow-host NAME`, `--log-requests` | none, off | as for `ikam live` | not scored |
| `max-conns N`, `conns NAME N`, `idle SECS`, `open-files N` in the `ikam host` config (E585) | off, off, 120, off | caps connections for the host and for each project (by the project a request names), so one project's clients cannot fill the open-files limit and leave the others unserved, against clients past a cap getting 503; `open-files` asks for a higher limit at start | at 256 open files, 124 held connections to one project stopped the other project's requests and commits; with `max-conns 90` and `conns` 20 each, the other project answered in 1 to 4 ms |
| `attribute NAME` in the `ikam host` config (E590) | off | each of NAME's commits names who made its edits, a `Changed-by:` line for each user or token (`token ID`, `unknown` for an edit with no caller), and a merge, proposal or acceptance through a share names who asked; a caller's own message with such a line is refused; the `history` tool and the changes page show the names; against names kept in the history, and a commit naming everyone whose waiting edits it holds rather than one commit per person | two writers and an owner on one project: on main no commit named anyone, a tool commit took another writer's save unsaid and a writer's message "bob: ..." or `Changed-by: bob` was taken as written; with the line every commit named its callers and the forged line was refused |
| `edit-journal NAME` in the `ikam host` config (E591) | off | as `ikam live --edit-journal` (E398), for project NAME: each answered edit is synced to `<store>/live-journal` before the answer, and the next start commits what a killed host left there, against one more sync per edit and a journal read at start | a host killed 0.2 s after answering five saves and an agent's write in two projects: 0 of 6 kept without, 6 of 6 with (and in five runs killed 0.01 to 0.05 s after); 3 s after, an agent's write held for its commit was still lost without |
| `auth-fails N/m` in the `ikam host` config (E592) | off | each user name or token id may fail sign-in N times a minute (a burst of N, then one every minute/N); past that, every request naming it gets 429 with `Retry-After`, the right password included, on every project and the explorer; against anyone who knows a name being able to pause it by failing on purpose | 4 clients guessing one password: about 2,800 wrong guesses a second, all 401, without; with 10/m, 10 answered 401 and the rest 429 |
| `--auth-fails N/m` (also `N/s`, `N/h`) on `ikam live` and `ikam db serve`, or `auth.fails.per` and `auth.fails.every` in a `--spec FILE` build spec (E570) | off; refused without `IKAM_AUTH` | as E592's host line, for these two servers: each user name may fail its password N times per unit (a burst of N, then one every unit/N); past that, every request naming it gets 429 with `Retry-After`, the right password included; guests on `live --public` and db serve's read-only password are never counted; a flag wins over the spec; against anyone who knows a name being able to pause it by failing on purpose | 4 clients guessing one password: about 4,300 to 4,500 wrong guesses a second on each, all 401, without; with 10/m (flag or spec), 10 answered 401 and the rest 429 |
| `paths=A,B` at the end of a `write` user or token line in the `ikam host` config (E593) | off (writes anywhere in the project) | the caller writes only those paths and below (WebDAV 403, a tool error; a change with any part outside refused whole), may not open, promote or discard drafts or propose to another project, and still reads the whole project; against an owner creating the folders above its paths | an agent's write token: on main it overwrote another file, rewrote a note and deleted a folder; with `paths=agent` each was refused and its own folder written as before |
| `scope=SCOPE` at the end of a `read` token line in the `ikam host` config (E599) | off (the token reads the whole project) | the token reads only that part (a share's scope: `path:`, `section:`, `fragments:`, `records:`, `records-content:`, `graph:`), as last committed, at `GET /scope/ACTION` with the share read actions; every other page, tool and WebDAV request answers 403, so it gets no project page, history or tools | a token meant for `pub/`: on main it read `priv/` by WebDAV, tools, search and history (200); with `scope=path:pub`, 403 for all of those, `pub/` through `/scope/` 200 |
| `frame-ancestors SOURCE...` in the `ikam host` config (E610) | off | every answer of every project and the explorer says which sites may show it in a frame (`Content-Security-Policy: frame-ancestors`, `X-Frame-Options` for `'none'` and `'self'`) and is not content-sniffed (`nosniff`), so another site cannot frame an owner's page under a decoy and steer a click; against pages that can no longer be embedded anywhere the line leaves out | headers only; no measurable cost |

## Text embeddings in the kernel (E387)

| Setting | Default | Trade | Measured |
|---|---|---|---|
| cargo feature `embed`, `embed::Embedder::open(dir, pin, max_tokens)` | off (not built) | vectors made in the kernel from a BERT-class model folder (bge-small-en-v1.5), `Embedder::id` (a BLAKE3 of weights, tokenizer, config, token limit and pooling) as the stored vectors' id and an optional pin on the weights; adds candle and tokenizers to the build; embedding is the ingest cost of semantic search on a CPU | E387: bge-small's shape on 4 cloud CPUs, 30-65 ms a 64-token text, 0.6-0.7 s a 510-token one, up to 2.2 GB for 32 long texts at once; quality on real weights not yet measured |

## Laying out a project for `ikam mcp` (E550 to E554)

Not settings but choices a project's owner makes; `docs/ikam/organizing-projects.md`
is the guide.

| Choice | Trade | Measured |
|---|---|---|
| where project lines fall (each project its own store) | isolation against bytes: a store learns its dictionaries, groups and slice bases from its own files, and nothing crosses stores | 24 cases' documents: one store 385,045 B; per size 1.40x, per industry 1.66x, per case 3.35x, per file type 1.003x (E550); with images per case 2.81x (E126: 2.81x) |
| folders inside a project | none in bytes beyond trees | by case 385,045, by type 391,110, flat 375,139 (E551) |
| versions as commits or side-by-side copies | the same bytes; copies crowd search | copies: 2.37 projects in a rank top 10, the newest first at most 66 of 550 times; commits search as newest-only (E552) |
| filling a project through the MCP or `ingest` | an agent's file-by-file writes against a store that waits for `repack` | 531 text files: MCP 806,263 B before repack (4.30x ingest), 200,878 after repack and gc (1.07x) (E554) |


## Backups (E579)

`ikam [--store SRC] backup --to DEST`, as flags or in a YAML build spec
(`--spec FILE`, `kind: Build`, under `backup:`); a flag wins over the spec.
`ikam backup list --from DEST` and `ikam backup restore --from DEST
[--snapshot N] --to NEWDIR [--prune]` read the backup.

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `backup.to`, `--to DIR` | none (required) | the backup store, an ikam store on disk of its own; a pack store and the store being backed up are refused | 40 rounds of kernel src: 1,513,432 B against git's packed 951,083 (E579) |
| `backup.verify`, `--verify new\|all\|fsck\|none` | `new` | what a run reads back before it records a snapshot: what the snapshot reaches that the last one did not, all of it, all of it plus `fsck` over the backup, or nothing; `none` records a snapshot it has not read | `new`: 2.4 s for 40 rounds of kernel src, 740 runs during commits, gc and repack with 0 failed and every snapshot restored (E579) |
| `backup.keep`, `--keep N` | 0 (all) | forgets all but the newest N snapshots and collects what only the forgotten ones reached; restore then reaches back only N | tests only (E579) |
| `backup.repack`, `--repack` | off | re-plans the backup's storage after the run, so it can keep an edit against content the source no longer holds; the next run copies back the source plan's pieces the repack dropped (a few hundred bytes in the tests) | repacked once after 40 rounds: 1,513,432 to 804,826 B (kernel src), 838,824 to 641,456 (docs), 12 and 32 s (E579) |
| `backup.passes`, `--passes N` | 3 | the most copy passes a run makes when its check finds an object missing (the source moved it mid-run) before it fails and records nothing | about 1,200 runs in the concurrent test never needed a third pass; a store hiding an object twice needs 3 (E579) |

## Compute's stored records (E670 to E683)

`ikam_compute::steps::Records`, from code or a YAML build spec (`steps::Records::from_spec`). Steps keep a stored evaluation as the kernel's recorded steps; the memo keeps its own database (E431, E452).

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `compute.records` | `steps` (E671; `memo` before) | `memo`: compute's own database, no platform key, no check steps or lineage | steps beat the memo in every phase on `MemStore`, `FsStore` and the `PackStore` ref log, ties aside; on a `PackStore` with ref files, per-node first runs 0.16 to 0.89x (a ref file and directory a step) and every other phase wins (E674, E675); `db serve --live` logs its refs from E676, `db serve --packs` keeps step refs as later records from E678, and with ref files alone they wait in memory for the next sync from E684, so every phase wins on every store (E684), and with a sync after each phase that writes, every phase but per-node first runs on light graphs with ref files alone (0.19 to 0.97x) |
| `compute.steps.platform`, `compute.steps.salt` | `pinned`, empty | part of every step's key: another platform or salt records apart and finds none of the old steps | (E670) |
| `compute.steps.batch` | on | a run's step refs (and on `FsStore` its objects) are made durable together at its end, so a crash mid-run keeps none of that run's refs; off, each ref is synced as it is filed | per-node first runs on disk 1.1 to 8.7x faster; nothing gained on `MemStore` (E671, E674) |
| `compute.steps.plain_writes` | on | step values are stored without the planner's search during a run, so more bytes until the cold pass or a repack plans them | per-node first runs on `MemStore` 1.4 to 3.3x faster (E672, E674) |
| `compute.steps.sync_later` (kernel `Repo::step_sync_later`, off unless set) | on | on a store that keeps refs in order without a sync (the pack store's ref log, or its later log in `db serve --packs`, E678), a run's step refs wait for the store's next sync, durable ref move or close (`Store::set_refs_later`): a crash before then loses them and their results are computed again, never a ref ahead of its output; on a pack store with ref files alone (`--packs --no-later-log`, E684) they wait in memory and are written as files then, after their objects; `MemStore` and `FsStore` move them durably as when off | whole-graph first runs on the ref log 5.52 to 11.7x the memo (rod, mixed) and 1.36 to 1.73x (matrix, chain), from 1.09 to 1.79x with durable step refs; per-node first runs 1.61 to 4.51x (E677); on `db serve --packs` with the later log 1.69 to 4.23x, whole-graph first runs 5.58 to 11.9x (rod, mixed) (E678); with ref files alone per-node first runs 5.31 to 12.2x, from 0.16 to 0.50x, and with a sync after each phase that writes every phase wins on every store but those first runs on light graphs, 0.19 to 0.97x on five of nine workloads (E684) |
| `compute.steps.check_threads` | 0 (every core) | a per-node check computes its heavy nodes on up to this many threads, each from the values its step recorded as inputs, then compares every node in order; 1 checks one node at a time | the matrix stage's per-node checks 1.57 to 1.99x the memo on every store, from 1.04 to 1.21x one at a time (E679) |
| `compute.steps.check_min_work` | 2^18 multiply-adds (2^20 in E679) | the least work for a node to be checked on a thread of its own, and for a part of a whole graph's check (E680); a check with fewer than two such nodes runs one node at a time | (E679, E680) |
| `compute.steps.check_parts` | on | a whole graph's first run that splits into two or more parts of `check_min_work` also files the values at the cuts between them, in one parts record named by a note on the graph's own step (kernel `Repo::step_put_noted`), so its checks run the parts at once on `check_threads` threads; the cost is one more object and the cut values' bytes on such a run, and gc, which does not follow notes, drops the parts record, after which a check runs in order | the matrix stage's whole-graph checks 1.76 to 2.90x the memo on every store, from 1.00 to 1.24x without parts in the same pass; a first run that files none pays about 1 us for its plan's lookup (E680) |
| `compute.steps.check_parts_percent` | 10 | the most a first run may spend filing its cut values, in percent of the graph's work, at `check_parts_price` an element; fewer parts when the cuts cost more, none when even two do | (E680) |
| `compute.steps.check_parts_price` | 16 multiply-adds an element | what filing a cut value costs; a node read across a cut that reads only inputs and constants and costs less to compute than to file is computed again by the part that reads it | stored as they are: about 20 on `FsStore`, 8 on the pack store, 4 in memory; compressed about 45 more (E680) |
| `compute.steps.check_parts_raw` (kernel `Repo::raw_hot_writes`, off unless set) | on | cut values are stored as they are, uncompressed and left out of the write-time slice index and sketches, until the cold pass or a repack; off, they are planned as other step values | a 128 KB cut costs its copy, where compressing it cost about 750 us and indexing it about 400 us (E680) |
| `compute.steps.known_bytes` | 32 MiB | memory: a process keeps a whole graph's inputs and outputs, once hashed, with their ids, for the store handle that hashed them, and a value that matches one of its own handle's bit for bit takes its id with a compare in place of a hash (and is stored again only where the store no longer holds it); past the limit every kept value is dropped at once, and a value of more than a quarter of it is not kept; 0 keeps none | the rod HVP n=1000 checked rerun 1.39 to 1.59x the memo on every store, from 0.86 to 1.20x without known values in the same pass; rod and mixed exact reruns 1.80 to 6.53x, from 1.02 to 3.66x (E681) |
| `compute.steps.raw_values` (kernel `Repo::raw_hot_writes` for step values) | on | step values are stored as they are, uncompressed, until the cold pass or a repack compresses them, and a per-node check reads the values it runs its heavy nodes from without their hash (kernel `Repo::read_unhashed`), comparing each bit for bit with the value it computes for that node before any node it fed is judged; a value whose bytes changed in the store makes the check run one node at a time, as in order; off, values are compressed as written and read with their hash | per-node checks of the matrix stage 1.24 to 2.02x the memo on every store, against 0.70 to 1.34x with it off in the same pass; first runs on `MemStore` 1.1 to 3.8x faster than with it off; the cost is room: a store holds 1.0 to 3.6 times the bytes until the cold pass or a repack (E683) |
| `compute.steps.op_prices` | `tanh=90 exp=51 ln=42 sin=35 cos=35 sqrt=13` | what an element of an op's output costs a check, in multiply-adds of a product, for the ops dearer than reading and writing it; a per-node check runs a node on a thread of its own and a whole graph's first run plans its parts by these costs; ops not named cost the elements they read or write | as `pinned` arithmetic took against its 128 by 128 product on a 4-core Xeon: `tanh` over 16,384 elements 215 us, the product 306 us; the matrix stage's per-node checks on `MemStore` 1,133 and 1,115 us with these prices, 1,277 and 1,241 us with every op priced by its bytes (30 repetitions, interleaved); its whole-graph checks 770 and 870 us against 780 and 899; the rod and mixed workloads unchanged (E683) |
| `Repo::step_keep` | 65,536 | memory: each kept lookup holds its ref name and decoded record; 0 keeps none | exact reruns per node 12 to 25x faster than the memo on `MemStore` (E673, E674) |

## The explorer's project pages (E900 to E907, E910, E914)

`ikam host` shows a project's runs and source only when its config names a Project spec; the spec, kept in the project's own tree, says how. Pictures and views also need `view-specs NAME` (E560).

| Setting | Default | Trade | Measured |
|---|---|---|---|
| `project-page NAME [PATH]` | off (PATH `project.yaml`) | the project page reads PATH on every view: a card per run (its table and kept spec read, its picture drawn by the view route on each load) and a page per run at `/projects/NAME/runs/RUN` | four runs, 45 of 45 demo checks (E900, E901) |
| `runs.*`, `source.*` in the spec | none | which folder holds the runs, what each card and run page shows, what counts as a good or bad verdict, where each run's spec lives now (for the "spec changed since" mark), which paths are the source and its mirror; unknown keys are refused | (E900) |
| `label` in a View | the y title, where the view has other layers | the main layer's name in the legend; with a colour field the series are named by it and nothing is added | (E902) |
| `scheme` design token | `light` | `dark` draws with the `dark.*` tokens; `auto` draws for both (light attributes, role classes and a small style per drawing), following the page's `data-theme` or the system; the explorer draws every view with `auto` | (E904) |
| `dark.color.*`, `dark.palette` design tokens | a dark set measured against the explorer's dark surface | the colours a view takes in dark; set in a design or a view's `style.*` | dark palette 6.0 to 9.2:1 on the dark surface (E904, E906) |
| `color.domain` in a View | none: colours by order of appearance | each listed value (or a layer's legend name) keeps its palette colour on every drawing, unlisted values follow; the legend follows the list | one colour per category across a gallery (E905) |
| the explorer's theme switch | the system's | light or dark kept in the browser (`ikam-theme` in localStorage), set before the page draws | (E904) |
| `?runs=table` on a project page | cards | one table to compare the runs: verdict, facts, the spec keys that differ between runs | (E907) |
| `select.NAME.as`, `select.NAME.field` in a View | none | the view writes selection NAME: `interval-x` a drag across a numeric x, `point` a click on a legend entry (the color field's values); its own clause is drawn | (E910) |
| `filter.NAME.rule`, `.field`, `.data`, `.mode` in a View | none (with a key set: `crossfilter`, every source with the field, `filter`) | the view reads selection NAME: its sources' rows filtered by the clauses its rule takes (crossfilter leaves its own out; intersect; union); `highlight` keeps the rows left out, greyed; the axes keep every row | a brush redraws 2 linked views in 6 to 8 ms, 0.3 ms from the cache (E910) |
| `runs.linked` in a Project spec | none | a run page tab drawing the named tabs side by side, full width, sharing their selections; selections kept in the page's address | (E910) |
| `runs.rerun` in a Project spec | none: an edited spec is only marked "spec changed since" | names the host's runner that makes a run again when its spec at `runs.source` changes (kind, uses or keys), and makes one for a spec there with no run; once per spec version, a failure kept until the spec changes, one job at a time per project; the new run's files replace its folder as one commit `rerun NAME (from PATH)`; needs `runs.spec`, `runs.source` and a `runner` line | each run back 0.4 to 0.8 s after its runner's own time for quick runs, under 2 s for a slow one; an idle host spends no CPU on it (E914) |
| `runner PROJECT NAME DIR [timeout=SECS] [scratch=DIR] ARGV...` host line | none | what a runner runs: ARGV in DIR with `{spec}`, `{out}`, `{name}`, `{path}` and `IKAM_*` variables, its own process group, stopped at the timeout (600 s) or with the host; the spec is copied into a scratch folder (mode 700, the system's temporary folder unless `scratch=`) removed after; only the host config says what runs, so an edit to a tree cannot start a command | (E914) |
