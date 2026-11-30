//! Vector search inside a filter, not after it (E534).
//!
//! A filter is one or more key prefixes. A row `base + S` passes when, for
//! every prefix `F`, the key `F + S` is set: rows stand for the same item
//! by their suffix, as a text row `P + S` and its vector `VP + S` do in
//! fused search. Empty marker rows (`lang/en/` + S) are the usual way to
//! file items under a value, and any rows already kept by suffix (the text
//! rows of a collection) filter as they are.
//!
//! A filtered vector search runs one of three plans (`FilterSpec::plan`):
//!
//! - `Post`: the unfiltered answer of `k` times `widen_cap` rows, kept
//!   where they pass: what a caller could do before, and it loses rows
//!   when few pass.
//! - `Exact`: the passing items listed from the filter's keys and their
//!   vectors scored exactly, a page at a time.
//! - `Auto`: the passing items counted first (one node of a counts view,
//!   E233, when the database keeps one; else the keys under the prefix).
//!   At most `exact_below` of them, or (`choose: Bytes`, the default) no
//!   more bytes of vectors than the codes the search below would read:
//!   `Exact`. Otherwise a cluster index (`clusters.rs`) reads `probes`
//!   times `rows / passing` lists (at most `widen_cap` times), and only
//!   rows that pass become candidates for rescoring. With `lists: Nearest`
//!   the lists read are the nearest, and the rows best by code are asked
//!   about a batch at a time; with `lists: Passing` only the lists holding
//!   a passing row are read (found from the index's graph of rows, the
//!   passing items listed), the nearest of those first. The server's own
//!   indexes, which are not read a list at a time, run `Post` there.
//!
//! Nothing here runs unless a query names a filter; a filter's plan is
//! `Post` unless a search spec says otherwise.

use std::collections::{BTreeSet, HashSet};

use crate::clusters::{Admit, ClusterIndex, ClusterSpec, Read, Where};
use crate::vectors::{dot_lanes, to_f32s};
use crate::{Db, Error, Repo, Store, prefix_end};

/// Items read at a time by `Exact`.
const PAGE: usize = 4096;

/// One or more key prefixes an item must be under, each by its suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    prefixes: Vec<String>,
}

impl Filter {
    /// A filter of `prefixes` (at least one, none empty), each once.
    pub fn new(mut prefixes: Vec<String>) -> Result<Filter, Error> {
        if prefixes.is_empty() || prefixes.iter().any(String::is_empty) {
            return Err(Error::Decode(
                "a filter is one or more key prefixes, none empty",
            ));
        }
        prefixes.sort();
        prefixes.dedup();
        Ok(Filter { prefixes })
    }

    pub fn prefixes(&self) -> &[String] {
        &self.prefixes
    }
}

/// How a filtered vector search runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Plan {
    /// Search, then keep what passes.
    #[default]
    Post,
    /// Score every passing item exactly.
    Exact,
    /// `Exact` when few pass, else search inside the filter.
    Auto,
}

impl Plan {
    pub fn name(&self) -> &'static str {
        match self {
            Plan::Post => "post",
            Plan::Exact => "exact",
            Plan::Auto => "auto",
        }
    }

    pub fn from_name(s: &str) -> Option<Plan> {
        [Plan::Post, Plan::Exact, Plan::Auto]
            .into_iter()
            .find(|p| p.name() == s)
    }
}

/// Which lists `Plan::Auto` reads when many pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lists {
    /// The nearest lists.
    #[default]
    Nearest,
    /// The nearest lists that hold a passing row.
    Passing,
}

impl Lists {
    pub fn name(&self) -> &'static str {
        match self {
            Lists::Nearest => "nearest",
            Lists::Passing => "passing",
        }
    }

    pub fn from_name(s: &str) -> Option<Lists> {
        [Lists::Nearest, Lists::Passing]
            .into_iter()
            .find(|p| p.name() == s)
    }
}

/// When `Auto` scores the passing items exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choose {
    /// When at most `exact_below` pass.
    Count,
    /// Also when, on a cluster index, their vectors are no more bytes than
    /// the codes of the lists a search inside the filter would read (E534:
    /// at every share measured, the faster of the two or within 15% of it,
    /// and where it was slower it scored exactly).
    #[default]
    Bytes,
}

impl Choose {
    pub fn name(&self) -> &'static str {
        match self {
            Choose::Count => "count",
            Choose::Bytes => "bytes",
        }
    }

    pub fn from_name(s: &str) -> Option<Choose> {
        [Choose::Count, Choose::Bytes]
            .into_iter()
            .find(|p| p.name() == s)
    }
}

