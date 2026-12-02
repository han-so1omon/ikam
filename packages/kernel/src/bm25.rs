//! Ranked keyword search (E324): Okapi BM25 over the rows under a prefix
//! of a database, the keyword list that hybrid ranking (`fusion`) fuses
//! with a vector list. The substring index (`search`) answers which
//! contents hold a pattern exactly; this ranks rows by how well their
//! words match a query.
//!
//! A row's value is read as text; its terms are runs of alphanumeric
//! characters, lowercased, with no stemming or stop words. A term `t` in a
//! row of length `dl` (terms) with frequency `tf` scores
//! `idf(t) * tf * (k1 + 1) / (tf + k1 * (1 - b + b * dl / avgdl))`, with
//! `idf(t) = ln(1 + (N - n + 0.5) / (n + 0.5))` over `N` rows, `n` of them
//! holding `t` (Robertson and Zaragoza, 2009; Lucene's form, whose idf is
//! never negative). `K1` 0.9 and `B` 0.4 are Anserini's defaults.
//!
//! The index is ordinary content, encoded as `rows:varint { key_len key
//! len }` then `terms:varint { term_len term n { row_delta tf } }`
//! (varints). It is built whole: a database update needs a rebuild.
//!
//! E344: `bm25_build_with` can stem terms (`Analyzer`); the index
//! records its analyzer, and a query is cut the same way. A plain index's
//! bytes are as before; a stemmed one starts `0x00 0x01 analyzer` (a plain
//! index never does: zero rows means zero terms). The views below
//! (`Bm25View`, `Bm25Live`) do not stem.
//!
//! E349: `Bm25::with_weights` scores a loaded index with other `k1` and `b`
//! (off by default; the views keep `K1` and `B`).
//!
//! E388: `Bm25Mem` keeps the same scores over keyed texts in memory, for
//! callers whose texts are not rows of a database.
//!
//! Opt-in: nothing in the kernel builds or reads it unless a caller asks.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::group::{put_varint, varint};
use crate::{Db, Error, Id, Repo, Store};

mod bisect;
mod blocks;
mod prune;
pub use bisect::{Bisection, Order, bisection_order};
pub use blocks::{Blocks, Gaps, Layout};
pub use prune::{BLOCK, Counts, Pruning};

pub const K1: f32 = 0.9;
pub const B: f32 = 0.4;

/// A loaded index: row keys and lengths, and each term's postings
/// `(row, tf)` in row order.
pub struct Bm25 {
    rows: Vec<String>,
    lens: Vec<u32>,
    avg: f32,
    postings: HashMap<String, Vec<(u32, u32)>>,
    analyzer: Analyzer,
    /// `(k1, b)` for scoring; `(K1, B)` unless `with_weights` set others.
    weights: (f32, f32),
    /// How `search` finds its best rows (E530); `None` unless
    /// `with_pruning` set another, with each term's bounds in `bounds`.
    pruning: Pruning,
    bounds: HashMap<String, prune::Meta>,
}

/// How a row's text and a query become terms (E344).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Analyzer {
    /// `terms` as they are.
    #[default]
    Plain,
    /// Plural endings cut (`stem::plural`).
    Plural,
    /// Porter's stemmer (`stem::porter`).
    Porter,
}

impl Analyzer {
    fn byte(self) -> u8 {
        match self {
            Analyzer::Plain => 0,
            Analyzer::Plural => 1,
            Analyzer::Porter => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => Analyzer::Plain,
            1 => Analyzer::Plural,
            2 => Analyzer::Porter,
            _ => return None,
        })
    }
}

/// `terms`, each cut as `a` says.
pub fn terms_with(text: &str, a: Analyzer) -> impl Iterator<Item = String> + '_ {
    terms(text).map(move |t| match a {
        Analyzer::Plain => t,
        Analyzer::Plural => crate::stem::plural(&t),
        Analyzer::Porter => crate::stem::porter(&t),
    })
}

/// The terms of `text`: alphanumeric runs, lowercased.
pub fn terms(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
}

/// E501: how a BM25 view is built and searched, given by the caller at run
/// time (a build spec) instead of compiled in. `Bm25Spec::default()` is
/// what the views have always done (`terms`, `K1`, `B`, nothing dropped or
/// added), and gives the same views and the same score bits; every field
/// is data, so the kernel keeps only the machinery each one drives.
///
/// A caller keeps the spec, and any data it was given (word lists, a
/// context table), in the store (a `spec::Lock` commit), and names the view
/// of a prefix by the spec's id, so views built with different specs are
/// never mixed. A spec changes how rows become terms (`stem`, `split`,
/// `keep_whole`, `context`), so a view must be built and searched with the
/// same one.
#[derive(Clone, Debug, PartialEq)]
pub struct Bm25Spec {
    /// BM25's `k1` and `b` (default `K1`, `B`: Anserini's).
    pub k1: f32,
    pub b: f32,
    /// How each term is cut (E344's analyzers).
    pub stem: Analyzer,
    /// Where a term is also split, before stemming.
    pub split: Vec<Split>,
    /// When a term is split, keep the whole term as well.
    pub keep_whole: bool,
    /// Query terms left out, as the spec's own analysis gives them.
    pub drop: std::collections::BTreeSet<String>,
    /// Query terms left out when more than this fraction of rows hold
    /// them (none: no limit).
    pub max_df: Option<f32>,
    /// Text indexed with a row, by key prefix: a row takes the text of the
    /// entry with the longest prefix of its key (none if no entry is one).
    /// Its terms count in the row's length.
    pub context: BTreeMap<String, String>,
    /// How a query finds its best rows (E530): the same rows and score
    /// bits either way, `None` scoring every posting. Query time only, so
    /// it is not part of the view.
    pub pruning: Pruning,
    /// How a view keeps its postings (E531): `Records` (as before) or
    /// `Blocks`, the same rows and score bits either way. It changes what
    /// a view holds, so a view is built and searched with the same one.
    pub layout: Layout,
    /// How a view's chunks are stored when it is built, updated or folded
    /// (E536): the same graphs, roots and rows either way, so it is not
    /// part of the view.
    pub writes: Writes,
}

/// How a BM25 view's chunks are stored (E536, an option; planned by
/// default). The graphs, and so their roots and every result, are the
/// same; what differs is the time a write takes and the bytes it stores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Writes {
    /// As the repository plans every write (as before): a chunk may be
    /// stored as a slice of a stored chunk or against a template fitted
    /// to similar ones, as its settings allow.
    #[default]
    Planned,
    /// Planned as slices only, without the template search
    /// (`Repo::object_templates` off while the view is written).
    Slices,
    /// Stored as they are, compressed, without any plan search
    /// (`Repo::plain_hot_writes` on while the view is written).
    Plain,
}

impl Writes {
    /// The setting's name, as a search spec writes it.
    pub fn name(self) -> &'static str {
        match self {
            Writes::Planned => "planned",
            Writes::Slices => "slices",
            Writes::Plain => "plain",
        }
    }

    /// The setting a name gives.
    pub fn from_name(s: &str) -> Option<Writes> {
        Some(match s {
            "planned" => Writes::Planned,
            "slices" => Writes::Slices,
            "plain" => Writes::Plain,
            _ => return None,
        })
    }
}

/// Where a term is split (E501).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    /// Where letters meet digits: `fy2020` gives `fy` and `2020`.
    LetterDigit,
}

impl Default for Bm25Spec {
    fn default() -> Self {
        Bm25Spec {
            k1: K1,
            b: B,
            stem: Analyzer::Plain,
            split: Vec::new(),
            keep_whole: false,
            drop: Default::default(),
            max_df: None,
            context: BTreeMap::new(),
            pruning: Pruning::None,
            layout: Layout::Records,
            writes: Writes::Planned,
        }
    }
}

impl Analyzer {
    /// The analyzer named `plain`, `plural` or `porter`.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "plain" => Analyzer::Plain,
            "plural" => Analyzer::Plural,
            "porter" => Analyzer::Porter,
            _ => return None,
        })
    }
}

impl Split {
    /// The rule named `letter-digit`.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "letter-digit" => Some(Split::LetterDigit),
            _ => None,
        }
    }

    /// `t` cut at this rule's boundaries (`t` itself when it has none).
    fn parts(self, t: &str) -> Vec<&str> {
        match self {
            Split::LetterDigit => {
                let mut out = Vec::new();
                let mut start = 0;
                let mut last: Option<bool> = None;
                for (i, c) in t.char_indices() {
                    let digit = c.is_numeric();
                    if last.is_some_and(|d| d != digit) {
                        out.push(&t[start..i]);
                        start = i;
                    }
                    last = Some(digit);
                }
                out.push(&t[start..]);
                out
            }
        }
    }
}

impl Bm25Spec {
    /// Whether this is the default spec (the views as they have always been).
    pub fn is_default(&self) -> bool {
        *self == Bm25Spec::default()
    }

    fn cut(&self, t: String) -> String {
        match self.stem {
            Analyzer::Plain => t,
            Analyzer::Plural => crate::stem::plural(&t),
            Analyzer::Porter => crate::stem::porter(&t),
        }
    }

    /// The terms of `text` under this spec, appended to `out`.
    pub fn terms_into(&self, text: &str, out: &mut Vec<String>) {
        if self.split.is_empty() && self.stem == Analyzer::Plain {
            out.extend(terms(text));
            return;
        }
        for t in terms(text) {
            let mut parts = vec![t.as_str()];
            for rule in &self.split {
                parts = parts.into_iter().flat_map(|p| rule.parts(p)).collect();
            }
            if parts.len() == 1 {
                out.push(self.cut(t));
                continue;
            }
            let parts: Vec<String> = parts.into_iter().map(str::to_string).collect();
            if self.keep_whole {
                out.push(self.cut(t));
            }
            out.extend(parts.into_iter().map(|p| self.cut(p)));
        }
    }

    /// The context text for the row `key`, if any.
    pub fn context_of(&self, key: &str) -> Option<&str> {
        if self.context.is_empty() {
            return None;
        }
        let mut end = key.len();
        loop {
            if let Some(v) = self.context.get(&key[..end]) {
                return Some(v);
            }
            if end == 0 {
                return None;
            }
            end -= 1;
            while !key.is_char_boundary(end) {
                end -= 1;
            }
        }
    }

