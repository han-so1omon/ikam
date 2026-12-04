//! Stored evaluation on kernel steps (E670): the same output ids as the
//! memo, reruns that hit, checks the kernel judges, bounds as check
//! steps, platforms and salts in the key, lineage back to the inputs,
//! records kept through gc, and the choice read from a build spec; the
//! batch (E671) and plain writes (E672) change speed, not records; a
//! whole graph's kept output list (E675) still needs its outputs here; on
//! the pack store's ref log a run's step refs wait for its next sync
//! (E677), and a kill before it costs only work done again; a per-node
//! check runs its heavy nodes apart on threads (E679) and judges the same
//! nodes as one at a time.

use std::collections::BTreeMap;

use ikam_compute::Tensor;
use ikam_compute::bounds::Verdict;
use ikam_compute::eval::{Arith, Env, eval};
use ikam_compute::grad::grad;
use ikam_compute::ir::{Graph, Op};
use ikam_compute::memo::{check_bounded, eval_graph_stored, eval_stored};
use ikam_compute::steps::{
    Records, StepOptions, check_steps_bounded, eval_graph_recorded, eval_graph_steps, eval_recorded, eval_steps,
};
use ikam_compute::Error;
use ikam_kernel::stepcache::{StepKey, StepKind};
use ikam_kernel::step::Found;
use ikam_kernel::{Arg, Id, MemStore, Repo, SharedStore, Store, func};

fn rod(n: usize) -> (Graph, Env) {
    let mut g = Graph::new();
    let phi = g.input("phi");
    let load = g.input("load");
    let zero = g.konst(Tensor::vector(vec![0.0]));
    let prev = g.slice(phi, 0, n - 1);
    let sh = g.concat(&[zero, prev]);
    let d = g.sub(phi, sh);
    let dd = g.mul(d, d);
    let bend = g.sum(dd);
    let s = g.unary(Op::Sin, phi);
    let ys = g.sum(s);
    let wp = g.mul(load, ys);
    let e = g.sub(bend, wp);
    let shapes = BTreeMap::from([("phi".into(), vec![n]), ("load".into(), vec![])]);
    let gg = grad(&g, &shapes, e, &["phi"]).unwrap();
    let env = Env::from([
        ("phi".into(), Tensor::vector((0..n).map(|i| 0.01 * i as f64).collect())),
        ("load".into(), Tensor::scalar(0.7)),
    ]);
    (gg, env)
}

fn ids_of(ts: &[Tensor]) -> Vec<Id> {
    ts.iter().map(|t| Id::of_content(&t.encode())).collect()
}

/// A sum whose order decides its bits (as tests/bounds.rs's).
fn cancelling(n: usize) -> Tensor {
    let mut s = 409u64;
    let mut unit = || {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((s >> 11) as f64) / ((1u64 << 52) as f64) - 1.0
    };
    Tensor::vector(
        (0..n)
            .map(|i| {
                let x = 10.0 * unit();
                match i % 4 {
                    0 => 1e10 * (1.0 + x * 1e-4),
                    2 => -1e10 * (1.0 + x * 1e-4),
                    _ => x,
                }
            })
            .collect(),
    )
}

#[test]
fn steps_give_the_memos_ids_and_reruns_hit() {
    let (g, env) = rod(40);
    let want = ids_of(&eval(&g, &env).unwrap());
    let ops = g.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    let mut repo = Repo::new(MemStore::default());
    let db = repo.db_empty().unwrap();
    let (memo_ids, _, ms) = eval_stored(&mut repo, &db, &g, &env, false).unwrap();
    let o = StepOptions::default();
    let (ids, s1) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    assert_eq!((&ids, &memo_ids), (&want, &want));
    // The memo writes its records after the graph, so an op repeated
    // inside it misses twice; a step is filed at once and the repeat hits.
    assert_eq!((ms.misses, s1.misses + s1.hits), (ops, ops));
    assert!(s1.misses < ops);
    let (ids2, s2) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    assert_eq!((ids2, s2.misses, s2.hits), (want.clone(), 0, ops));
    // A check reruns every op and the kernel finds the same bits.
    let (ids3, s3) = eval_steps(&mut repo, &g, &env, true, &o).unwrap();
    assert_eq!((ids3, s3.misses, s3.hits), (want.clone(), 0, ops));
    // The whole graph as one step.
    let gid = g.put(&mut repo).unwrap();
    let (gids, hit) = eval_graph_steps(&mut repo, &g, &gid, &env, false, &o).unwrap();
    assert_eq!((gids, hit), (want.clone(), false));
    let (gids, hit) = eval_graph_steps(&mut repo, &g, &gid, &env, false, &o).unwrap();
    assert_eq!((gids, hit), (want.clone(), true));
    let (gids, hit) = eval_graph_steps(&mut repo, &g, &gid, &env, true, &o).unwrap();
    assert_eq!((gids, hit), (want.clone(), true));
    let db = repo.db_empty().unwrap();
    let (mids, _, _) = eval_graph_stored(&mut repo, &db, &g, &gid, &env, false).unwrap();
    assert_eq!(mids, want);
    assert!(repo.fsck().unwrap().is_empty());
}

