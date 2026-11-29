//! E458: stored evaluation with one trace per run. A traced run gives the
//! output ids `eval_stored` gives; an exact rerun is one lookup; a rerun
//! after an input change computes only the nodes that input reaches;
//! `check` recomputes and catches a forged trace; a trace whose values
//! are not here is not reused.

use std::collections::BTreeMap;

use ikam_compute::Error;
use ikam_compute::Tensor;
use ikam_compute::eval::{Env, eval};
use ikam_compute::grad::{grad, hvp};
use ikam_compute::incr::depends;
use ikam_compute::ir::{Graph, Op, V};
use ikam_compute::memo::{self, eval_stored};
use ikam_compute::trace::{Keep, Trace, eval_traced, latest_key, trace_key};
use ikam_kernel::{Event, Id, MemStore, Repo};

fn loaded_rod(n: usize) -> (Graph, V, BTreeMap<String, Vec<usize>>) {
    let mut g = Graph::new();
    let phi = g.input("phi");
    let load = g.input("load");
    let h = 1.0 / n as f64;
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let sh = g.concat(&[zero, prev]);
    let d = g.sub(phi, sh);
    let mut w = vec![1.0 / (2.0 * h); n];
    w[0] = 1.0 / h;
    let w = g.konst(Tensor::vector(w));
    let dd = g.mul(d, d);
    let wd = g.mul(w, dd);
    let bend = g.sum(wd);
    let s = g.unary(Op::Sin, phi);
    let ys = g.sum(s);
    let hh = g.scalar(h);
    let lh = g.mul(load, hh);
    let wp = g.mul(lh, ys);
    let e = g.sub(bend, wp);
    (g, e, BTreeMap::from([("phi".into(), vec![n]), ("load".into(), vec![])]))
}

fn env(n: usize, load: f64) -> Env {
    Env::from([
        ("phi".into(), Tensor::vector((0..n).map(|i| 0.01 * i as f64).collect())),
        ("load".into(), Tensor::scalar(load)),
    ])
}

fn content_ids(ts: &[Tensor]) -> Vec<Id> {
    ts.iter().map(|t| Id::of_content(&t.encode())).collect()
}

fn t(shape: &[usize], data: &[f64]) -> Tensor {
    Tensor::new(shape.to_vec(), data.to_vec()).unwrap()
}

/// tests/engine.rs's mixed graph (four inputs, most ops).
fn mixed() -> (Graph, V, BTreeMap<String, Vec<usize>>) {
    let mut g = Graph::new();
    let w = g.input("w");
    let x = g.input("x");
    let u = g.input("u");
    let k = g.input("k");
    let y = g.push(Op::MatMul, &[w, x]);
    let yt = g.push(Op::Transpose, &[y]);
    let ys = g.unary(Op::Sin, yt);
    let ye = g.unary(Op::Exp, ys);
    let a = g.mul(ye, yt);
    let fl = g.scalar(0.1);
    let m = g.max(yt, fl);
    let a = g.add(a, m);
    let s1 = g.sum(a);
    let c = g.cumsum(u);
    let sl = g.slice(c, 1, 3);
    let p = g.concat(&[sl, u]);
    let pp = g.mul(p, p);
    let one = g.scalar(1.0);
    let q = g.add(pp, one);
    let l = g.unary(Op::Ln, q);
    let th = g.unary(Op::Tanh, p);
    let z = g.add(l, th);
    let z = g.div(z, k);
    let s2 = g.sum(z);
    let f = g.add(s1, s2);
    let shapes = BTreeMap::from([
        ("w".into(), vec![2, 3]),
        ("x".into(), vec![3, 1]),
        ("u".into(), vec![5]),
        ("k".into(), vec![]),
    ]);
    (g, f, shapes)
}

fn mixed_env() -> Env {
    Env::from([
        ("w".into(), t(&[2, 3], &[0.3, -0.2, 0.5, 0.1, 0.4, -0.6])),
        ("x".into(), t(&[3, 1], &[1.0, 0.5, -0.25])),
        ("u".into(), t(&[5], &[0.2, -0.7, 1.1, 0.05, -0.3])),
        ("k".into(), Tensor::scalar(1.7)),
    ])
}

#[test]
fn traced_runs_reuse_what_no_changed_input_reaches() {
    let mut listed = Vec::new();
    for keep in [Keep::All, Keep::Cut] {
        listed.push(reuse_case(keep));
    }
    // A cut trace lists and stores far fewer values, and reuses as much.
    assert!(listed[1] * 2 < listed[0], "{listed:?}");
}

