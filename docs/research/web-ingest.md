# Research note: web pages into ikam (Firecrawl Local, Firecrawl's Alexandria, alexandria.org and similar), E690 (2026-12-03)

## Question

The owner asked to look into "Firecrawl local, Alexandria, and similar". What would each give ikam: a fetcher to call, code to depend on, a design to borrow, or nothing? And which experiments, in this log's format, would settle it?

"Alexandria" names two unrelated things. **Firecrawl's Alexandria** (launched with its Series B, September 2026) is the likelier meaning, since Firecrawl Local's own README names it beside search as what still goes to Firecrawl's cloud. **alexandria.org** is an older open-source web search engine. Both are covered.

## ikam today (read in code at main 8bee982)

- **Links in specs.** A `kind: Load` source may be `from: url:<https url>`, optionally pinned `#id=<hex>` (`spec.rs`, E516). `Fetch` resolves a link with a downloader the caller supplies; only a spec read from disk downloads, fetched bytes are stored by content id, and the lock names them by id, so locking again needs no network. No downloader ships: `Fetch` is used by tests only, and the CLI has no web loader, crawler or HTML-to-text step.
- **Loaders** are a run-time list given to `lock_with` (examples: `tagged-text`, `lean-tags` in `examples/stacks_common`). A web loader would be one more entry with its own keys.
- **HTML.** E112's markup split stores an XML or HTML file as a skeleton (tags) and its text runs, so the same words in another format can share bytes. The north corpora have HTML only as generated from markdown (`north/multiformat`), not real pages.
- **Search.** BM25 with blocked, bitpacked postings (E531) and pruning (E530), vectors with a cluster index (E532) and RaBitQ codes (E533), filters planned per query (E534), fusion, and an in-kernel text embedder behind the `embed` feature (E387). All off by default where they change results.
- **License.** The repository has no license file, so which licenses may be linked into ikam is not decided. Calling a tool as a separate program avoids deciding it now.

## Sources read

Licenses were read from each project's own LICENSE file or Cargo manifest on 2026-12-03 unless marked otherwise.

1. **Firecrawl Local**, `apps/local` in github.com/firecrawl/firecrawl (main): `README.md` and `Cargo.toml`, read in full; the repository `LICENSE`; PR 5685 (which added it), read in part. *Facts:*
   - Crate `firecrawl-local` 0.1.1, `license = "AGPL-3.0"`, a library and a binary. Installed with `cargo install firecrawl-local`; needs Rust and a C compiler. "There is no database, queue or container to run."
   - `scrape`, `crawl`, `map` and batch scrape run on the machine, with "the same cleaning code the Firecrawl API uses" (the shared `firecrawl-core` crate). `serve` answers the v2 API on 127.0.0.1; jobs live in memory and expire after an hour.
   - Formats: `markdown`, `html`, `rawHtml`, `links`; navigation and footers dropped unless `--full-page`. "PDFs and Office documents are parsed on your machine too" (dependencies `anydoc`, `pdf-inspector`). `json` and `summary` are skipped with a warning; screenshots need Chrome.
   - Pages that need JavaScript use a Chrome already installed (`--browser auto|never|always`); without one, static pages still work.
   - Crawl options: `--limit` (default 100), `--max-depth`, `--include` and `--exclude` path regexes, `--entire-domain`, `--out` (one markdown file per page). It reads `robots.txt` when crawling and names itself `FirecrawlLocal` in its User-Agent.
   - **Cloud hand-off.** `FIRECRAWL_CLOUD=auto` is the default: search, the fallback for pages that block the machine, and Alexandria go to Firecrawl Cloud, and "cloud calls carry a random install ID". `off` sends nothing; an unrecognised value counts as `off`.
   - `serve` refuses localhost and private addresses unless `--allow-private`; link-local and cloud-metadata addresses are always refused, after redirects too.
   - PR 5685's own benchmark (Linux VM, 6 CPUs, 216 saved pages, browser off): 56, 243 and 237 pages a second at concurrency 1, 8 and 32, idle 20 MB, peak 594 MB, against the Docker stack's 1.1, 1.1 and 0.9 pages a second, idle 2.5 GB, peak 4.8 GB. Their numbers, not reproduced here.