#[test]
fn a_kept_output_list_still_needs_its_outputs() {
    // E675: an exact whole-graph rerun finds its output list in memory,
    // and computes again when an output has gone from the store.
    let (g, env) = rod(12);
    let want = ids_of(&eval(&g, &env).unwrap());
    let shared = SharedStore::new(MemStore::default());
    let mut repo = Repo::new(shared.clone());
    let o = StepOptions::default();
    let gid = g.put(&mut repo).unwrap();
    assert_eq!(eval_graph_steps(&mut repo, &g, &gid, &env, false, &o).unwrap(), (want.clone(), false));
    assert_eq!(eval_graph_steps(&mut repo, &g, &gid, &env, false, &o).unwrap(), (want.clone(), true));
    let mut store = shared.clone();
    store.delete(&want[0]).unwrap();
    assert!(!repo.has_content(&want[0]).unwrap());
    assert_eq!(eval_graph_steps(&mut repo, &g, &gid, &env, false, &o).unwrap(), (want.clone(), true));
    assert!(repo.has_content(&want[0]).unwrap());
}

#[test]
fn a_check_refuses_a_record_with_other_bits() {
    let mut g = Graph::new();
    let x = g.input("x");
    let e = g.unary(Op::Exp, x);
    let s = g.sum(e);
    g.outputs = vec![s];
    let env = Env::from([("x".into(), Tensor::vector(vec![0.5, 1.5]))]);
    let mut repo = Repo::new(MemStore::default());
    // File a wrong value for `exp` before the first run: the function of
    // an op's step is its encoding, behind a fixed header.
    let xid = repo.put_content(&env["x"].encode()).unwrap().id;
    let fbytes = [b"ikam-compute op 1\n".as_slice(), &Op::Exp.encode()].concat();
    let fid = repo.put_content(&fbytes).unwrap().id;
    let key = StepKey::new(fid, vec![Arg::Whole(xid)], StepKind::Recorded, "pinned");
    let wrong = Tensor::vector(vec![1.0, 2.0]).encode();
    repo.step_cached(&key, None, Some(&mut || Ok(wrong.clone()))).unwrap();
    let o = StepOptions::default();
    // A plain run trusts the record; a check reruns it and refuses.
    let (ids, s) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    assert_eq!(s.hits, 1);
    assert_ne!(ids, ids_of(&eval(&g, &env).unwrap()));
    match eval_steps(&mut repo, &g, &env, true, &o) {
        Err(Error::Nondeterministic { recorded, .. }) => assert_eq!(recorded, Id::of_content(&wrong)),
        other => panic!("expected nondeterminism, got {other:?}"),
    }
}

