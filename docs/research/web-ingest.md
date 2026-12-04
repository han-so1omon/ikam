# Research note: web techniques to build into ikam (from Firecrawl Local, Firecrawl's Alexandria, alexandria.org and similar), E690 (2026-12-03, reworked 2026-12-04)

## Question

The owner asked to look into "Firecrawl local, Alexandria, and similar", then said what for: "Not necessarily to use with ikam although maybe but to incorporate ideas from those into ikam". So the question is which of their techniques ikam should take in as its own, each as a spec option off by default ("build this with these parameters", YAML), and how to measure each one in this log's format. Running the tools beside ikam stays possible, as a reference to measure against or an optional fetcher, but it is not the plan.

"Alexandria" names two unrelated things. **Firecrawl's Alexandria** (launched with its Series B, September 2026) is the likelier meaning, since Firecrawl Local's own README names it beside search as what still goes to Firecrawl's cloud. **alexandria.org** is an older open-source web search engine. Both are covered.

## ikam today (read in code at main 8bee982)

- **Links in specs.** A `kind: Load` source may be `from: url:<https url>`, optionally pinned `#id=<hex>` (`spec.rs`, E516). `Fetch` resolves a link with a downloader the caller supplies; only a spec read from disk downloads, fetched bytes are stored by content id, and the lock names them by id, so locking again needs no network. No downloader ships: `Fetch` is used by tests only, and there is no web loader or crawler.
- **Loaders** are a run-time list given to `lock_with`, each with documented keys (`Key { name, ty, default, doc, since }`); `kind: Template` is a spec with holes that another spec fills in.
- **HTML.** E112's markup split stores an HTML or XML file as a skeleton (tags) and its text runs, so the same words in another format share bytes. The renderers turn markdown into HTML and docx and splice edits into them (E158 to E181); nothing turns HTML into markdown or picks a page's main text.
- **Search text.** `ikam live` searches a file's text (`bin/ikam/text.rs`, E110). An HTML file is UTF-8, so its text is the page as it is: tags, scripts and menus included. PDFs give their text layer (E102) and Office files their XML members as plain text, without headings or tables. Questions rank 12-line windows (`PASSAGE_LINES`), optionally from a kept word index (E378).
- **Search engine.** BM25 with blocked, bitpacked postings (E531) and pruning (E530), vectors with a cluster index (E532) and RaBitQ codes (E533), filters planned per query (E534), fusion, search specs (E501), and an in-kernel text embedder behind the `embed` feature (E387).
- **Agents.** `ikam mcp` serves tools to agents (read, drafts, render tools); there is no tool to find or run a spec.
- **License.** The repository has no license file. Ideas can be taken from any of the projects below; code only from the MIT or Apache-2.0 ones, with their notices. Firecrawl's code is AGPL-3.0 and is not copied.

## Sources read

Licenses were read from each project's own LICENSE file or Cargo manifest on 2026-12-03 unless marked otherwise.

1. **Firecrawl Local**, `apps/local` in github.com/firecrawl/firecrawl (main): `README.md`, `Cargo.toml` and `src/main.rs`, read in full; the repository `LICENSE`; PR 5685 (which added it), read in part. *Facts:*
   - Crate `firecrawl-local` 0.1.1, `license = "AGPL-3.0"`, a library and a binary, installed with `cargo install firecrawl-local`. "There is no database, queue or container to run."
   - `scrape`, `crawl`, `map` and batch scrape run on the machine, with "the same cleaning code the Firecrawl API uses" (the shared `firecrawl-core` crate). Formats: `markdown`, `html`, `rawHtml`, `links`. Main content only unless `--full-page`. "PDFs and Office documents are parsed on your machine too."
   - `crawl`: `--limit` (default 100), `--max-depth`, `--include` and `--exclude` path regexes, `--entire-domain`, `--concurrency`, `--ignore-robots`; robots.txt read by default; the JSON result lists pages, errors and robots-blocked URLs. `map` lists a site's URLs "from its sitemaps and start page".
   - Network safety: link-local and cloud-metadata addresses are refused in every mode, "including after redirects and DNS resolution"; `serve` also refuses localhost and private addresses unless `--allow-private`; `--public-only` does the same for the CLI. Chrome, when used, runs behind a loopback proxy that checks every connection it opens.
   - Cloud hand-off: `FIRECRAWL_CLOUD=auto` is the default: search, the fallback for pages that block the machine, and Alexandria go to Firecrawl Cloud, and "cloud calls carry a random install ID". `off` sends nothing; an unrecognised value counts as `off`.
   - PR 5685's own benchmark (216 saved pages, browser off): 56, 243 and 237 pages a second at concurrency 1, 8 and 32, peak 594 MB, against the Docker stack's 1.1 pages a second and 4.8 GB. Their numbers, not reproduced here.
