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
//!
//! What a hypothesis is for (E828). A prediction is used for a decision:
//! a level to hold (a stock, a reserve, a capacity) or whether to act
//! before an outcome. [`Decide`] names that decision and its costs, and
//! the decision is part of the hypothesis's graph: [`decision_graph`]
//! extends the model with the action it implies and the cost of that
//! action once the outcome is known, so a hypothesis is judged by
//! running its own graph on outcomes it has not seen ([`costs`]). With
//! [`Decision::Error`] the action is the prediction and its cost the
//! squared error, which is E810 exactly. A stated claim, an equation the
//! loop found and a learned net are the same kind of thing here: an op
//! graph over predicted data, fitted to recorded outcomes and judged by
//! what acting on it costs. [`put_with`] stores the decision graph, the
//! decision's rule, the outcome it is judged on and who wrote the
//! hypothesis beside the model, and [`rejudge`] scores a stored
//! hypothesis from those fragments alone.
//!
//! Recent rows (E833). A series that drifts makes old rows a worse guide
//! than new ones; [`Decide::halflife`] weights every fit, κ and train
//! criterion toward the latest rows ([`recent`]), and the refine finish's
//! BIC counts the effective rows ([`effective_rows`]).
//!
//! Models kept in the graph (E835). A fitted hypothesis is a model, and
//! [`Learned`] keeps one in the store as its own graph object (model
//! graph, parameters, the hypothesis that made it and the fit it came
//! from), in the units of the raw series: [`Learned::in_units`] bakes the
//! affine maps between two standardizations into the graph, so a model
//! fitted on one dataset reads another's columns exactly. [`Form::Stored`]
//! makes such a model a hypothesis's form: `frozen` fits only a gain and
//! offset on its output, `head` adds a linear term over the claim's own
//! columns, and `tune` also refits the model's parameters, each with its
//! penalty pulling toward the stored model rather than toward zero
//! (L2-SP), so the stored model is the prior and few rows only move it.
//! A deeper [`Form::Net`] (`layers` > 1) stacks tanh layers. The judge is
//! unchanged: a stored model is fitted, judged and stored like any claim.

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

    /// A column from its text (`x@2`, `tanh(x@2)`, `x@2*z@1`).
    pub fn parse(text: &str) -> Option<Feature> {
        let text = text.trim();
        let (main, by) = match text.rsplit_once('*') {
            Some((m, b)) => (m, Some(b)),
            None => (text, None),
        };
        let (fx, inner) = match main.find('(') {
            Some(i) if main.ends_with(')') => (Fx::parse(&main[..i])?, &main[i + 1..main.len() - 1]),
            _ => (Fx::Id, main),
        };
        let (series, lag) = inner.rsplit_once('@')?;
        let by = match by {
            Some(b) => {
                let (s, l) = b.rsplit_once('@')?;
                Some((s.to_string(), l.parse().ok()?))
            }
            None => None,
        };
        Some(Feature { series: series.into(), lag: lag.parse().ok()?, fx, by })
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
    /// The target as `layers` tanh layers of `hidden` units over the
    /// columns (E835: more than one).
    Net { hidden: usize, layers: usize },
    /// The target through a model stored in the graph (E835): the
    /// hypothesis's [`Learned`] model, used as [`Use`] says.
    Stored(Use),
}

/// How a hypothesis uses a stored model `M` (E835). Each is fitted and
/// judged like any other form; the penalty pulls the parameters toward
/// the stored model as stored (`a = 1`, no head, `M`'s own parameters),
/// not toward zero, so with few rows the stored model is what is kept
/// (L2-SP, Li et al. 2018).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    /// `a M + b`: the stored model's parameters fixed.
    Frozen,
    /// `a M + w . x`: fixed, with a linear head over every column.
    Head,
    /// `a M + w . x` with `M`'s parameters fitted too, from where they
    /// were stored.
    Tune,
}

impl Use {
    pub fn name(self) -> &'static str {
        match self {
            Use::Frozen => "frozen",
            Use::Head => "head",
            Use::Tune => "tune",
        }
    }

    pub fn parse(s: &str) -> Option<Use> {
        [Use::Frozen, Use::Head, Use::Tune].into_iter().find(|u| u.name() == s)
    }
}

impl Form {
    pub fn name(self) -> String {
        match self {
            Form::Expr => "expr".into(),
            Form::System => "system".into(),
            Form::Net { hidden, layers: 1 } => format!("net{hidden}"),
            Form::Net { hidden, layers } => format!("net{hidden}x{layers}"),
            Form::Stored(u) => format!("stored.{}", u.name()),
        }
    }

    /// A form from its name (`expr`, `system`, `net4`, `net8x2`,
    /// `stored.head`).
    pub fn parse(s: &str) -> Option<Form> {
        match s {
            "expr" => Some(Form::Expr),
            "system" => Some(Form::System),
            _ => {
                if let Some(u) = s.strip_prefix("stored.") {
                    return Use::parse(u).map(Form::Stored);
                }
                let n = s.strip_prefix("net")?;
                let (h, l) = n.split_once('x').unwrap_or((n, "1"));
                let (hidden, layers) = (h.parse().ok()?, l.parse().ok()?);
                (hidden > 0 && layers > 0).then_some(Form::Net { hidden, layers })
            }
        }
    }
}

/// Each series' mean and spread: the units a fit's columns are in
/// (a series not named is in its own units, mean 0 and spread 1).
pub type Scale = BTreeMap<String, (f64, f64)>;

/// A model kept in the graph, read back to be used by another
/// hypothesis (E835): its op graph (inputs `x` and `theta`), its
/// parameters, the columns its `x` holds (a column of ones last) and the
/// graph it was read from.
#[derive(Clone, Debug)]
pub struct Learned {
    /// What a spec or a claim calls it.
    pub name: String,
    /// The stored graph it was read from (`None`: not stored yet).
    pub id: Option<Id>,
    /// The stored model it was made from, in other units.
    pub source: Option<Id>,
    /// The hypothesis it was fitted as (target, form, columns).
    pub hyp: Hypothesis,
    pub theta: Vec<f64>,
    pub model: Graph,
}

impl Learned {
    /// A fitted hypothesis as a model another hypothesis can use.
    pub fn new(name: &str, hyp: &Hypothesis, theta: &[f64], id: Option<Id>) -> Learned {
        Learned { name: name.into(), id, source: None, hyp: hyp.clone(), theta: theta.to_vec(), model: hyp.model() }
    }

    /// The same model reading and predicting in units `to`, when it was
    /// fitted in units `from`: each plain column (a lagged series, no
    /// transform or product) moved by its series' two scales, and the
    /// output, the target or its change, moved back. Both moves are
    /// constants of its graph, so the result runs alone. A column with a
    /// transform or a product is passed as it is. With `from` a fit's
    /// scale and `to` empty, a model in the series' own units.
    pub fn in_units(&self, from: &Scale, to: &Scale) -> Result<Learned, Error> {
        let unit = (0.0, 1.0);
        let at = |s: &Scale, k: &str| s.get(k).copied().unwrap_or(unit);
        let ps = self.hyp.features.len() + 1;
        let mut a = vec![0.0; ps * ps];
        for (j, f) in self.hyp.features.iter().enumerate() {
            let (gain, shift) = if f.fx == Fx::Id && f.by.is_none() {
                let ((mf, sf), (mt, st)) = (at(from, &f.series), at(to, &f.series));
                (st / sf, (mt - mf) / sf)
            } else {
                (1.0, 0.0)
            };
            a[j * ps + j] = gain;
            a[(ps - 1) * ps + j] = shift;
        }
        a[ps * ps - 1] = 1.0;
        let ((mf, sf), (mt, st)) = (at(from, &self.hyp.target), at(to, &self.hyp.target));
        let (gain, shift) = if self.system() { (sf / st, 0.0) } else { (sf / st, (mf - mt) / st) };
        let mut g = Graph::new();
        let x = g.input("x");
        let th = g.input("theta");
        let a = g.konst(Tensor { shape: vec![ps, ps], data: a });
        let xa = g.push(Op::MatMul, &[x, a]);
        let out = g.inline(&self.model, &BTreeMap::from([("x".to_string(), xa), ("theta".to_string(), th)]))?[0];
        let gv = g.scalar(gain);
        let out = g.mul(out, gv);
        let sv = g.scalar(shift);
        g.outputs = vec![g.add(out, sv)];
        Ok(Learned { name: self.name.clone(), id: None, source: self.id.or(self.source), hyp: self.hyp.clone(), theta: self.theta.clone(), model: g })
    }

    /// Store the model as a graph of its own: its `hypothesis` text,
    /// `model` graph and `theta`, and the stored model it was made from
    /// (`source`). Returns it with its id.
    pub fn put<S: Store>(&self, repo: &mut Repo<S>) -> Result<Learned, Error> {
        let mut nodes = vec![
            Node { label: "model".into(), target: Target::Object(self.model.put(repo)?), edges: vec![] },
            Node { label: "theta".into(), target: Target::Content(Arg::Whole(repo.put_content(&Tensor::vector(self.theta.clone()).encode())?.id)), edges: vec![] },
        ];
        if let Some(s) = self.source {
            nodes.push(Node { label: "source".into(), target: Target::Object(s), edges: vec![] });
        }
        let edges: Vec<Edge> = nodes.iter().map(|n| Edge { to: node_key(&n.label), label: n.label.clone() }).collect();
        nodes.push(Node { label: "hypothesis".into(), target: Target::Content(Arg::Whole(repo.put_content(self.hyp.describe().as_bytes())?.id)), edges });
        Ok(Learned { id: Some(repo.put_graph(nodes)?), ..self.clone() })
    }

