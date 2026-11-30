use std::cell::RefCell;

use ikam_kernel::fusion::{
    DEFAULT_ALPHA, FusionSpec, Method, STRONG_VECTORS_ALPHA, convex, dbsf, hybrid, rrf,
    weighted_rrf,
};

fn list(rows: &[(&str, f32)]) -> Vec<(String, f32)> {
    rows.iter().map(|(k, s)| (k.to_string(), *s)).collect()
}

fn keys(l: &[(String, f32)]) -> Vec<&str> {
    l.iter().map(|x| x.0.as_str()).collect()
}

#[test]
fn hybrid_is_convex_at_the_default_weight() {
    let kw = list(&[("a", 12.0), ("b", 7.0), ("c", 2.0)]);
    let vec = list(&[("c", 0.9), ("d", 0.8), ("a", 0.1)]);
    assert_eq!(hybrid(&kw, &vec), convex(&kw, &vec, DEFAULT_ALPHA));
    assert_eq!(DEFAULT_ALPHA, 0.5);
    assert_eq!(STRONG_VECTORS_ALPHA, 0.4);
}

#[test]
fn convex_normalizes_each_list_and_weights_the_keyword_list() {
    let kw = list(&[("a", 10.0), ("b", 5.0), ("c", 0.0)]);
    let vec = list(&[("c", 1.0), ("b", 0.5), ("a", 0.0)]);
    let at = |alpha| convex(&kw, &vec, alpha);
    // a: alpha * 1 + 0; b: 0.5; c: (1 - alpha) * 1.
    assert_eq!(keys(&at(0.7)), ["a", "b", "c"]);
    assert_eq!(keys(&at(0.3)), ["c", "b", "a"]);
    let s = at(0.4);
    assert!((s.iter().find(|x| x.0 == "a").unwrap().1 - 0.4).abs() < 1e-6);
    assert!((s.iter().find(|x| x.0 == "b").unwrap().1 - 0.5).abs() < 1e-6);
}

#[test]
fn convex_scores_a_missing_row_zero_and_breaks_ties_by_key() {
    let kw = list(&[("b", 3.0), ("a", 1.0)]);
    let vec = list(&[("z", 0.4)]);
    // A one-row list normalizes to 0, so z ties with a.
    assert_eq!(keys(&convex(&kw, &vec, 0.5)), ["b", "a", "z"]);
    assert!(convex(&[], &[], 0.5).is_empty());
}

