//! Hybrid ranking (E312): one ranked list from a keyword list and a vector
//! list, each a row key with its score, best first. The default is a
//! convex combination (Bruch et al., 2022): each list's scores min-max
//! normalized, then `alpha * keyword + (1 - alpha) * vector`, with alpha
//! the weight on the keyword list. Reciprocal rank fusion stays available.
//!
//! The best alpha follows how strong the vectors are against the keyword
//! list (E259 and E312): 0.5 for MiniLM-class embedders, 0.4 for
//! bge-small-class ones whose vectors alone beat BM25, 0.6 to 0.7 for a
//! static model like WordLlama. Retune it on a few hundred judged queries
//! whenever the embedding model changes.
//!
//! Opt-in: nothing in the kernel ranks with it unless a caller asks.
//!
//! E535: [`FusionSpec`] names a fusion as a search spec's `search.fusion.*`
//! keys do: a [`Method`] (`convex`, the default and the functions above;
//! `rrf`, weighted when `alpha` is not 0.5; or `dbsf`, each list's scores
//! mapped by their own spread), the keyword list's share `alpha`, RRF's
//! `k`, how deep each list is read and a `window`: the fused top `window`
//! rows are scored again with each list's score filled in where a row was
//! missing from it (`FusionSpec::fuse_filled`). The default spec fuses as
//! [`hybrid`] does. With LSA vectors, weak against BM25, E535 found the
//! weight mattered far more than the method: given a good alpha, the three
//! methods scored within noise of each other.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::Error;

/// The default weight on the keyword list (MiniLM-class embedders).
pub const DEFAULT_ALPHA: f32 = 0.5;

/// The weight on the keyword list for embedders whose vectors alone beat
/// the keyword list (bge-small-class).
pub const STRONG_VECTORS_ALPHA: f32 = 0.4;

/// The default hybrid: [`convex`] with [`DEFAULT_ALPHA`].
pub fn hybrid(keyword: &[(String, f32)], vector: &[(String, f32)]) -> Vec<(String, f32)> {
    convex(keyword, vector, DEFAULT_ALPHA)
}

/// A convex combination of two scored lists: each list's scores min-max
/// normalized, then `alpha * a + (1 - alpha) * b`; a row missing from a
/// list scores 0 there. Ties go to the smaller key.
pub fn convex(a: &[(String, f32)], b: &[(String, f32)], alpha: f32) -> Vec<(String, f32)> {
    let (na, nb) = (normalized(a), normalized(b));
    let keys: BTreeSet<&String> = na.keys().chain(nb.keys()).copied().collect();
    let mut out: Vec<(String, f32)> = keys
        .into_iter()
        .map(|k| {
            let s = alpha * na.get(k).unwrap_or(&0.0) + (1.0 - alpha) * nb.get(k).unwrap_or(&0.0);
            (k.clone(), s)
        })
        .collect();
    sort(&mut out);
    out
}

/// Reciprocal rank fusion (Cormack, Clarke and Buettcher, 2009): a row's
/// score is the sum over lists of `1 / (k + rank)`, ranks from 1.
pub fn rrf(lists: &[Vec<String>], k: f32) -> Vec<(String, f32)> {
    let mut score: BTreeMap<String, f32> = BTreeMap::new();
    for list in lists {
        for (r, key) in list.iter().enumerate() {
            *score.entry(key.clone()).or_default() += 1.0 / (k + r as f32 + 1.0);
        }
    }
    let mut out: Vec<(String, f32)> = score.into_iter().collect();
    sort(&mut out);
    out
}

/// E535: weighted reciprocal rank fusion: a row's score is the sum over
/// lists of `w / (k + rank)`, ranks from 1. With every weight 1 it is
/// [`rrf`].
pub fn weighted_rrf(lists: &[(Vec<String>, f32)], k: f32) -> Vec<(String, f32)> {
    let mut score: BTreeMap<String, f32> = BTreeMap::new();
    for (list, w) in lists {
        for (r, key) in list.iter().enumerate() {
            *score.entry(key.clone()).or_default() += w / (k + r as f32 + 1.0);
        }
    }
    let mut out: Vec<(String, f32)> = score.into_iter().collect();
    sort(&mut out);
    out
}

