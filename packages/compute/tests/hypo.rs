//! Checks of hypotheses (E810): an expression's fit recovers known
//! coefficients, a system predicts the target's level from its fitted
//! change, a net fits a nonlinear link better than an expression, the
//! search finds a planted lagged driver, a stored hypothesis keeps its
//! model, parameters and the series it reads, the refine finish puts a
//! driver back at its lag, and the cross-validated skill sees a driver
//! and nothing in a column of noise.

use std::collections::BTreeMap;

use ikam_compute::hypo::{Choose, Finish, Pairs, self, Config, Data, Feature, Form, Fx, Hypothesis, Keep, Propose, Rng};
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
    Hypothesis { target: "y".into(), form, features, l2: 0.0 }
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
    for form in [Form::Expr, Form::Net { hidden: 8 }] {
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
