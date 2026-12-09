//! Checks of hypotheses (E810): an expression's fit recovers known
//! coefficients, a system predicts the target's level from its fitted
//! change, a net fits a nonlinear link better than an expression, the
//! search finds a planted lagged driver, a stored hypothesis keeps its
//! model, parameters and the series it reads, the refine finish puts a
//! driver back at its lag, and the cross-validated skill sees a driver
//! and nothing in a column of noise. Decisions (E828): the error
//! decision is the squared error, a level fitted to its decision finds a
//! series that moves the spread and least squares does not, an alarm
//! beats acting always or never, a stored hypothesis is judged from its
//! graph alone on the outcomes it was stored with, texts parse back, a
//! search keeps to the candidates it is given, and a rise is a change.
//! Recent rows (E833): under a half-life a fit follows a link that
//! changed late in its rows, and a level's offset the latest spread.
//! Stored models (E835): a net of two layers fits what a line cannot, a
//! model stored in the graph and read back is fitted and judged as a
//! hypothesis on another dataset's few rows (better than a net fitted on
//! them alone, and a wrong model is not), a large penalty keeps a tuned
//! model where it was stored, and a hypothesis using a stored model is
//! judged again from its graph alone.

use std::collections::BTreeMap;

use std::sync::Arc;

use ikam_compute::hypo::{Choose, Decide, Decision, Extra, Finish, Fit, Learned, Pairs, self, Config, Data, Feature, Form, Fx, Hypothesis, Keep, Propose, Rng, Scale, Use};
use ikam_kernel::{MemStore, Object, Repo, Target};

fn gauss(r: &mut Rng) -> f64 {
    let (u, v) = (r.unit().max(1e-300), r.unit());
    (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
}

/// y[t] = 0.5 y[t-1] + k * f(x[t-2]) + noise, x white.
fn data(n: usize, k: f64, f: fn(f64) -> f64, seed: u64) -> Data {
    let mut r = Rng(seed);
    let x: Vec<f64> = (0..n).map(|_| gauss(&mut r)).collect();
    let mut y = vec![0.0; n];
    for t in 2..n {
        y[t] = 0.5 * y[t - 1] + k * f(x[t - 2]) + 0.1 * gauss(&mut r);
    }
    BTreeMap::from([("x".to_string(), x), ("y".to_string(), y)])
}

fn hyp(form: Form, features: Vec<Feature>) -> Hypothesis {
    Hypothesis { target: "y".into(), form, features, l2: 0.0, learned: None }
}

#[test]
fn expression_recovers_coefficients() {
    let d = data(2000, 0.8, |v| v, 1);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)]);
    let (x, y, _) = h.design(&d, 3..2000);
    let theta = hypo::fit(&h, &x, &y, 0, 50).unwrap();
    assert!((theta[0] - 0.5).abs() < 0.02, "{theta:?}");
    assert!((theta[1] - 0.8).abs() < 0.02, "{theta:?}");
    assert!(theta[2].abs() < 0.02, "{theta:?}");
}

#[test]
fn system_predicts_levels() {
    let d = data(2000, 0.8, |v| v, 2);
    let h = hyp(Form::System, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)]);
    let (x, y, base) = h.design(&d, 3..1500);
    let theta = hypo::fit(&h, &x, &y, 0, 50).unwrap();
    // The change regresses on y@1 with coefficient 0.5 - 1.
    assert!((theta[0] + 0.5).abs() < 0.03, "{theta:?}");
    let (x, _, base_t) = h.design(&d, 1500..2000);
    let pred = hypo::predict(&h, &theta, &x, &base_t).unwrap();
    let loss = hypo::losses(&d, "y", 1500..2000, &pred);
    assert!(loss.iter().sum::<f64>() / 500.0 < 0.012, "mse");
    assert_eq!(base.len(), 1497);
}