    /// The model of a hypothesis graph stored by [`put`] or
    /// [`put_with`]: its `model`, `theta` and `hypothesis` nodes (and, for
    /// a hypothesis that itself uses a stored model, that model's graph).
    pub fn get<S: Store>(repo: &Repo<S>, id: &Id, name: &str) -> Result<Learned, Error> {
        let nodes = repo.graph_nodes(id)?;
        let find = |label: &str| nodes.iter().find(|n| n.label == label).map(|n| &n.target);
        let content = |label: &str| -> Result<Vec<u8>, Error> {
            match find(label) {
                Some(Target::Content(Arg::Whole(c))) => Ok(repo.read_content(c)?),
                _ => Err(Error::Decode("a model node is missing")),
            }
        };
        let text = String::from_utf8(content("hypothesis")?).map_err(|_| Error::Decode("not text"))?;
        let mut hyp = Hypothesis::parse(&text).ok_or(Error::Decode("hypothesis text"))?;
        hyp.learned = learned_node(repo, &nodes, &text)?;
        let model = match find("model") {
            Some(Target::Object(g)) => Graph::load(repo, g)?,
            _ => return Err(Error::Decode("no model graph")),
        };
        let source = match find("source") {
            Some(Target::Object(s)) => Some(*s),
            _ => None,
        };
        Ok(Learned { name: name.into(), id: Some(*id), source, hyp, theta: Tensor::decode(&content("theta")?)?.data, model })
    }

    /// Whether it predicts the target's change (a system), so a
    /// hypothesis using it adds the last value back.
    pub fn system(&self) -> bool {
        self.hyp.system()
    }
}

/// The stored model a hypothesis's `learned` node names, read with the
/// name its text gives.
fn learned_node<S: Store>(repo: &Repo<S>, nodes: &[Node], text: &str) -> Result<Option<std::sync::Arc<Learned>>, Error> {
    let Some(Target::Object(lid)) = nodes.iter().find(|n| n.label == "learned").map(|n| &n.target) else {
        return Ok(None);
    };
    let name = text.lines().find_map(|l| l.strip_prefix("learned:")).map_or("", str::trim);
    Ok(Some(std::sync::Arc::new(Learned::get(repo, lid, name)?)))
}

/// What a hypothesis's prediction is for, and what using it costs once
/// the outcome is known (E828).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    /// The prediction itself, at the cost of its squared error (E810).
    Error,
    /// A level set from the prediction, such as a stock, a reserve or a
    /// capacity: each unit above the outcome costs `over`, each unit
    /// short of it `under`. The best level is the outcome's
    /// `under / (under + over)` quantile (the newsvendor; quantiles are
    /// the optimal point forecasts for this loss, Gneiting 2011).
    Quantile { over: f64, under: f64 },
    /// Act or not before the outcome: acting costs `act`, and an outcome
    /// above `level` met without acting costs `miss` (the cost-loss
    /// model; acting pays when the event's chance is above act / miss).
    Alarm { act: f64, miss: f64, level: f64 },
}

impl Decision {
    pub fn name(&self) -> &'static str {
        match self {
            Decision::Error => "error",
            Decision::Quantile { .. } => "quantile",
            Decision::Alarm { .. } => "alarm",
        }
    }

    /// The quantile a level should sit at (0.5 otherwise).
    pub fn alpha(&self) -> f64 {
        match self {
            Decision::Quantile { over, under } => under / (under + over),
            _ => 0.5,
        }
    }

    /// The cost of `action` for an outcome `y` (an alarm's action is 1
    /// to act, 0 not to).
    pub fn cost(&self, action: f64, y: f64) -> f64 {
        match *self {
            Decision::Error => (y - action).powi(2),
            Decision::Quantile { over, under } => under * (y - action).max(0.0) + over * (action - y).max(0.0),
            Decision::Alarm { act, miss, level } => act * action + miss * (1.0 - action) * f64::from(u8::from(y > level)),
        }
    }
}

/// How a hypothesis's parameters are fitted for its decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Least squares, then the decision set on the same rows: a level's
    /// offset is the residuals' quantile, an alarm's cutoff the one with
    /// the least cost (predict, then optimize).
    Error,
    /// The decision's own loss, smoothed so Newton-CG can use it: the
    /// pinball loss for a level, and for an alarm the event's log loss
    /// weighted by the costs, whose minimum acts exactly when the
    /// event's chance exceeds act / miss (decision-focused learning:
    /// Donti, Amos and Kolter 2017; Elmachtoub and Grigas 2022).
    Decision,
}

/// A hypothesis's decision, how it is fitted, the width of the
/// smoothing of the decision loss's kink (in the target's units), and
/// whether the outcome is the target's rise from its last value rather
/// than the target itself (an alarm on a jump: a fixed level means
/// little on a series whose level drifts). `halflife` (E833), in rows,
/// weights every fit and every κ toward the latest of the rows it is
/// set on: a row `k` rows before the last counts `2^(-k / halflife)` as
/// much (exponential forgetting); 0 weights every row alike.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decide {
    pub decision: Decision,
    pub fit: Fit,
    pub smooth: f64,
    pub rise: bool,
    pub halflife: f64,
}

impl Default for Decide {
    fn default() -> Decide {
        Decide { decision: Decision::Error, fit: Fit::Error, smooth: 0.05, rise: false, halflife: 0.0 }
    }
}

/// Weights for `n` rows in time order under a half-life in rows, the
/// latest row's 1 before scaling, scaled to a mean of 1 (so a penalty
/// means what it means unweighted); `None` for a half-life of 0.
pub fn recent(n: usize, halflife: f64) -> Option<Vec<f64>> {
    if halflife <= 0.0 || n == 0 {
        return None;
    }
    let w: Vec<f64> = (0..n).map(|i| (-((n - 1 - i) as f64) / halflife * std::f64::consts::LN_2).exp()).collect();
    let mean = w.iter().sum::<f64>() / n as f64;
    Some(w.into_iter().map(|v| v / mean).collect())
}

/// Kish's effective number of rows, `(sum w)^2 / sum w^2`: what `n`
/// weighted rows are worth in a penalty (`n` unweighted).
pub fn effective_rows(n: usize, w: Option<&[f64]>) -> f64 {
    match w {
        None => n as f64,
        Some(w) => w.iter().sum::<f64>().powi(2) / w.iter().map(|v| v * v).sum::<f64>(),
    }
}

impl Decide {
    /// The decision's rule as text (stored as a hypothesis's `rule` node).
    pub fn describe(&self) -> String {
        let mut s = format!("decision: {}\n", self.decision.name());
        match self.decision {
            Decision::Error => {}
            Decision::Quantile { over, under } => s += &format!("over: {over}\nunder: {under}\n"),
            Decision::Alarm { act, miss, level } => s += &format!("act: {act}\nmiss: {miss}\nlevel: {level}\n"),
        }
        if self.rise {
            s += "event: rise\n";
        }
        let fit = if self.fit == Fit::Decision { "decision" } else { "error" };
        s += &format!("fit: {fit}\nsmooth: {}\n", self.smooth);
        if self.halflife > 0.0 {
            s += &format!("halflife: {}\n", self.halflife);
        }
        s
    }

    /// A rule from its text.
    pub fn parse(text: &str) -> Option<Decide> {
        let kv: BTreeMap<&str, &str> = text.lines().filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim(), v.trim())).collect();
        let num = |k: &str| kv.get(k)?.parse::<f64>().ok();
        let decision = match *kv.get("decision")? {
            "error" => Decision::Error,
            "quantile" => Decision::Quantile { over: num("over")?, under: num("under")? },
            "alarm" => Decision::Alarm { act: num("act")?, miss: num("miss")?, level: num("level")? },
            _ => return None,
        };
        let fit = if *kv.get("fit")? == "decision" { Fit::Decision } else { Fit::Error };
        Some(Decide { decision, fit, smooth: num("smooth")?, rise: kv.get("event") == Some(&"rise"), halflife: num("halflife").unwrap_or(0.0) })
    }

    /// The outcome over `rows` that the decision is judged on, and the
    /// base a prediction is added to (`base` as [`Hypothesis::design`]
    /// gives it): the target and `base`; or for a rise, the target less
    /// its last value and `base` less the same, so that the prediction
    /// and the outcome are both rises. A level's or an error's cost is
    /// the same either way; an alarm's event becomes a rise above its
    /// level.
    pub fn frame(&self, d: &Data, target: &str, rows: Range<usize>, base: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let y = &d[target];
        if self.rise {
            (rows.clone().map(|t| y[t] - y[t - 1]).collect(), rows.zip(base).map(|(t, b)| b - y[t - 1]).collect())
        } else {
            (rows.map(|t| y[t]).collect(), base.to_vec())
        }
    }

    /// Whether the decision's output is a log-odds score rather than a
    /// level (an alarm fitted to its decision).
    fn logit(&self) -> bool {
        self.fit == Fit::Decision && matches!(self.decision, Decision::Alarm { .. })
    }
}

#[derive(Clone, Debug)]
pub struct Hypothesis {
    pub target: String,
    pub form: Form,
    pub features: Vec<Feature>,
    pub l2: f64,
    /// The stored model a [`Form::Stored`] hypothesis uses: its columns
    /// are this model's first, then the head's.
    pub learned: Option<std::sync::Arc<Learned>>,
}

impl Hypothesis {
    /// Parameters: a weight per column and the intercept; for a net, the
    /// first hidden layer's weights (columns and intercept by units), each
    /// further layer's weights and intercepts, the output weights and the
    /// output's intercept; for a stored model, the scale `a` and the
    /// intercept (frozen), or `a` and a weight per column (head), after
    /// the model's own parameters (tune).
    pub fn params(&self) -> usize {
        let p = self.features.len() + 1;
        match self.form {
            Form::Net { hidden, layers } => p * hidden + (layers - 1) * (hidden * hidden + hidden) + hidden + 1,
            Form::Stored(Use::Frozen) => 2,
            Form::Stored(Use::Head) => 1 + p,
            Form::Stored(Use::Tune) => self.learned.as_ref().map_or(0, |m| m.theta.len()) + 1 + p,
            _ => p,
        }
    }