fn reuse_case(keep: Keep) -> usize {
    let n = 16;
    let (g, e, shapes) = loaded_rod(n);
    let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let gid = gg.put(&mut repo).unwrap();
    let db0 = repo.db_empty().unwrap();
    let ops = gg.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    // First run: everything computed, the same ids as eval and eval_stored.
    let (ids, db1, t1, s) = eval_traced(&mut repo, &db0, &gg, &gid, &env(n, 1.0), keep, false).unwrap();
    assert_eq!(ids, content_ids(&eval(&gg, &env(n, 1.0)).unwrap()));
    let (sids, _, _) = eval_stored(&mut repo, &db0, &gg, &env(n, 1.0), false).unwrap();
    assert_eq!(ids, sids);
    assert!(!s.hit && !s.based && s.computed == ops && s.reused == 0, "{s:?}");
    let listed = s.listed;
    assert_eq!(s.stored, if keep == Keep::All { ops } else { listed });
    // Exact rerun: a hit, nothing computed, the same trace.
    let (ids2, db2, t2, s) = eval_traced(&mut repo, &db1, &gg, &gid, &env(n, 1.0), keep, false).unwrap();
    assert!(s.hit && s.computed == 0 && ids2 == ids && t2 == t1 && db2 == db1, "{s:?}");
    // Another load: only the nodes that read it are computed.
    let (names, deps) = depends(&gg);
    let lb = 1u64 << names.iter().position(|m| m == "load").unwrap();
    let reach = gg.nodes.iter().zip(&deps).filter(|(n, d)| !matches!(n.op, Op::Input(_)) && *d & lb != 0).count();
    assert!(reach < ops / 2, "{reach} of {ops}");
    let (ids3, db3, t3, s) = eval_traced(&mut repo, &db2, &gg, &gid, &env(n, 2.0), keep, false).unwrap();
    assert!(s.based && s.computed == reach && s.reused == ops - reach, "{s:?}");
    assert_eq!(ids3, content_ids(&eval(&gg, &env(n, 2.0)).unwrap()));
    assert_ne!(t3, t1);
    // The latest trace is the new one; the old inputs are an exact hit again.
    assert_eq!(repo.db_get(&db3, &latest_key(&gid, keep)).unwrap().unwrap(), t3.as_bytes().to_vec());
    let (ids4, db4, t4, s) = eval_traced(&mut repo, &db3, &gg, &gid, &env(n, 1.0), keep, false).unwrap();
    assert!(s.hit && ids4 == ids && t4 == t1, "{s:?}");
    // Then a third load starts from the latest trace (load 2.0's) and is right.
    let (ids5, _, _, s) = eval_traced(&mut repo, &db4, &gg, &gid, &env(n, 3.0), keep, false).unwrap();
    assert!(s.based && s.computed == reach);
    assert_eq!(ids5, content_ids(&eval(&gg, &env(n, 3.0)).unwrap()));
    // A trace round-trips and refuses other bytes.
    let t = Trace::decode(&repo.read_content(&t3).unwrap()).unwrap();
    assert_eq!(Trace::decode(&t.encode()).unwrap(), t);
    let mut bad = t.encode();
    bad.push(0);
    assert!(Trace::decode(&bad).is_err());
    assert!(Trace::decode(&bad[..20]).is_err());
    listed
}

#[test]
fn the_hvp_graph_with_only_v_changing_runs_the_part_that_reads_v() {
    let n = 12;
    let (g, e, shapes) = loaded_rod(n);
    let hh = hvp(&g, &shapes, e, &["phi"]).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let gid = hh.put(&mut repo).unwrap();
    let mut db = repo.db_empty().unwrap();
    let (names, deps) = depends(&hh);
    let vb = 1u64 << names.iter().position(|m| m == "v:phi").unwrap();
    let reads_v = hh.nodes.iter().zip(&deps).filter(|(n, d)| !matches!(n.op, Op::Input(_)) && *d & vb != 0).count();
    for k in 0..6 {
        let mut en = env(n, 1.0);
        en.insert("v:phi".into(), Tensor::vector((0..n).map(|i| ((i * 3 + k * 7) % 11) as f64 - 5.0).collect()));
        let (ids, d2, _, s) = eval_traced(&mut repo, &db, &hh, &gid, &en, Keep::Cut, false).unwrap();
        assert_eq!(ids, content_ids(&eval(&hh, &en).unwrap()), "k {k}");
        if k > 0 {
            assert_eq!(s.computed, reads_v, "k {k}: {s:?}");
        }
        db = d2;
    }
}