#[test]
fn net_fits_what_a_line_cannot() {
    let d = data(1500, 1.0, |v| v * v - 1.0, 3);
    let cols = vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)];
    let mut val = BTreeMap::new();
    for form in [Form::Expr, Form::Net { hidden: 8, layers: 1 }] {
        let h = hyp(form, cols.clone());
        let (x, y, _) = h.design(&d, 3..1000);
        let theta = hypo::fit(&h, &x, &y, 7, 200).unwrap();
        let (x, _, b) = h.design(&d, 1000..1500);
        let loss = hypo::losses(&d, "y", 1000..1500, &hypo::predict(&h, &theta, &x, &b).unwrap());
        val.insert(form.name(), loss.iter().sum::<f64>() / 500.0);
    }
    assert!(val["net8"] < 0.5 * val["expr"], "{val:?}");
}

fn test_config() -> Config {
    Config {
        forms: vec![Form::Expr],
        lags: 4,
        own: 1,
        own_powers: 1,
        seasonal: vec![],
        known: vec![],
        screen: 4,
        screen_past: 0,
        pairs: Pairs::None,
        pair_keep: 0,
        pair_pre: 0,
        choose: Choose::Best,
        finish: Finish::None,
        explore: 0.0,
        transforms: vec![Fx::Id],
        products: false,
        max_terms: 2,
        rounds: 4,
        per_round: 4,
        keep: Keep::Ladder,
        propose: Propose::Fixed,
        l2: 0.0,
        net_iters: 10,
        seed: 1,
        decide: Decide::default(),
        only: None,
    }
}

#[test]
fn search_finds_a_planted_driver() {
    let mut d = data(1500, 0.6, |v| v, 4);
    let mut r = Rng(9);
    d.insert("z".into(), (0..1500).map(|_| gauss(&mut r)).collect());
    let cfg = test_config();
    let found = hypo::search(&d, "y", 5..1000, 1000..1250, &cfg).unwrap();
    let ch = found.champion();
    assert!(ch.hyp.features.iter().any(|f| f.series == "x" && f.lag == 2), "{}", ch.hyp.describe());
    assert!(ch.val_skill > 0.5, "{}", ch.val_skill);
}

#[test]
fn stored_hypothesis_keeps_its_parts() {
    let d = data(300, 0.8, |v| v, 5);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Tanh)]);
    let (x, y, _) = h.design(&d, 3..300);
    let theta = hypo::fit(&h, &x, &y, 0, 50).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let mut ids = BTreeMap::new();
    for (k, v) in &d {
        ids.insert(k.clone(), repo.put_content(&ikam_compute::Tensor::vector(v.clone()).encode()).unwrap().id);
    }
    let g = hypo::put(&mut repo, &h, &theta, "val_skill: 1\n", &ids, None).unwrap();
    let nodes = repo.graph_nodes(&g).unwrap();
    let labels: Vec<&str> = nodes.iter().map(|n| n.label.as_str()).collect();
    for l in ["model", "theta", "score", "series/x", "series/y", "hypothesis"] {
        assert!(labels.contains(&l), "{labels:?}");
    }
    let node = |l: &str| nodes.iter().find(|n| n.label == l).unwrap();
    let Target::Object(m) = node("model").target else { panic!("model is not an object") };
    assert!(matches!(repo.get(&m).unwrap(), Object::Graph(_)));
    assert_eq!(node("series/x").target, Target::Content(ikam_kernel::Arg::Whole(ids["x"])));
    assert_eq!(node("hypothesis").edges.len(), 5);
}

#[test]
fn refine_moves_a_driver_to_its_lag() {
    let d = data(1500, 0.8, |v| v, 6);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 4, Fx::Tanh)]);
    let cfg = Config { lags: 6, own: 1, transforms: vec![Fx::Id, Fx::Tanh], ..test_config() };
    let r = hypo::refine(&h, &d, 10..1200, &cfg).unwrap();
    assert_eq!(r.features[1], Feature::new("x", 2, Fx::Id), "{r:?}");
}

#[test]
fn cross_validated_skill_sees_a_driver_not_noise() {
    let mut d = data(1500, 0.5, |v| v, 7);
    let mut r = Rng(70);
    d.insert("z".into(), (0..1500).map(|_| gauss(&mut r)).collect());
    let base = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id)]);
    let with = |s: &str, l| hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new(s, l, Fx::Id)]);
    let driver = hypo::cv_skill(&with("x", 2), &base, &d, 10..1500, 5, 3, 30).unwrap();
    let noise = hypo::cv_skill(&with("z", 1), &base, &d, 10..1500, 5, 3, 30).unwrap();
    assert!(driver > 0.5, "{driver}");
    assert!(noise.abs() < 0.01, "{noise}");
    assert_eq!(hypo::cv_skill(&base, &base, &d, 10..1500, 5, 3, 30).unwrap(), 0.0);
}