#[test]
fn rrf_sums_reciprocal_ranks() {
    let out = rrf(
        &[vec!["a".into(), "b".into()], vec!["b".into(), "c".into()]],
        60.0,
    );
    assert_eq!(keys(&out), ["b", "a", "c"]);
    assert!((out[0].1 - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-7);
}

// E535.

fn score(l: &[(String, f32)], k: &str) -> f32 {
    l.iter().find(|x| x.0 == k).unwrap().1
}

#[test]
fn weighted_rrf_with_unit_weights_is_rrf_and_weights_scale_a_list() {
    let a: Vec<String> = vec!["a".into(), "b".into()];
    let b: Vec<String> = vec!["b".into(), "c".into()];
    assert_eq!(
        weighted_rrf(&[(a.clone(), 1.0), (b.clone(), 1.0)], 60.0),
        rrf(&[a.clone(), b.clone()], 60.0)
    );
    let w = weighted_rrf(&[(a, 3.0), (b, 0.5)], 10.0);
    assert!((score(&w, "a") - 3.0 / 11.0).abs() < 1e-7);
    assert!((score(&w, "b") - (3.0 / 12.0 + 0.5 / 11.0)).abs() < 1e-7);
    assert_eq!(keys(&w), ["b", "a", "c"]);
    // Weighted against b, a comes first.
    let w = weighted_rrf(
        &[
            (vec!["a".into(), "b".into()], 3.0),
            (vec!["c".into(), "b".into()], 0.1),
        ],
        10.0,
    );
    assert_eq!(keys(&w), ["a", "b", "c"]);
}

#[test]
fn dbsf_maps_each_list_by_its_mean_and_deviation() {
    // Scores 1, 2, 3: mean 2, deviation sqrt(2/3).
    let kw = list(&[("a", 3.0), ("b", 2.0), ("c", 1.0)]);
    let sd = (2.0f32 / 3.0).sqrt();
    let f = |s: f32| (s - (2.0 - 3.0 * sd)) / (6.0 * sd);
    let out = dbsf(&kw, &[], 1.0);
    for (k, s) in [("a", 3.0), ("b", 2.0), ("c", 1.0)] {
        assert!((score(&out, k) - f(s)).abs() < 1e-6, "{k}");
    }
    assert!((score(&out, "b") - 0.5).abs() < 1e-6);
    // Equal scores map to 0.5; a missing row scores 0 in that list.
    let vec = list(&[("z", 0.3), ("a", 0.3)]);
    let out = dbsf(&kw, &vec, 0.5);
    assert!((score(&out, "z") - 0.25).abs() < 1e-6);
    assert!((score(&out, "a") - (0.5 * f(3.0) + 0.25)).abs() < 1e-6);
    assert!(dbsf(&[], &[], 0.5).is_empty());
}

#[test]
fn the_default_spec_fuses_as_hybrid_and_rrf_at_half_is_plain_rrf() {
    let kw = list(&[("a", 12.0), ("b", 7.0), ("c", 2.0), ("e", 1.0)]);
    let vec = list(&[("c", 0.9), ("d", 0.8), ("a", 0.1)]);
    let spec = FusionSpec::default();
    assert_eq!(spec.method, Method::Convex);
    assert_eq!(
        (spec.alpha, spec.rrf_k, spec.depth, spec.window),
        (0.5, 60.0, 100, 0)
    );
    assert_eq!(spec.fuse(&kw, &vec), hybrid(&kw, &vec));
    let keys_of = |l: &[(String, f32)]| l.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    let r = FusionSpec {
        method: Method::Rrf,
        ..spec
    };
    assert_eq!(r.fuse(&kw, &vec), rrf(&[keys_of(&kw), keys_of(&vec)], 60.0));
    let d = FusionSpec {
        method: Method::Dbsf,
        alpha: 0.7,
        ..spec
    };
    assert_eq!(d.fuse(&kw, &vec), dbsf(&kw, &vec, 0.7));
    // Depth reads only the head of each list.
    let shallow = FusionSpec { depth: 2, ..spec };
    assert_eq!(shallow.fuse(&kw, &vec), convex(&kw[..2], &vec[..2], 0.5));
    for m in [Method::Convex, Method::Rrf, Method::Dbsf] {
        assert_eq!(Method::from_name(m.name()), Some(m));
    }
    assert_eq!(Method::from_name("weighted"), None);
}

#[test]
fn a_window_fills_missing_scores_for_its_rows_only() {
    // b is only in the keyword list, d only in the vector list.
    let kw = list(&[("a", 10.0), ("b", 8.0), ("c", 0.0)]);
    let vec = list(&[("c", 1.0), ("d", 0.9), ("a", 0.0)]);
    let spec = FusionSpec {
        window: 3,
        ..FusionSpec::default()
    };
    // No fillers, or rrf: the same as fuse.
    assert_eq!(
        spec.fuse_filled(&kw, &vec, None, None).unwrap(),
        spec.fuse(&kw, &vec)
    );
    let d = FusionSpec {
        method: Method::Dbsf,
        ..spec
    };
    assert_eq!(
        d.fuse_filled(&kw, &vec, None, None).unwrap(),
        d.fuse(&kw, &vec)
    );
    let asked: RefCell<Vec<Vec<String>>> = RefCell::new(Vec::new());
    let fill_vec = |ks: &[String]| {
        asked.borrow_mut().push(ks.to_vec());
        Ok(ks.iter().map(|k| (k == "b").then_some(0.5)).collect())
    };
    let fill_kw = |ks: &[String]| Ok(ks.iter().map(|k| (k == "d").then_some(-5.0)).collect());
    let plain = spec.fuse(&kw, &vec);
    // Fused: a 0.5, d 0.45, b 0.4, c 0.5: the top 3 are a, c, d.
    assert_eq!(keys(&plain), ["a", "c", "d", "b"]);
    let out = spec
        .fuse_filled(&kw, &vec, Some(&fill_kw), Some(&fill_vec))
        .unwrap();
    // Only d lacked a keyword score and nothing in the top 3 lacked a
    // vector score, so the vector filler was not asked; d's keyword score
    // maps below 0 (min-max over the list as read).
    assert!(asked.borrow().is_empty());
    assert!((score(&out, "d") - (0.5 * -0.5 + 0.45)).abs() < 1e-6);
    assert_eq!(keys(&out), ["a", "c", "d", "b"]);
    assert_eq!(score(&out, "b"), score(&plain, "b"));
    // A wider window takes in b, whose vector score is filled.
    let wide = FusionSpec { window: 4, ..spec };
    let out = wide.fuse_filled(&kw, &vec, None, Some(&fill_vec)).unwrap();
    assert_eq!(asked.borrow().as_slice(), [vec!["b".to_string()]]);
    assert!((score(&out, "b") - (0.4 + 0.5 * 0.5)).abs() < 1e-6);
    assert_eq!(keys(&out), ["b", "a", "c", "d"]);
    let r = FusionSpec {
        method: Method::Rrf,
        ..wide
    };
    assert_eq!(
        r.fuse_filled(&kw, &vec, Some(&fill_kw), Some(&fill_vec))
            .unwrap(),
        r.fuse(&kw, &vec)
    );
}