    /// Whether the fitted quantity is the target's change (a system, or a
    /// stored model of one).
    pub fn system(&self) -> bool {
        match self.form {
            Form::System => true,
            Form::Stored(_) => self.learned.as_ref().is_some_and(|m| m.system()),
            _ => false,
        }
    }

    /// Where the penalty pulls the parameters and the fit starts, when
    /// not zero: for a stored model, the model as stored (`a = 1`, the
    /// intercept and head 0, and under tune its own parameters).
    pub fn prior(&self) -> Option<Vec<f64>> {
        let Form::Stored(u) = self.form else { return None };
        let k = self.params();
        let mut c = vec![0.0; k];
        let off = match u {
            Use::Tune => {
                let m = self.learned.as_ref()?;
                c[..m.theta.len()].copy_from_slice(&m.theta);
                m.theta.len()
            }
            _ => 0,
        };
        c[off] = 1.0;
        Some(c)
    }

    /// The text that names the hypothesis (stored as its `hypothesis` node).
    pub fn describe(&self) -> String {
        let cols: Vec<String> = self.features.iter().map(|f| f.to_string()).collect();
        let learned = self.learned.as_ref().map_or(String::new(), |m| format!("learned: {}\n", m.name));
        format!(
            "target: {}\nform: {}\nfeatures: [{}]\nl2: {}\n{learned}",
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
            Form::Net { hidden, layers } => {
                let w1 = g.slice(th, 0, p * hidden);
                let w1 = g.push(Op::Reshape { shape: vec![p, hidden] }, &[w1]);
                let h = g.push(Op::MatMul, &[x, w1]);
                let mut h = g.unary(Op::Tanh, h);
                let mut off = p * hidden;
                if layers > 1 {
                    // A further layer's intercepts reach every row through
                    // x's column of ones: ones (rows by 1) times b (1 by
                    // units).
                    let mut e = vec![0.0; p];
                    e[p - 1] = 1.0;
                    let last = g.konst(Tensor { shape: vec![p, 1], data: e });
                    let ones = g.push(Op::MatMul, &[x, last]);
                    for _ in 1..layers {
                        let w = g.slice(th, off, hidden * hidden);
                        let w = g.push(Op::Reshape { shape: vec![hidden, hidden] }, &[w]);
                        let b = g.slice(th, off + hidden * hidden, hidden);
                        let b = g.push(Op::Reshape { shape: vec![1, hidden] }, &[b]);
                        let z = g.push(Op::MatMul, &[h, w]);
                        let bz = g.push(Op::MatMul, &[ones, b]);
                        let z = g.add(z, bz);
                        h = g.unary(Op::Tanh, z);
                        off += hidden * hidden + hidden;
                    }
                }
                let w2 = g.slice(th, off, hidden);
                let w2 = g.push(Op::Reshape { shape: vec![hidden, 1] }, &[w2]);
                let b = g.slice(th, off + hidden, 1);
                let b = g.push(Op::Reshape { shape: vec![] }, &[b]);
                let o = g.push(Op::MatMul, &[h, w2]);
                g.add(o, b)
            }
            Form::Stored(u) => {
                let m = self.learned.as_ref().expect("a stored form names its model");
                // The stored model reads its own columns, the first of
                // x's, and the ones column: x times a selection.
                let ps = m.hyp.features.len() + 1;
                let mut sel = vec![0.0; p * ps];
                for i in 0..ps - 1 {
                    sel[i * ps + i] = 1.0;
                }
                sel[(p - 1) * ps + ps - 1] = 1.0;
                let sel = g.konst(Tensor { shape: vec![p, ps], data: sel });
                let xs = g.push(Op::MatMul, &[x, sel]);
                let (tm, off) = match u {
                    Use::Tune => (g.slice(th, 0, m.theta.len()), m.theta.len()),
                    _ => (g.konst(Tensor::vector(m.theta.clone())), 0),
                };
                let mo = g
                    .inline(&m.model, &BTreeMap::from([("x".to_string(), xs), ("theta".to_string(), tm)]))
                    .expect("a stored model reads x and theta")[0];
                let a = g.slice(th, off, 1);
                let a = g.push(Op::Reshape { shape: vec![] }, &[a]);
                let am = g.mul(mo, a);
                match u {
                    Use::Frozen => {
                        let b = g.slice(th, off + 1, 1);
                        let b = g.push(Op::Reshape { shape: vec![] }, &[b]);
                        g.add(am, b)
                    }
                    _ => {
                        let w = g.slice(th, off + 1, p);
                        let w = g.push(Op::Reshape { shape: vec![p, 1] }, &[w]);
                        let hx = g.push(Op::MatMul, &[x, w]);
                        g.add(am, hx)
                    }
                }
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
            let b = if self.system() { tgt[t - 1] } else { 0.0 };
            y.push(tgt[t] - b);
            base.push(b);
        }
        (Tensor { shape: vec![n, p], data: x }, Tensor { shape: vec![n, 1], data: y }, base)
    }

    /// The largest lag any column reads (the first usable row).
    pub fn lag_max(&self) -> usize {
        self.features.iter().map(Feature::lag_max).max().unwrap_or(0).max(1)
    }

    /// A hypothesis from the text [`Hypothesis::describe`] writes.
    pub fn parse(text: &str) -> Option<Hypothesis> {
        let kv: BTreeMap<&str, &str> = text.lines().filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim(), v.trim())).collect();
        let cols = kv.get("features")?.trim_start_matches('[').trim_end_matches(']');
        let features = if cols.trim().is_empty() { Some(vec![]) } else { cols.split(", ").map(Feature::parse).collect() }?;
        Some(Hypothesis {
            target: kv.get("target")?.to_string(),
            form: Form::parse(kv.get("form")?)?,
            features,
            l2: kv.get("l2")?.parse().ok()?,
            learned: None,
        })
    }

    /// A stated claim, written `author: target: form: column + column
    /// ...` (`analyst: y: expr: y@1 + x@2`), with the `known` columns
    /// every hypothesis carries: who wrote it, and the hypothesis. A
    /// claim is fitted and judged as the loop's own are.
    pub fn claim(text: &str, l2: f64, known: &[String]) -> Option<(String, Hypothesis)> {
        Hypothesis::claim_with(text, l2, known, &BTreeMap::new())
    }

    /// [`Hypothesis::claim`], where a claim may also use a stored model
    /// by name (E835): `analyst: y: stored.ynet.head: x@24`, its form
    /// `stored.<model>.<frozen|head|tune>` and its columns, which may be
    /// none, the head's beyond the model's own.
    pub fn claim_with(text: &str, l2: f64, known: &[String], models: &BTreeMap<String, std::sync::Arc<Learned>>) -> Option<(String, Hypothesis)> {
        let mut parts = text.splitn(4, ':');
        let by = parts.next()?.trim().to_string();
        let target = parts.next()?.trim();
        let form_text = parts.next()?.trim();
        let cols = parts.next()?.trim();
        let mut features: Vec<Feature> = if cols.is_empty() { vec![] } else { cols.split(" + ").map(Feature::parse).collect::<Option<_>>()? };
        let (form, learned) = match form_text.strip_prefix("stored.").and_then(|r| r.rsplit_once('.')) {
            Some((name, u)) => {
                let m = models.get(name)?.clone();
                let mut own = m.hyp.features.clone();
                own.extend(features.into_iter().filter(|f| !m.hyp.features.contains(f)));
                features = own;
                (Form::Stored(Use::parse(u)?), Some(m))
            }
            None => (Form::parse(form_text)?, None),
        };
        if form != Form::Stored(Use::Frozen) {
            features.extend(known.iter().map(|k| Feature::new(k, 0, Fx::Id)).filter(|k| !features.contains(k)).collect::<Vec<_>>());
        }
        Some((by, Hypothesis { target: target.into(), form, features, l2, learned }))
    }
}

/// Fit by Newton-CG on mean squared error plus `l2` times the squared
/// parameters. A net starts from seeded small weights and gets
/// `net_iters` steps (a budget); a linear form is solved to convergence.
pub fn fit(h: &Hypothesis, x: &Tensor, y: &Tensor, seed: u64, net_iters: usize) -> Result<Vec<f64>, Error> {
    fit_w(h, x, y, None, seed, net_iters)
}

/// [`fit`] with a weight per row (`None`: every row alike).
pub fn fit_w(h: &Hypothesis, x: &Tensor, y: &Tensor, w: Option<&[f64]>, seed: u64, net_iters: usize) -> Result<Vec<f64>, Error> {
    let k = h.params();
    let n = y.shape[0];
    let model = h.model();
    let mut g = Graph::new();
    let xv = g.input("x");
    let th = g.input("theta");
    let yv = g.input("y");
    let f = g.inline(&model, &BTreeMap::from([("x".to_string(), xv), ("theta".to_string(), th)]))?[0];
    let r = g.sub(f, yv);
    let mut r2 = g.mul(r, r);
    if w.is_some() {
        let wv = g.input("w");
        r2 = g.mul(r2, wv);
    }
    let s = g.sum(r2);
    let inv = g.scalar(1.0 / n as f64);
    let mse = g.mul(s, inv);
    let pen = penalty(&mut g, th, h);
    let e: V = g.add(mse, pen);
    let mut shapes = BTreeMap::from([
        ("x".to_string(), x.shape.clone()),
        ("y".to_string(), y.shape.clone()),
        ("theta".to_string(), vec![k]),
    ]);
    let mut env: Env = BTreeMap::from([("x".to_string(), x.clone()), ("y".to_string(), y.clone())]);
    if let Some(w) = w {
        shapes.insert("w".to_string(), vec![n, 1]);
        env.insert("w".to_string(), Tensor { shape: vec![n, 1], data: w.to_vec() });
    }
    let m = Minimizer::new(&g, e, "theta", &shapes)?;
    let net = matches!(h.form, Form::Net { .. });
    let x0 = match h.prior() {
        Some(c) => c,
        None if net => seeded(k, seed, 0.5 / (x.shape[1] as f64).sqrt()),
        None => vec![0.0; k],
    };
    let opt = Options { tol: 1e-9, max_iter: if nonlinear(h) { net_iters } else { 50 }, budget: true, ..Options::default() };
    Ok(m.minimize(&env, Tensor::vector(x0), &opt)?.0.data)
}