/// y[t] = 0.5 y[t-1] + exp(k z[t-1]) e[t]: z moves the spread, not the mean.
fn spread(n: usize, k: f64, seed: u64) -> Data {
    let mut r = Rng(seed);
    let z: Vec<f64> = (0..n).map(|_| gauss(&mut r)).collect();
    let mut y = vec![0.0; n];
    for t in 1..n {
        y[t] = 0.5 * y[t - 1] + (k * z[t - 1]).exp() * gauss(&mut r);
    }
    BTreeMap::from([("z".to_string(), z), ("y".to_string(), y)])
}

#[test]
fn error_decision_is_the_squared_error() {
    let d = data(600, 0.8, |v| v, 11);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)]);
    let dc = Decide::default();
    let (theta, kappa) = hypo::fit_decide(&h, &d, 3..400, &dc, 0, 50).unwrap();
    assert_eq!(kappa, 0.0);
    let (x, _, b) = h.design(&d, 400..600);
    let want = hypo::losses(&d, "y", 400..600, &hypo::predict(&h, &theta, &x, &b).unwrap());
    let got = hypo::costs(&h, &theta, kappa, &d, 400..600, &dc).unwrap();
    for (a, b) in got.iter().zip(&want) {
        assert!((a - b).abs() < 1e-12, "{a} {b}");
    }
}

#[test]
fn level_fitted_to_its_decision_finds_the_spread() {
    let d = spread(3000, 0.7, 12);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("z", 1, Fx::Id)]);
    let q = Decision::Quantile { over: 1.0, under: 9.0 };
    let by_error = Decide { decision: q, ..Decide::default() };
    let by_decision = Decide { fit: Fit::Decision, ..by_error };
    let (ls, _) = hypo::fit_decide(&h, &d, 2..2000, &by_error, 0, 50).unwrap();
    let (dl, _) = hypo::fit_decide(&h, &d, 2..2000, &by_decision, 0, 50).unwrap();
    // Least squares sees z's mean effect (none); the decision's loss
    // sees its 0.9 quantile rise with z.
    assert!(ls[1].abs() < 0.15, "{ls:?}");
    assert!(dl[1] > 0.5, "{dl:?}");
    let without = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id)]);
    let (w, wk) = hypo::fit_decide(&without, &d, 2..2000, &by_decision, 0, 50).unwrap();
    let cost = |h: &Hypothesis, th: &[f64], k: f64| hypo::costs(h, th, k, &d, 2000..3000, &by_decision).unwrap().iter().sum::<f64>();
    assert!(cost(&h, &dl, 0.0) < 0.95 * cost(&without, &w, wk), "{} {}", cost(&h, &dl, 0.0), cost(&without, &w, wk));
}

#[test]
fn alarm_beats_acting_always_or_never() {
    let d = data(3000, 0.8, |v| v, 13);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)]);
    let level = hypo::quantile(&d["y"][3..2000], 0.9);
    let alarm = Decision::Alarm { act: 1.0, miss: 5.0, level };
    for fit in [Fit::Error, Fit::Decision] {
        let dc = Decide { decision: alarm, fit, ..Decide::default() };
        let (theta, kappa) = hypo::fit_decide(&h, &d, 3..2000, &dc, 0, 50).unwrap();
        let c: f64 = hypo::costs(&h, &theta, kappa, &d, 2000..3000, &dc).unwrap().iter().sum();
        let clim: f64 = hypo::constant_costs(&d, "y", 3..2000, 2000..3000, &dc).iter().sum();
        let perfect: f64 = hypo::perfect_costs(&d, "y", 2000..3000, &dc).iter().sum();
        let v = hypo::value(&[c], &[clim], &[perfect]);
        assert!(v > 0.5 && v <= 1.0, "{fit:?}: value {v}");
    }
}