    /// The terms a row indexes: its context's, then its value's.
    fn row_terms_into(&self, key: &str, value: &[u8], out: &mut Vec<String>) {
        if let Some(c) = self.context_of(key) {
            self.terms_into(c, out);
        }
        self.terms_into(&String::from_utf8_lossy(value), out);
    }

    /// A query's distinct terms, less those the spec drops by name.
    pub fn query_terms(&self, query: &str) -> std::collections::BTreeSet<String> {
        let mut v = Vec::new();
        self.terms_into(query, &mut v);
        v.into_iter().filter(|t| !self.drop.contains(t)).collect()
    }

    /// Add the words of `text` (whitespace separated; `#` to the end of a
    /// line is a comment) to the drop list, as this spec analyzes them, so
    /// set `stem` and `split` first.
    pub fn drop_words(&mut self, text: &str) {
        let mut v = Vec::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("");
            self.terms_into(line, &mut v);
        }
        self.drop.extend(v);
    }

    /// Whether a query term held by `df` of `n` rows is kept.
    fn df_ok(&self, df: usize, n: f32) -> bool {
        self.max_df.is_none_or(|f| df as f32 <= f * n)
    }
}

fn encode(rows: &[(String, Vec<u8>)], analyzer: Analyzer) -> Vec<u8> {
    let mut post: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut out = Vec::new();
    if analyzer != Analyzer::Plain {
        out.extend_from_slice(&[0, 1, analyzer.byte()]);
    }
    put_varint(&mut out, rows.len());
    for (i, (key, value)) in rows.iter().enumerate() {
        let mut tf: BTreeMap<String, usize> = BTreeMap::new();
        let mut len = 0;
        for t in terms_with(&String::from_utf8_lossy(value), analyzer) {
            *tf.entry(t).or_default() += 1;
            len += 1;
        }
        put_varint(&mut out, key.len());
        out.extend_from_slice(key.as_bytes());
        put_varint(&mut out, len);
        tf.into_iter()
            .for_each(|(t, n)| post.entry(t).or_default().push((i, n)));
    }
    put_varint(&mut out, post.len());
    for (t, list) in post {
        put_varint(&mut out, t.len());
        out.extend_from_slice(t.as_bytes());
        put_varint(&mut out, list.len());
        let mut prev = 0;
        for (i, n) in list {
            put_varint(&mut out, i - prev);
            put_varint(&mut out, n);
            prev = i;
        }
    }
    out
}

fn decode(mut b: &[u8]) -> Option<Bm25> {
    let mut analyzer = Analyzer::Plain;
    if let [0, 1, a, rest @ ..] = b {
        analyzer = Analyzer::from_byte(*a)?;
        b = rest;
    }
    let b = &mut b;
    let take = |b: &mut &[u8], n: usize| -> Option<String> {
        let (s, rest) = (b.get(..n)?, b.get(n..)?);
        *b = rest;
        String::from_utf8(s.to_vec()).ok()
    };
    let n = varint(b)?;
    let (mut rows, mut lens) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for _ in 0..n {
        let kl = varint(b)?;
        rows.push(take(b, kl)?);
        lens.push(varint(b)? as u32);
    }
    let mut postings = HashMap::new();
    for _ in 0..varint(b)? {
        let tl = varint(b)?;
        let t = take(b, tl)?;
        let mut list = Vec::new();
        let mut row = 0;
        for _ in 0..varint(b)? {
            row += varint(b)?;
            list.push((row as u32, varint(b)? as u32));
        }
        postings.insert(t, list);
    }
    let avg = lens.iter().map(|&l| l as f32).sum::<f32>() / (n.max(1) as f32);
    Some(Bm25 {
        rows,
        lens,
        avg,
        postings,
        analyzer,
        weights: (K1, B),
        pruning: Pruning::None,
        bounds: HashMap::new(),
    })
}

/// A loaded index's postings list, as pruning reads it.
struct RowList<'a> {
    list: &'a [(u32, u32)],
    lens: &'a [u32],
}

impl prune::List for RowList<'_> {
    type Key = u32;
    fn len(&self) -> usize {
        self.list.len()
    }
    fn key(&self, i: usize) -> u32 {
        self.list[i].0
    }
    fn tf_dl(&self, i: usize) -> (u32, u32) {
        let (row, tf) = self.list[i];
        (tf, self.lens[row as usize])
    }
}

/// A view's postings list `(key, tf, dl)`, as pruning reads it.
struct KeyList<'a, 'b>(&'b [(&'a str, usize, usize)]);

impl<'a> prune::List for KeyList<'a, '_> {
    type Key = &'a str;
    fn len(&self) -> usize {
        self.0.len()
    }
    fn key(&self, i: usize) -> &'a str {
        self.0[i].0
    }
    fn tf_dl(&self, i: usize) -> (u32, u32) {
        let (_, tf, dl) = self.0[i];
        (tf as u32, dl as u32)
    }
}

/// BM25's idf of a term in `df` of `n` rows (Lucene's).
fn idf(n: f32, df: usize) -> f32 {
    let df = df as f32;
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

impl Bm25 {
    /// The same index scoring with `k1` and `b` in place of `K1` and `B`
    /// (E349, off by default). Query time only: the stored index is the
    /// same. On E344's PyPI READMEs, `with_weights(1.2, 0.9)` (stronger
    /// length normalization) found known items better (nDCG@10 +0.030 dev,
    /// +0.039 test) and topics a little worse (-0.011, -0.008).
    pub fn with_weights(mut self, k1: f32, b: f32) -> Self {
        self.weights = (k1, b);
        self
    }

    /// The `(k1, b)` this index scores with.
    pub fn weights(&self) -> (f32, f32) {
        self.weights
    }

    /// The same index finding its best rows by `pruning` (E530, off by
    /// default): the same rows and scores, to the bit, from fewer
    /// postings. Its bounds are made here, once, from each term's `(tf,
    /// dl)`, so they hold for any `with_weights` (with `k1 > 0` and `b` in
    /// `[0, 1]`; others score every posting).
    pub fn with_pruning(mut self, pruning: Pruning) -> Self {
        if pruning != Pruning::None && self.bounds.is_empty() {
            self.bounds = self
                .postings
                .iter()
                .map(|(t, list)| {
                    let rows = RowList {
                        list,
                        lens: &self.lens,
                    };
                    (t.clone(), prune::Meta::of(&rows))
                })
                .collect();
        }
        self.pruning = pruning;
        self
    }

    /// How this index finds its best rows.
    pub fn pruning(&self) -> Pruning {
        self.pruning
    }

    /// Bytes the pruning bounds take in memory (none unless pruning).
    pub fn bounds_bytes(&self) -> usize {
        self.bounds.values().map(prune::Meta::bytes).sum()
    }

    /// The `k` best rows for `query`, best first, ties by key.
    pub fn search(&self, query: &str, k: usize) -> Vec<(String, f32)> {
        self.search_counted(query, k).0
    }

    /// `search`, and what it scored and skipped (E530's measures).
    pub fn search_counted(&self, query: &str, k: usize) -> (Vec<(String, f32)>, Counts) {
        let n = self.rows.len() as f32;
        let mut seen = std::collections::HashSet::new();
        let mut named = Vec::new();
        let lists: Vec<&Vec<(u32, u32)>> = terms_with(query, self.analyzer)
            .filter_map(|t| {
                let list = self.postings.get(&t).filter(|_| seen.insert(t.clone()))?;
                named.push(t);
                Some(list)
            })
            .collect();
        let touched: usize = lists.iter().map(|l| l.len()).sum();
        if self.pruning != Pruning::None {
            let (k1, b) = self.weights;
            let w = prune::Weights {
                k1,
                b,
                avg: self.avg.max(1.0),
            };
            let terms: Vec<prune::Term<RowList>> = lists
                .iter()
                .zip(&named)
                .map(|(list, t)| prune::Term {
                    list: RowList {
                        list,
                        lens: &self.lens,
                    },
                    meta: &self.bounds[t],
                    idf: idf(n, list.len()),
                })
                .collect();
            let mut counts = Counts::default();
            let order = |a: u32, b: u32| self.rows[a as usize].cmp(&self.rows[b as usize]);
            if let Some(top) =
                prune::top_k(&terms, &w, k, self.pruning, order, |_| false, &mut counts)
            {
                let top = top
                    .into_iter()
                    .map(|(r, s)| (self.rows[r as usize].clone(), s))
                    .collect();
                return (top, counts);
            }
        }
        let counts = Counts {
            postings: touched,
            scored: touched,
            ..Counts::default()
        };
        (self.search_all(&lists, n, k), counts)
    }

    /// Every posting of `lists` scored, and the best `k` rows.
    fn search_all(&self, lists: &[&Vec<(u32, u32)>], n: f32, k: usize) -> Vec<(String, f32)> {
        // E338: sums in a dense array when the query touches enough rows,
        // else in a map; in the same order either way (so the same floats),
        // and only the best `k` rows' keys copied.
        let touched: usize = lists.iter().map(|l| l.len()).sum();
        if touched * 16 >= self.rows.len() {
            let mut score = vec![0f32; self.rows.len()];
            let hit = self.sum(lists, n, &mut score);
            self.best(hit, k, |r| score[r as usize])
        } else {
            let mut score: HashMap<u32, f32> = HashMap::new();
            let hit = self.sum(lists, n, &mut score);
            self.best(hit, k, |r| score[&r])
        }
    }

    /// Add each list's terms into `slot`, as `search` always has; the rows
    /// touched, in first-touch order.
    fn sum(&self, lists: &[&Vec<(u32, u32)>], n: f32, score: &mut impl Sums) -> Vec<u32> {
        let mut hit = Vec::new();
        for list in lists {
            let df = list.len() as f32;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            for &(row, tf) in list.iter() {
                let (tf, dl) = (tf as f32, self.lens[row as usize] as f32);
                let (k1, b) = self.weights;
                let norm = k1 * (1.0 - b + b * dl / self.avg.max(1.0));
                let s = score.slot(row);
                // Every term adds more than 0 (idf > 0, tf >= 1).
                if *s == 0.0 {
                    hit.push(row);
                }
                *s += idf * tf * (k1 + 1.0) / (tf + norm);
            }
        }
        hit
    }

    /// The `k` best of `hit` by `score`, best first, ties by key.
    fn best(&self, mut hit: Vec<u32>, k: usize, score: impl Fn(u32) -> f32) -> Vec<(String, f32)> {
        let order = |a: &u32, b: &u32| {
            score(*b)
                .total_cmp(&score(*a))
                .then_with(|| self.rows[*a as usize].cmp(&self.rows[*b as usize]))
        };
        if hit.len() > k && k > 0 {
            hit.select_nth_unstable_by(k - 1, order);
        }
        hit.truncate(k);
        hit.sort_by(order);
        hit.into_iter()
            .map(|r| (self.rows[r as usize].clone(), score(r)))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

impl<S: Store> Repo<S> {
    /// A BM25 index of the rows of `db` under `prefix`, stored as content.
    pub fn bm25_build(&mut self, db: &Db, prefix: &str) -> Result<Id, Error> {
        self.bm25_build_with(db, prefix, Analyzer::Plain)
    }

    /// `bm25_build` with terms cut by `analyzer` (E344).
    pub fn bm25_build_with(
        &mut self,
        db: &Db,
        prefix: &str,
        analyzer: Analyzer,
    ) -> Result<Id, Error> {
        let rows = self.db_prefix(db, prefix, usize::MAX, false)?;
        self.put_derived(&encode(&rows, analyzer))
    }

    pub fn bm25_load(&self, id: &Id) -> Result<Bm25, Error> {
        decode(&self.read_content(id)?).ok_or(Error::Decode("bm25 index"))
    }
}

/// A BM25 index kept as a view of the database (E329): a graph with one
/// node per term (`t US term`, its postings `{ key_len key tf dl }` as
/// content, sorted by key) and a stats node (`s`: rows and total length).
/// An update edits only the terms of the rows in the `kv` diff, and a
/// query reads only its own terms' postings, so nothing is loaded whole.
/// The same rows give the same root, however the view got there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bm25View {
    pub root: Id,
}

/// A view kept in two parts (E329, an option): `base`, a `Bm25View` at
/// the database `base_db`, and `delta`, a small graph of the rows changed
/// since: their postings (`t US term`), a mark per changed row (`k US
/// key`, removed rows included) and the stats of the whole (`s`). An
/// update edits only the delta, whose lists are short; once the delta
/// marks more than `merge_rows` rows it is folded into the base. A query
/// reads each term's list from both, drops the base postings of marked
/// rows, and scores as a rebuild would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bm25Live {
    pub base: Bm25View,
    pub base_db: Db,
    pub delta: Id,
    pub merge_rows: usize,
}

const US: char = '\u{1f}';
const STATS: &str = "s";
/// E531's nodes, in a view whose postings are blocks: its layout, the
/// row map's head, its first keys, and (in a live view's delta) the
/// marked base rows.
const LAYOUT: &str = "l";
const ROWS: &str = "r";
const FIRSTS: &str = "rf";
const MARKED: &str = "m";
const BLOCKS_V1: &[u8] = b"b1";
/// E538: a blocks view whose rows are not in key order, with its maps
/// from row to rank (`RANK`) and rank to row (`ROW_OF`).
const BLOCKS_ORDERED: &[u8] = b"b1o";
const RANK: &str = "o";
const ROW_OF: &str = "ro";

type Postings = BTreeMap<String, (usize, usize)>;

fn encode_postings(p: &Postings) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, (tf, dl)) in p {
        put_varint(&mut out, k.len());
        out.extend_from_slice(k.as_bytes());
        put_varint(&mut out, *tf);
        put_varint(&mut out, *dl);
    }
    out
}