/// Whether the fit is not linear in the parameters (a net, or a stored
/// model being tuned): it gets the net's step budget.
fn nonlinear(h: &Hypothesis) -> bool {
    matches!(h.form, Form::Net { .. } | Form::Stored(Use::Tune))
}

/// `l2` times the squared distance of the parameters from the
/// hypothesis's [`Hypothesis::prior`], or from zero.
fn penalty(g: &mut Graph, th: V, h: &Hypothesis) -> V {
    let d = match h.prior() {
        Some(c) => {
            let c = g.konst(Tensor::vector(c));
            g.sub(th, c)
        }
        None => th,
    };
    let t2 = g.mul(d, d);
    let t2 = g.sum(t2);
    let l2 = g.scalar(h.l2);
    g.mul(t2, l2)
}

/// Predictions of the target (the base added back) for `x`.
pub fn predict(h: &Hypothesis, theta: &[f64], x: &Tensor, base: &[f64]) -> Result<Vec<f64>, Error> {
    let env: Env = BTreeMap::from([("x".to_string(), x.clone()), ("theta".to_string(), Tensor::vector(theta.to_vec()))]);
    let out = eval(&h.model(), &env)?.remove(0);
    Ok(out.data.iter().zip(base).map(|(p, b)| p + b).collect())
}

/// Fit `h` for its decision on design rows `x` and `y` (the fitted
/// quantity, as [`Hypothesis::design`] gives them, with `base`) whose
/// outcomes are `level`: the parameters and κ, the offset a level adds
/// to the prediction or the cutoff an alarm acts above. With
/// [`Fit::Error`] (or the error decision) the parameters are [`fit`]'s
/// and κ is set on the same rows; with [`Fit::Decision`] they minimize
/// the decision's smoothed loss from there and κ is 0. Rows are in time
/// order: under `dc.halflife` the fit and κ weight the latest most.
#[allow(clippy::too_many_arguments)]
pub fn fit_xy(
    h: &Hypothesis,
    x: &Tensor,
    y: &Tensor,
    base: &[f64],
    level: &[f64],
    dc: &Decide,
    seed: u64,
    net_iters: usize,
) -> Result<(Vec<f64>, f64), Error> {
    let w = recent(y.shape[0], dc.halflife);
    let ls = fit_w(h, x, y, w.as_deref(), seed, net_iters)?;
    if dc.fit == Fit::Error || dc.decision == Decision::Error {
        let kappa = calibrate(h, &ls, x, base, level, &dc.decision, w.as_deref())?;
        return Ok((ls, kappa));
    }
    Ok((fit_smooth(h, x, y, level, &ls, dc, w.as_deref(), seed, net_iters)?, 0.0))
}

/// κ for parameters fitted by least squares: a level's offset is the
/// residuals' quantile, an alarm's cutoff the one with the least cost,
/// on the given rows (weighted by `w`).
fn calibrate(h: &Hypothesis, theta: &[f64], x: &Tensor, base: &[f64], level: &[f64], dec: &Decision, w: Option<&[f64]>) -> Result<f64, Error> {
    Ok(match *dec {
        Decision::Error => 0.0,
        Decision::Quantile { .. } => {
            let p = predict(h, theta, x, base)?;
            let r: Vec<f64> = level.iter().zip(&p).map(|(y, p)| y - p).collect();
            match w {
                Some(w) => wquantile(&r, w, dec.alpha()),
                None => quantile(&r, dec.alpha()),
            }
        }
        Decision::Alarm { act, miss, level: lv } => {
            let p = predict(h, theta, x, base)?;
            let ev: Vec<bool> = level.iter().map(|y| *y > lv).collect();
            cutoff(&p, &ev, act, miss, w)
        }
    })
}

/// κ on `rows` for fitted parameters `theta`: a level's offset, an
/// alarm's cutoff (on the score, for an alarm fitted to its decision).
/// For a hypothesis found by squared error and then used for a
/// decision, or to set κ again on later rows than the fit's when the
/// outcome's distribution drifts.
pub fn kappa_for(h: &Hypothesis, theta: &[f64], d: &Data, rows: Range<usize>, dc: &Decide) -> Result<f64, Error> {
    let (x, _, base) = h.design(d, rows.clone());
    let (level, base) = dc.frame(d, &h.target, rows, &base);
    let base = if dc.logit() { vec![0.0; base.len()] } else { base };
    calibrate(h, theta, &x, &base, &level, &dc.decision, recent(level.len(), dc.halflife).as_deref())
}

/// [`fit_xy`] on `rows` of `d`.
pub fn fit_decide(h: &Hypothesis, d: &Data, rows: Range<usize>, dc: &Decide, seed: u64, net_iters: usize) -> Result<(Vec<f64>, f64), Error> {
    let (x, y, base) = h.design(d, rows.clone());
    let (level, base) = dc.frame(d, &h.target, rows, &base);
    fit_xy(h, &x, &y, &base, &level, dc, seed, net_iters)
}

/// `ln(1 + e^z)` without overflow: `max(z, 0) + ln(1 + e^-|z|)`.
fn softplus(g: &mut Graph, z: V) -> V {
    let zero = g.scalar(0.0);
    let pos = g.max(z, zero);
    let nz = g.neg(z);
    let abs = g.max(z, nz);
    let na = g.neg(abs);
    let e = g.unary(Op::Exp, na);
    let one = g.scalar(1.0);
    let l = g.add(one, e);
    let l = g.unary(Op::Ln, l);
    g.add(pos, l)
}

/// The decision's own loss per row, smoothed, as ops on the model's
/// output `f` and the fitted quantity `y` (for an alarm, the event as 0
/// or 1): the pinball loss of `y - f` at the decision's quantile, its
/// kink `(alpha - 1) u + s softplus(u / s)`; or the event's log loss
/// with the miss weighted `(miss - act) / miss` and the false alarm
/// `act / miss`.
fn smooth_loss(g: &mut Graph, f: V, y: V, dc: &Decide) -> V {
    match dc.decision {
        Decision::Alarm { act, miss, .. } => {
            let nf = g.neg(f);
            let sp1 = softplus(g, nf);
            let sp0 = softplus(g, f);
            let w1 = g.scalar((miss - act) / miss);
            let w0 = g.scalar(act / miss);
            let a1 = g.mul(y, sp1);
            let a1 = g.mul(a1, w1);
            let one = g.scalar(1.0);
            let ne = g.sub(one, y);
            let a0 = g.mul(ne, sp0);
            let a0 = g.mul(a0, w0);
            g.add(a1, a0)
        }
        _ => {
            let u = g.sub(y, f);
            let c = g.scalar(dc.decision.alpha() - 1.0);
            let lin = g.mul(u, c);
            let inv = g.scalar(1.0 / dc.smooth);
            let z = g.mul(u, inv);
            let sp = softplus(g, z);
            let sc = g.scalar(dc.smooth);
            let sm = g.mul(sp, sc);
            g.add(lin, sm)
        }
    }
}

/// Minimize the mean smoothed decision loss plus `l2` times the squared
/// parameters by Newton-CG: a level's fit starts from least squares
/// `start`, an alarm's from zero (a net's from seeded weights).
#[allow(clippy::too_many_arguments)]
fn fit_smooth(
    h: &Hypothesis,
    x: &Tensor,
    y: &Tensor,
    level: &[f64],
    start: &[f64],
    dc: &Decide,
    w: Option<&[f64]>,
    seed: u64,
    net_iters: usize,
) -> Result<Vec<f64>, Error> {
    let k = h.params();
    let n = y.shape[0];
    let mut g = Graph::new();
    let xv = g.input("x");
    let th = g.input("theta");
    let yv = g.input("y");
    let f = g.inline(&h.model(), &BTreeMap::from([("x".to_string(), xv), ("theta".to_string(), th)]))?[0];
    let mut per = smooth_loss(&mut g, f, yv, dc);
    if w.is_some() {
        let wv = g.input("w");
        per = g.mul(per, wv);
    }
    let s = g.sum(per);
    let inv = g.scalar(1.0 / n as f64);
    let mean = g.mul(s, inv);
    let pen = penalty(&mut g, th, h);
    let e: V = g.add(mean, pen);
    let mut shapes = BTreeMap::from([
        ("x".to_string(), x.shape.clone()),
        ("y".to_string(), y.shape.clone()),
        ("theta".to_string(), vec![k]),
    ]);
    if w.is_some() {
        shapes.insert("w".to_string(), vec![n, 1]);
    }
    let m = Minimizer::new(&g, e, "theta", &shapes)?;
    let alarm = dc.logit();
    let yt = match dc.decision {
        Decision::Alarm { level: lv, .. } => Tensor { shape: vec![n, 1], data: level.iter().map(|v| f64::from(u8::from(*v > lv))).collect() },
        _ => y.clone(),
    };
    let mut env: Env = BTreeMap::from([("x".to_string(), x.clone()), ("y".to_string(), yt)]);
    if let Some(w) = w {
        env.insert("w".to_string(), Tensor { shape: vec![n, 1], data: w.to_vec() });
    }
    let net = matches!(h.form, Form::Net { .. });
    let x0 = match (alarm, net, h.prior()) {
        (true, _, Some(c)) => c,
        (true, true, None) => seeded(k, seed, 0.5 / (x.shape[1] as f64).sqrt()),
        (true, false, None) => vec![0.0; k],
        _ => start.to_vec(),
    };
    let opt = Options { tol: 1e-9, max_iter: if nonlinear(h) { net_iters } else { 50 }, budget: true, ..Options::default() };
    Ok(m.minimize(&env, Tensor::vector(x0), &opt)?.0.data)
}