#[test]
fn checks_apart_judge_the_nodes_one_at_a_time_would() {
    // E679: three products and a transpose, every one heavy enough to be
    // checked on a thread of its own.
    let mut g = Graph::new();
    let m = g.input("m");
    let s = g.input("s");
    let p = g.push(Op::MatMul, &[m, m]);
    let q = g.push(Op::MatMul, &[p, m]);
    let mt = g.push(Op::Transpose, &[m]);
    let r = g.push(Op::MatMul, &[q, mt]);
    let y = g.mul(r, s);
    let out = g.sum(y);
    g.outputs = vec![out];
    let n = 6;
    let data: Vec<f64> = (0..n * n).map(|i| (i * 37 % 11) as f64 / 7.0 - 0.6).collect();
    let mt_ = Tensor::new(vec![n, n], data).unwrap();
    let env = Env::from([("m".into(), mt_.clone()), ("s".into(), Tensor::scalar(0.5))]);
    let want = ids_of(&eval(&g, &env).unwrap());
    let ops = g.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    let apart = StepOptions { check_threads: 4, check_min_work: 1, ..StepOptions::default() };
    let one = StepOptions { check_threads: 1, ..apart.clone() };
    let mut repo = Repo::new(MemStore::default());
    assert_eq!(eval_steps(&mut repo, &g, &env, false, &apart).unwrap().0, want);
    for o in [&apart, &one] {
        let (ids, s) = eval_steps(&mut repo, &g, &env, true, o).unwrap();
        assert_eq!((ids, s.misses, s.hits), (want.clone(), 0, ops));
    }
    // A check with nothing recorded runs one at a time and records.
    let mut fresh = Repo::new(MemStore::default());
    let (ids, s) = eval_steps(&mut fresh, &g, &env, true, &apart).unwrap();
    assert_eq!((ids, s.misses), (want.clone(), ops));
    // A wrong value filed for the first product: a plain run trusts it and
    // files the nodes after it from it; a check, apart or not, reruns the
    // product first in order and refuses it there, not at a node it fed.
    let mut repo = Repo::new(MemStore::default());
    let mid = repo.put_content(&env["m"].encode()).unwrap().id;
    let fbytes = [b"ikam-compute op 1\n".as_slice(), &Op::MatMul.encode()].concat();
    let fid = repo.put_content(&fbytes).unwrap().id;
    let key = StepKey::new(fid, vec![Arg::Whole(mid), Arg::Whole(mid)], StepKind::Recorded, "pinned");
    let mut bad = eval(&{
        let mut h = Graph::new();
        let a = h.input("m");
        let pp = h.push(Op::MatMul, &[a, a]);
        h.outputs = vec![pp];
        h
    }, &env)
    .unwrap()
    .remove(0);
    bad.data[0] += 1.0;
    let wrong = bad.encode();
    repo.step_cached(&key, None, Some(&mut || Ok(wrong.clone()))).unwrap();
    let (ids, _) = eval_steps(&mut repo, &g, &env, false, &apart).unwrap();
    assert_ne!(ids, want);
    for o in [&apart, &one] {
        match eval_steps(&mut repo, &g, &env, true, o) {
            Err(Error::Nondeterministic { recorded, .. }) => assert_eq!(recorded, Id::of_content(&wrong)),
            other => panic!("expected nondeterminism, got {other:?}"),
        }
    }
}

#[test]
fn platform_and_salt_are_part_of_the_key() {
    let (g, env) = rod(10);
    let ops = g.nodes.iter().filter(|n| !matches!(n.op, Op::Input(_))).count();
    let mut repo = Repo::new(MemStore::default());
    let a = StepOptions::default();
    let b = StepOptions { platform: "other".into(), ..StepOptions::default() };
    let c = StepOptions { salt: "v2".into(), ..StepOptions::default() };
    let first = eval_steps(&mut repo, &g, &env, false, &a).unwrap().1.misses;
    assert!(first > 0);
    assert_eq!(eval_steps(&mut repo, &g, &env, false, &b).unwrap().1.misses, first);
    assert_eq!(eval_steps(&mut repo, &g, &env, false, &c).unwrap().1.misses, first);
    for o in [&a, &b, &c] {
        assert_eq!(eval_steps(&mut repo, &g, &env, false, o).unwrap().1.hits, ops);
    }
}

