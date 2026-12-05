//! E458: stored evaluation with one trace per run (`trace::eval_traced`)
//! against E431's per-node records (`memo::eval_stored`) and whole-graph
//! records (`memo::eval_graph_stored`), on parameter sweeps over the
//! compute crate's own graphs: a first run, an exact rerun, and reruns
//! after one input changes. Every run's output ids are checked equal
//! across the three and against `eval`.
//!
//! `cargo run --release --example e458_traced -- [reps] [mem|fs DIR] [hot]`

use std::time::Instant;

use ikam_compute::eval::eval;
use ikam_compute::ir::Op;
use ikam_compute::memo::{eval_graph_stored, eval_stored};
use ikam_compute::trace::{Keep, eval_traced};
use ikam_kernel::{Db, FsStore, Id, MemStore, Repo, Store};

#[path = "common/workloads.rs"]
mod workloads;
use workloads::{Work, median, works};

#[derive(Default, Clone)]
struct Row {
    first: f64,
    exact: f64,
    sweep: f64,
    computed: f64,
    events: f64,
    bytes: f64,
    listed: f64,
}

fn dir_bytes(p: &std::path::Path) -> u64 {
    let mut t = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let m = e.metadata().unwrap();
            t += if m.is_dir() { dir_bytes(&e.path()) } else { m.len() };
        }
    }
    t
}

fn run<S: Store>(mk: &dyn Fn() -> Repo<S>, size: &dyn Fn() -> u64, w: &Work, method: usize, hot: bool) -> Row {
    let mut repo = mk();
    repo.plain_hot_writes = hot;
    let gid = w.g.put(&mut repo).unwrap();
    let mut db: Db = repo.db_empty().unwrap();
    let want: Vec<Vec<Id>> =
        w.sweep.iter().map(|e| eval(&w.g, e).unwrap().iter().map(|t| Id::of_content(&t.encode())).collect()).collect();
    let once = |repo: &mut Repo<S>, db: &mut Db, i: usize| -> (f64, usize, usize) {
        let e = &w.sweep[i];
        let t0 = Instant::now();
        let inputs = w.g.nodes.iter().filter(|n| matches!(n.op, Op::Input(_))).count();
        let (ids, d2, computed, listed) = match method {
            0 => {
                let (ids, d2, s) = eval_stored(repo, db, &w.g, e, false).unwrap();
                (ids, d2, s.misses, w.g.nodes.len() - inputs)
            }
            1 => {
                let (ids, d2, hit) = eval_graph_stored(repo, db, &w.g, &gid, e, false).unwrap();
                (ids, d2, if hit { 0 } else { w.g.nodes.len() }, w.g.outputs.len())
            }
            m => {
                let keep = if m == 2 { Keep::All } else { Keep::Cut };
                let (ids, d2, _, s) = eval_traced(repo, db, &w.g, &gid, e, keep, false).unwrap();
                (ids, d2, s.computed, s.listed)
            }
        };
        let us = t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(ids, want[i], "{} method {method}", w.name);
        *db = d2;
        (us, computed, listed)
    };
    let (first, _, listed) = once(&mut repo, &mut db, 0);
    let (exact, _, _) = once(&mut repo, &mut db, 0);
    let h0 = repo.db_head(&db.log).unwrap();
    let b0 = size();
    let mut ts = Vec::new();
    let mut comp = 0;
    for i in 1..w.sweep.len() {
        let (us, c, _) = once(&mut repo, &mut db, i);
        ts.push(us);
        comp += c;
    }
    let h1 = repo.db_head(&db.log).unwrap();
    let k = (w.sweep.len() - 1) as f64;
    let bytes = (size() - b0) as f64 / k;
    Row {
        first,
        exact,
        sweep: median(ts),
        computed: comp as f64 / k,
        events: (h1 - h0) as f64 / k,
        bytes,
        listed: listed as f64,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let reps: usize = args.get(1).map(|s| s.parse().unwrap()).unwrap_or(3);
    let fs_dir = (args.get(2).map(|s| s.as_str()) == Some("fs")).then(|| args[3].clone());
    // `hot`: every store skips the content planner's searches
    // (`Repo::plain_hot_writes`), as the kernel's derive scratch does.
    let hot = args.iter().any(|a| a == "hot");
    let names =
        ["per node (eval_stored)", "whole graph (eval_graph_stored)", "traced, keep all", "traced, keep the cut"];
    println!(
        "## stored evaluation, {} store{}; us a run, median of {reps} (each run's sweep median); nodes computed and database events a sweep run",
        if fs_dir.is_some() { "FsStore" } else { "MemStore" },
        if hot { ", plain hot writes" } else { "" }
    );
    println!(
        "| workload (nodes) | method | first run | exact rerun | after one input changes | nodes computed | ids listed | events | store bytes | vs per node | vs whole graph |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let only = std::env::var("E458_ONLY").unwrap_or_default();
    for w in works().into_iter().filter(|w| w.name.contains(&only)) {
        let mut rows: Vec<Vec<Row>> = vec![Vec::new(); 4];
        for r in 0..reps {
            for (m, rs) in rows.iter_mut().enumerate() {
                let row = match &fs_dir {
                    None => run(&|| Repo::new(MemStore::default()), &|| 0, &w, m, hot),
                    Some(d) => {
                        let dir = format!("{d}/r{r}m{m}");
                        let _ = std::fs::remove_dir_all(&dir);
                        let row = run(
                            &|| Repo::new(FsStore::open(&dir).unwrap()),
                            &|| dir_bytes(std::path::Path::new(&dir)),
                            &w,
                            m,
                            hot,
                        );
                        let _ = std::fs::remove_dir_all(&dir);
                        row
                    }
                };
                rs.push(row);
            }
        }
        let med = |rs: &[Row], f: fn(&Row) -> f64| median(rs.iter().map(f).collect());
        let base = med(&rows[0], |r| r.sweep);
        let whole = med(&rows[1], |r| r.sweep);
        for (m, rs) in rows.iter().enumerate() {
            let sweep = med(rs, |r| r.sweep);
            println!(
                "| {} ({}) | {} | {:.0} | {:.0} | {:.0} | {:.1} | {:.0} | {:.0} | {:.0} | {:.1}x | {:.2}x |",
                w.name,
                w.g.nodes.len(),
                names[m],
                med(rs, |r| r.first),
                med(rs, |r| r.exact),
                sweep,
                med(rs, |r| r.computed),
                med(rs, |r| r.listed),
                med(rs, |r| r.events),
                med(rs, |r| r.bytes),
                base / sweep,
                whole / sweep
            );
        }
    }
}