/// How filtered vector searches run (E534).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilterSpec {
    pub plan: Plan,
    /// `Auto` scores the passing items exactly when at most this many pass.
    pub exact_below: usize,
    /// And, with `Choose::Bytes`, when that reads fewer bytes.
    pub choose: Choose,
    /// `Auto` reads at most this many times the lists an unfiltered query
    /// reads, and `Post` takes this many times `k` rows before keeping
    /// what passes.
    pub widen_cap: usize,
    pub lists: Lists,
}

impl FilterSpec {
    pub const EXACT_BELOW: usize = 2000;
    pub const WIDEN_CAP: usize = 8;
}

impl Default for FilterSpec {
    fn default() -> Self {
        FilterSpec {
            plan: Plan::Post,
            exact_below: FilterSpec::EXACT_BELOW,
            choose: Choose::Bytes,
            widen_cap: FilterSpec::WIDEN_CAP,
            lists: Lists::Nearest,
        }
    }
}

/// Which plan a filtered search ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ran {
    #[default]
    Post,
    Exact,
    /// A cluster index searched inside the filter.
    Inside,
}

/// What a filtered search did (for measuring).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub ran: Ran,
    /// Items counted as passing (`Auto`), or listed (`Exact`).
    pub passing: Option<usize>,
    /// What the cluster index read (`Post`, `Auto` inside).
    pub read: Read,
}

impl<S: Store> Repo<S> {
    /// At most how many items pass `f`: the fewest keys under one of its
    /// prefixes (the number that pass, for one prefix), each read from the
    /// database's counts view when it keeps that prefix (E233).
    pub fn filter_count(&self, db: &Db, f: &Filter) -> Result<usize, Error> {
        let ps: Vec<&str> = f.prefixes.iter().map(String::as_str).collect();
        Ok(self
            .db_count_prefixes(db, &ps)?
            .into_iter()
            .min()
            .unwrap_or(0))
    }

    /// The suffixes of the items passing `f`, in order: the keys under the
    /// prefix with the fewest (the only one, for one prefix), kept where
    /// every other prefix has them too.
    pub fn filter_suffixes(&self, db: &Db, f: &Filter) -> Result<BTreeSet<String>, Error> {
        let ps = &f.prefixes;
        let first = if ps.len() == 1 {
            0
        } else {
            let refs: Vec<&str> = ps.iter().map(String::as_str).collect();
            let counts = self.db_count_prefixes(db, &refs)?;
            (0..ps.len()).min_by_key(|&i| counts[i]).unwrap_or(0)
        };
        let p = &ps[first];
        let end = prefix_end(p);
        let mut out: BTreeSet<String> = self
            .graph_range(&db.kv, p, end.as_deref(), usize::MAX, false)?
            .into_iter()
            .filter_map(|n| n.label.strip_prefix(p.as_str()).map(str::to_string))
            .collect();
        for (i, p) in ps.iter().enumerate() {
            if i != first && !out.is_empty() {
                out = self.filter_present(db, p, &out)?;
            }
        }
        Ok(out)
    }

