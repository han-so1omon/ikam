//! Hypotheses over series kept in a graph (E810, opt-in).
//!
//! A hypothesis says how a target series follows from lagged series:
//! an expression (a weighted sum of lagged, transformed series and their
//! products), a system (a difference equation for the target's change,
//! with the target's own state in its library, as SINDy's discrete form)
//! or a learned model (a one-layer tanh network over the same columns).
//! All three are one op graph `f(x; theta)` of this crate, so they are
//! fitted by the same Newton-CG, run forward by the same evaluator and
//! stored the same way: as an ikam graph object whose nodes are the
//! hypothesis's text, its model graph, its fitted parameters, its scores,
//! the series it reads (by content id) and its parent, so each refinement
//! is a new version with lineage.
//!
//! [`search`] is the loop: it proposes candidates from the data (a screen
//! of lagged series against the target's own-lag residual), fits them on
//! a train window, judges them on a validation window against the
//! target's own-lag baseline, and refines the champions by edits. Every
//! setting is a field of [`Config`], read from a spec by the caller. The
//! search never reads the test window; [`skill`] and [`dm`] are for the
//! caller to judge the result there, and a caller corrects for the search
//! by running the same search on surrogate data.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use ikam_kernel::{Arg, Edge, Id, Node, Repo, Store, Target, node_key};

use crate::eval::{Env, eval};
use crate::ir::{Graph, Op, V};
use crate::solve::{Minimizer, Options};
use crate::{Error, Tensor};

/// Series by name, one value per row.
pub type Data = BTreeMap<String, Vec<f64>>;

/// A transform of one lagged value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fx {
    Id,
    Tanh,
    Square,
    Cube,
}

impl Fx {
    pub fn name(self) -> &'static str {
        match self {
            Fx::Id => "id",
            Fx::Tanh => "tanh",
            Fx::Square => "square",
            Fx::Cube => "cube",
        }
    }
    pub fn parse(s: &str) -> Option<Fx> {
        [Fx::Id, Fx::Tanh, Fx::Square, Fx::Cube].into_iter().find(|f| f.name() == s)
    }
    fn apply(self, v: f64) -> f64 {
        match self {
            Fx::Id => v,
            Fx::Tanh => libm::tanh(v),
            Fx::Square => v * v,
            Fx::Cube => v * v * v,
        }
    }
}

/// One column: `fx(series[t - lag])`, times `by`'s lagged value if set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Feature {
    pub series: String,
    pub lag: usize,
    pub fx: Fx,
    pub by: Option<(String, usize)>,
}