/// The `a` quantile of `v` (linear between order statistics).
pub fn quantile(v: &[f64], a: f64) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let h = (s.len() - 1) as f64 * a.clamp(0.0, 1.0);
    let (lo, hi) = (h.floor() as usize, h.ceil() as usize);
    s[lo] + (h - lo as f64) * (s[hi] - s[lo])
}

/// The `a` quantile of `v` with a weight per value: the least value
/// whose share of the total weight at or below it reaches `a`.
pub fn wquantile(v: &[f64], w: &[f64], a: f64) -> f64 {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|i, j| v[*i].total_cmp(&v[*j]));
    let total: f64 = w.iter().sum();
    let mut acc = 0.0;
    for &i in &idx {
        acc += w[i];
        if acc >= a.clamp(0.0, 1.0) * total {
            return v[i];
        }
    }
    idx.last().map_or(0.0, |i| v[*i])
}

/// The cutoff with the least cost for acting when a prediction is above
/// it, given which rows had the event (each row's cost weighted by `w`):
/// below every prediction (always act), at a prediction (act on those
/// above), or at the largest (never).
fn cutoff(p: &[f64], ev: &[bool], act: f64, miss: f64, w: Option<&[f64]>) -> f64 {
    let wt = |i: usize| w.map_or(1.0, |w| w[i]);
    let mut idx: Vec<usize> = (0..p.len()).collect();
    idx.sort_by(|a, b| p[*a].total_cmp(&p[*b]));
    let mut cost = match w {
        Some(w) => act * w.iter().sum::<f64>(),
        None => act * p.len() as f64,
    };
    let lowest = idx.first().map_or(0.0, |i| p[*i]);
    let (mut best, mut kappa) = (cost, lowest - 1.0);
    for (j, &i) in idx.iter().enumerate() {
        cost += if ev[i] { (miss - act) * wt(i) } else { -act * wt(i) };
        let next_differs = j + 1 == idx.len() || p[idx[j + 1]] > p[i];
        if next_differs && cost < best {
            best = cost;
            kappa = p[i];
        }
    }
    kappa
}

/// The hypothesis's decision as one op graph: inputs `x`, `theta`,
/// `kappa`, `y` (the outcome, rows by 1) and `base` (rows by 1);
/// outputs the prediction, the action and the action's cost per row.
/// The prediction is the model's output plus `base` (an alarm fitted to
/// its decision outputs a log-odds score instead); the action is the
/// prediction (error), the prediction plus `kappa` (a level), or 1 where
/// the prediction is above `kappa` (an alarm); its cost is the squared
/// error, the level's over and under costs, or the act and miss costs.
pub fn decision_graph(h: &Hypothesis, dc: &Decide) -> Result<Graph, Error> {
    let mut g = Graph::new();
    let x = g.input("x");
    let th = g.input("theta");
    let kappa = g.input("kappa");
    let y = g.input("y");
    let base = g.input("base");
    let f = g.inline(&h.model(), &BTreeMap::from([("x".to_string(), x), ("theta".to_string(), th)]))?[0];
    let pred = if dc.logit() { f } else { g.add(f, base) };
    let (action, cost) = match dc.decision {
        Decision::Error => {
            let r = g.sub(y, pred);
            (pred, g.mul(r, r))
        }
        Decision::Quantile { over, under } => {
            let a = g.add(pred, kappa);
            let u = g.sub(y, a);
            let zero = g.scalar(0.0);
            let up = g.max(u, zero);
            let nu = g.neg(u);
            let dn = g.max(nu, zero);
            let cu = g.scalar(under);
            let co = g.scalar(over);
            let c1 = g.mul(up, cu);
            let c2 = g.mul(dn, co);
            (a, g.add(c1, c2))
        }
        Decision::Alarm { act, miss, level } => {
            let a = g.push(Op::Gt, &[pred, kappa]);
            let lv = g.scalar(level);
            let ev = g.push(Op::Gt, &[y, lv]);
            let one = g.scalar(1.0);
            let na = g.sub(one, a);
            let m = g.mul(na, ev);
            let ca = g.scalar(act);
            let cm = g.scalar(miss);
            let c1 = g.mul(a, ca);
            let c2 = g.mul(m, cm);
            (a, g.add(c1, c2))
        }
    };
    g.outputs = vec![pred, action, cost];
    Ok(g)
}

/// The decision's cost per row, by running [`decision_graph`] on design
/// rows `x` with outcomes `level` and `base`.
#[allow(clippy::too_many_arguments)]
pub fn costs_xy(h: &Hypothesis, theta: &[f64], kappa: f64, x: &Tensor, level: &[f64], base: &[f64], dc: &Decide) -> Result<Vec<f64>, Error> {
    run_decision(&decision_graph(h, dc)?, theta, kappa, x, level, base)
}

fn run_decision(g: &Graph, theta: &[f64], kappa: f64, x: &Tensor, level: &[f64], base: &[f64]) -> Result<Vec<f64>, Error> {
    let n = level.len();
    let env: Env = BTreeMap::from([
        ("x".to_string(), x.clone()),
        ("theta".to_string(), Tensor::vector(theta.to_vec())),
        ("kappa".to_string(), Tensor::scalar(kappa)),
        ("y".to_string(), Tensor { shape: vec![n, 1], data: level.to_vec() }),
        ("base".to_string(), Tensor { shape: vec![n, 1], data: base.to_vec() }),
    ]);
    Ok(eval(g, &env)?.remove(2).data)
}

/// The decision's cost per row of a fitted hypothesis over `rows`.
pub fn costs(h: &Hypothesis, theta: &[f64], kappa: f64, d: &Data, rows: Range<usize>, dc: &Decide) -> Result<Vec<f64>, Error> {
    let (x, _, base) = h.design(d, rows.clone());
    let (level, base) = dc.frame(d, &h.target, rows, &base);
    costs_xy(h, theta, kappa, &x, &level, &base, dc)
}

/// The cost per row on `rows` of the best constant action on `train`
/// (the outcome's train mean, its quantile, or always or never acting;
/// weighted toward the latest rows under `dc.halflife`): the
/// climatological reference of forecast value.
pub fn constant_costs(d: &Data, target: &str, train: Range<usize>, rows: Range<usize>, dc: &Decide) -> Vec<f64> {
    let dec = &dc.decision;
    let tr = dc.frame(d, target, train.clone(), &vec![0.0; train.len()]).0;
    let w = recent(tr.len(), dc.halflife);
    let action = match (*dec, &w) {
        (Decision::Error, None) => tr.iter().sum::<f64>() / tr.len() as f64,
        (Decision::Error, Some(w)) => tr.iter().zip(w).map(|(y, w)| y * w).sum::<f64>() / w.iter().sum::<f64>(),
        (Decision::Quantile { .. }, None) => quantile(&tr, dec.alpha()),
        (Decision::Quantile { .. }, Some(w)) => wquantile(&tr, w, dec.alpha()),
        (Decision::Alarm { act, miss, level }, _) => {
            let (hit, all) = match &w {
                Some(w) => (tr.iter().zip(w).filter(|(y, _)| **y > level).map(|(_, w)| w).sum::<f64>(), w.iter().sum::<f64>()),
                None => (tr.iter().filter(|y| **y > level).count() as f64, tr.len() as f64),
            };
            f64::from(u8::from(act < miss * (hit / all)))
        }
    };
    dc.frame(d, target, rows.clone(), &vec![0.0; rows.len()]).0.iter().map(|y| dec.cost(action, *y)).collect()
}

/// The cost per row of acting with perfect foresight: nothing for a
/// prediction or a level, the act cost on each event for an alarm.
pub fn perfect_costs(d: &Data, target: &str, rows: Range<usize>, dc: &Decide) -> Vec<f64> {
    dc.frame(d, target, rows.clone(), &vec![0.0; rows.len()])
        .0
        .iter()
        .map(|y| match dc.decision {
            Decision::Alarm { act, level, .. } if *y > level => act,
            _ => 0.0,
        })
        .collect()
}