/// E535: distribution-based score fusion (DBSF, as Qdrant's): each list's
/// scores mapped by `(s - (mean - 3 sd)) / (6 sd)` over that list, then
/// `alpha * a + (1 - alpha) * b`; a row missing from a list scores 0
/// there. A list whose scores are all equal maps them to 0.5. Not
/// clipped: a score outside three deviations maps below 0 or above 1.
pub fn dbsf(a: &[(String, f32)], b: &[(String, f32)], alpha: f32) -> Vec<(String, f32)> {
    let (ma, mb) = (Spread::of(a), Spread::of(b));
    let (na, nb): (HashMap<&String, f32>, HashMap<&String, f32>) = (
        a.iter().map(|(k, s)| (k, ma.map(*s))).collect(),
        b.iter().map(|(k, s)| (k, mb.map(*s))).collect(),
    );
    let keys: BTreeSet<&String> = na.keys().chain(nb.keys()).copied().collect();
    let mut out: Vec<(String, f32)> = keys
        .into_iter()
        .map(|k| {
            let s = alpha * na.get(k).unwrap_or(&0.0) + (1.0 - alpha) * nb.get(k).unwrap_or(&0.0);
            (k.clone(), s)
        })
        .collect();
    sort(&mut out);
    out
}

/// A list's scores as DBSF or min-max maps them.
#[derive(Clone, Copy, Debug)]
struct Spread {
    lo: f32,
    span: f32,
}

impl Spread {
    /// DBSF's: from three deviations under the mean, six deviations wide.
    fn of(l: &[(String, f32)]) -> Spread {
        if l.is_empty() {
            return Spread { lo: 0.0, span: 1.0 };
        }
        let n = l.len() as f64;
        let mean = l.iter().map(|x| x.1 as f64).sum::<f64>() / n;
        let var = l.iter().map(|x| (x.1 as f64 - mean).powi(2)).sum::<f64>() / n;
        let sd = var.sqrt();
        if sd <= 0.0 {
            return Spread {
                lo: mean as f32 - 0.5,
                span: 1.0,
            };
        }
        Spread {
            lo: (mean - 3.0 * sd) as f32,
            span: (6.0 * sd) as f32,
        }
    }

    /// Min-max's: the list's lowest score to its highest.
    fn min_max(l: &[(String, f32)]) -> Spread {
        let (lo, hi) = l.iter().fold((f32::MAX, f32::MIN), |(lo, hi), x| {
            (lo.min(x.1), hi.max(x.1))
        });
        Spread {
            lo,
            span: if hi > lo { hi - lo } else { 1.0 },
        }
    }

    fn map(&self, s: f32) -> f32 {
        (s - self.lo) / self.span
    }
}

/// E535: how two lists become one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Method {
    /// [`convex`]: min-max normalized, weighted by `alpha`.
    #[default]
    Convex,
    /// [`weighted_rrf`] with weights `2 alpha` and `2 (1 - alpha)`, so
    /// `alpha` 0.5 is plain [`rrf`].
    Rrf,
    /// [`dbsf`], weighted by `alpha`.
    Dbsf,
}

impl Method {
    pub fn name(&self) -> &'static str {
        match self {
            Method::Convex => "convex",
            Method::Rrf => "rrf",
            Method::Dbsf => "dbsf",
        }
    }

    pub fn from_name(s: &str) -> Option<Method> {
        Some(match s {
            "convex" => Method::Convex,
            "rrf" => Method::Rrf,
            "dbsf" => Method::Dbsf,
            _ => return None,
        })
    }
}

/// E535: one fusion setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusionSpec {
    pub method: Method,
    /// The keyword list's share, 0 to 1.
    pub alpha: f32,
    /// RRF's `k` (ranks from 1).
    pub rrf_k: f32,
    /// How many rows of each list are read before fusing.
    pub depth: usize,
    /// How many of the fused rows are scored again with missing scores
    /// filled in (0: none). Not used by `rrf`, whose missing rows have no
    /// rank.
    pub window: usize,
}

impl FusionSpec {
    /// RRF's usual `k`, as `rrf` callers in the server pass it.
    pub const RRF_K: f32 = 60.0;
    /// How deep `db serve` read each list before E535 (its old `FUSE_DEPTH`).
    pub const DEPTH: usize = 100;