#[test]
fn bounds_are_check_steps_and_agree_with_the_memo() {
    let env = Env::from([("x".into(), cancelling(1000))]);
    for (ulp, want) in [(u64::MAX, Verdict::Within), (0, Verdict::Outside)] {
        let mut g = Graph::new();
        let xi = g.input("x");
        let s = g.sum(xi);
        let b = g.within(s, ulp, 0.0, 0.0, false);
        let e = g.unary(Op::Exp, b);
        let b2 = g.within(e, 0, f64::INFINITY, 0.0, false);
        g.outputs = vec![b2];
        let mut repo = Repo::new(MemStore::default());
        let db = repo.db_empty().unwrap();
        let (_, db, _) = eval_stored(&mut repo, &db, &g, &env, false).unwrap();
        let memo = check_bounded(&repo, &db, &g, &env, Arith::Host).unwrap();
        let o = StepOptions::default();
        let (ids, _) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
        // The bound's step names a within-f64 check step.
        let runs = repo.step_records(&ids[0]).unwrap();
        let check = runs[0].1.check.as_ref().expect("a check step");
        assert_eq!(check.func, func::within_f64());
        let spec = String::from_utf8(repo.read_content(&check.args[0].id()).unwrap()).unwrap();
        assert_eq!(spec, "skip=6 ulp=0 abs=inf rel=0e0");
        let r = check_steps_bounded(&mut repo, &g, &env, Arith::Host, &o).unwrap();
        assert_eq!(r.report, memo);
        assert_eq!(r.report.bounds[0].verdict, want);
        // The kernel's verdict on the moved sum agrees with compute's.
        let (node, rerun) = &r.reruns[0];
        assert_eq!(*node, 2);
        assert_eq!(rerun.within, Some(want == Verdict::Within));
        let text = String::from_utf8(repo.read_content(&rerun.verdict.unwrap()).unwrap()).unwrap();
        assert!(text.starts_with(if want == Verdict::Within { "within" } else { "outside" }), "{text}");
        // Pinned, nothing moved: no rerun, nothing judged against.
        let r = check_steps_bounded(&mut repo, &g, &env, Arith::Pinned, &o).unwrap();
        assert!(r.report.same() && r.reruns.is_empty());
    }
    // Without a bound, a moved value is refused as by the memo.
    let mut g = Graph::new();
    let xi = g.input("x");
    let s = g.sum(xi);
    g.outputs = vec![s];
    let mut repo = Repo::new(MemStore::default());
    let o = StepOptions::default();
    assert!(matches!(check_steps_bounded(&mut repo, &g, &env, Arith::Pinned, &o), Err(Error::NotRecorded(_))));
    eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    assert!(matches!(
        check_steps_bounded(&mut repo, &g, &env, Arith::Host, &o),
        Err(Error::Nondeterministic { .. })
    ));
}

#[test]
fn lineage_walks_back_to_the_inputs_and_gc_keeps_the_records() {
    let (g, env) = rod(8);
    let mut repo = Repo::new(MemStore::default());
    let o = StepOptions::default();
    let (ids, _) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    let lin = repo.lineage(&ids[0]).unwrap();
    assert!(lin.missing.is_empty());
    assert!(lin.recorded().count() > 5);
    let inputs = [Id::of_content(&env["phi"].encode()), Id::of_content(&env["load"].encode())];
    let leaves: Vec<Id> = lin.nodes.iter().filter(|(_, f)| f.is_empty()).map(|(id, _)| *id).collect();
    assert!(inputs.iter().all(|i| leaves.contains(i)), "inputs are leaves of the walk");
    assert!(lin.recorded().all(|(_, f)| matches!(f, Found::Recorded { .. })));
    // No commit names anything, yet the step refs keep every record.
    repo.gc().unwrap();
    assert!(repo.fsck().unwrap().is_empty());
    let (again, s) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
    assert_eq!((again, s.misses), (ids, 0));
}