/// Relative value (Richardson 2000): the share of the gap between a
/// reference's cost and perfect foresight's that `cost` closes (1:
/// perfect, 0: no better than the reference, below 0: worse).
pub fn value(cost: &[f64], reference: &[f64], perfect: &[f64]) -> f64 {
    let (c, r, p) = (cost.iter().sum::<f64>(), reference.iter().sum::<f64>(), perfect.iter().sum::<f64>());
    (r - c) / (r - p)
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

/// Blocked cross-validated skill of `h` over `base` on `rows`: the rows
/// cut into `folds` contiguous blocks, each predicted by both models
/// refitted on the other rows less `gap` rows either side of the block
/// (h-block cross-validation, Burman, Chow and Nolan 1994), the
/// out-of-block losses pooled. Every row is scored once, so the estimate
/// rests on all of `rows` rather than one window; a caller can use it as
/// the statistic of a search-corrected p, computed the same way on the
/// real data and on each surrogate.
pub fn cv_skill(h: &Hypothesis, base: &Hypothesis, d: &Data, rows: Range<usize>, folds: usize, gap: usize, net_iters: usize) -> Result<f64, Error> {
    cv_skill_decide(h, base, d, rows, folds, gap, net_iters, &Decide::default())
}

/// [`cv_skill`] by the decision's cost: each block's rows judged by a
/// model and κ fitted for the decision on the other rows.
#[allow(clippy::too_many_arguments)]
pub fn cv_skill_decide(
    h: &Hypothesis,
    base: &Hypothesis,
    d: &Data,
    rows: Range<usize>,
    folds: usize,
    gap: usize,
    net_iters: usize,
    dc: &Decide,
) -> Result<f64, Error> {
    let n = rows.len();
    let folds = folds.clamp(2, n.max(2));
    let pooled = |h: &Hypothesis| -> Result<Vec<f64>, Error> {
        let (x, y, b) = h.design(d, rows.clone());
        let (level, b) = dc.frame(d, &h.target, rows.clone(), &b);
        let p = x.shape[1];
        let take = |t: &Tensor, idx: &[usize], w: usize| Tensor {
            shape: vec![idx.len(), w],
            data: idx.iter().flat_map(|i| t.data[i * w..(i + 1) * w].iter().copied()).collect(),
        };
        let mut out = vec![0.0; n];
        for k in 0..folds {
            let (lo, hi) = (k * n / folds, (k + 1) * n / folds);
            let fit_rows: Vec<usize> = (0..n).filter(|i| *i + gap < lo || *i >= hi + gap).collect();
            let block: Vec<usize> = (lo..hi).collect();
            let pick = |v: &[f64], idx: &[usize]| -> Vec<f64> { idx.iter().map(|i| v[*i]).collect() };
            let (theta, kappa) =
                fit_xy(h, &take(&x, &fit_rows, p), &take(&y, &fit_rows, 1), &pick(&b, &fit_rows), &pick(&level, &fit_rows), dc, 0, net_iters)?;
            let c = costs_xy(h, &theta, kappa, &take(&x, &block, p), &pick(&level, &block), &pick(&b, &block), dc)?;
            for (i, v) in block.iter().zip(c) {
                out[*i] = v;
            }
        }
        Ok(out)
    };
    Ok(skill(&pooled(h)?, &pooled(base)?))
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
    put_with(repo, h, theta, score, series, parent, None)
}

/// What [`put_with`] stores beside a hypothesis's model (E828).
#[derive(Clone, Debug)]
pub struct Extra<'a> {
    /// The decision the hypothesis serves.
    pub decide: &'a Decide,
    /// Its fitted offset or cutoff.
    pub kappa: f64,
    /// Who wrote it: the loop and its spec, a person, or an agent.
    pub by: &'a str,
}

/// [`put`], and with `extra` the nodes that make the hypothesis judgeable
/// from the graph alone: `decision` (its [`decision_graph`]), `rule`
/// (the decision as text), `kappa`, `by` (who wrote it) and an
/// `outcome` edge to the target's series node, the outcomes it is
/// judged on, pinned by content id.
#[allow(clippy::too_many_arguments)]
pub fn put_with<S: Store>(
    repo: &mut Repo<S>,
    h: &Hypothesis,
    theta: &[f64],
    score: &str,
    series: &BTreeMap<String, Id>,
    parent: Option<Id>,
    extra: Option<&Extra>,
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
    // A hypothesis using a stored model names that model's graph (E835),
    // storing it first when it is new (a stored model put in this data's
    // units); its own model graph holds the model inline, so it runs
    // alone.
    if let Some(m) = &h.learned {
        let id = match m.id {
            Some(id) => id,
            None => m.put(repo)?.id.expect("a put model has an id"),
        };
        nodes.push(Node { label: "learned".into(), target: Target::Object(id), edges: vec![] });
    }
    if let Some(e) = extra {
        nodes.push(Node { label: "decision".into(), target: Target::Object(decision_graph(h, e.decide)?.put(repo)?), edges: vec![] });
        nodes.push(Node { label: "rule".into(), target: content(repo, e.decide.describe().as_bytes())?, edges: vec![] });
        nodes.push(Node { label: "kappa".into(), target: content(repo, &Tensor::scalar(e.kappa).encode())?, edges: vec![] });
        nodes.push(Node { label: "by".into(), target: content(repo, e.by.as_bytes())?, edges: vec![] });
    }
    let mut edges: Vec<Edge> = nodes.iter().map(|n| Edge { to: node_key(&n.label), label: n.label.clone() }).collect();
    let outcome = format!("series/{}", h.target);
    if extra.is_some() && nodes.iter().any(|n| n.label == outcome) {
        edges.push(Edge { to: node_key(&outcome), label: "outcome".into() });
    }
    nodes.push(Node { label: "hypothesis".into(), target: content(repo, h.describe().as_bytes())?, edges });
    Ok(repo.put_graph(nodes)?)
}

/// A stored hypothesis, read back from its graph's nodes.
#[derive(Clone, Debug)]
pub struct Stored {
    pub hyp: Hypothesis,
    pub decide: Decide,
    pub theta: Vec<f64>,
    pub kappa: f64,
    pub by: String,
    /// The series it reads, from the content its nodes name.
    pub data: Data,
    /// The content id of the outcomes it is judged on.
    pub outcome: Id,
    decision: Graph,
}

/// Read a hypothesis stored by [`put_with`] with its extra nodes.
pub fn get<S: Store>(repo: &Repo<S>, id: &Id) -> Result<Stored, Error> {
    let nodes = repo.graph_nodes(id)?;
    let text = |label: &str| -> Result<Vec<u8>, Error> {
        match nodes.iter().find(|n| n.label == label).map(|n| &n.target) {
            Some(Target::Content(Arg::Whole(c))) => Ok(repo.read_content(c)?),
            _ => Err(Error::Decode("a hypothesis node is missing")),
        }
    };
    let utf8 = |b: Vec<u8>| String::from_utf8(b).map_err(|_| Error::Decode("not text"));
    let hyp_text = utf8(text("hypothesis")?)?;
    let mut hyp = Hypothesis::parse(&hyp_text).ok_or(Error::Decode("hypothesis text"))?;
    hyp.learned = learned_node(repo, &nodes, &hyp_text)?;
    let decide = Decide::parse(&utf8(text("rule")?)?).ok_or(Error::Decode("decision rule"))?;
    let decision = match nodes.iter().find(|n| n.label == "decision").map(|n| &n.target) {
        Some(Target::Object(g)) => Graph::load(repo, g)?,
        _ => return Err(Error::Decode("no decision graph")),
    };
    let mut data = Data::new();
    let mut outcome = None;
    for n in &nodes {
        if let (Some(name), Target::Content(Arg::Whole(c))) = (n.label.strip_prefix("series/"), &n.target) {
            data.insert(name.to_string(), Tensor::decode(&repo.read_content(c)?)?.data);
            if name == hyp.target {
                outcome = Some(*c);
            }
        }
    }
    Ok(Stored {
        theta: Tensor::decode(&text("theta")?)?.data,
        kappa: Tensor::decode(&text("kappa")?)?.data[0],
        by: utf8(text("by")?)?,
        outcome: outcome.ok_or(Error::Decode("no outcome series"))?,
        hyp,
        decide,
        data,
        decision,
    })
}

/// The decision costs of a stored hypothesis on `rows`, from its graph
/// alone: its text and rule, parameters and κ, the series its nodes name
/// (pinned by content id when it was stored, so a later write to a
/// series, by a person or an agent, cannot change what it is judged on)
/// and its stored decision graph, run by the evaluator.
pub fn rejudge<S: Store>(repo: &Repo<S>, id: &Id, rows: Range<usize>) -> Result<Vec<f64>, Error> {
    let s = get(repo, id)?;
    let (x, _, base) = s.hyp.design(&s.data, rows.clone());
    let (level, base) = s.decide.frame(&s.data, &s.hyp.target, rows, &base);
    run_decision(&s.decision, &s.theta, s.kappa, &x, &level, &base)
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
    /// Further own lags of the target (a season, say 24 for hourly data),
    /// in the baseline and in every hypothesis, so other series are judged
    /// beyond a cycle the target already carries (E821).
    pub seasonal: Vec<usize>,
    /// Series known ahead of time (calendar columns such as a daily
    /// sine and cosine), read at lag 0 in the baseline and in every
    /// hypothesis and never screened, edited or shifted (E821).
    pub known: Vec<String>,
    /// Lagged series kept by the screen, best first.
    pub screen: usize,
    /// Each candidate is first regressed on this many of its own earlier
    /// values and screened by what is left (0: screened as is). PCMCI's
    /// momentary test conditions a lagged driver on its own past the same
    /// way, so an autocorrelated driver stops lighting up its
    /// neighbouring lags (E822).
    pub screen_past: usize,
    /// Products of two lagged series added to the screened columns
    /// (E820): none, every pair, or pairs among the columns whose square
    /// tracks the squared residual (Fan, Kong, Li and Lv 2016), which
    /// finds a factor of a pure interaction that plain correlation misses.
    pub pairs: Pairs,
    /// Products kept by the pair screen, best first.
    pub pair_keep: usize,
    /// For `Pairs::Square`, columns kept by the squared screen before
    /// their pairs are formed.
    pub pair_pre: usize,
    /// How the final champion is picked among the forms' champions (E815).
    pub choose: Choose,
    /// What happens to the final champion once the rounds are done (E823).
    pub finish: Finish,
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
    /// The decision every hypothesis serves and is judged by (E828).
    pub decide: Decide,
    /// Series the loop may add (the target's links in the graph, say);
    /// `None`: every other series (E828).
    pub only: Option<Vec<String>>,
}

/// How the final champion is picked among the forms' champions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choose {
    /// The lowest validation loss.
    Best,
    /// The fewest parameters among those whose validation loss is not
    /// worse than the best's by more than the paired standard error (the
    /// one-standard-error rule of Breiman et al. 1984), with each system's
    /// and net's columns also tried as an expression, so a net that only
    /// matches a line on the judged rows gives way to the line (KAN's and
    /// PySR's preference for the simpler of two equally good fits).
    Simplest,
}