fn decode_postings(mut b: &[u8]) -> Option<Postings> {
    let b = &mut b;
    let mut out = Postings::new();
    while !b.is_empty() {
        let n = varint(b)?;
        let k = String::from_utf8(b.get(..n)?.to_vec()).ok()?;
        *b = b.get(n..)?;
        let tf = varint(b)?;
        out.insert(k, (tf, varint(b)?));
    }
    Some(out)
}

/// Term frequencies and length of a row (`key`, `value`) under `spec`.
fn row_terms(spec: &Bm25Spec, key: &str, value: &[u8]) -> (BTreeMap<String, usize>, usize) {
    let mut v = Vec::new();
    spec.row_terms_into(key, value, &mut v);
    let len = v.len();
    let mut tf = BTreeMap::new();
    for t in v {
        *tf.entry(t).or_default() += 1;
    }
    (tf, len)
}

fn term_label(t: &str) -> String {
    format!("t{US}{t}")
}

/// A query term as a blocks search keeps it: its base header, its delta
/// list and its idf over the whole.
type Kept<'h, 'd, 'a> = (
    Option<&'h blocks::Header>,
    Option<&'d [(&'a str, usize, usize)]>,
    f32,
);

/// A query term's delta list and its idf.
type DeltaTerm<'d, 'a> = (&'d [(&'a str, usize, usize)], f32);

/// Every base posting of `kept` scored into `score`, leaving out marked
/// rows, in the query's term order (as `bm25_score` adds); the rows
/// touched.
fn sum_blocks(
    kept: &[Kept],
    w: &prune::Weights,
    load: &dyn Fn(&Id) -> Option<Vec<u8>>,
    failed: &Cell<bool>,
    marked: &dyn Fn(u32) -> bool,
    rows: usize,
    score: &mut impl Sums,
) -> Vec<u32> {
    let mut hit = Vec::new();
    for &(h, _, idf) in kept {
        let Some(h) = h else { continue };
        blocks::BlockList::new(h, load, failed).for_each(|row, tf, dl| {
            if row as usize >= rows {
                failed.set(true);
                return;
            }
            if marked(row) {
                return;
            }
            let s = score.slot(row);
            // Every term adds more than 0 (idf > 0, tf >= 1).
            if *s == 0.0 {
                hit.push(row);
            }
            *s += prune::score(idf, tf, dl, w);
        });
    }
    hit
}

/// E538: a blocks base's rank of each row (its place in key order), read
/// a content of the map at a time as a query asks. In key order a row is
/// its own rank. A map that cannot be read sets `failed`.
struct Ranks<'r, S: Store> {
    repo: &'r Repo<S>,
    base: &'r Id,
    ordered: bool,
    per: usize,
    rows: usize,
    got: RefCell<HashMap<usize, Option<Vec<u32>>>>,
    failed: &'r Cell<bool>,
}

impl<S: Store> Ranks<'_, S> {
    fn rank(&self, row: u32) -> u32 {
        if !self.ordered {
            return row;
        }
        let (g, i) = (row as usize / self.per, row as usize % self.per);
        let mut got = self.got.borrow_mut();
        let map = got.entry(g).or_insert_with(|| self.read(g));
        match map.as_ref().and_then(|m| m.get(i)) {
            Some(&r) => r,
            None => {
                self.failed.set(true);
                0
            }
        }
    }

    fn read(&self, g: usize) -> Option<Vec<u32>> {
        let labels = BTreeSet::from([format!("{RANK}{US}{g}")]);
        let nodes = self.repo.graph_nodes_in(self.base, &labels).ok()?;
        let (_, b) = self.repo.node_values(nodes).ok()?.into_iter().next()?;
        blocks::decode_map(&b, g, self.per, self.rows)
    }

    /// The parts of the map that hold `rows`, read in one pass (the
    /// results' ranks; ties read theirs one part at a time).
    fn load(&self, rows: impl Iterator<Item = u32>) {
        if !self.ordered {
            return;
        }
        let mut got = self.got.borrow_mut();
        let want: BTreeSet<usize> = rows
            .map(|r| r as usize / self.per)
            .filter(|g| !got.contains_key(g))
            .collect();
        if want.is_empty() {
            return;
        }
        let labels: BTreeSet<String> = want.iter().map(|g| format!("{RANK}{US}{g}")).collect();
        let read = self
            .repo
            .graph_nodes_in(self.base, &labels)
            .and_then(|n| self.repo.node_values(n));
        let Ok(values) = read else {
            self.failed.set(true);
            return;
        };
        for (label, b) in values {
            let g = label[RANK.len() + US.len_utf8()..].parse::<usize>();
            if let Ok(g) = g
                && want.contains(&g)
            {
                got.insert(g, blocks::decode_map(&b, g, self.per, self.rows));
            }
        }
    }

    /// Rows by their keys' order.
    fn cmp(&self, a: u32, b: u32) -> std::cmp::Ordering {
        if !self.ordered {
            return a.cmp(&b);
        }
        self.rank(a).cmp(&self.rank(b))
    }
}

/// The `k` best of `hit` by `score`, best first, ties by `tie` (key
/// order: the row itself, or with rows reordered its rank, E538).
fn best_rows(
    mut hit: Vec<u32>,
    k: usize,
    score: impl Fn(u32) -> f32,
    tie: impl Fn(u32, u32) -> std::cmp::Ordering,
) -> Vec<(u32, f32)> {
    let order = |a: &u32, b: &u32| score(*b).total_cmp(&score(*a)).then_with(|| tie(*a, *b));
    if hit.len() > k && k > 0 {
        // The k-th best score by score alone: only rows tied with it are
        // put in the tie order to choose among (a lookup each, E538).
        hit.select_nth_unstable_by(k - 1, |a, b| score(*b).total_cmp(&score(*a)));
        let cut = score(hit[k - 1]);
        let mut top: Vec<u32> = Vec::with_capacity(k);
        let mut tied: Vec<u32> = Vec::new();
        for &r in &hit {
            match score(r).total_cmp(&cut) {
                std::cmp::Ordering::Greater => top.push(r),
                std::cmp::Ordering::Equal => tied.push(r),
                std::cmp::Ordering::Less => {}
            }
        }
        let need = k - top.len();
        if tied.len() > need {
            tied.select_nth_unstable_by(need - 1, |a, b| tie(*a, *b));
            tied.truncate(need);
        }
        top.extend(tied);
        hit = top;
    }
    hit.truncate(k);
    hit.sort_by(order);
    hit.into_iter().map(|r| (r, score(r))).collect()
}

/// What a `kv` diff does to postings: per term, keys dropped and keys set
/// to `(tf, dl)`; the rows changed; and the change in rows and length.
#[derive(Default)]
struct Change {
    drops: BTreeMap<String, Vec<String>>,
    sets: BTreeMap<String, Vec<(String, usize, usize)>>,
    rows: Vec<String>,
    added: (usize, usize),
    removed: (usize, usize),
}