2. **Firecrawl self-hosted**, docs.firecrawl.dev/contributing/self-host and `SELF_HOST.md` (v2.11.0): a Docker Compose stack (API with workers, Playwright, Redis, a Postgres queue), AGPL-3.0; anti-bot "is not included"; Alexandria: "Use Firecrawl Cloud".
3. **Firecrawl's Alexandria**: its launch post (2026-09-22), the ChatGPT and Codex post (2026-09-29), VentureBeat's article (2026-11-19) and its catalog pages. *Facts:* a hosted layer that lets an agent **discover**, **inspect** and **call** 550+ data providers (Wikipedia, GitHub, Hugging Face, ClinicalTrials.gov, SEC filings and others) and Firecrawl's own indexes (Research; Developer, over documentation, READMEs, issues and merged pull requests, returning matched passages; Government and Legal, over 30 million US government pages per VentureBeat). Billed per call in Firecrawl credits, discovery free, an account required. VentureBeat: "The materials reviewed for this article do not establish an open-source release of Alexandria itself." Nothing read says how its indexes are built.
4. **alexandria.org**, github.com/alexandria-org/alexandria: README, `documentation/full_text_indexes.md`, LICENSE (MIT). A C++ full-text engine: word ids hashed to posting lists stored as roaring bitmaps, in a paged file with per-page headers.
5. **spider and spider_transformations** (Rust, MIT), docs.rs manifests and READMEs: an async crawler with optional `sitemap`, `chrome`, `smart` (plain HTTP first, browser when needed), `cache` and `rate_limit` features, robots.txt, depth and budget limits; HTML to Markdown, CommonMark or text with a readability pass.
6. **Other extractors**, LICENSE files: Trafilatura (Apache-2.0; Python main-text extraction), Crawl4AI (Apache-2.0; Python and Playwright), Jina Reader (Apache-2.0), Docling and MarkItDown (MIT; documents to markdown).
7. **Open web indexes**, LICENSE files: Stract, Marginalia Search, Mwmbl (AGPL-3.0). Common Crawl publishes monthly crawls as WARC (raw responses), WAT (metadata) and WET (extracted text) under its own terms of use (not read).
8. **Article extraction benchmark**, github.com/scrapinghub/article-extraction-benchmark: README, `evaluate.py`, `ground-truth.json`, `output/trafilatura.json` and the 181 pages in `html/`, LICENSE (MIT), read 2026-12-04. 181 pages from different sites, each with its article body by hand; scored on 4-word shingles, each page normalised, mean precision and recall over pages, F1 of the two means. Its README's table (their runs): Trafilatura 2.0.0 F1 0.958, `rs_trafilatura` (a Rust port, listed as MIT or Apache-2.0, not checked in its repository) 0.970, Readability.js 0.947, `dom_smoothie` (Rust) 0.865, plain HTML to text 0.665, HTML-to-markdown crates without extraction 0.15 to 0.52.

## Techniques to take into ikam

Each is a key of a loader or a render in a `kind: Load` spec, with a default that leaves today's behaviour unchanged, and each is measured before it is kept.

**T1. Main text: pick what a reader came for (sources 1, 5, 6, 8).** Firecrawl's "main content only", Trafilatura, readability and the boilerpipe family all drop menus, footers and sidebars, with three kinds of rule: tag and name rules (`nav`, `footer`, `class="sidebar"`), block rules (length and share of words inside links) and container scoring (the element whose paragraphs hold the most text wins). In ikam, E112 already splits a page into a skeleton and text runs, so a main-text method only has to **choose runs**: the cleaned page is a render over the same stored runs, a few bytes a page, and a better method later re-renders without fetching again. Key: `keep.main: none | tags | main | density | container | shared` (default `none`).