impl Feature {
    pub fn new(series: &str, lag: usize, fx: Fx) -> Feature {
        Feature { series: series.into(), lag, fx, by: None }
    }
    fn value(&self, d: &Data, t: usize) -> f64 {
        let v = self.fx.apply(d[&self.series][t - self.lag]);
        match &self.by {
            Some((s, l)) => v * d[s][t - l],
            None => v,
        }
    }
    fn lag_max(&self) -> usize {
        self.lag.max(self.by.as_ref().map_or(0, |b| b.1))
    }
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.fx {
            Fx::Id => write!(f, "{}@{}", self.series, self.lag)?,
            fx => write!(f, "{}({}@{})", fx.name(), self.series, self.lag)?,
        }
        if let Some((s, l)) = &self.by {
            write!(f, "*{s}@{l}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The target as a weighted sum of the columns.
    Expr,
    /// The target's change as a weighted sum of the columns.
    System,
    /// The target as a tanh layer of `hidden` units over the columns.
    Net { hidden: usize },
}

impl Form {
    pub fn name(self) -> String {
        match self {
            Form::Expr => "expr".into(),
            Form::System => "system".into(),
            Form::Net { hidden } => format!("net{hidden}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Hypothesis {
    pub target: String,
    pub form: Form,
    pub features: Vec<Feature>,
    pub l2: f64,
}

impl Hypothesis {
    /// Parameters: a weight per column and the intercept; for a net, the
    /// hidden layer's weights (columns and intercept by units), the output
    /// weights and the output's intercept.
    pub fn params(&self) -> usize {
        let p = self.features.len() + 1;
        match self.form {
            Form::Net { hidden } => p * hidden + hidden + 1,
            _ => p,
        }
    }

    /// The text that names the hypothesis (stored as its `hypothesis` node).
    pub fn describe(&self) -> String {
        let cols: Vec<String> = self.features.iter().map(|f| f.to_string()).collect();
        format!(
            "target: {}\nform: {}\nfeatures: [{}]\nl2: {}\n",
            self.target,
            self.form.name(),
            cols.join(", "),
            self.l2
        )
    }

    /// The model graph: inputs `x` (rows by columns, a column of ones
    /// last) and `theta`; output the prediction, rows by 1. It does not
    /// depend on the number of rows, so one stored graph serves every
    /// window.
    pub fn model(&self) -> Graph {
        let p = self.features.len() + 1;
        let mut g = Graph::new();
        let x = g.input("x");
        let th = g.input("theta");
        let out = match self.form {
            Form::Net { hidden } => {
                let w1 = g.slice(th, 0, p * hidden);
                let w1 = g.push(Op::Reshape { shape: vec![p, hidden] }, &[w1]);
                let h = g.push(Op::MatMul, &[x, w1]);
                let h = g.unary(Op::Tanh, h);
                let w2 = g.slice(th, p * hidden, hidden);
                let w2 = g.push(Op::Reshape { shape: vec![hidden, 1] }, &[w2]);
                let b = g.slice(th, p * hidden + hidden, 1);
                let b = g.push(Op::Reshape { shape: vec![] }, &[b]);
                let o = g.push(Op::MatMul, &[h, w2]);
                g.add(o, b)
            }
            _ => {
                let w = g.push(Op::Reshape { shape: vec![p, 1] }, &[th]);
                g.push(Op::MatMul, &[x, w])
            }
        };
        g.outputs = vec![out];
        g
    }

    /// Columns and the fitted quantity over `rows`: `x` (with the ones
    /// column), `y` (the target, or its change for a system) and `base`
    /// (what a prediction of `y` is added to: the last value for a
    /// system, else 0).
    pub fn design(&self, d: &Data, rows: Range<usize>) -> (Tensor, Tensor, Vec<f64>) {
        let p = self.features.len() + 1;
        let n = rows.len();
        let (mut x, mut y, mut base) = (Vec::with_capacity(n * p), Vec::with_capacity(n), Vec::with_capacity(n));
        let tgt = &d[&self.target];
        for t in rows {
            x.extend(self.features.iter().map(|f| f.value(d, t)));
            x.push(1.0);
            let b = if self.form == Form::System { tgt[t - 1] } else { 0.0 };
            y.push(tgt[t] - b);
            base.push(b);
        }
        (Tensor { shape: vec![n, p], data: x }, Tensor { shape: vec![n, 1], data: y }, base)
    }

    /// The largest lag any column reads (the first usable row).
    pub fn lag_max(&self) -> usize {
        self.features.iter().map(Feature::lag_max).max().unwrap_or(0).max(1)
    }
}

/// Fit by Newton-CG on mean squared error plus `l2` times the squared
/// parameters. A net starts from seeded small weights and gets
/// `net_iters` steps (a budget); a linear form is solved to convergence.
pub fn fit(h: &Hypothesis, x: &Tensor, y: &Tensor, seed: u64, net_iters: usize) -> Result<Vec<f64>, Error> {
    let k = h.params();
    let n = y.shape[0];
    let model = h.model();
    let mut g = Graph::new();
    let xv = g.input("x");
    let th = g.input("theta");
    let yv = g.input("y");
    let f = g.inline(&model, &BTreeMap::from([("x".to_string(), xv), ("theta".to_string(), th)]))?[0];
    let r = g.sub(f, yv);
    let r2 = g.mul(r, r);
    let s = g.sum(r2);
    let inv = g.scalar(1.0 / n as f64);
    let mse = g.mul(s, inv);
    let t2 = g.mul(th, th);
    let t2 = g.sum(t2);
    let l2 = g.scalar(h.l2);
    let pen = g.mul(t2, l2);
    let e: V = g.add(mse, pen);
    let shapes = BTreeMap::from([
        ("x".to_string(), x.shape.clone()),
        ("y".to_string(), y.shape.clone()),
        ("theta".to_string(), vec![k]),
    ]);
    let m = Minimizer::new(&g, e, "theta", &shapes)?;
    let env: Env = BTreeMap::from([("x".to_string(), x.clone()), ("y".to_string(), y.clone())]);
    let net = matches!(h.form, Form::Net { .. });
    let x0 = if net { seeded(k, seed, 0.5 / (x.shape[1] as f64).sqrt()) } else { vec![0.0; k] };
    let opt = Options { tol: 1e-9, max_iter: if net { net_iters } else { 50 }, budget: true, ..Options::default() };
    Ok(m.minimize(&env, Tensor::vector(x0), &opt)?.0.data)
}

/// Predictions of the target (the base added back) for `x`.
pub fn predict(h: &Hypothesis, theta: &[f64], x: &Tensor, base: &[f64]) -> Result<Vec<f64>, Error> {
    let env: Env = BTreeMap::from([("x".to_string(), x.clone()), ("theta".to_string(), Tensor::vector(theta.to_vec()))]);
    let out = eval(&h.model(), &env)?.remove(0);
    Ok(out.data.iter().zip(base).map(|(p, b)| p + b).collect())
}

/// Squared errors of predictions against the target over `rows`.
pub fn losses(d: &Data, target: &str, rows: Range<usize>, pred: &[f64]) -> Vec<f64> {
    rows.zip(pred).map(|(t, p)| (d[target][t] - p).powi(2)).collect()
}

/// 1 - MSE / baseline MSE: above 0 the hypothesis predicts better than
/// the baseline over the same rows.
pub fn skill(loss: &[f64], base: &[f64]) -> f64 {
    1.0 - loss.iter().sum::<f64>() / base.iter().sum::<f64>()
}

/// Diebold-Mariano with the Harvey-Leybourne-Newbold factor for one step
/// ahead: the mean of `base - loss` over its Newey-West standard error
/// (lags T^(1/3)), and the one-sided normal p-value that the hypothesis
/// is no better than the baseline.
pub fn dm(loss: &[f64], base: &[f64]) -> (f64, f64) {
    let d: Vec<f64> = base.iter().zip(loss).map(|(b, l)| b - l).collect();
    let t = d.len() as f64;
    let mean = d.iter().sum::<f64>() / t;
    let lags = t.cbrt() as usize;
    let gamma = |k: usize| d[k..].iter().zip(&d).map(|(a, b)| (a - mean) * (b - mean)).sum::<f64>() / t;
    let mut lrv = gamma(0);
    for k in 1..=lags {
        lrv += 2.0 * (1.0 - k as f64 / (lags as f64 + 1.0)) * gamma(k);
    }
    let hln = ((t - 1.0) / t).sqrt();
    let stat = hln * mean / (lrv.max(1e-300) / t).sqrt();
    (stat, 0.5 * erfc(stat / std::f64::consts::SQRT_2))
}

fn erfc(x: f64) -> f64 {
    libm::erfc(x)
}

/// Seeded uniform values in `[-a, a]` (splitmix64).
pub fn seeded(k: usize, seed: u64, a: f64) -> Vec<f64> {
    let mut r = Rng(seed);
    (0..k).map(|_| a * (2.0 * r.unit() - 1.0)).collect()
}

/// splitmix64: the same draws on every platform.
#[derive(Clone, Debug)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Store a fitted hypothesis as a graph object: nodes `hypothesis` (its
/// text), `model` (its op graph), `theta`, `score` (text), one
/// `series/<name>` per series it reads (that series' stored content) and
/// `parent` (the hypothesis it was refined from), with edges from
/// `hypothesis` to each. Returns the graph's id.
pub fn put<S: Store>(
    repo: &mut Repo<S>,
    h: &Hypothesis,
    theta: &[f64],
    score: &str,
    series: &BTreeMap<String, Id>,
    parent: Option<Id>,
) -> Result<Id, Error> {
    let content = |repo: &mut Repo<S>, b: &[u8]| -> Result<Target, Error> {
        Ok(Target::Content(Arg::Whole(repo.put_content(b)?.id)))
    };
    let mut nodes = vec![
        Node { label: "model".into(), target: Target::Object(h.model().put(repo)?), edges: vec![] },
        Node { label: "theta".into(), target: content(repo, &Tensor::vector(theta.to_vec()).encode())?, edges: vec![] },
        Node { label: "score".into(), target: content(repo, score.as_bytes())?, edges: vec![] },
    ];
    let mut read: BTreeSet<&str> = h.features.iter().map(|f| f.series.as_str()).collect();
    read.extend(h.features.iter().filter_map(|f| f.by.as_ref().map(|b| b.0.as_str())));
    read.insert(h.target.as_str());
    for s in read {
        if let Some(id) = series.get(s) {
            nodes.push(Node { label: format!("series/{s}"), target: Target::Content(Arg::Whole(*id)), edges: vec![] });
        }
    }
    if let Some(p) = parent {
        nodes.push(Node { label: "parent".into(), target: Target::Object(p), edges: vec![] });
    }
    let edges = nodes.iter().map(|n| Edge { to: node_key(&n.label), label: n.label.clone() }).collect();
    nodes.push(Node { label: "hypothesis".into(), target: content(repo, h.describe().as_bytes())?, edges });
    Ok(repo.put_graph(nodes)?)
}

/// How the loop replaces a champion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Any lower validation loss (the naive rule).
    Best,
    /// Lower by more than the paired loss difference's standard error
    /// (Blum and Hardt's parameter-free Ladder).
    Ladder,
}

/// How edits are chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Propose {
    /// Each edit kind equally often.
    Fixed,
    /// Each edit kind in proportion to how often it was kept so far (a
    /// count-based bandit): the proposer learns from the judge's verdicts.
    Adapt,
}

/// The loop's settings, all from the caller's spec.
#[derive(Clone, Debug)]
pub struct Config {
    pub forms: Vec<Form>,
    /// Lags tried for the other series: 1..=lags.
    pub lags: usize,
    /// The target's own lags, in the baseline and in every hypothesis.
    pub own: usize,
    /// For a system, powers 1..=own_powers of the target's last value.
    pub own_powers: usize,
    /// Lagged series kept by the screen, best first.
    pub screen: usize,
    /// Chance that an added column is any lagged series, not a screened one.
    pub explore: f64,
    pub transforms: Vec<Fx>,
    pub products: bool,
    pub max_terms: usize,
    pub rounds: usize,
    pub per_round: usize,
    pub keep: Keep,
    pub propose: Propose,
    pub l2: f64,
    pub net_iters: usize,
    pub seed: u64,
}

/// One judged candidate.
#[derive(Clone, Debug)]
pub struct Trial {
    pub round: usize,
    pub hyp: Hypothesis,
    pub theta: Vec<f64>,
    pub val_skill: f64,
    pub edit: &'static str,
    pub kept: bool,
    /// The trial it was edited from (an index into the trials).
    pub parent: Option<usize>,
}

/// What a search found: every trial, the baseline's fit and each round's
/// champion (an index into `trials`).
#[derive(Clone, Debug)]
pub struct Found {
    pub trials: Vec<Trial>,
    pub baseline: (Hypothesis, Vec<f64>),
    pub champions: Vec<usize>,
}

impl Found {
    pub fn champion(&self) -> &Trial {
        &self.trials[*self.champions.last().unwrap()]
    }
}

/// The target's own-lag baseline.
pub fn baseline(target: &str, cfg: &Config) -> Hypothesis {
    let features = (1..=cfg.own).map(|l| Feature::new(target, l, Fx::Id)).collect();
    Hypothesis { target: target.into(), form: Form::Expr, features, l2: cfg.l2 }
}

/// Lagged series ranked by |correlation| with the baseline's residual on
/// the train rows (the target's past taken out first, PCMCI's point that
/// raw lagged correlation is inflated by autocorrelation).
pub fn screen(d: &Data, resid: &[f64], target: &str, train: Range<usize>, cfg: &Config) -> Vec<Feature> {
    let mut ranked: Vec<(f64, Feature)> = Vec::new();
    for s in d.keys().filter(|s| *s != target) {
        for lag in 1..=cfg.lags {
            let xs: Vec<f64> = train.clone().map(|t| d[s][t - lag]).collect();
            ranked.push((corr(&xs, resid).abs(), Feature::new(s, lag, Fx::Id)));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.into_iter().take(cfg.screen).map(|(_, f)| f).collect()
}

fn corr(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len() as f64;
    let (ma, mb) = (a.iter().sum::<f64>() / n, b.iter().sum::<f64>() / n);
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        sab += (x - ma) * (y - mb);
        saa += (x - ma).powi(2);
        sbb += (y - mb).powi(2);
    }
    sab / (saa * sbb).sqrt().max(1e-300)
}

/// Edit kinds the proposer chooses from.
pub const EDITS: [&str; 6] = ["add", "drop", "lag", "transform", "product", "width"];

/// One edit of `h`, or `None` if that edit does not apply.
fn edit(h: &Hypothesis, kind: &str, pool: &[Feature], all: &[Feature], cfg: &Config, r: &mut Rng) -> Option<Hypothesis> {
    let mut e = h.clone();
    // Columns past the target's own state are the ones an edit may touch.
    let fixed = own_columns(h, cfg);
    let free = e.features.len() - fixed;
    match kind {
        "add" if free < cfg.max_terms => {
            let src = if r.unit() < cfg.explore || pool.is_empty() { all } else { pool };
            let mut f = src[r.below(src.len())].clone();
            f.fx = cfg.transforms[r.below(cfg.transforms.len())];
            if e.features.contains(&f) {
                return None;
            }
            e.features.push(f);
        }
        "drop" if free > 0 => {
            e.features.remove(fixed + r.below(free));
        }
        "lag" if free > 0 => {
            let f = &mut e.features[fixed + r.below(free)];
            f.lag = if r.unit() < 0.5 { f.lag.saturating_sub(1).max(1) } else { (f.lag + 1).min(cfg.lags) };
        }
        "transform" if free > 0 && cfg.transforms.len() > 1 => {
            let i = fixed + r.below(free);
            e.features[i].fx = cfg.transforms[r.below(cfg.transforms.len())];
        }
        "product" if cfg.products && free > 0 && free < cfg.max_terms => {
            let mut f = e.features[fixed + r.below(free)].clone();
            let src = if r.unit() < cfg.explore || pool.is_empty() { all } else { pool };
            let g = &src[r.below(src.len())];
            f.by = Some((g.series.clone(), g.lag));
            if e.features.contains(&f) {
                return None;
            }
            e.features.push(f);
        }
        "width" => {
            let Form::Net { hidden } = h.form else { return None };
            e.form = Form::Net { hidden: if r.unit() < 0.5 { (hidden / 2).max(1) } else { hidden * 2 } };
        }
        _ => return None,
    }
    (e.features != h.features || e.form != h.form).then_some(e)
}

/// The leading columns every hypothesis of a form keeps: the target's own
/// lags, or for a system its last value's powers.
fn own_columns(h: &Hypothesis, cfg: &Config) -> usize {
    if h.form == Form::System { cfg.own_powers } else { cfg.own }
}

/// A form's starting hypothesis: the target's own columns, nothing else.
fn start(target: &str, form: Form, cfg: &Config) -> Hypothesis {
    let features = if form == Form::System {
        [Fx::Id, Fx::Square, Fx::Cube][..cfg.own_powers.min(3)].iter().map(|fx| Feature::new(target, 1, *fx)).collect()
    } else {
        (1..=cfg.own).map(|l| Feature::new(target, l, Fx::Id)).collect()
    };
    Hypothesis { target: target.into(), form, features, l2: cfg.l2 }
}

/// Validation losses of a fitted hypothesis.
fn judge(h: &Hypothesis, theta: &[f64], d: &Data, val: Range<usize>) -> Result<Vec<f64>, Error> {
    let (x, _, base) = h.design(d, val.clone());
    Ok(losses(d, &h.target, val, &predict(h, theta, &x, &base)?))
}

/// Whether `new` should replace `old` under the keep rule.
fn better(new: &[f64], old: &[f64], keep: Keep) -> bool {
    let n = new.len() as f64;
    let diff: Vec<f64> = new.iter().zip(old).map(|(a, b)| a - b).collect();
    let mean = diff.iter().sum::<f64>() / n;
    match keep {
        Keep::Best => mean < 0.0,
        Keep::Ladder => {
            let sd = (diff.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
            mean < -sd / n.sqrt()
        }
    }
}

/// The loop for one target: start each form from the target's own
/// columns, then for `rounds` rounds edit the champions `per_round`
/// times, fit each edit on `train`, judge it on `val` and keep it under
/// `cfg.keep`. Rows must leave room for every lag (`train.start >
/// cfg.lags`). Reads nothing outside `train` and `val`.
pub fn search(d: &Data, target: &str, train: Range<usize>, val: Range<usize>, cfg: &Config) -> Result<Found, Error> {
    let mut r = Rng(cfg.seed);
    let base_h = baseline(target, cfg);
    let (bx, by, bb) = base_h.design(d, train.clone());
    let base_theta = fit(&base_h, &bx, &by, 0, cfg.net_iters)?;
    let resid: Vec<f64> = by.data.iter().zip(predict(&base_h, &base_theta, &bx, &bb)?).map(|(y, p)| y - p).collect();
    let pool = screen(d, &resid, target, train.clone(), cfg);
    let all: Vec<Feature> =
        d.keys().filter(|s| *s != target).flat_map(|s| (1..=cfg.lags).map(move |l| Feature::new(s, l, Fx::Id))).collect();
    let mut trials: Vec<Trial> = Vec::new();
    // Champion per form: (trial index, validation losses).
    let mut champs: Vec<(usize, Vec<f64>)> = Vec::new();
    let run = |h: Hypothesis, round, edit, parent, trials: &mut Vec<Trial>| -> Result<(usize, Vec<f64>), Error> {
        let (x, y, _) = h.design(d, train.clone());
        let theta = fit(&h, &x, &y, cfg.seed ^ trials.len() as u64, cfg.net_iters)?;
        let loss = judge(&h, &theta, d, val.clone())?;
        trials.push(Trial { round, hyp: h, theta, val_skill: 0.0, edit, kept: false, parent });
        Ok((trials.len() - 1, loss))
    };
    let base_loss = judge(&base_h, &base_theta, d, val.clone())?;
    for form in &cfg.forms {
        let (i, loss) = run(start(target, *form, cfg), 0, "start", None, &mut trials)?;
        trials[i].kept = true;
        champs.push((i, loss));
    }
    let mut wins = [1.0f64; EDITS.len()];
    let mut tries = [2.0f64; EDITS.len()];
    let mut history = vec![best_of(&champs)];
    for round in 1..=cfg.rounds {
        for _ in 0..cfg.per_round {
            let c = r.below(champs.len());
            let parent = champs[c].0;
            // Redraw an edit that does not apply (dropping from a bare
            // start, say), so every slot in a round is a fitted trial.
            // An adaptive draw skips kinds that did not apply in this slot.
            let mut skip = [false; EDITS.len()];
            let drawn = (0..20).find_map(|_| {
                let k = pick(&wins, &tries, &skip, cfg.propose, &mut r)?;
                skip[k] = true;
                edit(&trials[parent].hyp, EDITS[k], &pool, &all, cfg, &mut r).map(|h| (k, h))
            });
            let Some((k, h)) = drawn else { continue };
            let (i, loss) = run(h, round, EDITS[k], Some(parent), &mut trials)?;
            tries[k] += 1.0;
            if better(&loss, &champs[c].1, cfg.keep) {
                trials[i].kept = true;
                wins[k] += 1.0;
                champs[c] = (i, loss);
            }
        }
        history.push(best_of(&champs));
    }
    for t in trials.iter_mut() {
        let (x, _, b) = t.hyp.design(d, val.clone());
        let loss = losses(d, target, val.clone(), &predict(&t.hyp, &t.theta, &x, &b)?);
        t.val_skill = skill(&loss, &base_loss);
    }
    Ok(Found { trials, baseline: (base_h, base_theta), champions: history })
}

fn best_of(champs: &[(usize, Vec<f64>)]) -> usize {
    champs.iter().min_by(|a, b| a.1.iter().sum::<f64>().total_cmp(&b.1.iter().sum::<f64>())).unwrap().0
}

/// An edit kind: uniform, or in proportion to its kept share among the
/// kinds not skipped (none left: no draw).
fn pick(wins: &[f64], tries: &[f64], skip: &[bool], how: Propose, r: &mut Rng) -> Option<usize> {
    if how == Propose::Fixed {
        return Some(r.below(wins.len()));
    }
    let w: Vec<f64> = (0..wins.len()).map(|i| if skip[i] { 0.0 } else { wins[i] / tries[i] }).collect();
    let mut u = r.unit() * w.iter().sum::<f64>();
    let last = w.iter().rposition(|v| *v > 0.0)?;
    for (i, v) in w.iter().enumerate() {
        if u < *v {
            return Some(i);
        }
        u -= v;
    }
    Some(last)
}