    /// The two lists, best first, fused as this spec says (no window).
    pub fn fuse(&self, keyword: &[(String, f32)], vector: &[(String, f32)]) -> Vec<(String, f32)> {
        let a = &keyword[..keyword.len().min(self.depth)];
        let b = &vector[..vector.len().min(self.depth)];
        match self.method {
            Method::Convex => convex(a, b, self.alpha),
            Method::Dbsf => dbsf(a, b, self.alpha),
            Method::Rrf => {
                let keys = |l: &[(String, f32)]| l.iter().map(|x| x.0.clone()).collect();
                weighted_rrf(
                    &[
                        (keys(a), 2.0 * self.alpha),
                        (keys(b), 2.0 * (1.0 - self.alpha)),
                    ],
                    self.rrf_k,
                )
            }
        }
    }

    /// As [`FusionSpec::fuse`], then the top `window` rows scored again:
    /// a row missing from a list gets the score `fill_keyword` or
    /// `fill_vector` gives it for that list (`None`: still missing),
    /// mapped by that list's own normalization, and those rows are sorted
    /// again ahead of the rest. A filler is asked once, for the rows it
    /// lacks. With no window, or with `rrf`, this is `fuse`.
    pub fn fuse_filled(
        &self,
        keyword: &[(String, f32)],
        vector: &[(String, f32)],
        fill_keyword: Option<&Filler<'_>>,
        fill_vector: Option<&Filler<'_>>,
    ) -> Result<Vec<(String, f32)>, Error> {
        let mut out = self.fuse(keyword, vector);
        if self.window == 0 || self.method == Method::Rrf || out.is_empty() {
            return Ok(out);
        }
        let a = &keyword[..keyword.len().min(self.depth)];
        let b = &vector[..vector.len().min(self.depth)];
        let spread = |l| match self.method {
            Method::Dbsf => Spread::of(l),
            _ => Spread::min_max(l),
        };
        let (sa, sb) = (spread(a), spread(b));
        let mut ia: HashMap<&str, f32> = a.iter().map(|(k, s)| (k.as_str(), sa.map(*s))).collect();
        let mut ib: HashMap<&str, f32> = b.iter().map(|(k, s)| (k.as_str(), sb.map(*s))).collect();
        let w = self.window.min(out.len());
        let top: Vec<String> = out[..w].iter().map(|x| x.0.clone()).collect();
        for (fill, have, sp) in [(fill_keyword, &mut ia, sa), (fill_vector, &mut ib, sb)] {
            let Some(fill) = fill else { continue };
            let lack: Vec<String> = top
                .iter()
                .filter(|k| !have.contains_key(k.as_str()))
                .cloned()
                .collect();
            if lack.is_empty() {
                continue;
            }
            let got = fill(&lack)?;
            for (k, s) in lack.iter().zip(got) {
                if let (Some(s), Some(t)) = (s, top.iter().find(|t| *t == k)) {
                    have.insert(t.as_str(), sp.map(s));
                }
            }
        }
        let mut head: Vec<(String, f32)> = top
            .iter()
            .map(|k| {
                let s = self.alpha * ia.get(k.as_str()).unwrap_or(&0.0)
                    + (1.0 - self.alpha) * ib.get(k.as_str()).unwrap_or(&0.0);
                (k.clone(), s)
            })
            .collect();
        sort(&mut head);
        out.splice(..w, head);
        Ok(out)
    }
}

impl Default for FusionSpec {
    fn default() -> Self {
        FusionSpec {
            method: Method::Convex,
            alpha: DEFAULT_ALPHA,
            rrf_k: FusionSpec::RRF_K,
            depth: FusionSpec::DEPTH,
            window: 0,
        }
    }
}

/// E535: given row keys, each one's score in a list, or `None`.
pub type Filler<'a> = dyn Fn(&[String]) -> Result<Vec<Option<f32>>, Error> + 'a;

fn normalized(l: &[(String, f32)]) -> BTreeMap<&String, f32> {
    let (lo, hi) = l.iter().fold((f32::MAX, f32::MIN), |(lo, hi), x| {
        (lo.min(x.1), hi.max(x.1))
    });
    let span = if hi > lo { hi - lo } else { 1.0 };
    l.iter().map(|(k, s)| (k, (s - lo) / span)).collect()
}

fn sort(out: &mut [(String, f32)]) {
    out.sort_by(|x, y| y.1.total_cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
}
