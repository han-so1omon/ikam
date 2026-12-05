#!/usr/bin/env python3
"""E691: main-text extraction and crawling techniques for web pages, measured
before any of them becomes an ikam spec option (docs/research/web-ingest.md).

Every method reads the same HTML bytes. The prototype methods use only the
standard library, so each one is small enough to write again in Rust as a
`web` loader key if it earns it:

  text       every visible text block (script, style and head dropped)
  tags       `text` without navigation-like elements: nav, header, footer,
             aside, form and others, and elements whose id or class names
             menus, footers, sidebars, cookie banners, sharing and the like
  main       `tags` inside the page's single <main> or <article>, if it has one
  density    `tags` blocks kept by length and link density, short blocks
             between kept ones kept too (the boilerpipe and jusText family)
  container  the element whose paragraphs hold the most text, scored and
             passed up to parent and grandparent (the readability family)
  shared     (sites only) `tags` blocks less those found on at least half of
             the same site's pages: boilerplate is what dedups across pages
  shared-text (sites only) the same over `text`, with no tag rules at all

Reference methods, when present: `trafilatura` (if importable) and
`firecrawl` (Firecrawl Local, given with --firecrawl, run with
FIRECRAWL_CLOUD=off and no browser, scraping the same bytes served on
127.0.0.1).

Subcommands (paths are arguments; nothing is written outside OUT):
  aeb AEB_DIR OUT [--firecrawl BIN]
      The article extraction benchmark (github.com/scrapinghub/
      article-extraction-benchmark, MIT): AEB_DIR/html/*.html.gz and
      AEB_DIR/ground-truth.json. Scored with the benchmark's own measure
      (4-word shingles, each page normalised, mean precision and recall over
      pages, F1 of the two means), reimplemented here.
  score AEB_DIR PRED.json
      Scores one prediction file in the benchmark's format (to check this
      scorer against a published number).
  crawl SITES OUT [--limit N] [--depth D] [--rate S] [--firecrawl BIN]
      Fetches each seed's pages: robots.txt read and obeyed (crawl-delay
      too), one request per S seconds per host, links under the seed's path,
      HTML only, 5 MB a page at most. Raw bytes go to OUT/pages, named by
      content hash, so a page served under two URLs is kept once. A second
      run with the same OUT sends If-None-Match / If-Modified-Since and
      counts what came back unchanged. With --firecrawl, Firecrawl Local
      crawls the same seeds too, for its speed and memory only.
  sites OUT [--firecrawl BIN]
      Every method over OUT/pages: output size, boilerplate share (output
      shingles also in half or more of the site's pages' full text), and
      agreement with the reference methods. No truth here.

  python3 -I web_extract.py aeb AEB_DIR OUT [--firecrawl BIN]
"""
import argparse, gzip, hashlib, html, http.server, json, os, random, re
import resource, statistics, subprocess, sys, threading, time
import urllib.error, urllib.parse, urllib.request, urllib.robotparser
from collections import Counter
from html.parser import HTMLParser

UA = "ikam-web-extract/0.1 (research crawler; obeys robots.txt)"

# ---------------------------------------------------------------- parsing

VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link",
        "meta", "param", "source", "track", "wbr"}
DROP = {"script", "style", "noscript", "template", "svg", "head", "iframe",
        "canvas", "math", "object"}
BLOCK = {"address", "article", "aside", "blockquote", "body", "dd", "details",
         "dialog", "div", "dl", "dt", "fieldset", "figcaption", "figure",
         "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr",
         "li", "main", "nav", "ol", "p", "pre", "section", "summary", "table",
         "tbody", "td", "tfoot", "th", "thead", "tr", "ul", "br", "caption",
         "center", "menu", "option", "select", "textarea", "legend"}
# An open element of the first kind is closed by a new one of the second.
AUTOCLOSE = {"p": BLOCK - {"br", "hr"}, "li": {"li"}, "dt": {"dt", "dd"},
             "dd": {"dt", "dd"}, "tr": {"tr"}, "td": {"td", "th", "tr"},
             "th": {"td", "th", "tr"}, "option": {"option"}}