#[test]
fn stored_decision_is_judged_on_its_own_outcomes() {
    let mut d = data(500, 0.8, |v| v, 14);
    let h = hyp(Form::Expr, vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)]);
    let dc = Decide { decision: Decision::Quantile { over: 1.0, under: 3.0 }, fit: Fit::Decision, ..Decide::default() };
    let (theta, kappa) = hypo::fit_decide(&h, &d, 3..400, &dc, 0, 50).unwrap();
    let want = hypo::costs(&h, &theta, kappa, &d, 400..500, &dc).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let mut ids = BTreeMap::new();
    for (k, v) in &d {
        ids.insert(k.clone(), repo.put_content(&ikam_compute::Tensor::vector(v.clone()).encode()).unwrap().id);
    }
    let extra = Extra { decide: &dc, kappa, by: "agent" };
    let g = hypo::put_with(&mut repo, &h, &theta, "value: 1\n", &ids, None, Some(&extra)).unwrap();
    let s = hypo::get(&repo, &g).unwrap();
    assert_eq!(s.hyp.describe(), h.describe());
    assert_eq!(s.decide, dc);
    assert_eq!((s.theta.clone(), s.kappa, s.by.as_str()), (theta.clone(), kappa, "agent"));
    assert_eq!(s.outcome, ids["y"]);
    // A later version of the outcomes, written by anyone, is new content:
    // the stored hypothesis is still judged on the ones it named.
    for v in d.get_mut("y").unwrap().iter_mut() {
        *v += 10.0;
    }
    repo.put_content(&ikam_compute::Tensor::vector(d["y"].clone()).encode()).unwrap();
    assert_eq!(hypo::rejudge(&repo, &g, 400..500).unwrap(), want);
}

#[test]
fn texts_parse_back() {
    for t in ["x@2", "tanh(x@2)", "x@2*z@1", "square(x@1)*y@3"] {
        assert_eq!(Feature::parse(t).map(|f| f.to_string()).as_deref(), Some(t));
    }
    let h = Hypothesis { l2: 0.01, ..hyp(Form::Net { hidden: 8, layers: 1 }, vec![Feature::new("y", 1, Fx::Id), Feature::parse("x@2*z@1").unwrap()]) };
    assert_eq!(Hypothesis::parse(&h.describe()).unwrap().describe(), h.describe());
    for dc in [
        Decide::default(),
        Decide { decision: Decision::Quantile { over: 1.0, under: 9.0 }, fit: Fit::Decision, ..Decide::default() },
        Decide { decision: Decision::Alarm { act: 1.0, miss: 5.0, level: 0.25 }, rise: true, ..Decide::default() },
        Decide { decision: Decision::Quantile { over: 1.0, under: 9.0 }, halflife: 720.0, ..Decide::default() },
    ] {
        assert_eq!(Decide::parse(&dc.describe()), Some(dc));
    }
    assert!(!Decide::default().describe().contains("halflife"));
    let (by, c) = Hypothesis::claim("analyst: y: expr: y@1 + x@2", 0.0, &["cal".to_string()]).unwrap();
    assert_eq!(by, "analyst");
    assert_eq!(c.describe(), "target: y\nform: expr\nfeatures: [y@1, x@2, cal@0]\nl2: 0\n");
    assert!(Hypothesis::claim("no form here", 0.0, &[]).is_none());
}

#[test]
fn search_keeps_to_its_candidates() {
    let mut d = data(1500, 0.6, |v| v, 4);
    let mut r = Rng(9);
    d.insert("z".into(), (0..1500).map(|_| gauss(&mut r)).collect());
    let cfg = Config { only: Some(vec!["z".into()]), ..test_config() };
    let found = hypo::search(&d, "y", 5..1000, 1000..1250, &cfg).unwrap();
    for t in &found.trials {
        assert!(t.hyp.features.iter().all(|f| f.series != "x"), "{}", t.hyp.describe());
    }
}

#[test]
fn rise_is_a_change() {
    let d = data(50, 0.8, |v| v, 15);
    let dc = Decide { rise: true, ..Decide::default() };
    let (o, b) = dc.frame(&d, "y", 5..10, &[0.0; 5]);
    for (i, t) in (5..10).enumerate() {
        assert_eq!(o[i], d["y"][t] - d["y"][t - 1]);
        assert_eq!(b[i], -d["y"][t - 1]);
    }
    assert_eq!(Decide::default().frame(&d, "y", 5..10, &[0.0; 5]).0, d["y"][5..10].to_vec());
}