2. **Firecrawl self-hosted**, docs.firecrawl.dev/contributing/self-host and `SELF_HOST.md` (v2.11.0). A Docker Compose stack in `apps/api` (API with workers, a Playwright service, Redis, a Postgres queue), AGPL-3.0. Fire-engine (anti-bot) "is not included"; LLM formats need an OpenAI-compatible endpoint or Ollama; Alexandria: "Use Firecrawl Cloud". No published minimum host size. Firecrawl Local does not change it.
3. **Firecrawl's Alexandria**: its launch post (2026-09-22), the ChatGPT and Codex post (2026-09-29), VentureBeat's article (2026-11-19), and its catalog pages. *Facts:* a hosted layer that lets an agent discover, inspect and call 550+ data providers (Wikipedia, GitHub, Hugging Face, ClinicalTrials.gov, SEC filings and others) and Firecrawl's own indexes (Research; Developer, over documentation, READMEs, issues and merged pull requests, returning matched passages; Government and Legal, over 30 million US government pages per VentureBeat). Billed in Firecrawl credits per call (the Developer Index 2 credits per 10 results; others vary), discovery free, an account required; providers are paid per use. VentureBeat: "The materials reviewed for this article do not establish an open-source release of Alexandria itself." Nothing read says how its indexes are built (crawl cadence, chunking, embeddings).
4. **alexandria.org**, github.com/alexandria-org/alexandria: README, `documentation/full_text_indexes.md`, `CMakeLists.txt`, LICENSE (MIT). C++ "Full text search engine powering Alexandria.org". An index is a hash table of word ids to posting lists stored as roaring bitmaps, in a paged file with per-page headers of keys, positions and lengths. A 2022 forum comment says it is built on Common Crawl (not checked). Recent activity not checked.
5. **spider and spider_transformations** (Rust), docs.rs manifests and READMEs, LICENSE (MIT). An async crawler (Tokio, reqwest, lol_html) with optional features: `sitemap`, `chrome` (headless browser), `smart` (plain HTTP first, browser when needed), `cache`, `rate_limit`; robots.txt and depth and budget limits. `spider_transformations` turns HTML into Markdown, CommonMark or text, with a readability pass. Both are libraries; the defaults pull in `io_uring` and NUMA features, so `default-features = false` suits a library user. A commercial cloud (spider.cloud) sits beside the MIT crates. Latest spider 2.53.9 (2026-09-05).
6. **Other extractors and crawlers**, LICENSE files: Crawl4AI (Apache-2.0; Python and Playwright; markdown, CSS and LLM extraction, adaptive crawling, a Docker server with MCP), Jina Reader (Apache-2.0; one URL to markdown; its hosted API is separate), Trafilatura (Apache-2.0; Python main-text extraction), Docling and MarkItDown (MIT; documents to markdown, not crawlers). From a review page only, not their repositories: Crawlee (Apache-2.0), Scrapy (BSD-3-Clause), fastCRW (Rust, AGPL-3.0).
7. **Open web indexes**, LICENSE files: Stract (AGPL-3.0, Rust), Marginalia Search (AGPL-3.0), Mwmbl (AGPL-3.0); each runs its own crawl and index. Common Crawl publishes monthly crawls as WARC (raw responses), WAT (metadata) and WET (extracted text) files under its own terms of use (not read this session).

## Already the same in ikam

- Firecrawl's job is turning a URL into clean text; ikam's is keeping what was fetched, once, versioned and searchable. They meet at the loader: ikam needs bytes and a cleaned form, not a crawler of its own.
- Pinning a link by content id, and a lock that needs no network to rebuild, already give what a crawl archive needs for reproducibility.
- Alexandria's "library of providers an agent calls" is, in ikam terms, a set of `Load` templates (where a source is and how to read it) stored like any other content and shared. The owner already asked for specs and templates to live in chaotica; nothing new is needed to copy the idea.
- alexandria.org's posting lists: ikam's E531 blocks already store gaps bitpacked in blocks of 128 behind skip entries, which serves scoring. Roaring bitmaps would only matter for presence sets (filters), which E534 handles without stored bitmaps.

## Hypotheses

Each is off by default, its parameters in a spec, and its data fetched at run time and never committed. Runs that fetch pages need a machine with open network; the cloud machines this log usually runs on reach very few sites.