/// An encoded postings list read in place: `(key, tf, dl)` in key order.
fn postings_in(mut b: &[u8]) -> Option<Vec<(&str, usize, usize)>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let n = varint(&mut b)?;
        let k = std::str::from_utf8(b.get(..n)?).ok()?;
        b = b.get(n..)?;
        let tf = varint(&mut b)?;
        out.push((k, tf, varint(&mut b)?));
    }
    Some(out)
}

fn bm25_score<'a>(
    p: &[(&'a str, usize, usize)],
    (n, avg): (f32, f32),
    (k1, b): (f32, f32),
    score: &mut HashMap<&'a str, f32>,
) {
    let df = p.len() as f32;
    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
    for (key, tf, dl) in p {
        let (tf, dl) = (*tf as f32, *dl as f32);
        let norm = k1 * (1.0 - b + b * dl / avg.max(1.0));
        *score.entry(key).or_default() += idf * tf * (k1 + 1.0) / (tf + norm);
    }
}

fn ranked(score: HashMap<&str, f32>, k: usize) -> Vec<(String, f32)> {
    let mut out: Vec<(&str, f32)> = score.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    out.truncate(k);
    out.into_iter().map(|(k, s)| (k.to_string(), s)).collect()
}

impl<S: Store> Repo<S> {
    fn bm25_node(&mut self, label: String, bytes: &[u8]) -> Result<crate::Node, Error> {
        Ok(crate::Node {
            label,
            target: crate::Target::Content(crate::Arg::Whole(self.put_derived(bytes)?)),
            edges: Vec::new(),
        })
    }

    /// `(rows, total length)` kept in a graph's stats node.
    fn bm25_stats(&self, root: &Id) -> Result<(usize, usize), Error> {
        match self.graph_node(root, STATS)? {
            Some(n) => {
                let b = self.node_value(&n)?;
                let mut b = b.as_slice();
                let rows = varint(&mut b).ok_or(Error::Decode("bm25 stats"))?;
                Ok((rows, varint(&mut b).ok_or(Error::Decode("bm25 stats"))?))
            }
            None => Ok((0, 0)),
        }
    }

    fn bm25_stats_node(&mut self, rows: usize, total: usize) -> Result<crate::Node, Error> {
        let mut stats = Vec::new();
        put_varint(&mut stats, rows);
        put_varint(&mut stats, total);
        self.bm25_node(STATS.to_string(), &stats)
    }

    /// The postings lists of `terms` in a graph, by term; absent terms
    /// are left out.
    fn bm25_lists<'a>(
        &self,
        root: &Id,
        terms: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<String, Postings>, Error> {
        let mut out = BTreeMap::new();
        for (t, v) in self.bm25_encoded(root, terms)? {
            out.insert(
                t,
                decode_postings(&v).ok_or(Error::Decode("bm25 postings"))?,
            );
        }
        Ok(out)
    }

    /// The encoded postings lists of `terms` in a graph, by term.
    fn bm25_encoded<'a>(
        &self,
        root: &Id,
        terms: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<String, Vec<u8>>, Error> {
        let labels = terms.map(|t| term_label(t)).collect();
        let mut out = BTreeMap::new();
        for (label, v) in self.node_values(self.graph_nodes_in(root, &labels)?)? {
            out.insert(label[2..].to_string(), v);
        }
        Ok(out)
    }

    fn bm25_change(
        &self,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Change, Error> {
        let mut c = Change::default();
        for (row, before, after) in self.graph_diff(&old.kv, &new.kv)? {
            if !row.starts_with(prefix) {
                continue;
            }
            if let Some(n) = before {
                let (tf, len) = row_terms(spec, &row, &self.node_value(&n)?);
                c.removed = (c.removed.0 + 1, c.removed.1 + len);
                tf.into_keys()
                    .for_each(|t| c.drops.entry(t).or_default().push(row.clone()));
            }
            if let Some(n) = after {
                let (tf, len) = row_terms(spec, &row, &self.node_value(&n)?);
                c.added = (c.added.0 + 1, c.added.1 + len);
                for (t, f) in tf {
                    c.sets.entry(t).or_default().push((row.clone(), f, len));
                }
            }
            c.rows.push(row);
        }
        Ok(c)
    }

    /// Apply a change's postings edits to the term lists of `root`, with
    /// `extra` nodes edited too.
    fn bm25_apply(
        &mut self,
        root: &Id,
        c: &Change,
        mut extra: BTreeMap<String, Option<crate::Node>>,
    ) -> Result<Id, Error> {
        let touched: std::collections::BTreeSet<&String> =
            c.drops.keys().chain(c.sets.keys()).collect();
        let mut lists = self.bm25_lists(root, touched.iter().copied())?;
        for t in touched {
            let p = lists.entry(t.clone()).or_default();
            c.drops.get(t).into_iter().flatten().for_each(|k| {
                p.remove(k);
            });
            for (k, f, len) in c.sets.get(t).into_iter().flatten() {
                p.insert(k.clone(), (*f, *len));
            }
            let node = if p.is_empty() {
                None
            } else {
                Some(self.bm25_node(term_label(t), &encode_postings(p))?)
            };
            extra.insert(term_label(t), node);
        }
        self.graph_edit_with(root, extra, crate::Keys::Any)
    }

    pub fn bm25_view_empty(&mut self) -> Result<Bm25View, Error> {
        Ok(Bm25View {
            root: self.put_graph_with(Vec::new(), crate::Keys::Any)?,
        })
    }

    /// Bring `v`, kept at `old`, up to `new` for the rows under `prefix`.
    /// With an empty view and `old` empty, this is a build.
    pub fn bm25_view_update(
        &mut self,
        v: &Bm25View,
        old: &Db,
        new: &Db,
        prefix: &str,
    ) -> Result<Bm25View, Error> {
        self.bm25_view_update_spec(v, old, new, prefix, &Bm25Spec::default())
    }

    /// `bm25_view_update` for a view built with `spec` (E501).
    pub fn bm25_view_update_spec(
        &mut self,
        v: &Bm25View,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Bm25View, Error> {
        self.bm25_writes(spec.writes, |r| {
            r.bm25_view_update_in(v, old, new, prefix, spec)
        })
    }

    fn bm25_view_update_in(
        &mut self,
        v: &Bm25View,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Bm25View, Error> {
        // Blocks number rows in key order, so a change renumbers them: the
        // view is built again (E531).
        if matches!(spec.layout, Layout::Blocks(_)) {
            return self.bm25_view_build_spec(new, prefix, spec);
        }
        let c = self.bm25_change(old, new, prefix, spec)?;
        let (rows, total) = self.bm25_stats(&v.root)?;
        let stats = self.bm25_stats_node(
            rows + c.added.0 - c.removed.0,
            total + c.added.1 - c.removed.1,
        )?;
        Ok(Bm25View {
            root: self.bm25_apply(&v.root, &c, [(STATS.to_string(), Some(stats))].into())?,
        })
    }

    /// The view of the rows under `prefix` at `db`, built in one pass
    /// (E382): the same graph as `bm25_view_update` from an empty view
    /// and an empty database, without a diff against nothing. Rows are
    /// read in key order, a content once however many rows it holds, and
    /// each term's postings are encoded as rows arrive (key order is
    /// postings order); the graph is put whole rather than edited in.
    pub fn bm25_view_build(&mut self, db: &Db, prefix: &str) -> Result<Bm25View, Error> {
        self.bm25_view_build_observed(db, prefix, None, &Bm25Spec::default())
    }

    /// `bm25_view_build` with the terms `spec` gives (E501).
    pub fn bm25_view_build_spec(
        &mut self,
        db: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Bm25View, Error> {
        self.bm25_writes(spec.writes, |r| {
            r.bm25_view_build_observed(db, prefix, None, spec)
        })
    }

    /// `f`, with this repository's writes set as `w` asks (E536) and its
    /// own settings back after. `Planned` changes nothing, so a repository
    /// that already plans without templates (`db serve --live`) keeps
    /// doing so.
    pub(crate) fn bm25_writes<T>(
        &mut self,
        w: Writes,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let kept = (self.object_templates, self.plain_hot_writes);
        match w {
            Writes::Planned => {}
            Writes::Slices => self.object_templates = false,
            Writes::Plain => self.plain_hot_writes = true,
        }
        let out = f(self);
        (self.object_templates, self.plain_hot_writes) = kept;
        out
    }

    /// E403: `bm25_view_build` that also gathers the rows' column
    /// statistics into `stats` (`colstats.rs`) in the same pass.
    pub fn bm25_view_build_with_stats(
        &mut self,
        db: &Db,
        prefix: &str,
        stats: &mut crate::colstats::TableStats,
    ) -> Result<Bm25View, Error> {
        self.bm25_view_build_observed(db, prefix, Some(stats), &Bm25Spec::default())
    }

    /// E403: keep `stats` as a derived content of the table (its JSON,
    /// `TableStats::to_json`); its id.
    pub fn put_table_stats(
        &mut self,
        stats: &mut crate::colstats::TableStats,
    ) -> Result<Id, Error> {
        self.put_derived(stats.to_json().as_bytes())
    }

    fn bm25_view_build_observed(
        &mut self,
        db: &Db,
        prefix: &str,
        mut stats: Option<&mut crate::colstats::TableStats>,
        spec: &Bm25Spec,
    ) -> Result<Bm25View, Error> {
        let rows = self.node_values(self.graph_prefix(&db.kv, prefix)?)?;
        if let Layout::Blocks(b) = spec.layout {
            return self.bm25_blocks_build(rows, stats, spec, &b);
        }
        let mut post: HashMap<String, Vec<u8>> = HashMap::new();
        let mut row_terms: Vec<String> = Vec::new();
        let (n, mut total) = (rows.len(), 0);
        for (key, value) in &rows {
            if let Some(s) = stats.as_deref_mut() {
                s.observe_at(key, value);
            }
            row_terms.clear();
            spec.row_terms_into(key, value, &mut row_terms);
            let len = row_terms.len();
            total += len;
            row_terms.sort_unstable();
            let mut i = 0;
            while i < len {
                let mut j = i + 1;
                while j < len && row_terms[j] == row_terms[i] {
                    j += 1;
                }
                let t = std::mem::take(&mut row_terms[i]);
                let b = post.entry(t).or_default();
                put_varint(b, key.len());
                b.extend_from_slice(key.as_bytes());
                put_varint(b, j - i);
                put_varint(b, len);
                i = j;
            }
        }
        drop(rows);
        let mut nodes = Vec::with_capacity(post.len() + 1);
        if self.bm25_pack == 0 {
            for (t, b) in post {
                nodes.push(self.bm25_node(term_label(&t), &b)?);
            }
        } else {
            self.bm25_packed(post, &mut nodes)?;
        }
        nodes.push(self.bm25_stats_node(n, total)?);
        Ok(Bm25View {
            root: self.put_graph_with(nodes, crate::Keys::Any)?,
        })
    }

    /// `bm25_view_build_observed` for the blocks layout (E531): rows are
    /// numbered in key order, each term's postings `(row, tf, dl)` become
    /// a header and its groups, and the row map, the layout and the stats
    /// are put beside them. Headers are packed as lists are (E408).
    fn bm25_blocks_build(
        &mut self,
        mut rows: Vec<(String, Vec<u8>)>,
        mut stats: Option<&mut crate::colstats::TableStats>,
        spec: &Bm25Spec,
        b: &Blocks,
    ) -> Result<Bm25View, Error> {
        if !rows.windows(2).all(|w| w[0].0 < w[1].0) {
            rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }
        let mut post: HashMap<String, Vec<(u32, u32, u32)>> = HashMap::new();
        let mut terms: Vec<String> = Vec::new();
        let mut total = 0;
        // E538: with bisection, each row's terms as numbers (numbered as
        // first seen in key order), for the order.
        let bisection = match b.order {
            Order::Keys => None,
            Order::Bisection(p) => Some(p),
        };
        let mut ids: HashMap<String, u32> = HashMap::new();
        let mut fwd = bisect::Forward {
            at: vec![0],
            terms: Vec::new(),
            n_terms: 0,
        };
        for (row, (key, value)) in rows.iter().enumerate() {
            if let Some(s) = stats.as_deref_mut() {
                s.observe_at(key, value);
            }
            terms.clear();
            spec.row_terms_into(key, value, &mut terms);
            let len = terms.len();
            total += len;
            terms.sort_unstable();
            let mut i = 0;
            while i < len {
                let mut j = i + 1;
                while j < len && terms[j] == terms[i] {
                    j += 1;
                }
                let t = std::mem::take(&mut terms[i]);
                if bisection.is_some() {
                    let next = ids.len() as u32;
                    fwd.terms.push(*ids.entry(t.clone()).or_insert(next));
                }
                post.entry(t)
                    .or_default()
                    .push((row as u32, (j - i) as u32, len as u32));
                i = j;
            }
            if bisection.is_some() {
                fwd.at.push(fwd.terms.len());
            }
        }
        // Rows renumbered: `order[i]` is the key-order row (its rank) that
        // becomes row `i`, `row_of[rank]` the inverse; postings re-sorted.
        let order = bisection.map(|p| {
            fwd.n_terms = ids.len();
            drop(std::mem::take(&mut ids));
            let order = bisect::order(&fwd, &p);
            drop(fwd);
            let mut row_of = vec![0u32; order.len()];
            for (i, &r) in order.iter().enumerate() {
                row_of[r as usize] = i as u32;
            }
            for p in post.values_mut() {
                for x in p.iter_mut() {
                    x.0 = row_of[x.0 as usize];
                }
                p.sort_unstable_by_key(|x| x.0);
            }
            (order, row_of)
        });
        let mut nodes = Vec::with_capacity(post.len() + 4);
        let mut heads: HashMap<String, Vec<u8>> = HashMap::with_capacity(post.len());
        for (t, p) in post {
            let e = blocks::encode_term(&p, b);
            for (i, g) in e.groups.iter().enumerate() {
                nodes.push(self.bm25_node(format!("g{US}{t}{US}{i}"), g)?);
            }
            heads.insert(t, e.header);
        }
        if self.bm25_pack == 0 {
            for (t, h) in heads {
                nodes.push(self.bm25_node(term_label(&t), &h)?);
            }
        } else {
            self.bm25_packed(heads, &mut nodes)?;
        }
        let keys: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
        let map = blocks::encode_rows(&keys, b.keys);
        nodes.push(self.bm25_node(ROWS.to_string(), &map.head)?);
        nodes.push(self.bm25_node(FIRSTS.to_string(), &map.firsts)?);
        for (i, g) in map.groups.iter().enumerate() {
            nodes.push(self.bm25_node(format!("r{US}{i}"), g)?);
        }
        let layout = match &order {
            None => BLOCKS_V1,
            Some((order, row_of)) => {
                let n = rows.len();
                for (i, g) in blocks::encode_map(order, blocks::map_per(b.keys), n)
                    .iter()
                    .enumerate()
                {
                    nodes.push(self.bm25_node(format!("{RANK}{US}{i}"), g)?);
                }
                for (i, g) in blocks::encode_map(row_of, blocks::map_per(b.keys), n)
                    .iter()
                    .enumerate()
                {
                    nodes.push(self.bm25_node(format!("{ROW_OF}{US}{i}"), g)?);
                }
                BLOCKS_ORDERED
            }
        };
        nodes.push(self.bm25_node(LAYOUT.to_string(), layout)?);
        nodes.push(self.bm25_stats_node(rows.len(), total)?);
        Ok(Bm25View {
            root: self.put_graph_with(nodes, crate::Keys::Any)?,
        })
    }

    /// The rows of a blocks base (E531) that hold `keys`, by key; keys
    /// not in the base are left out.
    fn bm25_base_rows(&self, base: &Id, keys: &[&String]) -> Result<HashMap<String, u32>, Error> {
        let bad = || Error::Decode("bm25 row map");
        let labels = BTreeSet::from([ROWS.to_string(), FIRSTS.to_string(), LAYOUT.to_string()]);
        let (mut head, mut firsts, mut layout) = (None, None, None);
        for (label, b) in self.node_values(self.graph_nodes_in(base, &labels)?)? {
            match label.as_str() {
                ROWS => head = blocks::decode_head(&b),
                LAYOUT => layout = Some(b),
                _ => firsts = blocks::decode_firsts(&b),
            }
        }
        let ((rows, per), firsts) = (head.ok_or_else(bad)?, firsts.ok_or_else(bad)?);
        let mut want: BTreeMap<usize, Vec<&String>> = BTreeMap::new();
        for k in keys {
            if let Some(g) = blocks::group_of(&firsts, k) {
                want.entry(g).or_default().push(k);
            }
        }
        let labels = want.keys().map(|g| format!("r{US}{g}")).collect();
        let mut out = HashMap::new();
        for (label, b) in self.node_values(self.graph_nodes_in(base, &labels)?)? {
            let g: usize = label[2..].parse().map_err(|_| bad())?;
            for k in want.get(&g).into_iter().flatten() {
                if let Some(i) = blocks::index_of(&b, k) {
                    out.insert(k.to_string(), (g * per + i) as u32);
                }
            }
        }
        // E538: with rows reordered, that is the key's rank; its row is in
        // the rank-to-row map.
        match layout.as_deref() {
            Some(BLOCKS_V1) => {}
            Some(BLOCKS_ORDERED) if !out.is_empty() => {
                let per = blocks::map_per(per);
                let labels: BTreeSet<String> = out
                    .values()
                    .map(|&r| format!("{ROW_OF}{US}{}", r as usize / per))
                    .collect();
                let mut maps: HashMap<usize, Vec<u32>> = HashMap::new();
                for (label, b) in self.node_values(self.graph_nodes_in(base, &labels)?)? {
                    let g: usize = label[ROW_OF.len() + 1..].parse().map_err(|_| bad())?;
                    maps.insert(g, blocks::decode_map(&b, g, per, rows).ok_or_else(bad)?);
                }
                for r in out.values_mut() {
                    let (g, i) = (*r as usize / per, *r as usize % per);
                    *r = *maps.get(&g).and_then(|m| m.get(i)).ok_or_else(bad)?;
                }
            }
            Some(BLOCKS_ORDERED) => {}
            _ => return Err(Error::Decode("bm25 view not kept as blocks")),
        }
        Ok(out)
    }

    /// In a live view over a blocks base (E531), what `c` adds to the
    /// delta beyond its lists and row marks: the base rows it changes join
    /// `m`, the sorted base row numbers a search leaves out of the base
    /// (and counts out of each term's df).
    fn bm25_blocks_marks(
        &mut self,
        v: &Bm25Live,
        c: &Change,
        extra: &mut BTreeMap<String, Option<crate::Node>>,
    ) -> Result<(), Error> {
        let bad = || Error::Decode("bm25 blocks delta");
        let keys: Vec<&String> = c.rows.iter().collect();
        let rows = self.bm25_base_rows(&v.base.root, &keys)?;
        if rows.is_empty() {
            return Ok(());
        }
        let labels = BTreeSet::from([MARKED.to_string()]);
        let mut marked = Vec::new();
        for (_, b) in self.node_values(self.graph_nodes_in(&v.delta, &labels)?)? {
            marked = blocks::decode_marked(&b).ok_or_else(bad)?;
        }
        let before = marked.len();
        marked.extend(rows.values());
        marked.sort_unstable();
        marked.dedup();
        if marked.len() == before {
            return Ok(());
        }
        let node = self.bm25_node(MARKED.to_string(), &blocks::encode_marked(&marked))?;
        extra.insert(MARKED.to_string(), Some(node));
        Ok(())
    }

    /// A search of a view whose base keeps blocks (E531), with a live
    /// view's delta if it has one: the base and the delta are ranked
    /// apart (a row is in one or the other) and their best merged, so the
    /// rows and score bits are those of the records layout. Each term's df
    /// is the base's, less its postings of marked rows, plus the delta's.
    fn bm25_blocks_search(
        &self,
        base: &Id,
        delta: Option<&Id>,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<(Vec<(String, f32)>, Counts), Error> {
        let bad = || Error::Decode("bm25 blocks");
        let (rows, total) = self.bm25_stats(delta.unwrap_or(base))?;
        let (n, avg) = (rows as f32, total as f32 / rows.max(1) as f32);
        let q = spec.query_terms(query);
        let mut labels: BTreeSet<String> = q.iter().map(|t| term_label(t)).collect();
        labels.insert(ROWS.to_string());
        labels.insert(LAYOUT.to_string());
        let mut heads: BTreeMap<String, blocks::Header> = BTreeMap::new();
        let (mut layout, mut head) = (None, None);
        for (label, b) in self.node_values(self.graph_nodes_in(base, &labels)?)? {
            match label.as_str() {
                LAYOUT => layout = Some(b),
                ROWS => head = blocks::decode_head(&b),
                _ => {
                    let h = blocks::Header::decode(&b).ok_or_else(bad)?;
                    heads.insert(label[2..].to_string(), h);
                }
            }
        }
        let ordered = match layout.as_deref() {
            Some(BLOCKS_V1) => false,
            Some(BLOCKS_ORDERED) => true,
            _ => return Err(Error::Decode("bm25 view not kept as blocks")),
        };
        let (base_rows, per) = head.ok_or_else(bad)?;
        let mut lists: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut marked: Vec<u32> = Vec::new();
        if let Some(d) = delta {
            let mut labels: BTreeSet<String> = q.iter().map(|t| term_label(t)).collect();
            labels.insert(MARKED.to_string());
            for (label, b) in self.node_values(self.graph_nodes_in(d, &labels)?)? {
                if label == MARKED {
                    marked = blocks::decode_marked(&b).ok_or_else(bad)?;
                } else {
                    lists.insert(label[2..].to_string(), b);
                }
            }
        }
        let mut delta_lists: BTreeMap<&str, Vec<(&str, usize, usize)>> = BTreeMap::new();
        for (t, b) in &lists {
            delta_lists.insert(t, postings_in(b).ok_or_else(bad)?);
        }
        let failed = Cell::new(false);
        // Each group read once a query, though counting marked rows and
        // scoring may both want it.
        let groups: RefCell<HashMap<Id, Option<Vec<u8>>>> = RefCell::new(HashMap::new());
        let load = |id: &Id| {
            if let Some(b) = groups.borrow().get(id) {
                return b.clone();
            }
            let b = self.read_content(id).ok();
            groups.borrow_mut().insert(*id, b.clone());
            b
        };
        let mut kept: Vec<Kept> = Vec::new();
        for t in &q {
            let h = heads.get(t);
            let d = delta_lists.get(t.as_str()).map(Vec::as_slice);
            // A term's postings of marked rows are not counted in its df.
            let gone = match h {
                Some(h) if !marked.is_empty() => {
                    blocks::BlockList::new(h, &load, &failed).count_in(&marked)
                }
                _ => 0,
            };
            let df =
                h.map_or(0, |h| h.df).checked_sub(gone).ok_or_else(bad)? + d.map_or(0, <[_]>::len);
            if df > 0 && spec.df_ok(df, n) {
                kept.push((h, d, idf(n, df)));
            }
        }
        let w = prune::Weights {
            k1: spec.k1,
            b: spec.b,
            avg: avg.max(1.0),
        };
        let is_marked = |r: u32| marked.binary_search(&r).is_ok();
        let ranks = Ranks {
            repo: self,
            base,
            ordered,
            per: blocks::map_per(per),
            rows: base_rows,
            got: RefCell::new(HashMap::new()),
            failed: &failed,
        };
        let by_rank = |a: u32, b: u32| ranks.cmp(a, b);
        let mut counts = Counts::default();
        let mut found = None;
        if spec.pruning != Pruning::None && w.monotone() {
            let base_terms: Vec<prune::Term<blocks::BlockList>> = kept
                .iter()
                .filter_map(|&(h, _, idf)| {
                    h.map(|h| prune::Term {
                        list: blocks::BlockList::new(h, &load, &failed),
                        meta: &h.meta,
                        idf,
                    })
                })
                .collect();
            let with_delta: Vec<DeltaTerm> = kept
                .iter()
                .filter_map(|&(_, d, idf)| d.map(|d| (d, idf)))
                .collect();
            let metas: Vec<prune::Meta> = with_delta
                .iter()
                .map(|(d, _)| prune::Meta::of(&KeyList(d)))
                .collect();
            let delta_terms: Vec<prune::Term<KeyList>> = with_delta
                .iter()
                .zip(&metas)
                .map(|(&(d, idf), meta)| prune::Term {
                    list: KeyList(d),
                    meta,
                    idf,
                })
                .collect();
            let b = prune::top_k(
                &base_terms,
                &w,
                k,
                spec.pruning,
                by_rank,
                is_marked,
                &mut counts,
            );
            let by_key = |a: &str, b: &str| a.cmp(b);
            let d = prune::top_k(
                &delta_terms,
                &w,
                k,
                spec.pruning,
                by_key,
                |_| false,
                &mut counts,
            );
            if let (Some(b), Some(d)) = (b, d) {
                let d: Vec<(String, f32)> =
                    d.into_iter().map(|(k, s)| (k.to_string(), s)).collect();
                found = Some((b, d));
            }
        }
        let (base_top, delta_top) = match found {
            Some(f) => f,
            None => {
                let touched: usize = kept.iter().filter_map(|k| k.0.map(|h| h.df)).sum();
                let in_delta: usize = kept.iter().filter_map(|k| k.1.map(<[_]>::len)).sum();
                counts = Counts {
                    postings: touched + in_delta,
                    scored: touched + in_delta,
                    ..Counts::default()
                };
                // Dense sums when the query touches enough rows (E338).
                let b = if touched * 16 >= base_rows {
                    let mut s = vec![0f32; base_rows];
                    let hit = sum_blocks(&kept, &w, &load, &failed, &is_marked, base_rows, &mut s);
                    best_rows(hit, k, |r| s[r as usize], by_rank)
                } else {
                    let mut s: HashMap<u32, f32> = HashMap::new();
                    let hit = sum_blocks(&kept, &w, &load, &failed, &is_marked, base_rows, &mut s);
                    best_rows(hit, k, |r| s[&r], by_rank)
                };
                let mut score: HashMap<&str, f32> = HashMap::new();
                for &(_, d, idf) in &kept {
                    for &(key, tf, dl) in d.into_iter().flatten() {
                        *score.entry(key).or_default() +=
                            prune::score(idf, tf as u32, dl as u32, &w);
                    }
                }
                (b, ranked(score, k))
            }
        };
        // The row map is in key order: a row's key is at its rank.
        ranks.load(base_top.iter().map(|x| x.0));
        let base_top: Vec<(u32, f32)> = base_top
            .into_iter()
            .map(|(r, s)| (ranks.rank(r), s))
            .collect();
        if failed.get() {
            return Err(Error::Decode("bm25 blocks: a group could not be read"));
        }
        let groups: BTreeSet<String> = base_top
            .iter()
            .map(|&(r, _)| format!("r{US}{}", r as usize / per))
            .collect();
        // Each row map content once, read only as far as its last row here.
        let mut wanted: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(r, _) in &base_top {
            let r = r as usize;
            wanted.entry(r / per).or_default().push(r % per);
        }
        wanted.values_mut().for_each(|at| at.sort_unstable());
        let mut names: HashMap<usize, Vec<String>> = HashMap::new();
        for (label, b) in self.node_values(self.graph_nodes_in(base, &groups)?)? {
            let g = label[2..].parse().map_err(|_| bad())?;
            let at = wanted.get(&g).ok_or_else(bad)?;
            let found = blocks::keys_at(&b, at).filter(|f| f.len() == at.len());
            names.insert(g, found.ok_or_else(bad)?);
        }
        let mut all = Vec::with_capacity(base_top.len() + delta_top.len());
        for (r, s) in base_top {
            let (g, i) = (r as usize / per, r as usize % per);
            let key = wanted
                .get(&g)
                .and_then(|at| at.binary_search(&i).ok())
                .and_then(|j| names.get(&g)?.get(j));
            all.push((key.ok_or_else(bad)?.clone(), s));
        }
        all.extend(delta_top);
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        all.truncate(k);
        Ok((all, counts))
    }

    /// Term nodes for `post` with the lists packed (E408): in term order,
    /// lists are appended to a pack until the next would take it past
    /// `bm25_pack` bytes, and each term's node is its range of the pack.
    /// A list of `bm25_pack` bytes or more is a content of its own.
    fn bm25_packed(
        &mut self,
        post: HashMap<String, Vec<u8>>,
        nodes: &mut Vec<crate::Node>,
    ) -> Result<(), Error> {
        let target = self.bm25_pack;
        let mut post: Vec<(String, Vec<u8>)> = post.into_iter().collect();
        post.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut pack: Vec<u8> = Vec::new();
        let mut members: Vec<(String, u64, u64)> = Vec::new();
        for (t, b) in post {
            if b.len() >= target {
                nodes.push(self.bm25_node(term_label(&t), &b)?);
                continue;
            }
            if pack.len() + b.len() > target {
                self.bm25_pack_flush(&mut pack, &mut members, nodes)?;
            }
            members.push((t, pack.len() as u64, b.len() as u64));
            pack.extend_from_slice(&b);
        }
        self.bm25_pack_flush(&mut pack, &mut members, nodes)
    }

    fn bm25_pack_flush(
        &mut self,
        pack: &mut Vec<u8>,
        members: &mut Vec<(String, u64, u64)>,
        nodes: &mut Vec<crate::Node>,
    ) -> Result<(), Error> {
        if members.is_empty() {
            return Ok(());
        }
        let id = self.put_derived(pack)?;
        for (t, start, len) in members.drain(..) {
            nodes.push(crate::Node {
                label: term_label(&t),
                target: crate::Target::Content(crate::Arg::Range { id, start, len }),
                edges: Vec::new(),
            });
        }
        pack.clear();
        Ok(())
    }

    /// The `k` best rows for `query`, best first, ties by key; the same
    /// scores as `Bm25::search` over the same rows.
    pub fn bm25_view_search(
        &self,
        v: &Bm25View,
        query: &str,
        k: usize,
    ) -> Result<Vec<(String, f32)>, Error> {
        self.bm25_view_search_spec(v, query, k, &Bm25Spec::default())
    }

    /// `bm25_view_search` over a view built with `spec`, scored and its
    /// query cut as `spec` says (E501).
    pub fn bm25_view_search_spec(
        &self,
        v: &Bm25View,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<Vec<(String, f32)>, Error> {
        if matches!(spec.layout, Layout::Blocks(_)) {
            return Ok(self.bm25_blocks_search(&v.root, None, query, k, spec)?.0);
        }
        let (rows, total) = self.bm25_stats(&v.root)?;
        let (n, avg) = (rows as f32, total as f32 / rows.max(1) as f32);
        let q = spec.query_terms(query);
        let encoded = self.bm25_encoded(&v.root, q.iter())?;
        let mut score = HashMap::new();
        for b in encoded.values() {
            let p = postings_in(b).ok_or(Error::Decode("bm25 postings"))?;
            if spec.df_ok(p.len(), n) {
                bm25_score(&p, (n, avg), (spec.k1, spec.b), &mut score);
            }
        }
        Ok(ranked(score, k))
    }

    /// A live view of the rows under `prefix` at `db`: the base built
    /// there, the delta empty.
    pub fn bm25_live_build(
        &mut self,
        db: &Db,
        prefix: &str,
        merge_rows: usize,
    ) -> Result<Bm25Live, Error> {
        self.bm25_live_build_spec(db, prefix, merge_rows, &Bm25Spec::default())
    }

    /// `bm25_live_build` with the terms `spec` gives (E501).
    pub fn bm25_live_build_spec(
        &mut self,
        db: &Db,
        prefix: &str,
        merge_rows: usize,
        spec: &Bm25Spec,
    ) -> Result<Bm25Live, Error> {
        self.bm25_writes(spec.writes, |r| {
            r.bm25_live_build_in(db, prefix, merge_rows, spec)
        })
    }

    fn bm25_live_build_in(
        &mut self,
        db: &Db,
        prefix: &str,
        merge_rows: usize,
        spec: &Bm25Spec,
    ) -> Result<Bm25Live, Error> {
        let base = self.bm25_view_build_spec(db, prefix, spec)?;
        let stats = self.bm25_stats(&base.root)?;
        let node = self.bm25_stats_node(stats.0, stats.1)?;
        Ok(Bm25Live {
            base,
            base_db: *db,
            delta: self.put_graph_with(vec![node], crate::Keys::Any)?,
            merge_rows,
        })
    }

    /// Bring `v`, kept at `old`, up to `new`. Edits the delta only, unless
    /// it then marks more than `merge_rows` rows: then the base is updated
    /// from `base_db` to `new` and the delta emptied.
    pub fn bm25_live_update(
        &mut self,
        v: &Bm25Live,
        old: &Db,
        new: &Db,
        prefix: &str,
    ) -> Result<Bm25Live, Error> {
        self.bm25_live_update_spec(v, old, new, prefix, &Bm25Spec::default())
    }

    /// `bm25_live_update` for a view built with `spec` (E501).
    pub fn bm25_live_update_spec(
        &mut self,
        v: &Bm25Live,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Bm25Live, Error> {
        self.bm25_writes(spec.writes, |r| {
            r.bm25_live_update_in(v, old, new, prefix, spec)
        })
    }

    fn bm25_live_update_in(
        &mut self,
        v: &Bm25Live,
        old: &Db,
        new: &Db,
        prefix: &str,
        spec: &Bm25Spec,
    ) -> Result<Bm25Live, Error> {
        let c = self.bm25_change(old, new, prefix, spec)?;
        let (rows, total) = self.bm25_stats(&v.delta)?;
        let (rows, total) = (
            rows + c.added.0 - c.removed.0,
            total + c.added.1 - c.removed.1,
        );
        let mut extra = BTreeMap::new();
        for row in &c.rows {
            let label = format!("k{US}{row}");
            let node = crate::Node {
                label: label.clone(),
                target: crate::Target::None,
                edges: Vec::new(),
            };
            extra.insert(label, Some(node));
        }
        if matches!(spec.layout, Layout::Blocks(_)) {
            self.bm25_blocks_marks(v, &c, &mut extra)?;
        }
        extra.insert(STATS.to_string(), Some(self.bm25_stats_node(rows, total)?));
        let delta = self.bm25_apply(&v.delta, &c, extra)?;
        let marked = self.graph_prefix(&delta, &format!("k{US}"))?.len();
        if marked <= v.merge_rows {
            return Ok(Bm25Live { delta, ..*v });
        }
        let base = self.bm25_view_update_spec(&v.base, &v.base_db, new, prefix, spec)?;
        let node = self.bm25_stats_node(rows, total)?;
        Ok(Bm25Live {
            base,
            base_db: *new,
            delta: self.put_graph_with(vec![node], crate::Keys::Any)?,
            merge_rows: v.merge_rows,
        })
    }

    /// Keep `v`, at `at`, on the ref `name` (E369): a commit with no
    /// parent whose tree holds both databases (`at`, `base_db`), both
    /// graphs and `merge_rows`, so the view outlives the process and
    /// `gc` keeps what it needs while the ref stands. Each save replaces
    /// the last; nothing older stays reachable.
    pub fn bm25_live_save(&mut self, name: &str, at: &Db, v: &Bm25Live) -> Result<Id, Error> {
        use crate::{Commit, Kind, Object, TreeEntry};
        let dir = |r: &mut Self, label: &str, db: &Db| -> Result<TreeEntry, Error> {
            Ok(TreeEntry {
                name: label.into(),
                ..r.db_entry(db)?
            })
        };
        let graph = |label: &str, id: Id| TreeEntry {
            name: label.into(),
            kind: Kind::Graph,
            id,
        };
        let rows = self.put_content(v.merge_rows.to_string().as_bytes())?.id;
        let entries = vec![
            dir(self, "at", at)?,
            dir(self, "base_db", &v.base_db)?,
            graph("base", v.base.root),
            graph("delta", v.delta),
            TreeEntry {
                name: "merge_rows".into(),
                kind: Kind::File,
                id: rows,
            },
        ];
        let tree = self.put(&Object::tree(entries)?)?;
        let commit = self.put(&Object::Commit(Commit {
            tree,
            parents: Vec::new(),
            message: "bm25 view".into(),
        }))?;
        let old = self.store.get_ref(name)?;
        self.store.set_ref(name, old, commit)?;
        Ok(commit)
    }

    /// The view `bm25_live_save` kept on `name`, and the database it is
    /// at; none without the ref. An error if what it names cannot be read.
    pub fn bm25_live_load(&mut self, name: &str) -> Result<Option<(Db, Bm25Live)>, Error> {
        use crate::Object;
        let Some(c) = self.store.get_ref(name)? else {
            return Ok(None);
        };
        let tree = self.commit_tree(&c)?;
        let Object::Tree(entries) = self.get(&tree)? else {
            return Err(Error::WrongKind(tree));
        };
        let get = |n: &str| {
            entries
                .iter()
                .find(|e| e.name == n)
                .map(|e| e.id)
                .ok_or(Error::Decode("kept bm25 view"))
        };
        let at = self.db_in(&get("at")?)?;
        let base_db = self.db_in(&get("base_db")?)?;
        let merge_rows = String::from_utf8(self.read_content(&get("merge_rows")?)?)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::Decode("kept bm25 merge_rows"))?;
        let v = Bm25Live {
            base: Bm25View { root: get("base")? },
            base_db,
            delta: get("delta")?,
            merge_rows,
        };
        // Both graphs readable, or the caller builds again.
        self.bm25_stats(&v.base.root)?;
        self.bm25_stats(&v.delta)?;
        Ok(Some((at, v)))
    }

    /// `bm25_view_search` over a live view: the same scores as a view
    /// built at the rows it is at.
    pub fn bm25_live_search(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
    ) -> Result<Vec<(String, f32)>, Error> {
        self.bm25_live_search_spec(v, query, k, &Bm25Spec::default())
    }

    /// `bm25_live_search` over a live view built with `spec`, scored and
    /// its query cut as `spec` says (E501).
    pub fn bm25_live_search_spec(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<Vec<(String, f32)>, Error> {
        Ok(self.bm25_live_search_counted(v, query, k, spec)?.0)
    }

    /// `bm25_live_search_spec`, and what it scored and skipped when it
    /// prunes or keeps blocks (E530, E531; none counted otherwise).
    pub fn bm25_live_search_counted(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<(Vec<(String, f32)>, Counts), Error> {
        if matches!(spec.layout, Layout::Blocks(_)) {
            return self.bm25_blocks_search(&v.base.root, Some(&v.delta), query, k, spec);
        }
        if spec.pruning != Pruning::None {
            return self.bm25_live_pruned(v, query, k, spec);
        }
        Ok((
            self.bm25_live_records(v, query, k, spec)?,
            Counts::default(),
        ))
    }

    /// `bm25_live_search_spec` over a records base, every posting scored.
    fn bm25_live_records(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<Vec<(String, f32)>, Error> {
        let (rows, total) = self.bm25_stats(&v.delta)?;
        let (n, avg) = (rows as f32, total as f32 / rows.max(1) as f32);
        let q = spec.query_terms(query);
        let base = self.bm25_encoded(&v.base.root, q.iter())?;
        let delta = self.bm25_encoded(&v.delta, q.iter())?;
        let marked: std::collections::HashSet<String> = if base.is_empty() {
            Default::default()
        } else {
            self.graph_prefix(&v.delta, &format!("k{US}"))?
                .into_iter()
                .map(|n| n.label[2..].to_string())
                .collect()
        };
        let bad = || Error::Decode("bm25 postings");
        let mut score = HashMap::new();
        for t in &q {
            let mut p = match base.get(t) {
                Some(b) => postings_in(b).ok_or_else(bad)?,
                None => Vec::new(),
            };
            p.retain(|x| !marked.contains(x.0));
            if let Some(d) = delta.get(t) {
                p.extend(postings_in(d).ok_or_else(bad)?);
            }
            if !p.is_empty() && spec.df_ok(p.len(), n) {
                bm25_score(&p, (n, avg), (spec.k1, spec.b), &mut score);
            }
        }
        Ok(ranked(score, k))
    }

    /// `bm25_live_search` finding its best rows by `pruning` (E530, off
    /// by default): the same rows and scores, to the bit, and what it
    /// scored and skipped. A view keeps no bounds yet, so they are made
    /// from the query's lists as they are read.
    pub fn bm25_live_search_with(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
        pruning: Pruning,
    ) -> Result<(Vec<(String, f32)>, Counts), Error> {
        if pruning == Pruning::None {
            return Ok((self.bm25_live_search(v, query, k)?, Counts::default()));
        }
        let spec = Bm25Spec {
            pruning,
            ..Bm25Spec::default()
        };
        self.bm25_live_pruned(v, query, k, &spec)
    }

    /// `bm25_live_search_spec` by `spec.pruning`, and what it scored.
    fn bm25_live_pruned(
        &self,
        v: &Bm25Live,
        query: &str,
        k: usize,
        spec: &Bm25Spec,
    ) -> Result<(Vec<(String, f32)>, Counts), Error> {
        let (rows, total) = self.bm25_stats(&v.delta)?;
        let (n, avg) = (rows as f32, total as f32 / rows.max(1) as f32);
        let q = spec.query_terms(query);
        let base = self.bm25_encoded(&v.base.root, q.iter())?;
        let delta = self.bm25_encoded(&v.delta, q.iter())?;
        let marked: std::collections::HashSet<String> = if base.is_empty() {
            Default::default()
        } else {
            self.graph_prefix(&v.delta, &format!("k{US}"))?
                .into_iter()
                .map(|n| n.label[2..].to_string())
                .collect()
        };
        let bad = || Error::Decode("bm25 postings");
        let mut lists = Vec::new();
        for t in &q {
            let mut p = match base.get(t) {
                Some(b) => postings_in(b).ok_or_else(bad)?,
                None => Vec::new(),
            };
            p.retain(|x| !marked.contains(x.0));
            if let Some(d) = delta.get(t) {
                // Both in key order, and no key in both (marked above).
                let d = postings_in(d).ok_or_else(bad)?;
                let mut all = Vec::with_capacity(p.len() + d.len());
                let (mut a, mut b) = (p.into_iter().peekable(), d.into_iter().peekable());
                while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
                    all.push(if x.0 < y.0 { a.next() } else { b.next() }.unwrap());
                }
                all.extend(a);
                all.extend(b);
                p = all;
            }
            if !p.is_empty() && spec.df_ok(p.len(), n) {
                lists.push(p);
            }
        }
        let metas: Vec<prune::Meta> = lists.iter().map(|p| prune::Meta::of(&KeyList(p))).collect();
        let terms: Vec<prune::Term<KeyList>> = lists
            .iter()
            .zip(&metas)
            .map(|(p, meta)| prune::Term {
                list: KeyList(p),
                meta,
                idf: idf(n, p.len()),
            })
            .collect();
        let w = prune::Weights {
            k1: spec.k1,
            b: spec.b,
            avg: avg.max(1.0),
        };
        let mut counts = Counts::default();
        let order = |a: &str, b: &str| a.cmp(b);
        let top = match prune::top_k(&terms, &w, k, spec.pruning, order, |_| false, &mut counts) {
            Some(top) => top,
            // Weights no bound holds for: every posting, as without pruning.
            None => {
                let plain = Bm25Spec {
                    pruning: Pruning::None,
                    ..spec.clone()
                };
                return Ok((self.bm25_live_records(v, query, k, &plain)?, counts));
            }
        };
        let top = top
            .into_iter()
            .map(|(key, s)| (key.to_string(), s))
            .collect();
        Ok((top, counts))
    }
}

/// E388: BM25 over keyed texts held in memory and kept up by `put` and
/// `remove`, for callers whose texts are not rows of a database (the files
/// `ikam live` serves). It scores as `bm25_live_search` does over rows with
/// the same keys and values: the same terms (plain), `K1` and `B`, the same
/// `N` and average length, and the query's distinct terms summed in sorted
/// order, so the same floats and the same ranks. Opt-in, as the rest.
#[derive(Default)]
pub struct Bm25Mem {
    ids: HashMap<String, u32>,
    keys: Vec<String>,
    /// Per key ordinal: length in terms and its distinct terms (term ids).
    docs: Vec<Option<(u32, Vec<u32>)>>,
    terms: HashMap<String, u32>,
    /// Per term id: `(key ordinal, tf)` in ordinal order.
    postings: Vec<Vec<(u32, u32)>>,
    /// Ordinals of removed keys, for the next new key: the index holds
    /// about as many slots as keys, however many edits it has seen.
    free: Vec<u32>,
    rows: usize,
    total: usize,
}

impl Bm25Mem {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key`'s text, in place of any earlier one.
    pub fn put(&mut self, key: &str, text: &str) {
        let old = self.ids.get(key).copied();
        self.remove(key);
        let mut tf: BTreeMap<String, u32> = BTreeMap::new();
        let mut len = 0u32;
        for t in terms(text) {
            *tf.entry(t).or_default() += 1;
            len += 1;
        }
        // The key's own slot again, else a freed one, else a new one;
        // postings are kept in ordinal order by inserting in place.
        let id = match old {
            Some(id) => {
                self.free.retain(|&f| f != id);
                id
            }
            None => self.free.pop().unwrap_or_else(|| {
                self.keys.push(String::new());
                self.docs.push(None);
                (self.docs.len() - 1) as u32
            }),
        };
        self.keys[id as usize] = key.to_string();
        self.ids.insert(key.to_string(), id);
        let mut own = Vec::with_capacity(tf.len());
        for (t, n) in tf {
            let next = self.postings.len() as u32;
            let tid = *self.terms.entry(t).or_insert(next);
            if tid == next {
                self.postings.push(Vec::new());
            }
            let p = &mut self.postings[tid as usize];
            let at = p.partition_point(|x| x.0 < id);
            p.insert(at, (id, n));
            own.push(tid);
        }
        self.docs[id as usize] = Some((len, own));
        self.rows += 1;
        self.total += len as usize;
    }

    /// Drop `key`; true if it was held.
    pub fn remove(&mut self, key: &str) -> bool {
        let Some(id) = self.ids.remove(key) else {
            return false;
        };
        let (len, own) = self.docs[id as usize].take().expect("held key");
        for tid in own {
            let p = &mut self.postings[tid as usize];
            if let Ok(at) = p.binary_search_by_key(&id, |x| x.0) {
                p.remove(at);
            }
        }
        self.keys[id as usize] = String::new();
        self.free.push(id);
        self.rows -= 1;
        self.total -= len as usize;
        true
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// Key slots held (live keys and freed slots).
    pub fn slots(&self) -> usize {
        self.docs.len()
    }

    /// Distinct terms ever seen and postings held, for sizing.
    pub fn size(&self) -> (usize, usize) {
        (self.terms.len(), self.postings.iter().map(Vec::len).sum())
    }

    /// The `k` best keys for `query`, best first, ties by key: the scores
    /// `bm25_live_search` gives over the same rows.
    pub fn search(&self, query: &str, k: usize) -> Vec<(String, f32)> {
        let (n, avg) = (
            self.rows as f32,
            self.total as f32 / self.rows.max(1) as f32,
        );
        let q: std::collections::BTreeSet<String> = terms(query).collect();
        let mut score: HashMap<u32, f32> = HashMap::new();
        for t in &q {
            let Some(p) = self.terms.get(t).map(|&tid| &self.postings[tid as usize]) else {
                continue;
            };
            if p.is_empty() {
                continue;
            }
            let df = p.len() as f32;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            for &(id, tf) in p {
                let dl = self.docs[id as usize].as_ref().expect("posted key").0 as f32;
                let tf = tf as f32;
                let norm = K1 * (1.0 - B + B * dl / avg.max(1.0));
                *score.entry(id).or_default() += idf * tf * (K1 + 1.0) / (tf + norm);
            }
        }
        let mut out: Vec<(u32, f32)> = score.into_iter().collect();
        let order = |a: &(u32, f32), b: &(u32, f32)| {
            b.1.total_cmp(&a.1)
                .then_with(|| self.keys[a.0 as usize].cmp(&self.keys[b.0 as usize]))
        };
        if out.len() > k && k > 0 {
            out.select_nth_unstable_by(k - 1, order);
        }
        out.truncate(k);
        out.sort_by(order);
        out.into_iter()
            .map(|(id, s)| (self.keys[id as usize].clone(), s))
            .collect()
    }
}

/// Where `search` adds up a row's score: a dense array or a map.
trait Sums {
    fn slot(&mut self, row: u32) -> &mut f32;
}

impl Sums for Vec<f32> {
    fn slot(&mut self, row: u32) -> &mut f32 {
        &mut self[row as usize]
    }
}

impl Sums for HashMap<u32, f32> {
    fn slot(&mut self, row: u32) -> &mut f32 {
        self.entry(row).or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// E338: both ways of adding up give the same rows and the same score
    /// bits, for small and large `k`.
    #[test]
    fn dense_and_map_sums_agree() {
        let mut seed = 7u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 33
        };
        let (mut rows, mut lens) = (Vec::new(), Vec::new());
        let mut postings: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        for r in 0..500u32 {
            rows.push(format!("r{:03}", next() % 1000));
            let mut len = 0;
            for t in 0..20u64 {
                if next() % 3 == 0 {
                    let tf = 1 + (next() % 4) as u32;
                    len += tf;
                    postings.entry(format!("t{t}")).or_default().push((r, tf));
                }
            }
            lens.push(len);
        }
        let avg = lens.iter().map(|&l| l as f32).sum::<f32>() / rows.len() as f32;
        let bm = Bm25 {
            rows,
            lens,
            avg,
            postings,
            analyzer: Analyzer::Plain,
            weights: (K1, B),
            pruning: Pruning::None,
            bounds: HashMap::new(),
        };
        let n = bm.rows.len() as f32;
        for query in ["t1", "t2 t3 t2", "t0 t5 t9 t13 t19"] {
            let mut seen = std::collections::HashSet::new();
            let lists: Vec<&Vec<(u32, u32)>> = terms(query)
                .filter_map(|t| bm.postings.get(&t).filter(|_| seen.insert(t.clone())))
                .collect();
            for k in [0, 1, 10, 100, 1000] {
                let mut dense = vec![0f32; bm.rows.len()];
                let hit = bm.sum(&lists, n, &mut dense);
                let a = bm.best(hit, k, |r| dense[r as usize]);
                let mut map: HashMap<u32, f32> = HashMap::new();
                let hit = bm.sum(&lists, n, &mut map);
                let b = bm.best(hit, k, |r| map[&r]);
                let bits = |v: &[(String, f32)]| -> Vec<(String, u32)> {
                    v.iter().map(|(s, f)| (s.clone(), f.to_bits())).collect()
                };
                assert_eq!(bits(&a), bits(&b), "{query} k={k}");
                assert_eq!(a, bm.search(query, k), "{query} k={k}");
                assert!(
                    a.windows(2)
                        .all(|w| w[0].1 > w[1].1 || (w[0].1 == w[1].1 && w[0].0 <= w[1].0))
                );
            }
        }
    }
}