**T2. Boilerplate as what dedups across pages (ikam's own; prompted by sources 1 and 4).** The other tools judge one page at a time. ikam stores a run once however many pages reach it, so the count of a site's pages that reach a run is a boilerplate signal no single-page tool has: a block on half or more of a site's pages is a menu or a footer. Key value `keep.main: shared`, with `keep.shared.min_pages` (default 4) and `keep.shared.share` (default 0.5).

**T3. Markdown as a render, not a copy (sources 1, 5, 6).** Every tool here outputs markdown. In ikam it should be a render chain over the page's skeleton and runs (headings, lists, links, tables, code), like the existing markdown-to-HTML renderers run backwards, so the page's words are stored once. Keys: `keep.markdown: false | true`, `render.markdown.links: inline | text | drop`, `render.markdown.tables: gfm | text`.

**T4. A polite crawler with its state in the store (sources 1, 5, 7).** Frontier, visited set, per-URL validators (ETag, Last-Modified) and content ids kept as ikam content, so a crawl resumes from its lock, a recrawl sends conditional requests, and an unchanged page costs no bytes. Robots.txt (with crawl-delay), a rate per host, sitemaps as seeds (Firecrawl's `map`), path include and exclude, depth and page limits, a User-Agent that names ikam. Keys: `crawl.limit`, `crawl.depth`, `crawl.include`, `crawl.exclude`, `crawl.rate`, `crawl.robots` (default `true`), `crawl.sitemap`, `crawl.recrawl: none | conditional`.

**T5. Fetch safety (source 1).** Refuse localhost, private, link-local and cloud-metadata addresses, checked after every redirect and DNS answer, unless a spec says `fetch.private: true`; cap bytes a page (`fetch.max_bytes`). Firecrawl Local's rule is the model; a spec read from a shared catalog must not reach the machine's own network by default.

**T6. Documents with structure (sources 1, 6).** ikam already stores PDFs and Office files losslessly and searches their text, but flat. Firecrawl Local, Docling and MarkItDown give headings, tables and reading order as markdown. Key: `keep.structure: none | headings | tables` on PDF and Office loaders, rendered like T3.

**T7. Passages cut at headings, and a developer index (sources 3, 4).** Firecrawl's Developer Index returns matched passages over docs, READMEs, issues and pull requests. ikam's questions rank 12-line windows; cutting at headings is a search spec key, `search.rows.cut: lines | headings` (default `lines`). Roaring bitmaps for filter sets (alexandria.org) are kept as a low-priority option, `search.filter.sets: none | roaring`.

**T8. A catalog of sources an agent can discover, inspect and run (source 3).** Alexandria's three steps map onto pieces ikam has: discover is a search over stored `kind: Template` specs and their key docs; inspect is a template's keys, defaults, docs and an example; run is lock and build. What is missing is the call path: `ikam spec find`, `ikam spec show` and `ikam spec run`, and the same three as `ikam mcp` tools, over templates stored in chaotica. No credits, no provider broker: a template says where a source is and how to read it, and the bytes it fetches are pinned in the lock.

A spec using T1 to T5 would read:

```yaml
apiVersion: ikam/v1
kind: Load
source:
  rust-book:
    from: url:https://doc.rust-lang.org/book/
    as: web
    crawl: { limit: 200, depth: 3, include: ["^/book/"], rate: 1.0, recrawl: conditional }
    fetch: { via: http, max_bytes: 5000000 }
    keep: { main: container, markdown: true }
```

## Measured so far (E691, part one, on a cloud machine)

The harness `packages/kernel/experiments/web-extract/web_extract.py` has the T1 and T2 methods as small standard-library prototypes, so each can be written again in Rust if it earns it. Its scorer, run on the benchmark's own `output/trafilatura.json`, gives F1 0.9575, precision 0.9383, recall 0.9775 (the README: 0.958, 0.938, 0.978). On the 181 benchmark pages (one core, no network after download):

| method | F1 | precision | recall | pages a second |
| --- | --- | --- | --- | --- |
| text (all visible text) | 0.672 | 0.507 | 0.994 | 105 |
| tags | 0.784 | 0.736 | 0.839 | 112 |
| main (single main or article) | 0.836 | 0.795 | 0.882 | 112 |
| density | 0.819 | 0.844 | 0.795 | 113 |
| container | 0.877 | 0.892 | 0.863 | 102 |
| Trafilatura 2.4.0 | 0.960 | 0.942 | 0.978 | 70 |

Container scoring is the best simple rule, 8 points behind Trafilatura; tag rules alone cut too much (recall 0.84). Trafilatura's mix of rules is the bar, and a Rust port of it is listed at 0.970 under licenses ikam can use. The `shared` method needs several pages from one site, which the benchmark does not have; it runs on the crawl in part two. Part two (Firecrawl Local on the same pages, a live crawl of six public sites, `shared`) needs a machine with open network.

## Planned experiments

Each is off by default, its parameters in a spec, and its fetched data never committed.

- **E691, main-text methods (T1, T2).** Part one above. Part two on a machine with open network: Firecrawl Local (cloud off, no browser) on the same 181 pages, served from 127.0.0.1; a crawl of six public documentation and encyclopedia sites, 25 pages each, by the harness's own polite crawler and by Firecrawl Local; on those pages, every method's size, boilerplate share and agreement with Trafilatura and Firecrawl Local. Keep: a method within 2 F1 points of Trafilatura on the benchmark, or `shared` cutting boilerplate share by half with agreement above 0.9.
- **E692, the `web` loader (T3, T4, T5).** `as: web` with the `crawl.*`, `fetch.*` and `keep.*` keys above; ikam's own fetcher by default, `fetch.via: firecrawl-local | spider` as optional outside fetchers (a separate program, or a cargo feature, off). Gate: a crawl relocked with the network off gives the same lock id; every page reads back byte for byte; no URL robots.txt disallows is fetched; a redirect to a private address is refused.
- **E693, `north/web` (T1, T3).** A few hundred saved public pages, each stored raw with its main-text choice and markdown as renders over the same runs. Expect the main text and markdown to cost a few percent over the raw page, against roughly the page's text size again when stored as copies.
- **E694, recrawl and boilerplate dedup (T2, T4).** The same sites recrawled at several dates with conditional requests, and Common Crawl WARC records of the same URLs read by a `warc` loader. Measure: bytes per later crawl against its WARC gzip and zstd with a dictionary; requests answered 304; runs reached from two or more pages; near-duplicates by 64-bit simhash.
- **E695, a developer index (T7).** A search spec over a crawl of public Rust documentation: BM25, the E387 embedder and fusion, over 12-line windows against heading passages; 60 questions with the page that answers each. Firecrawl's Developer Index only as an outside baseline on the owner's say-so (paid, and it sends the questions out).
- **E696, roaring filter sets (T7).** Low priority, as before.
- **E697, documents with structure (T6).** PDF and docx to markdown with headings and tables, scored against the markdown originals in `north/tables` (E100) and `north/multiformat`, with Docling, MarkItDown and Firecrawl Local's document parsing as references.
- **E698, a source catalog (T8).** Templates for a dozen kinds of public source (a documentation site, a sitemap, a Wikipedia article, a GitHub repository's files, an arXiv listing, a CSV over https, a Common Crawl WARC set and others), found, shown and run through `ikam spec find/show/run` and `ikam mcp`. Gate: each template locks and builds from its pins with the network off.

## Using the tools themselves (optional)

- **Firecrawl Local** is the strongest outside fetcher: one binary, fast, robots and address rules built in. It can sit behind `fetch.via: firecrawl-local` as a separate program, started with `FIRECRAWL_CLOUD=off`. Linking its crate would put ikam under AGPL-3.0.
- **spider** (MIT) could be the in-process fetcher behind a cargo feature if E692's own fetcher proves too slow.
- **Trafilatura** stays the quality reference for E691; the Rust port is the candidate to depend on if a home-grown method does not reach it.

## Not borrowed

- **Firecrawl's Alexandria as a service.** A paid, hosted broker: an account, credits per call, every query sent to Firecrawl. T8 takes its three steps, not the service.
- **Firecrawl's Docker stack.** Firecrawl Local does the same scrape, crawl and map without it.
- **A web search engine of ikam's own (Stract, Marginalia, Mwmbl, alexandria.org).** A crawl of the open web is a different product from a store of chosen sources; their designs are covered by E531 to E535.
- **Browser-first defaults.** A browser for every page is slow and heavy; a browser stays an optional fetcher for pages that need one.
- **Install ids and cloud fallbacks.** Nothing in an ikam spec reaches a third party unless the spec names it.

## Unknowns

- Whether Firecrawl Local builds and runs on Apple silicon (likely: plain Rust with optional Chrome; inferred) and its speed outside its own benchmark.
- How Firecrawl's indexes are built and refreshed; nothing read says.
- Whether `rs_trafilatura`'s license and quality hold as listed; not read in its own repository.
- Common Crawl's terms for keeping its records in a store.