#[test]
fn check_recomputes_and_catches_a_forged_trace() {
    for keep in [Keep::All, Keep::Cut] {
        let n = 8;
        let (g, e, shapes) = loaded_rod(n);
        let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
        let mut repo = Repo::new(MemStore::default());
        let gid = gg.put(&mut repo).unwrap();
        let db0 = repo.db_empty().unwrap();
        let en = env(n, 1.5);
        let (ids, db1, tid, _) = eval_traced(&mut repo, &db0, &gg, &gid, &en, keep, false).unwrap();
        let (ids_c, _, _, s) = eval_traced(&mut repo, &db1, &gg, &gid, &en, keep, true).unwrap();
        assert!(!s.hit && !s.based && ids_c == ids, "{s:?}");
        // A forged trace under the same key: one kept node names other content.
        let mut t = Trace::decode(&repo.read_content(&tid).unwrap()).unwrap();
        let wrong = repo.put_content(&Tensor::scalar(42.0).encode()).unwrap().id;
        t.nodes[0] = wrong;
        let forged = repo.put_content(&t.encode()).unwrap().id;
        let key = trace_key(&gid, keep, &t.inputs);
        let db_f = repo.db_append(&db0, &[Event::upsert(&key, forged.as_bytes(), &key)]).unwrap();
        match eval_traced(&mut repo, &db_f, &gg, &gid, &en, keep, true) {
            Err(Error::Nondeterministic { recorded, .. }) => assert_eq!(recorded, wrong),
            other => panic!("forged trace not caught: {:?}", other.map(|r| r.3)),
        }
        // Without check the forged record is trusted (as any memo record is).
        assert!(eval_traced(&mut repo, &db_f, &gg, &gid, &en, keep, false).unwrap().3.hit);
        // A trace whose kept nodes are right but whose output list is forged
        // (an exact rerun returns that list): check catches it too.
        let mut t = Trace::decode(&repo.read_content(&tid).unwrap()).unwrap();
        t.outputs[0] = wrong;
        let forged = repo.put_content(&t.encode()).unwrap().id;
        let db_o = repo.db_append(&db0, &[Event::upsert(&key, forged.as_bytes(), &key)]).unwrap();
        assert_eq!(eval_traced(&mut repo, &db_o, &gg, &gid, &en, keep, false).unwrap().0[0], wrong);
        match eval_traced(&mut repo, &db_o, &gg, &gid, &en, keep, true) {
            Err(Error::Nondeterministic { recorded, .. }) => assert_eq!(recorded, wrong),
            other => panic!("forged outputs not caught: {:?}", other.map(|r| r.3)),
        }
    }
}

#[test]
fn cut_traces_stay_right_over_random_changes_of_several_inputs() {
    let (g, f, shapes) = mixed();
    let gg = grad(&g, &shapes, f, &["w", "x", "u", "k"]).unwrap();
    let mut repo = Repo::new(MemStore::default());
    let gid = gg.put(&mut repo).unwrap();
    let mut dbs = [repo.db_empty().unwrap(), repo.db_empty().unwrap()];
    let mut en = mixed_env();
    let names = ["w", "x", "u", "k"];
    let mut seed = 7u64;
    let mut computed = [0usize; 2];
    for step in 0..40 {
        // A pseudo-random subset of the inputs moves (sometimes none).
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        for (b, name) in names.iter().enumerate() {
            if (seed >> (33 + b)) & 1 == 1 && step % 7 != 6 {
                for (i, v) in en.get_mut(*name).unwrap().data.iter_mut().enumerate() {
                    *v += 0.01 * (((seed >> (i % 16)) & 7) as f64 - 3.5);
                }
            }
        }
        let want = content_ids(&eval(&gg, &en).unwrap());
        for (m, keep) in [Keep::All, Keep::Cut].into_iter().enumerate() {
            let (ids, d2, _, s) = eval_traced(&mut repo, &dbs[m], &gg, &gid, &en, keep, false).unwrap();
            assert_eq!(ids, want, "step {step} {keep:?}");
            dbs[m] = d2;
            computed[m] += s.computed;
        }
    }
    // Both kinds reuse the same nodes.
    assert_eq!(computed[0], computed[1]);
}