#[test]
fn records_come_from_a_build_spec() {
    let head = "apiVersion: ikam/v1\nkind: Build\n";
    // Steps are the default (E671); the memo is a choice.
    assert_eq!(Records::from_spec(&format!("{head}spec: {{}}\n")).unwrap(), Records::default());
    assert_eq!(Records::default(), Records::Steps(StepOptions::default()));
    assert_eq!(Records::from_spec(&format!("{head}spec:\n  compute.records: memo\n")).unwrap(), Records::Memo);
    let steps = Records::from_spec(&format!(
        "{head}spec:\n  compute:\n    records: steps\n    steps:\n      platform: m3-pro\n      salt: \"2\"\n"
    ))
    .unwrap();
    assert_eq!(steps, Records::Steps(StepOptions { platform: "m3-pro".into(), salt: "2".into(), ..StepOptions::default() }));
    let (o, d) = (StepOptions::default(), StepOptions::default());
    assert!(o.batch && o.plain_writes);
    assert_eq!(
        Records::from_spec(&format!("{head}spec:\n  compute.steps.batch: false\n  compute.steps.plain_writes: false\n"))
            .unwrap(),
        Records::Steps(StepOptions { batch: false, plain_writes: false, ..d })
    );
    assert_eq!(
        Records::from_spec(&format!("{head}spec:\n  compute.records: steps\n")).unwrap(),
        Records::Steps(StepOptions::default())
    );
    assert_eq!(
        Records::from_spec(&format!(
            "{head}spec:\n  compute.steps.check_threads: 1\n  compute.steps.check_min_work: 4096\n"
        ))
        .unwrap(),
        Records::Steps(StepOptions { check_threads: 1, check_min_work: 4096, ..StepOptions::default() })
    );
    assert!(Records::from_spec(&format!("{head}spec:\n  compute.records: wal\n")).is_err());
    assert!(Records::from_spec(&format!("{head}spec:\n  compute.memo: 1\n")).is_err());
    // Either choice evaluates to the same ids through one call.
    let (g, env) = rod(6);
    let want = ids_of(&eval(&g, &env).unwrap());
    for records in [Records::Memo, steps] {
        let mut repo = Repo::new(MemStore::default());
        let db = repo.db_empty().unwrap();
        let (ids, db2, s) = eval_recorded(&mut repo, &db, &g, &env, false, &records).unwrap();
        assert_eq!(ids, want);
        assert!(s.misses > 0);
        // Steps keep no database.
        assert_eq!(db2 == db, records != Records::Memo);
        let gid = g.put(&mut repo).unwrap();
        let (gids, _, hit) = eval_graph_recorded(&mut repo, &db, &g, &gid, &env, false, &records).unwrap();
        assert_eq!((gids, hit), (want.clone(), false));
        assert!(repo.store().refs().unwrap().iter().any(|(n, _)| n.starts_with("steps/")) == (records != Records::Memo));
    }
}

#[test]
fn batch_and_plain_writes_change_speed_not_records() {
    use ikam_kernel::backends::{PackOptions, PackStore};
    use ikam_kernel::FsStore;
    let (g, env) = rod(12);
    let want = ids_of(&eval(&g, &env).unwrap());
    let mut refs_of = Vec::new();
    for batch in [false, true] {
        for plain_writes in [false, true] {
            let o = StepOptions { batch, plain_writes, ..StepOptions::default() };
            let mut repo = Repo::new(MemStore::default());
            let (ids, s) = eval_steps(&mut repo, &g, &env, false, &o).unwrap();
            assert_eq!(ids, want);
            assert!(s.misses > 0);
            assert!(!repo.plain_hot_writes, "the repo's writes are put back");
            let (_, s) = eval_steps(&mut repo, &g, &env, true, &o).unwrap();
            assert_eq!(s.misses, 0);
            let mut refs = repo.store().refs().unwrap();
            refs.sort();
            refs_of.push(refs);
            assert!(repo.fsck().unwrap().is_empty());
        }
    }
    assert!(refs_of.windows(2).all(|w| w[0] == w[1]), "the same steps every way");
    // A failed run puts the writes back too.
    let mut repo = Repo::new(MemStore::default());
    let mut bad = env.clone();
    bad.remove("load");
    assert!(eval_steps(&mut repo, &g, &bad, false, &StepOptions::default()).is_err());
    assert!(!repo.plain_hot_writes);
    // On disk the batch's refs are there for the next process.
    fn reopened<S: Store>(open: impl Fn() -> Repo<S>, g: &Graph, env: &Env, want: &[Id]) {
        let o = StepOptions::default();
        assert_eq!(eval_steps(&mut open(), g, env, false, &o).unwrap().0, want);
        let mut repo = open();
        let (ids, s) = eval_steps(&mut repo, g, env, false, &o).unwrap();
        assert_eq!((ids.as_slice(), s.misses), (want, 0));
        assert!(repo.fsck().unwrap().is_empty());
    }
    let dir = tempfile::tempdir().unwrap();
    reopened(|| Repo::new(FsStore::open(dir.path()).unwrap()), &g, &env, &want);
    let dir = tempfile::tempdir().unwrap();
    let live = PackOptions { lazy_checkpoint: true, filters: true, ref_log: false, later_log: false };
    reopened(|| Repo::new(PackStore::open_with(dir.path(), live).unwrap()), &g, &env, &want);
    let dir = tempfile::tempdir().unwrap();
    let log = PackOptions { ref_log: true, ..live };
    reopened(|| Repo::new(PackStore::open_with(dir.path(), log).unwrap()), &g, &env, &want);
    let dir = tempfile::tempdir().unwrap();
    let later = PackOptions { later_log: true, ..live };
    reopened(|| Repo::new(PackStore::open_with(dir.path(), later).unwrap()), &g, &env, &want);
}