/// y[t] = a x[t-1] + s e[t], with a and s changing at row `at`.
fn changed(n: usize, at: usize, a: (f64, f64), s: (f64, f64), seed: u64) -> Data {
    let mut r = Rng(seed);
    let x: Vec<f64> = (0..n).map(|_| gauss(&mut r)).collect();
    let mut y = vec![0.0; n];
    for t in 1..n {
        let (a, s) = if t < at { (a.0, s.0) } else { (a.1, s.1) };
        y[t] = a * x[t - 1] + s * gauss(&mut r);
    }
    BTreeMap::from([("x".to_string(), x), ("y".to_string(), y)])
}

#[test]
fn recent_rows_weigh_more_under_a_halflife() {
    let w = hypo::recent(5, 1.0).unwrap();
    assert!((w.iter().sum::<f64>() - 5.0).abs() < 1e-12);
    assert!((w[4] / w[3] - 2.0).abs() < 1e-12, "{w:?}");
    assert!(hypo::recent(5, 0.0).is_none());
    assert_eq!(hypo::effective_rows(5, None), 5.0);
    assert!(hypo::effective_rows(5, Some(&w)) < 5.0);
    // The link triples for the last fifth of the rows: unweighted, the
    // fit sits between; with a half-life of 50 rows it follows the end.
    let d = changed(2000, 1600, (1.0, 3.0), (0.1, 0.1), 21);
    let h = hyp(Form::Expr, vec![Feature::new("x", 1, Fx::Id)]);
    let plain = Decide::default();
    let recent = Decide { halflife: 50.0, ..plain };
    let (all, _) = hypo::fit_decide(&h, &d, 1..2000, &plain, 0, 50).unwrap();
    let (late, _) = hypo::fit_decide(&h, &d, 1..2000, &recent, 0, 50).unwrap();
    assert!(all[0] > 1.2 && all[0] < 2.0, "{all:?}");
    assert!((late[0] - 3.0).abs() < 0.05, "{late:?}");
    // The noise triples for the last fifth: a level's offset (the 0.9
    // quantile of the residuals) follows the latest spread when weighted.
    let d = changed(2000, 1600, (1.0, 1.0), (1.0, 3.0), 22);
    let q = Decision::Quantile { over: 1.0, under: 9.0 };
    let by = |halflife: f64| Decide { decision: q, halflife, ..Decide::default() };
    let (_, k_all) = hypo::fit_decide(&h, &d, 1..2000, &by(0.0), 0, 50).unwrap();
    let (_, k_late) = hypo::fit_decide(&h, &d, 1..2000, &by(50.0), 0, 50).unwrap();
    assert!(k_all < 2.5, "{k_all}");
    assert!((k_late - 3.0 * 1.2816).abs() < 0.6, "{k_late}");
    // Decision-fitted, the level's intercept moves up with the spread too.
    let fitd = |halflife: f64| Decide { fit: Fit::Decision, ..by(halflife) };
    let (t_all, _) = hypo::fit_decide(&h, &d, 1..2000, &fitd(0.0), 0, 50).unwrap();
    let (t_late, _) = hypo::fit_decide(&h, &d, 1..2000, &fitd(50.0), 0, 50).unwrap();
    assert!(t_late[1] > t_all[1] + 1.0, "{t_all:?} {t_late:?}");
}

#[test]
fn deeper_net_fits_what_a_line_cannot() {
    assert_eq!(Form::parse("net8x2"), Some(Form::Net { hidden: 8, layers: 2 }));
    assert_eq!(Form::parse("net8"), Some(Form::Net { hidden: 8, layers: 1 }));
    assert_eq!(Form::parse("stored.tune"), Some(Form::Stored(Use::Tune)));
    assert_eq!(Form::Net { hidden: 8, layers: 2 }.name(), "net8x2");
    assert!(Form::parse("net8x0").is_none());
    let d = data(1500, 1.0, |v| v * v - 1.0, 3);
    let cols = vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)];
    let deep = hyp(Form::Net { hidden: 4, layers: 2 }, cols.clone());
    assert_eq!(deep.params(), 3 * 4 + (16 + 4) + 4 + 1);
    let mut val = BTreeMap::new();
    for h in [hyp(Form::Expr, cols), deep] {
        let (x, y, _) = h.design(&d, 3..1000);
        let theta = hypo::fit(&h, &x, &y, 7, 200).unwrap();
        let (x, _, b) = h.design(&d, 1000..1500);
        let loss = hypo::losses(&d, "y", 1000..1500, &hypo::predict(&h, &theta, &x, &b).unwrap());
        val.insert(h.form.name(), loss.iter().sum::<f64>() / 500.0);
    }
    assert!(val["net4x2"] < 0.5 * val["expr"], "{val:?}");
}