/// The last step on the champion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// Kept as the rounds left it.
    None,
    /// Each column's lags and transform set by train loss (equal size, so
    /// the 60% of rows that fit it decide, not the 20% that judge it),
    /// then columns dropped while the train BIC falls; kept unless the
    /// validation rows find it worse by more than their paired standard
    /// error. A lag next to the true one fits the validation rows almost
    /// as well when a driver is autocorrelated, and train rows tell them
    /// apart three times more surely.
    Refine,
}

/// How products of two lagged series are screened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pairs {
    None,
    All,
    Square,
}

impl Config {
    /// The most rows back any column, screen or baseline reads, so the
    /// first usable row is `reach() + 1`.
    pub fn reach(&self) -> usize {
        (self.lags + self.screen_past).max(self.own).max(self.seasonal.iter().copied().max().unwrap_or(0))
    }
}

/// One judged candidate.
#[derive(Clone, Debug)]
pub struct Trial {
    pub round: usize,
    pub hyp: Hypothesis,
    pub theta: Vec<f64>,
    /// The decision's offset or cutoff (0 for the error decision).
    pub kappa: f64,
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
    /// The screened columns edits drew from.
    pub pool: Vec<Feature>,
    pub baseline: (Hypothesis, Vec<f64>),
    /// The baseline's κ.
    pub baseline_kappa: f64,
    pub champions: Vec<usize>,
}

impl Found {
    pub fn champion(&self) -> &Trial {
        &self.trials[*self.champions.last().unwrap()]
    }
}

/// The target's own-lag baseline.
pub fn baseline(target: &str, cfg: &Config) -> Hypothesis {
    let features =
        own_lags(cfg).map(|l| Feature::new(target, l, Fx::Id)).chain(cfg.known.iter().map(|k| Feature::new(k, 0, Fx::Id))).collect();
    Hypothesis { target: target.into(), form: Form::Expr, features, l2: cfg.l2, learned: None }
}

/// Lagged series ranked by |correlation| with the baseline's residual on
/// the train rows (the target's past taken out first, PCMCI's point that
/// raw lagged correlation is inflated by autocorrelation), each first
/// conditioned on `screen_past` of its own earlier values, then the
/// best `pair_keep` products of two lagged series under `pairs`.
pub fn screen(d: &Data, resid: &[f64], target: &str, train: Range<usize>, cfg: &Config) -> Vec<Feature> {
    let cands = candidates(d, target, cfg);
    let cols: Vec<Vec<f64>> = cands.iter().map(|f| train.clone().map(|t| d[&f.series][t - f.lag]).collect()).collect();
    let mut ranked: Vec<(f64, Feature)> = cands
        .iter()
        .zip(&cols)
        .map(|(f, xs)| {
            let c = if cfg.screen_past > 0 { corr(&own_past_resid(d, f, train.clone(), cfg.screen_past), resid) } else { corr(xs, resid) };
            (c.abs(), f.clone())
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut out: Vec<Feature> = ranked.into_iter().take(cfg.screen).map(|(_, f)| f).collect();
    out.extend(pair_screen(&cands, &cols, resid, cfg));
    out
}

/// Every other series at lags `1..=lags`: the columns a search may add.
fn candidates(d: &Data, target: &str, cfg: &Config) -> Vec<Feature> {
    d.keys()
        .filter(|s| *s != target && !cfg.known.contains(s) && cfg.only.as_ref().is_none_or(|o| o.contains(s)))
        .flat_map(|s| (1..=cfg.lags).map(move |l| Feature::new(s, l, Fx::Id)))
        .collect()
}

/// A lagged series less its least-squares fit on its own `k` earlier
/// values (and a constant), over the train rows.
fn own_past_resid(d: &Data, f: &Feature, train: Range<usize>, k: usize) -> Vec<f64> {
    let v = &d[&f.series];
    let rows: Vec<(f64, Vec<f64>)> = train
        .map(|t| (v[t - f.lag], (1..=k).map(|j| v[t - f.lag - j]).chain(std::iter::once(1.0)).collect()))
        .collect();
    let beta = least_squares(&rows);
    rows.iter().map(|(y, x)| y - x.iter().zip(&beta).map(|(a, b)| a * b).sum::<f64>()).collect()
}

/// Ordinary least squares by the normal equations (few columns), with a
/// tiny ridge so a constant column cannot make them singular.
fn least_squares(rows: &[(f64, Vec<f64>)]) -> Vec<f64> {
    let p = rows.first().map_or(0, |r| r.1.len());
    let mut a = vec![vec![0.0; p + 1]; p];
    for (y, x) in rows {
        for i in 0..p {
            for j in 0..p {
                a[i][j] += x[i] * x[j];
            }
            a[i][p] += x[i] * y;
        }
    }
    for (i, row) in a.iter_mut().enumerate() {
        row[i] += 1e-9;
    }
    // Gauss-Jordan with partial pivoting.
    for c in 0..p {
        let piv = (c..p).max_by(|i, j| a[*i][c].abs().total_cmp(&a[*j][c].abs())).unwrap();
        a.swap(c, piv);
        let lead = a[c][c];
        for v in a[c].iter_mut() {
            *v /= lead;
        }
        for r in 0..p {
            if r != c {
                let m = a[r][c];
                let pivot_row = a[c].clone();
                for (v, w) in a[r].iter_mut().zip(&pivot_row) {
                    *v -= m * w;
                }
            }
        }
    }
    a.iter().map(|row| row[p]).collect()
}

/// The best `pair_keep` products of two lagged series by |correlation|
/// of the product with the residual: over every pair, or over pairs of
/// the `pair_pre` columns whose square best tracks the squared residual.
fn pair_screen(cands: &[Feature], cols: &[Vec<f64>], resid: &[f64], cfg: &Config) -> Vec<Feature> {
    let pick: Vec<usize> = match cfg.pairs {
        Pairs::None => return vec![],
        Pairs::All => (0..cands.len()).collect(),
        Pairs::Square => {
            let r2: Vec<f64> = resid.iter().map(|v| v * v).collect();
            let mut by: Vec<(f64, usize)> = cols
                .iter()
                .enumerate()
                .map(|(i, xs)| (corr(&xs.iter().map(|v| v * v).collect::<Vec<_>>(), &r2).abs(), i))
                .collect();
            by.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            by.into_iter().take(cfg.pair_pre).map(|(_, i)| i).collect()
        }
    };
    let mut ranked: Vec<(f64, usize, usize)> = Vec::new();
    let mut prod = vec![0.0; resid.len()];
    for (a, &i) in pick.iter().enumerate() {
        for &j in &pick[a + 1..] {
            for (p, (x, y)) in prod.iter_mut().zip(cols[i].iter().zip(&cols[j])) {
                *p = x * y;
            }
            ranked.push((corr(&prod, resid).abs(), i.min(j), i.max(j)));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then((a.1, a.2).cmp(&(b.1, b.2))));
    ranked
        .into_iter()
        .take(cfg.pair_keep)
        .map(|(_, i, j)| Feature { by: Some((cands[j].series.clone(), cands[j].lag)), ..cands[i].clone() })
        .collect()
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
            // A screened product is added as found; a single column gets a
            // drawn transform.
            if f.by.is_none() {
                f.fx = cfg.transforms[r.below(cfg.transforms.len())];
            }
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
            let Form::Net { hidden, layers } = h.form else { return None };
            e.form = Form::Net { hidden: if r.unit() < 0.5 { (hidden / 2).max(1) } else { hidden * 2 }, layers };
        }
        _ => return None,
    }
    (e.features != h.features || e.form != h.form).then_some(e)
}

/// The leading columns every hypothesis of a form keeps: the target's own
/// lags, or for a system its last value's powers.
fn own_columns(h: &Hypothesis, cfg: &Config) -> usize {
    cfg.seasonal.len() + cfg.known.len() + if h.form == Form::System { cfg.own_powers.min(3) } else { cfg.own }
}

/// The target's own lags: `1..=own`, then the seasonal ones.
fn own_lags(cfg: &Config) -> impl Iterator<Item = usize> + '_ {
    (1..=cfg.own).chain(cfg.seasonal.iter().copied())
}

/// A form's starting hypothesis: the target's own columns, nothing else.
fn start(target: &str, form: Form, cfg: &Config) -> Hypothesis {
    let mut features: Vec<Feature> = if form == Form::System {
        [Fx::Id, Fx::Square, Fx::Cube][..cfg.own_powers.min(3)].iter().map(|fx| Feature::new(target, 1, *fx)).collect()
    } else {
        (1..=cfg.own).map(|l| Feature::new(target, l, Fx::Id)).collect()
    };
    features.extend(cfg.seasonal.iter().map(|l| Feature::new(target, *l, Fx::Id)));
    features.extend(cfg.known.iter().map(|k| Feature::new(k, 0, Fx::Id)));
    Hypothesis { target: target.into(), form, features, l2: cfg.l2, learned: None }
}

/// Validation costs of a fitted hypothesis under its decision.
fn judge(h: &Hypothesis, theta: &[f64], kappa: f64, d: &Data, val: Range<usize>, dc: &Decide) -> Result<Vec<f64>, Error> {
    costs(h, theta, kappa, d, val, dc)
}