/// A copy of a store's folder as a kill would leave it now: what its
/// handle wrote out, not what it holds in memory.
fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

#[test]
fn later_syncs_cost_a_kill_only_work_done_again() {
    use ikam_kernel::backends::{PackOptions, PackStore};
    let (g, env) = rod(12);
    let want = ids_of(&eval(&g, &env).unwrap());
    // The ref log (E677), and ref files with the later log (E678).
    let log = PackOptions { lazy_checkpoint: true, filters: true, ref_log: true, later_log: false };
    let later = PackOptions { ref_log: false, later_log: true, ..log };
    for log in [log, later] {
        let steps = |r: &Repo<PackStore>| r.store().refs().unwrap().iter().filter(|(n, _)| n.starts_with("steps/")).count();
        let fresh = || -> (tempfile::TempDir, Repo<PackStore>) {
            let dir = tempfile::tempdir().unwrap();
            let repo = Repo::new(PackStore::open_with(dir.path(), log).unwrap());
            (dir, repo)
        };
        // A kill right after a run: the store syncs nothing for it, so its
        // step refs are gone, the store is whole, and a rerun computes again.
        for per_node in [true, false] {
            let (dir, mut repo) = fresh();
            let gid = g.put(&mut repo).unwrap();
            let run = |repo: &mut Repo<PackStore>, o: &StepOptions| -> (Vec<Id>, bool) {
                if per_node {
                    let (ids, s) = eval_steps(repo, &g, &env, false, o).unwrap();
                    (ids, s.misses > 0)
                } else {
                    let (ids, hit) = eval_graph_steps(repo, &g, &gid, &env, false, o).unwrap();
                    (ids, !hit)
                }
            };
            repo.sync().unwrap();
            assert_eq!(run(&mut repo, &StepOptions::default()), (want.clone(), true));
            assert!(!repo.step_sync_later, "the repo's setting is put back");
            let n = steps(&repo);
            assert!(n > 0);
            let killed = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), killed.path());
            {
                let mut k = Repo::new(PackStore::open_with(killed.path(), log).unwrap());
                assert_eq!(steps(&k), 0, "the run's step refs wait for the next sync");
                assert!(k.fsck().unwrap().is_empty());
                assert_eq!(run(&mut k, &StepOptions::default()), (want.clone(), true), "computed again");
            }
            // After the store's next sync they are there for the next process.
            repo.sync().unwrap();
            let killed = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), killed.path());
            let mut k = Repo::new(PackStore::open_with(killed.path(), log).unwrap());
            assert_eq!(steps(&k), n);
            assert_eq!(run(&mut k, &StepOptions::default()), (want.clone(), false));
            assert!(k.fsck().unwrap().is_empty());
            // Off, a run makes its step refs durable itself.
            let (dir, mut repo) = fresh();
            g.put(&mut repo).unwrap();
            let off = StepOptions { sync_later: false, ..StepOptions::default() };
            assert_eq!(run(&mut repo, &off), (want.clone(), true));
            let killed = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), killed.path());
            let k = Repo::new(PackStore::open_with(killed.path(), log).unwrap());
            assert_eq!(steps(&k), steps(&repo));
        }
    }
}