/// Mean squared error of `h` fitted on `fit` and run on `test`.
fn fitted_mse(h: &Hypothesis, d: &Data, fit: std::ops::Range<usize>, test: std::ops::Range<usize>) -> (Vec<f64>, f64) {
    let (x, y, _) = h.design(d, fit);
    let theta = hypo::fit(h, &x, &y, 7, 200).unwrap();
    let (x, _, b) = h.design(d, test.clone());
    let loss = hypo::losses(d, "y", test.clone(), &hypo::predict(h, &theta, &x, &b).unwrap());
    let n = loss.len() as f64;
    (theta, loss.iter().sum::<f64>() / n)
}

#[test]
fn stored_model_is_a_hypothesis_on_few_rows() {
    // A net fitted on one dataset's many rows, stored, and read back.
    let cols = vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)];
    let src = hyp(Form::Net { hidden: 8, layers: 1 }, cols.clone());
    let mut repo = Repo::new(MemStore::default());
    let mut stored = |d: &Data| {
        let (x, y, _) = src.design(d, 3..1500);
        let theta = hypo::fit(&src, &x, &y, 7, 200).unwrap();
        let id = hypo::put(&mut repo, &src, &theta, "", &BTreeMap::new(), None).unwrap();
        (id, theta)
    };
    let (right_id, right_theta) = stored(&data(1500, 1.0, |v| v * v - 1.0, 21));
    // A wrong model: the same columns, fitted where x does nothing.
    let (wrong_id, _) = stored(&data(1500, 0.0, |v| v, 23));
    let right = Arc::new(Learned::get(&repo, &right_id, "right").unwrap());
    let wrong = Arc::new(Learned::get(&repo, &wrong_id, "wrong").unwrap());
    assert_eq!((right.theta.clone(), right.hyp.describe()), (right_theta, src.describe()));
    // Another dataset of the same process, with 97 rows to fit on.
    let d = data(600, 1.0, |v| v * v - 1.0, 22);
    let (fit, test) = (3..100, 100..600);
    let use_ = |m: &Arc<Learned>, u: Use| Hypothesis { learned: Some(m.clone()), ..hyp(Form::Stored(u), cols.clone()) };
    let (theta, frozen) = fitted_mse(&use_(&right, Use::Frozen), &d, fit.clone(), test.clone());
    assert!((theta[0] - 1.0).abs() < 0.15 && theta[1].abs() < 0.15, "{theta:?}");
    let (_, head) = fitted_mse(&use_(&right, Use::Head), &d, fit.clone(), test.clone());
    let (_, tune) = fitted_mse(&Hypothesis { l2: 1e-3, ..use_(&right, Use::Tune) }, &d, fit.clone(), test.clone());
    let (_, scratch) = fitted_mse(&src, &d, fit.clone(), test.clone());
    let (_, line) = fitted_mse(&hyp(Form::Expr, cols.clone()), &d, fit.clone(), test.clone());
    let (_, bad) = fitted_mse(&use_(&wrong, Use::Frozen), &d, fit.clone(), test.clone());
    for (name, v) in [("frozen", frozen), ("head", head), ("tune", tune)] {
        assert!(v < 0.8 * scratch && v < 0.5 * line, "{name} {v} scratch {scratch} line {line}");
    }
    eprintln!("frozen {frozen:.4} head {head:.4} tune {tune:.4} scratch {scratch:.4} line {line:.4} wrong {bad:.4}");
    assert!(bad > 2.0 * frozen, "wrong {bad} frozen {frozen}");
    // A large penalty keeps a tuned model where it was stored.
    let pinned = Hypothesis { l2: 1e6, ..use_(&right, Use::Tune) };
    let (theta, _) = fitted_mse(&pinned, &d, fit.clone(), test.clone());
    let prior = pinned.prior().unwrap();
    assert!(theta.iter().zip(&prior).all(|(a, b)| (a - b).abs() < 1e-3), "tuned away from the stored model");
    // A claim names the model; stored with its decision, it is judged
    // again from its graph alone, the model read back through it.
    let models = BTreeMap::from([("right".to_string(), right.clone())]);
    let (_, c) = Hypothesis::claim_with("agent: y: stored.right.head: x@1", 0.0, &[], &models).unwrap();
    assert_eq!(c.features.iter().map(|f| f.to_string()).collect::<Vec<_>>(), ["y@1", "x@2", "x@1"]);
    assert_eq!(c.params(), 1 + 4);
    let dc = Decide { decision: Decision::Quantile { over: 1.0, under: 9.0 }, fit: Fit::Decision, ..Decide::default() };
    let (theta, kappa) = hypo::fit_decide(&c, &d, fit.clone(), &dc, 0, 50).unwrap();
    let want = hypo::costs(&c, &theta, kappa, &d, test.clone(), &dc).unwrap();
    let mut ids = BTreeMap::new();
    for (k, v) in &d {
        ids.insert(k.clone(), repo.put_content(&ikam_compute::Tensor::vector(v.clone()).encode()).unwrap().id);
    }
    let g = hypo::put_with(&mut repo, &c, &theta, "", &ids, None, Some(&Extra { decide: &dc, kappa, by: "agent" })).unwrap();
    let s = hypo::get(&repo, &g).unwrap();
    assert_eq!(s.hyp.learned.as_ref().map(|m| m.name.as_str()), Some("right"));
    assert_eq!(s.hyp.describe(), c.describe());
    assert_eq!(hypo::rejudge(&repo, &g, test).unwrap(), want);
}