/// What the screen ranks lagged series against: the baseline's residual,
/// or under [`Fit::Decision`] the decision loss's negative gradient at
/// the baseline (for a level, `alpha - [y below]`; for an alarm, the
/// cost-weighted event less its chance), the score a column must move
/// to lower the decision's cost (a score test).
fn screen_target(base_h: &Hypothesis, theta: &[f64], d: &Data, train: Range<usize>, dc: &Decide) -> Result<Vec<f64>, Error> {
    let (x, y, b) = base_h.design(d, train.clone());
    let level = dc.frame(d, &base_h.target, train, &b).0;
    if dc.fit == Fit::Error || dc.decision == Decision::Error {
        return Ok(y.data.iter().zip(predict(base_h, theta, &x, &b)?).map(|(y, p)| y - p).collect());
    }
    let f = predict(base_h, theta, &x, &vec![0.0; b.len()])?;
    Ok(match dc.decision {
        Decision::Alarm { act, miss, level: lv } => {
            let sig = |z: f64| 1.0 / (1.0 + (-z).exp());
            level
                .iter()
                .zip(&f)
                .map(|(y, f)| if *y > lv { (miss - act) / miss * sig(-f) } else { -act / miss * sig(*f) })
                .collect()
        }
        _ => {
            let a = dc.decision.alpha();
            y.data.iter().zip(&f).map(|(y, f)| if y - f < 0.0 { a - 1.0 } else { a }).collect()
        }
    })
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
    let (base_theta, base_kappa) = fit_decide(&base_h, d, train.clone(), &cfg.decide, 0, cfg.net_iters)?;
    let resid = screen_target(&base_h, &base_theta, d, train.clone(), &cfg.decide)?;
    let pool = screen(d, &resid, target, train.clone(), cfg);
    let all = candidates(d, target, cfg);
    let mut trials: Vec<Trial> = Vec::new();
    // Champion per form: (trial index, validation losses).
    let mut champs: Vec<(usize, Vec<f64>)> = Vec::new();
    let run = |h: Hypothesis, round, edit, parent, trials: &mut Vec<Trial>| -> Result<(usize, Vec<f64>), Error> {
        let (theta, kappa) = fit_decide(&h, d, train.clone(), &cfg.decide, cfg.seed ^ trials.len() as u64, cfg.net_iters)?;
        let loss = judge(&h, &theta, kappa, d, val.clone(), &cfg.decide)?;
        trials.push(Trial { round, hyp: h, theta, kappa, val_skill: 0.0, edit, kept: false, parent });
        Ok((trials.len() - 1, loss))
    };
    let base_loss = judge(&base_h, &base_theta, base_kappa, d, val.clone(), &cfg.decide)?;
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
    // The final champion: the lowest validation loss among the forms'
    // champions, or under `Choose::Simplest` the one with the fewest
    // parameters whose validation loss is not clearly worse (each
    // system's and net's columns also offered as an expression).
    let mut finals: Vec<(usize, Vec<f64>)> = champs.clone();
    if cfg.choose == Choose::Simplest {
        for (i, _) in champs.clone() {
            let h = trials[i].hyp.clone();
            if h.form == Form::Expr {
                continue;
            }
            let mut e = start(target, Form::Expr, cfg);
            e.features.extend(h.features[own_columns(&h, cfg)..].iter().cloned());
            if finals.iter().any(|(j, _)| trials[*j].hyp.form == Form::Expr && trials[*j].hyp.features == e.features) {
                continue;
            }
            finals.push(run(e, cfg.rounds + 1, "simplify", Some(i), &mut trials)?);
        }
    }
    let total = |l: &[f64]| l.iter().sum::<f64>();
    let best = (0..finals.len()).min_by(|a, b| total(&finals[*a].1).total_cmp(&total(&finals[*b].1))).unwrap();
    let pick = match cfg.choose {
        Choose::Best => best,
        Choose::Simplest => (0..finals.len())
            .filter(|k| not_worse(&finals[*k].1, &finals[best].1))
            .min_by(|a, b| {
                let (pa, pb) = (trials[finals[*a].0].hyp.params(), trials[finals[*b].0].hyp.params());
                pa.cmp(&pb).then(total(&finals[*a].1).total_cmp(&total(&finals[*b].1)))
            })
            .unwrap_or(best),
    };
    let (mut fi, mut floss) = finals[pick].clone();
    trials[fi].kept = true;
    if cfg.finish == Finish::Refine {
        let h = refine(&trials[fi].hyp, d, train.clone(), cfg)?;
        if h.features != trials[fi].hyp.features {
            let (i, loss) = run(h, cfg.rounds + 1, "refine", Some(fi), &mut trials)?;
            if not_worse(&loss, &floss) {
                trials[i].kept = true;
                (fi, floss) = (i, loss);
            }
        }
    }
    let _ = floss;
    if cfg.choose != Choose::Best || cfg.finish != Finish::None {
        history.push(fi);
    }
    for t in trials.iter_mut() {
        let loss = judge(&t.hyp, &t.theta, t.kappa, d, val.clone(), &cfg.decide)?;
        t.val_skill = skill(&loss, &base_loss);
    }
    Ok(Found { trials, pool, baseline: (base_h, base_theta), baseline_kappa: base_kappa, champions: history })
}

/// Whether `new` is no worse than `old` by more than the paired loss
/// difference's standard error.
fn not_worse(new: &[f64], old: &[f64]) -> bool {
    let n = new.len() as f64;
    let diff: Vec<f64> = new.iter().zip(old).map(|(a, b)| a - b).collect();
    let mean = diff.iter().sum::<f64>() / n;
    let sd = (diff.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    mean <= sd / n.sqrt()
}

/// The finish step (see [`Finish::Refine`]): one pass setting each free
/// column's lags and transform by train loss, then backward elimination
/// by the train BIC.
pub fn refine(h: &Hypothesis, d: &Data, train: Range<usize>, cfg: &Config) -> Result<Hypothesis, Error> {
    // The train criterion: the squared error, or under a decision fit the
    // decision's exact loss (a level's pinball loss; an alarm's
    // cost-weighted log loss, scaled to the rows' mean weight so that
    // twice it is a deviance).
    // Under a half-life (E833) every row's loss counts by its weight and
    // the BIC counts the effective rows.
    let dc = cfg.decide;
    let by_decision = dc.fit == Fit::Decision && dc.decision != Decision::Error;
    let w = recent(train.len(), dc.halflife);
    let wsum = |v: &[f64]| -> f64 {
        match &w {
            Some(w) => v.iter().zip(w).map(|(a, b)| a * b).sum(),
            None => v.iter().sum(),
        }
    };
    let sse = |h: &Hypothesis| -> Result<f64, Error> {
        let (x, y, b) = h.design(d, train.clone());
        if !by_decision {
            let theta = fit_w(h, &x, &y, w.as_deref(), cfg.seed, cfg.net_iters)?;
            return Ok(wsum(&losses(d, &h.target, train.clone(), &predict(h, &theta, &x, &b)?)));
        }
        let (level, b) = dc.frame(d, &h.target, train.clone(), &b);
        let (theta, kappa) = fit_xy(h, &x, &y, &b, &level, &dc, cfg.seed, cfg.net_iters)?;
        match dc.decision {
            Decision::Alarm { act, miss, level: lv } => {
                let f = predict(h, &theta, &x, &vec![0.0; b.len()])?;
                let sp = |z: f64| z.max(0.0) + (-z.abs()).exp().ln_1p();
                let (w1, w0) = ((miss - act) / miss, act / miss);
                let ev: Vec<f64> = level.iter().map(|y| f64::from(u8::from(*y > lv))).collect();
                let rate = wsum(&ev) / wsum(&vec![1.0; ev.len()]);
                let mean_w = rate * w1 + (1.0 - rate) * w0;
                let per: Vec<f64> = level.iter().zip(&f).map(|(y, f)| if *y > lv { w1 * sp(-f) } else { w0 * sp(*f) }).collect();
                Ok(wsum(&per) / mean_w)
            }
            _ => Ok(wsum(&costs_xy(h, &theta, kappa, &x, &level, &b, &dc)?)),
        }
    };
    let fixed = own_columns(h, cfg);
    let mut cur = h.clone();
    let mut cur_sse = sse(&cur)?;
    let try_swap = |cur: &mut Hypothesis, cur_sse: &mut f64, e: Hypothesis| -> Result<(), Error> {
        let dup = e.features.iter().enumerate().any(|(i, f)| e.features[..i].contains(f));
        if e.features != cur.features && !dup {
            let s = sse(&e)?;
            if s < *cur_sse {
                *cur = e;
                *cur_sse = s;
            }
        }
        Ok(())
    };
    for i in fixed..cur.features.len() {
        for lag in 1..=cfg.lags {
            let mut e = cur.clone();
            e.features[i].lag = lag;
            try_swap(&mut cur, &mut cur_sse, e)?;
        }
        if cur.features[i].by.is_some() {
            for lag in 1..=cfg.lags {
                let mut e = cur.clone();
                if let Some(b) = e.features[i].by.as_mut() {
                    b.1 = lag;
                }
                try_swap(&mut cur, &mut cur_sse, e)?;
            }
        }
        for fx in &cfg.transforms {
            let mut e = cur.clone();
            e.features[i].fx = *fx;
            try_swap(&mut cur, &mut cur_sse, e)?;
        }
    }
    let n = train.len() as f64;
    // Gaussian BIC on squared error; a Laplace likelihood's on a level's
    // pinball loss (twice the log of its mean); a deviance for an alarm.
    // Weighted, each counts `ne` effective rows (`n` unweighted).
    let ne = effective_rows(train.len(), w.as_deref());
    let bic = |s: f64, k: usize| match (by_decision, dc.decision) {
        (false, _) | (_, Decision::Error) => ne * (s / n).max(1e-300).ln() + k as f64 * ne.ln(),
        (true, Decision::Quantile { .. }) => 2.0 * ne * (s / n).max(1e-300).ln() + k as f64 * ne.ln(),
        (true, Decision::Alarm { .. }) => 2.0 * s * (ne / n) + k as f64 * ne.ln(),
    };
    loop {
        let here = bic(cur_sse, cur.params());
        let mut best: Option<(f64, Hypothesis, f64)> = None;
        for i in fixed..cur.features.len() {
            let mut e = cur.clone();
            e.features.remove(i);
            let s = sse(&e)?;
            let b = bic(s, e.params());
            if b < here && best.as_ref().is_none_or(|x| b < x.0) {
                best = Some((b, e, s));
            }
        }
        match best {
            Some((_, e, s)) => {
                cur = e;
                cur_sse = s;
            }
            None => return Ok(cur),
        }
    }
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