#[test]
fn traces_without_their_values_are_computed_again() {
    let n = 8;
    let (g, e, shapes) = loaded_rod(n);
    let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
    let mut a = Repo::new(MemStore::default());
    let gid = gg.put(&mut a).unwrap();
    let db_a = a.db_empty().unwrap();
    let (ids, _, tid, _) = eval_traced(&mut a, &db_a, &gg, &gid, &env(n, 1.0), Keep::Cut, false).unwrap();
    // Another repo gets the trace and the two records (as a records share
    // would bring them, with the trace's bytes) but none of the values.
    let mut b = Repo::new(MemStore::default());
    assert_eq!(gg.put(&mut b).unwrap(), gid);
    let tb = b.put_content(&a.read_content(&tid).unwrap()).unwrap().id;
    let t = Trace::decode(&a.read_content(&tid).unwrap()).unwrap();
    let key = trace_key(&gid, Keep::Cut, &t.inputs);
    let latest = latest_key(&gid, Keep::Cut);
    let empty = b.db_empty().unwrap();
    let db_b = b
        .db_append(&empty, &[Event::upsert(&key, tb.as_bytes(), &key), Event::upsert(&latest, tb.as_bytes(), &latest)])
        .unwrap();
    assert!(!b.has_content(&ids[0]).unwrap());
    // The same inputs: not a hit, computed.
    let (ids_b, db_b2, _, s) = eval_traced(&mut b, &db_b, &gg, &gid, &env(n, 1.0), Keep::Cut, false).unwrap();
    assert!(!s.hit && ids_b == ids, "{s:?}");
    // Another load from a base whose values are missing: computed, not based.
    let mut c = Repo::new(MemStore::default());
    assert_eq!(gg.put(&mut c).unwrap(), gid);
    let tc = c.put_content(&a.read_content(&tid).unwrap()).unwrap().id;
    let empty = c.db_empty().unwrap();
    let db_c = c.db_append(&empty, &[Event::upsert(&latest, tc.as_bytes(), &latest)]).unwrap();
    let (ids_c, _, _, s) = eval_traced(&mut c, &db_c, &gg, &gid, &env(n, 2.0), Keep::Cut, false).unwrap();
    assert!(!s.based, "{s:?}");
    assert_eq!(ids_c, content_ids(&eval(&gg, &env(n, 2.0)).unwrap()));
    // The values are now here, in each repo.
    for id in &ids_b {
        memo::get(&b, id, &mut std::collections::HashMap::new()).unwrap();
    }
    for id in &ids_c {
        memo::get(&c, id, &mut std::collections::HashMap::new()).unwrap();
    }
    // And the next run in b is an exact hit on its own trace.
    assert!(eval_traced(&mut b, &db_b2, &gg, &gid, &env(n, 1.0), Keep::Cut, false).unwrap().3.hit);
}

#[test]
fn cheap_values_over_inputs_are_computed_again_not_kept() {
    // y = sin(s)*s + (a*c)*c: `(a*c)*c` reads an input and constants only
    // (through `a*c`), so the cut computes both again where `y` needs them
    // instead of keeping them; `sin(s)*s` is kept.
    let mut g = Graph::new();
    let s = g.input("s");
    let a = g.input("a");
    let c = g.konst(Tensor::vector(vec![1.0, 2.0, 3.0]));
    let sn = g.unary(Op::Sin, s);
    let x = g.mul(sn, s);
    let ac = g.mul(a, c);
    let fu = g.mul(ac, c);
    let y = g.add(x, fu);
    g.outputs = vec![y];
    let (_, deps) = depends(&g);
    let k = ikam_compute::trace::kept(&g, &deps, Keep::Cut);
    assert_eq!(k, [false, false, false, false, true, false, false, true]);
    let mut repo = Repo::new(MemStore::default());
    let gid = g.put(&mut repo).unwrap();
    let mut db = repo.db_empty().unwrap();
    let env = |sv: f64, av: f64| {
        Env::from([("s".into(), Tensor::vector(vec![sv, 2.0 * sv, 3.0 * sv])), ("a".into(), Tensor::scalar(av))])
    };
    for (i, (sv, av, computed, rebuilt)) in
        [(1.0, 1.0, 6, 0), (2.0, 1.0, 3, 2), (2.0, 5.0, 3, 0), (3.0, 5.0, 3, 2)].into_iter().enumerate()
    {
        let e = env(sv, av);
        let (ids, d2, _, st) = eval_traced(&mut repo, &db, &g, &gid, &e, Keep::Cut, false).unwrap();
        assert_eq!(ids, content_ids(&eval(&g, &e).unwrap()), "run {i}");
        assert_eq!((st.computed, st.rebuilt, st.listed), (computed, rebuilt, 2), "run {i}: {st:?}");
        db = d2;
    }
}