**H1. Which fetcher gives the best text per CPU second (sources 1, 5, 6).** Planned as **E691**.
- Change: none in the kernel. A harness under `experiments/web-fetch/` takes one URL list (documentation sites, a news site, encyclopedia pages, forum threads, 20 PDFs and Office files; about 300 URLs) and fetches it with Firecrawl Local (`--browser never` and `auto`, `FIRECRAWL_CLOUD=off`), spider with spider_transformations (readability on and off), Crawl4AI, Trafilatura and Jina Reader self-hosted, each from a fresh start, the same concurrency, the same hour.
- Measure: pages a second, CPU seconds, peak memory; main-text word precision and recall against a hand-checked main text for 40 of the pages; boilerplate share (words also found on 50% of a site's pages); links found; PDFs and Office files read; bytes of markdown per page.
- Expect: Firecrawl Local and spider far ahead of the browser-first tools in pages a second and memory; Trafilatura and Firecrawl Local ahead on main-text precision; spider_transformations within a few points of Firecrawl Local. If so, spider can be an in-process option behind a cargo feature and Firecrawl Local stays an external one.

**H2. A web loader: "load from here like this" for pages and sites (sources 1, 5).** Planned as **E692**, after E691.
- Change: a `web` loader for `kind: Load` specs. `from: url:https://...` plus keys `fetch` (`firecrawl-local` | `spider` | `http`; which program or library fetches), `endpoint` (for `firecrawl-local`, an address on this machine), `formats` (`[markdown, raw]` by default), `crawl.limit`, `crawl.depth`, `crawl.include`, `crawl.exclude`, `robots` (default `true`), `rate` (requests a second per host) and `browser` (`never` | `auto`). Each page is stored raw and cleaned, both by content id, as a tree under the source's `at` with a graph node per page and `links` edges between pages fetched. The lock names every page by id, so relocking needs no network and a page whose content changes gives a new lock. Firecrawl Local is called as a separate program over HTTP, never linked (AGPL-3.0); spider only behind a cargo feature, off by default.
- Gate: a crawl relocked with the network off gives the same lock id; every stored page reads back byte for byte; no URL a site's robots.txt disallows is fetched when `robots: true`; with `fetch: firecrawl-local`, the harness checks that nothing reached Firecrawl Cloud (it is started with `FIRECRAWL_CLOUD=off`).
- Expect: a capability, neither score moves.

**H3. A page and its markdown as one graph (sources 1, 5; E112).** Planned as **E693**, after E691.
- Change: a benchmark change, its own entry: `north/web`, a few hundred saved public pages as raw HTML beside the markdown E691's winner made of each. No kernel change.
- Expect: with E112's split the markdown's words are found in the HTML's text runs, so the one-store bytes are well below the HTML and the markdown stored apart (`sharing_kernel` below 0.8), and the markdown costs little over the HTML alone. If the extractor rewrites text (entities, whitespace, list markers), the sharing falls, and how far measures how much a cleaned form should be stored as a derivation of the raw page instead of on its own.

**H4. Recrawls and boilerplate dedup (sources 1, 7; `semantic-grouping.md`, Manku et al.).** Planned as **E694**.
- Change: none in the kernel. The same few sites crawled at several dates by E692's loader, and, as a second corpus, the WARC records of the same URLs taken from three monthly Common Crawl crawls. Each crawl committed to one store in order.
- Measure: stored bytes per crawl after the first, against the crawl's own WARC gzip and against zstd with a dictionary; bytes reached from two or more pages (headers, footers, navigation); how many pages are near-duplicates by a 64-bit simhash at distance 3 or less.
- Expect: a later crawl costs a few percent of a compressed archive of it, as E579's backups of edited trees did, and a site's shared boilerplate is stored about once. If near-duplicate pages are many and not deduplicated, that is a case for grouping by simhash, recorded as a new hypothesis.

**H5. Search over a crawled documentation set: ikam's own developer index (sources 3, 1, 5).** Planned as **E695**, after E692.
- Change: none in the kernel. A search spec (E501) over a crawl of a few public Rust documentation sites: BM25, the E387 embedder, and their fusion, over pages and over passages cut at headings. 60 questions written from the pages, each with the page that answers it.
- Measure: recall at 10 and MRR for each method and cut; index bytes; p50 and p99 query time.
- Expect: fusion over heading passages best (an inference, not measured on web pages yet). Firecrawl's Developer Index is the outside baseline Alexandria offers, but it costs credits per call and sends the questions to Firecrawl, so it is run only on the owner's say-so and otherwise left out.

**H6. Roaring bitmaps for presence sets (source 4).** Planned as **E696**, low priority.
- Change: `search.filter.sets: none | roaring` (default `none`): a roaring bitmap per filter prefix and per term's rows, for E534's `exact` plan.
- Expect: little. E534 already plans filters without stored bitmaps and E531's blocks serve scoring; the bitmaps may pay only for many-filter queries over a million rows. Kept here so the idea is not lost.

## Not borrowed

- **Firecrawl's Alexandria itself.** It is a paid, hosted broker: an account, credits per call, and every query sent to Firecrawl. Nothing of it runs locally or can be stored, beyond what a call returns. The idea (a catalog of sources an agent can call) is already ikam's templates.
- **Firecrawl's Docker stack.** Firecrawl Local does the same scrape, crawl and map from one binary with no database or queue; the stack adds LLM extraction and screenshots ikam does not need.
- **Linking Firecrawl Local's crate.** It is a library too, but AGPL-3.0, so linking it would put the binary under that license; calling the program keeps the question open.
- **A web search index of ikam's own (Stract, Marginalia, Mwmbl, alexandria.org).** A crawl of the open web is a different product from a store of chosen sources; their code is AGPL-3.0 (alexandria.org MIT) and their use to ikam is as designs, which E531 to E535 already cover.
- **Browser-first tools (Crawl4AI, Crawlee) as defaults.** Python or Node plus a browser for every page is heavy beside two Rust options; Crawl4AI stays in E691 as a quality reference.

## Unknowns

- Whether Firecrawl Local builds and runs on Apple silicon (not stated; it is plain Rust with optional Chrome, so likely, inferred) and its real speed outside Firecrawl's benchmark.
- How Firecrawl's Developer Index is built and refreshed; nothing read says.
- alexandria.org's current activity and index size.
- Common Crawl's terms for keeping its data in a store, and the size of one month's WARC records for a few chosen sites.