#[test]
fn stored_model_carries_its_units() {
    // A net fitted on series standardized one way, kept in the series'
    // own units, then read in units standardized another way, predicts
    // the same values in the series' own units.
    let raw = data(800, 1.0, |v| v * v - 1.0, 31);
    let scale = |rows: std::ops::Range<usize>| -> Scale {
        raw.iter()
            .map(|(k, v)| {
                let n = rows.len() as f64;
                let m = v[rows.clone()].iter().sum::<f64>() / n;
                let s = (v[rows.clone()].iter().map(|x| (x - m).powi(2)).sum::<f64>() / n).sqrt();
                (k.clone(), (m, s))
            })
            .collect()
    };
    let std = |s: &Scale| -> Data { raw.iter().map(|(k, v)| (k.clone(), v.iter().map(|x| (x - s[k].0) / s[k].1).collect())).collect() };
    let (a, b) = (scale(3..800), scale(3..60));
    let (da, db) = (std(&a), std(&b));
    let cols = vec![Feature::new("y", 1, Fx::Id), Feature::new("x", 2, Fx::Id)];
    for form in [Form::Net { hidden: 4, layers: 1 }, Form::System] {
        let h = hyp(form, cols.clone());
        let (x, y, _) = h.design(&da, 3..800);
        let theta = hypo::fit(&h, &x, &y, 7, 100).unwrap();
        let own = Learned::new("m", &h, &theta, None).in_units(&a, &Scale::new()).unwrap();
        let there = Arc::new(own.in_units(&Scale::new(), &b).unwrap());
        let frozen = Hypothesis { learned: Some(there), ..hyp(Form::Stored(Use::Frozen), cols.clone()) };
        let (xa, _, ba) = h.design(&da, 100..200);
        let (xb, _, bb) = frozen.design(&db, 100..200);
        let pa = hypo::predict(&h, &theta, &xa, &ba).unwrap();
        let pb = hypo::predict(&frozen, &frozen.prior().unwrap(), &xb, &bb).unwrap();
        let (ya, yb) = (a["y"], b["y"]);
        for (p, q) in pa.iter().zip(&pb) {
            assert!((p * ya.1 + ya.0 - (q * yb.1 + yb.0)).abs() < 1e-9, "{form:?} {p} {q}");
        }
    }
}