NAV_TAGS = {"nav", "header", "footer", "aside", "form", "menu", "dialog",
            "select", "button", "label", "fieldset"}
NAV_WORDS = re.compile(
    r"(^|[-_ ])(nav|navbar|navigation|menu|footer|header|masthead|sidebar|"
    r"side-?bar|breadcrumbs?|cookies?|consent|gdpr|share|sharing|social|"
    r"related|recommended|comments?|advert|ads?|sponsor|promo|newsletter|"
    r"subscribe|signup|banner|modal|popup|overlay|skip|toolbar|pagination|"
    r"widget|tags|byline|author-bio|login)([-_ ]|$)", re.I)


class Node:
    __slots__ = ("tag", "attrs", "kids", "parent")

    def __init__(self, tag, attrs, parent):
        self.tag, self.attrs, self.kids, self.parent = tag, attrs, [], parent


class Tree(HTMLParser):
    """A forgiving DOM: implied end tags for p, li, td and the like; an end
    tag with no open element is ignored."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.root = Node("#root", {}, None)
        self.stack = [self.root]

    def handle_starttag(self, tag, attrs):
        for i in range(len(self.stack) - 1, 0, -1):
            open_tag = self.stack[i].tag
            if open_tag in AUTOCLOSE and tag in AUTOCLOSE[open_tag]:
                del self.stack[i:]
                break
            if open_tag in BLOCK and open_tag not in AUTOCLOSE:
                break
        node = Node(tag, dict((k, v or "") for k, v in attrs), self.stack[-1])
        self.stack[-1].kids.append(node)
        if tag not in VOID:
            self.stack.append(node)

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        if tag not in VOID and self.stack[-1].tag == tag:
            self.stack.pop()

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, 0, -1):
            if self.stack[i].tag == tag:
                del self.stack[i:]
                return

    def handle_data(self, data):
        self.stack[-1].kids.append(data)


def parse(raw):
    t = Tree()
    try:
        t.feed(decode(raw))
        t.close()
    except Exception:  # a broken page still gives what was parsed
        pass
    return t.root


def decode(raw):
    if isinstance(raw, str):
        return raw
    m = re.search(rb'<meta[^>]+charset=["\']?([A-Za-z0-9_-]+)', raw[:4096], re.I)
    for enc in ([m.group(1).decode("ascii", "ignore")] if m else []) + ["utf-8"]:
        try:
            return raw.decode(enc)
        except (LookupError, UnicodeDecodeError):
            pass
    return raw.decode("utf-8", "replace")


def is_nav(node):
    if node.tag in NAV_TAGS:
        return True
    if node.attrs.get("role") in ("navigation", "banner", "contentinfo",
                                  "complementary", "search", "dialog"):
        return True
    if node.attrs.get("aria-hidden") == "true" or "hidden" in node.attrs:
        return True
    names = (node.attrs.get("id", "") + " " + node.attrs.get("class", ""))
    return bool(NAV_WORDS.search(names.replace(".", " ")))


def blocks(node, skip=None):
    """Text blocks in document order: (text, words, link words). A block ends
    at every block-level element."""
    out, cur = [], [[], 0]

    def flush():
        text = " ".join(" ".join(cur[0]).split())
        if text:
            out.append((text, len(text.split()), cur[1]))
        cur[0], cur[1] = [], 0

    def walk(n, in_link):
        for k in n.kids:
            if isinstance(k, str):
                cur[0].append(k)
                if in_link:
                    cur[1] += len(k.split())
                continue
            if k.tag in DROP or (skip and skip(k)):
                continue
            if k.tag in BLOCK:
                flush()
            walk(k, in_link or k.tag == "a")
            if k.tag in BLOCK:
                flush()
    walk(node, False)
    flush()
    return out


def find_all(node, tags):
    found = []
    stack = [node]
    while stack:
        n = stack.pop()
        for k in n.kids:
            if not isinstance(k, str):
                if k.tag in tags:
                    found.append(k)
                stack.append(k)
    return found


def body_of(root):
    b = find_all(root, {"body"})
    return b[0] if b else root


def m_text(root):
    return [b[0] for b in blocks(body_of(root))]


def m_tags(root):
    return [b[0] for b in blocks(body_of(root), skip=is_nav)]


def m_main(root):
    for tag in ("main", "article"):
        found = find_all(root, {tag})
        if len(found) == 1:
            return [b[0] for b in blocks(found[0], skip=is_nav)]
    return m_tags(root)


def m_density(root, min_words=10, max_link=0.33):
    bs = blocks(body_of(root), skip=is_nav)
    good = [(w >= min_words and lw / w <= max_link) or (w >= 30 and lw / w < 0.5)
            for _, w, lw in bs]
    keep = list(good)
    # Short blocks between two kept blocks are kept: headings, captions.
    idx = [i for i, g in enumerate(good) if g]
    for a, b in zip(idx, idx[1:]):
        if b - a <= 3:
            for i in range(a + 1, b):
                if bs[i][2] <= bs[i][1] / 2:
                    keep[i] = True
    return [b[0] for b, k in zip(bs, keep) if k]


def m_container(root):
    scores = {}
    for p in find_all(body_of(root), {"p", "pre", "td", "blockquote"}):
        text = " ".join(t for t, _, _ in blocks(p))
        if len(text) < 25:
            continue
        s = 1 + text.count(",") + min(len(text) // 100, 3)
        for node, share in ((p.parent, 1.0), (p.parent and p.parent.parent, 0.5)):
            if node is not None and not is_nav(node):
                scores[id(node)] = (scores.get(id(node), (0, node))[0] + s * share, node)
    if not scores:
        return m_tags(root)
    best = max(scores.values(), key=lambda v: v[0])[1]
    return [b[0] for b in blocks(best, skip=is_nav)]


METHODS = {"text": m_text, "tags": m_tags, "main": m_main,
           "density": m_density, "container": m_container}


def m_trafilatura(raw):
    import trafilatura
    return (trafilatura.extract(decode(raw), include_comments=False) or "").split("\n")


def have_trafilatura():
    try:
        import trafilatura  # noqa: F401
        return True
    except ImportError:
        return False


MD_IMAGE = re.compile(r"!\[[^\]]*\]\([^)]*\)")
MD_LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
BARE_URL = re.compile(r"<?https?://\S+>?")


def markdown_text(md):
    """What a reader sees in markdown: link and image targets dropped."""
    md = MD_IMAGE.sub(" ", md)
    md = MD_LINK.sub(r"\1", md)
    return BARE_URL.sub(" ", md)


# ---------------------------------------------------------------- Firecrawl


def firecrawl_env():
    env = dict(os.environ)
    env["FIRECRAWL_CLOUD"] = "off"           # nothing goes to Firecrawl's servers
    env["FIRECRAWL_LOCAL_BROWSER"] = "never"
    return env


class Pages(http.server.BaseHTTPRequestHandler):
    pages = {}

    def do_GET(self):
        body = self.pages.get(self.path)
        if body is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


def firecrawl_scrape(binary, pages, concurrency=8):
    """Markdown for each page: {key: raw bytes} -> {key: markdown}, served on
    127.0.0.1 so Firecrawl Local reads exactly these bytes."""
    Pages.pages = {f"/{k}.html": v for k, v in pages.items()}
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Pages)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    keys, out = list(pages), {}
    try:
        for i in range(0, len(keys), 40):
            chunk = keys[i:i + 40]
            r = subprocess.run(
                [binary, "--browser", "never", "scrape", *[f"{base}/{k}.html" for k in chunk],
                 "--format", "markdown", "--concurrency", str(concurrency)],
                capture_output=True, text=True, env=firecrawl_env(), timeout=900)
            try:
                res = json.loads(r.stdout)
            except json.JSONDecodeError:
                sys.stderr.write(r.stderr[-2000:])
                raise SystemExit("firecrawl-local printed no JSON")
            if isinstance(res, dict):
                res = [res]
            for k, item in zip(chunk, res):
                md = ((item or {}).get("data") or {}).get("markdown") or ""
                out[k] = md
    finally:
        srv.shutdown()
    return out


# ---------------------------------------------------------------- scoring

TOKEN = re.compile(r"\w+", re.UNICODE)


def shingles(text, n=4):
    toks = TOKEN.findall(text or "")
    return Counter(tuple(toks[i:i + n]) for i in range(max(1, len(toks) - n + 1))
                   if toks[i:i + n])


def tp_fp_fn(true, pred):
    t, p = shingles(true), shingles(pred)
    tp = sum((t & p).values())
    fp = sum((p - t).values())
    fn = sum((t - p).values())
    s = tp + fp + fn
    return (tp / s, fp / s, fn / s) if s else (0.0, 0.0, 0.0)


def prf(rows):
    def prec(tp, fp, fn):
        return 1.0 if fp == fn == 0 else (0.0 if tp == fp == 0 else tp / (tp + fp))

    def rec(tp, fp, fn):
        return 1.0 if fp == fn == 0 else (0.0 if tp == fn == 0 else tp / (tp + fn))
    ps = [prec(*r) for r in rows if r[0] + r[1] > 0]
    rs = [rec(*r) for r in rows if r[0] + r[2] > 0]
    p = statistics.mean(ps) if ps else 0.0
    r = statistics.mean(rs) if rs else 0.0
    return p, r, (2 * p * r / (p + r) if p + r else 0.0)


def score(truth, pred, boot=200, seed=0):
    keys = list(truth)
    rows = [tp_fp_fn(truth[k], pred.get(k, "")) for k in keys]
    p, r, f = prf(rows)
    acc = statistics.mean(float(TOKEN.findall(truth[k]) == TOKEN.findall(pred.get(k, "")))
                          for k in keys)
    rnd = random.Random(seed)
    fs = [prf([rows[rnd.randrange(len(rows))] for _ in rows])[2] for _ in range(boot)]
    return {"f1": round(f, 4), "f1_sd": round(statistics.stdev(fs), 4) if boot > 1 else 0,
            "precision": round(p, 4), "recall": round(r, 4), "accuracy": round(acc, 4)}


def usage():
    me, kids = resource.getrusage(resource.RUSAGE_SELF), resource.getrusage(resource.RUSAGE_CHILDREN)
    unit = 1 if sys.platform == "darwin" else 1024   # ru_maxrss: bytes on macOS, KiB on Linux
    return (me.ru_utime + me.ru_stime, kids.ru_utime + kids.ru_stime,
            kids.ru_maxrss * unit)


def emit(out, row):
    line = json.dumps(row, sort_keys=True)
    print(line, flush=True)
    with open(os.path.join(out, "results.jsonl"), "a") as f:
        f.write(line + "\n")


# ---------------------------------------------------------------- aeb


def run_methods(pages, firecrawl, extra=()):
    """{method: {key: text}, ...} and {method: (seconds, cpu seconds)}."""
    outs, cost = {}, {}
    names = list(METHODS) + (["trafilatura"] if have_trafilatura() else [])
    for name in names:
        t0, c0 = time.perf_counter(), usage()[0]
        res = {}
        for k, raw in pages.items():
            res[k] = "\n".join(m_trafilatura(raw) if name == "trafilatura"
                               else METHODS[name](parse(raw)))
        outs[name] = res
        cost[name] = (time.perf_counter() - t0, usage()[0] - c0, None)
    if firecrawl:
        t0, (_, k0, _) = time.perf_counter(), usage()
        md = firecrawl_scrape(firecrawl, pages)
        _, k1, rss = usage()
        outs["firecrawl"] = {k: markdown_text(v) for k, v in md.items()}
        outs["firecrawl-md"] = md
        cost["firecrawl"] = (time.perf_counter() - t0, k1 - k0, rss)
    for name, fn in extra:
        t0, c0 = time.perf_counter(), usage()[0]
        outs[name] = fn(outs)
        cost[name] = (time.perf_counter() - t0, usage()[0] - c0, None)
    return outs, cost


def cmd_aeb(a):
    os.makedirs(a.out, exist_ok=True)
    truth = {k: v.get("articleBody", "") for k, v in
             json.load(open(os.path.join(a.aeb, "ground-truth.json"))).items()}
    pages = {k: gzip.decompress(open(os.path.join(a.aeb, "html", k + ".html.gz"), "rb").read())
             for k in truth}
    outs, cost = run_methods(pages, a.firecrawl)
    os.makedirs(os.path.join(a.out, "aeb-output"), exist_ok=True)
    for name, res in outs.items():
        with open(os.path.join(a.out, "aeb-output", name + ".json"), "w") as f:
            json.dump({k: {"articleBody": v} for k, v in res.items()}, f)
        if name == "firecrawl-md":
            continue
        secs, cpu, rss = cost[name]
        row = {"set": "aeb", "method": name, "pages": len(pages),
               "seconds": round(secs, 2), "cpu_seconds": round(cpu, 2),
               "pages_per_second": round(len(pages) / secs, 1) if secs else None,
               "chars_per_page": round(sum(map(len, res.values())) / len(res))}
        if rss:
            row["child_peak_rss_mb"] = round(rss / 2**20)
        row.update(score(truth, res))
        emit(a.out, row)


def cmd_score(a):
    truth = {k: v.get("articleBody", "") for k, v in
             json.load(open(os.path.join(a.aeb, "ground-truth.json"))).items()}
    pred = json.load(open(a.pred))
    if set(pred) == {"version", "output"}:
        pred = pred["output"]
    print(json.dumps({"file": os.path.basename(a.pred),
                      **score(truth, {k: v.get("articleBody", "") for k, v in pred.items()}, 1000)}))


# ---------------------------------------------------------------- crawl


class Robots:
    def __init__(self):
        self.parsers = {}

    def get(self, base):
        if base not in self.parsers:
            rp = urllib.robotparser.RobotFileParser(base + "/robots.txt")
            try:
                req = urllib.request.Request(base + "/robots.txt", headers={"User-Agent": UA})
                with urllib.request.urlopen(req, timeout=20) as r:
                    rp.parse(r.read(512 * 1024).decode("utf-8", "replace").splitlines())
            except urllib.error.HTTPError as e:
                rp.parse([] if e.code in (404, 410) else ["User-agent: *", "Disallow: /"])
            except Exception:
                rp.parse(["User-agent: *", "Disallow: /"])   # unknown: fetch nothing
            self.parsers[base] = rp
        return self.parsers[base]


SKIP_EXT = re.compile(r"\.(pdf|zip|gz|tgz|png|jpe?g|gif|svg|webp|ico|css|js|json|xml|"
                      r"mp4|mp3|woff2?|ttf|epub|docx?|xlsx?|pptx?)$", re.I)


def links_of(root, url):
    out = []
    for a in find_all(root, {"a"}):
        href = a.attrs.get("href", "").strip()
        if not href or href.startswith(("mailto:", "javascript:", "tel:", "#")):
            continue
        u = urllib.parse.urldefrag(urllib.parse.urljoin(url, href))[0]
        if u.startswith(("http://", "https://")):
            out.append(u)
    return out


def load_index(path):
    rows = {}
    if os.path.exists(path):
        with open(path) as f:
            for line in f:
                if line.startswith("#"):
                    continue
                url, host, status, size, sha, etag, modified, depth = line.rstrip("\n").split("\t")
                rows[url] = {"sha": sha, "etag": etag, "modified": modified}
    return rows


def crawl_site(seed, limit, depth, rate, robots, pages_dir, old, stats):
    parts = urllib.parse.urlsplit(seed)
    base = f"{parts.scheme}://{parts.netloc}"
    prefix = parts.path.rsplit("/", 1)[0] + "/"
    rp = robots.get(base)
    delay = max(rate, float(rp.crawl_delay(UA) or 0))
    queue, seen, rows, last = [(seed, 0)], {seed}, [], 0.0
    while queue and len(rows) < limit:
        url, d = queue.pop(0)
        if not rp.can_fetch(UA, url):
            stats["robots_blocked"] += 1
            continue
        wait = last + delay - time.monotonic()
        if wait > 0:
            time.sleep(wait)
        last = time.monotonic()
        headers = {"User-Agent": UA, "Accept": "text/html"}
        prev = old.get(url)
        if prev and prev["etag"]:
            headers["If-None-Match"] = prev["etag"]
        if prev and prev["modified"]:
            headers["If-Modified-Since"] = prev["modified"]
        host_dir = os.path.join(pages_dir, parts.netloc)
        os.makedirs(host_dir, exist_ok=True)
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=headers),
                                        timeout=20) as r:
                if not r.headers.get("Content-Type", "").startswith("text/html"):
                    stats["not_html"] += 1
                    continue
                body = r.read(5 * 2**20 + 1)
                if len(body) > 5 * 2**20:
                    stats["too_big"] += 1
                    continue
                status, etag, modified = r.status, r.headers.get("ETag", ""), r.headers.get("Last-Modified", "")
                final = r.geturl()
        except urllib.error.HTTPError as e:
            kept = prev and os.path.join(host_dir, prev["sha"][:24] + ".html")
            if e.code == 304 and kept and os.path.exists(kept):
                # Not modified: nothing downloaded; links come from the kept copy.
                stats["not_modified"] += 1
                stats["fetch_seconds"] += time.perf_counter() - t0
                body = open(kept, "rb").read()
                status, etag, modified, final = 304, prev["etag"], prev["modified"], url
            else:
                stats["errors"] += 1
                continue
        except Exception:
            stats["errors"] += 1
            continue
        sha = hashlib.sha256(body).hexdigest()
        if status != 304:
            stats["fetch_seconds"] += time.perf_counter() - t0
            stats["bytes"] += len(body)
            if prev and prev["sha"] == sha:
                stats["unchanged_200"] += 1
            path = os.path.join(host_dir, sha[:24] + ".html")
            if os.path.exists(path):
                stats["duplicate_bodies"] += 1
            else:
                with open(path, "wb") as f:
                    f.write(body)
        rows.append((url, base, status, len(body), sha, etag.replace("\t", " "),
                     modified.replace("\t", " "), d))
        if d < depth:
            for u in links_of(parse(body), final):
                s = urllib.parse.urlsplit(u)
                if (s.netloc == parts.netloc and s.path.startswith(prefix) and not s.query
                        and not SKIP_EXT.search(s.path) and u not in seen):
                    seen.add(u)
                    queue.append((u, d + 1))
    return rows


def cmd_crawl(a):
    pages_dir = os.path.join(a.out, "pages")
    os.makedirs(pages_dir, exist_ok=True)
    index = os.path.join(pages_dir, "index.tsv")
    old = load_index(index)
    robots, all_rows = Robots(), []
    seeds = [l.split()[0] for l in open(a.sites) if l.strip() and not l.startswith("#")]
    for seed in seeds:
        stats = Counter()
        t0 = time.perf_counter()
        rows = crawl_site(seed, a.limit, a.depth, a.rate, robots, pages_dir, old, stats)
        all_rows += rows
        emit(a.out, {"set": "crawl", "method": "own", "seed_host": urllib.parse.urlsplit(seed).netloc,
                     "pages": len(rows), "seconds": round(time.perf_counter() - t0, 1),
                     "fetch_seconds": round(stats.pop("fetch_seconds", 0), 1),
                     "recrawl": bool(old), **stats})
        if a.firecrawl:
            _, k0, _ = usage()
            t0 = time.perf_counter()
            r = subprocess.run([a.firecrawl, "--browser", "never", "crawl", seed,
                                "--limit", str(a.limit), "--max-depth", str(a.depth),
                                "--concurrency", "2"],
                               capture_output=True, text=True, env=firecrawl_env(), timeout=3600)
            secs = time.perf_counter() - t0
            _, k1, rss = usage()
            try:
                res = json.loads(r.stdout)
            except json.JSONDecodeError:
                res = {"error": (r.stderr or "")[-300:]}
            data = res.get("data") or []
            emit(a.out, {"set": "crawl", "method": "firecrawl",
                         "seed_host": urllib.parse.urlsplit(seed).netloc,
                         "pages": len(data), "seconds": round(secs, 1),
                         "cpu_seconds": round(k1 - k0, 1),
                         "peak_rss_mb_so_far": round(rss / 2**20),
                         "errors": len(res.get("errors") or []),
                         "robots_blocked": len(res.get("robotsBlocked") or []),
                         "markdown_chars": sum(len((p or {}).get("markdown") or "") for p in data),
                         "failed": "error" in res})
    with open(index, "w") as f:
        f.write("#url\thost\tstatus\tbytes\tsha256\tetag\tlast_modified\tdepth\n")
        for row in all_rows:
            f.write("\t".join(map(str, row)) + "\n")


# ---------------------------------------------------------------- sites


def shared_filter(outs, base, hosts, min_pages=4):
    """`base` blocks minus those on at least half of the same host's pages."""
    res = {}
    by_host = {}
    for k, h in hosts.items():
        by_host.setdefault(h, []).append(k)
    for h, keys in by_host.items():
        counts = Counter()
        for k in keys:
            counts.update(set(outs[base][k].split("\n")))
        cut = max(2, (len(keys) + 1) // 2)
        for k in keys:
            lines = outs[base][k].split("\n")
            res[k] = "\n".join(l for l in lines
                               if len(keys) < min_pages or counts[l] < cut)
    return res


def cmd_sites(a):
    index = os.path.join(a.out, "pages", "index.tsv")
    pages, hosts = {}, {}
    for line in open(index):
        if line.startswith("#"):
            continue
        url, host, status, size, sha = line.split("\t")[:5]
        netloc = urllib.parse.urlsplit(host).netloc
        path = os.path.join(a.out, "pages", netloc, sha[:24] + ".html")
        if os.path.exists(path) and sha not in pages:
            pages[sha] = open(path, "rb").read()
            hosts[sha] = netloc
    extra = [("shared", lambda o: shared_filter(o, "tags", hosts)),
             ("shared-text", lambda o: shared_filter(o, "text", hosts))]
    outs, cost = run_methods(pages, a.firecrawl, extra)
    # Boilerplate: shingles of a page's full text found on half or more of
    # its site's pages.
    common = {}
    for h in set(hosts.values()):
        keys = [k for k in pages if hosts[k] == h]
        c = Counter()
        for k in keys:
            c.update(set(shingles(outs["text"][k])))
        common[h] = {s for s, n in c.items() if n >= max(2, (len(keys) + 1) // 2)}
    refs = [r for r in ("trafilatura", "firecrawl") if r in outs]
    for name, res in outs.items():
        if name == "firecrawl-md":
            continue
        total = boiler = 0
        for k, text in res.items():
            sh = shingles(text)
            total += sum(sh.values())
            boiler += sum(n for s, n in sh.items() if s in common[hosts[k]])
        secs, cpu, rss = cost[name]
        row = {"set": "sites", "method": name, "pages": len(res), "sites": len(common),
               "seconds": round(secs, 2), "cpu_seconds": round(cpu, 2),
               "chars_per_page": round(sum(map(len, res.values())) / max(1, len(res))),
               "boilerplate_share": round(boiler / total, 4) if total else None}
        if rss:
            row["child_peak_rss_mb"] = round(rss / 2**20)
        for ref in refs:
            if ref != name:
                s = score(outs[ref], res, boot=1)
                row[f"f1_vs_{ref}"] = s["f1"]
        emit(a.out, row)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("aeb")
    p.add_argument("aeb"); p.add_argument("out"); p.add_argument("--firecrawl")
    p = sub.add_parser("score")
    p.add_argument("aeb"); p.add_argument("pred")
    p = sub.add_parser("crawl")
    p.add_argument("sites"); p.add_argument("out"); p.add_argument("--firecrawl")
    p.add_argument("--limit", type=int, default=25)
    p.add_argument("--depth", type=int, default=2)
    p.add_argument("--rate", type=float, default=1.0)
    p = sub.add_parser("sites")
    p.add_argument("out"); p.add_argument("--firecrawl")
    a = ap.parse_args()
    {"aeb": cmd_aeb, "score": cmd_score, "crawl": cmd_crawl, "sites": cmd_sites}[a.cmd](a)


if __name__ == "__main__":
    main()