    /// The suffixes of `sufs` that `p` + suffix is set for.
    fn filter_present(
        &self,
        db: &Db,
        p: &str,
        sufs: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, Error> {
        let keys: BTreeSet<String> = sufs.iter().map(|s| format!("{p}{s}")).collect();
        Ok(self
            .graph_nodes_in(&db.kv, &keys)?
            .into_iter()
            .filter_map(|n| n.label.strip_prefix(p).map(str::to_string))
            .collect())
    }

    /// Which of `keys` (each `base` + a suffix) pass `f`, in order; a key
    /// not under `base` does not. Reads only the filter's keys for them.
    pub fn filter_pass(
        &self,
        db: &Db,
        f: &Filter,
        base: &str,
        keys: &[String],
    ) -> Result<Vec<bool>, Error> {
        let mut sufs: BTreeSet<String> = keys
            .iter()
            .filter_map(|k| k.strip_prefix(base))
            .map(str::to_string)
            .collect();
        for p in &f.prefixes {
            if sufs.is_empty() {
                break;
            }
            sufs = self.filter_present(db, p, &sufs)?;
        }
        Ok(keys
            .iter()
            .map(|k| k.strip_prefix(base).is_some_and(|s| sufs.contains(s)))
            .collect())
    }

    /// The rows of `list` (each `base` + a suffix, best first) that pass
    /// `f`, at most `k`, in order.
    pub fn filter_keep(
        &self,
        db: &Db,
        f: &Filter,
        base: &str,
        list: Vec<(String, f32)>,
        k: usize,
    ) -> Result<Vec<(String, f32)>, Error> {
        let keys: Vec<String> = list.iter().map(|x| x.0.clone()).collect();
        let pass = self.filter_pass(db, f, base, &keys)?;
        Ok(list
            .into_iter()
            .zip(pass)
            .filter(|x| x.1)
            .map(|x| x.0)
            .take(k)
            .collect())
    }

    /// The `k` vectors under `vp` nearest `q` by dot product among the
    /// items passing `f`, scored as the server's exact index and the
    /// cluster index's rescoring score them (`dot_lanes`), ties to the
    /// smaller key, and how many items passed. Rows that are not vectors
    /// of `q`'s length are left out.
    pub fn vectors_filtered_exact(
        &self,
        db: &Db,
        vp: &str,
        f: &Filter,
        q: &[f32],
        k: usize,
    ) -> Result<(Vec<(String, f32)>, usize), Error> {
        let sufs: Vec<String> = self.filter_suffixes(db, f)?.into_iter().collect();
        let by =
            |a: &(String, f32), b: &(String, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        let mut best: Vec<(String, f32)> = Vec::new();
        for page in sufs.chunks(PAGE) {
            let keys: BTreeSet<String> = page.iter().map(|s| format!("{vp}{s}")).collect();
            for (key, v) in self.db_get_many(db, &keys)? {
                if v.len() == q.len() * 4 {
                    let s = dot_lanes(q, &to_f32s(&v));
                    best.push((key, s));
                }
            }
            if best.len() > k {
                best.sort_by(by);
                best.truncate(k);
            }
        }
        best.sort_by(by);
        best.truncate(k);
        Ok((best, sufs.len()))
    }
}

impl ClusterIndex {
    /// The `k` rows under `vp` nearest `q` among the items passing `f`,
    /// found as `fs` plans (the module's docs), and what ran. `spec` is the
    /// cluster index's own: its `probes` and `rescore` are what an
    /// unfiltered query reads and rescores.
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered<S: Store>(
        &self,
        repo: &Repo<S>,
        db: &Db,
        vp: &str,
        q: &[f32],
        k: usize,
        spec: &ClusterSpec,
        f: &Filter,
        fs: &FilterSpec,
    ) -> Result<(Vec<(String, f32)>, Done), Error> {
        let exact = || -> Result<(Vec<(String, f32)>, Done), Error> {
            let (got, n) = repo.vectors_filtered_exact(db, vp, f, q, k)?;
            Ok((
                got,
                Done {
                    ran: Ran::Exact,
                    passing: Some(n),
                    read: Read::default(),
                },
            ))
        };
        match fs.plan {
            Plan::Post => {
                let wide = k.saturating_mul(fs.widen_cap.max(1));
                let (got, read) = self.search_where(repo, db, q, wide, spec, &Where::default())?;
                Ok((
                    repo.filter_keep(db, f, vp, got, k)?,
                    Done {
                        ran: Ran::Post,
                        passing: None,
                        read,
                    },
                ))
            }
            Plan::Exact => exact(),
            Plan::Auto => {
                let n = repo.filter_count(db, f)?;
                if n <= fs.exact_below {
                    return exact();
                }
                let total = repo.db_count_prefix(db, vp)?;
                let widen = total.div_ceil(n.max(1)).clamp(1, fs.widen_cap.max(1));
                let lists = spec.probes.saturating_mul(widen);
                if fs.choose == Choose::Bytes
                    && n.saturating_mul(self.dim().saturating_mul(4))
                        <= self.code_bytes(lists, spec)
                {
                    return exact();
                }
                let probes = Some(lists);
                let (got, read) = match fs.lists {
                    Lists::Nearest => {
                        let ask = |keys: &[String]| repo.filter_pass(db, f, vp, keys);
                        let w = Where {
                            probes,
                            lists: None,
                            admit: Admit::Ask(&ask),
                        };
                        self.search_where(repo, db, q, k, spec, &w)?
                    }
                    Lists::Passing => {
                        let keys: BTreeSet<String> = repo
                            .filter_suffixes(db, f)?
                            .into_iter()
                            .map(|s| format!("{vp}{s}"))
                            .collect();
                        let lists = self.lists_holding(repo, &keys)?;
                        let keys: HashSet<String> = keys.into_iter().collect();
                        let w = Where {
                            probes,
                            lists: Some(&lists),
                            admit: Admit::Set(&keys),
                        };
                        self.search_where(repo, db, q, k, spec, &w)?
                    }
                };
                Ok((
                    got,
                    Done {
                        ran: Ran::Inside,
                        passing: Some(n),
                        read,
                    },
                ))
            }
        }
    }
}
