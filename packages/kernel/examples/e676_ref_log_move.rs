//! E676: a pack store moving its refs from files to the ref log (E172).
//!
//! Makes a `PackStore` with ref files, as `db serve --live` kept them before
//! E676, holding N refs named as the step cache names them
//! (`steps/<group>/<platform>`, a directory a step), then times:
//! - the first open with the ref log, which reads every ref file, writes
//!   each as a record in the pack, syncs it and writes the marker;
//! - the next open, which reads the refs back from the snapshot;
//! - an open after a kill (no snapshot), which replays the pack's records.
//!
//! `cargo run --release --example e676_ref_log_move -- [DIR] [N ...]`
//! (DIR: where to make the stores, a fresh folder each; the system's
//! temporary folder by default.)

use std::time::Instant;

use ikam_kernel::backends::{PackOptions, PackStore};
use ikam_kernel::{Id, Store};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let base = match args.first() {
        Some(a) if a.parse::<usize>().is_err() => Some(args.remove(0)),
        _ => None,
    };
    let ns: Vec<usize> = if args.is_empty() {
        vec![100, 1_000, 10_000]
    } else {
        args.iter().map(|a| a.parse().expect("N")).collect()
    };
    let live = PackOptions {
        lazy_checkpoint: true,
        filters: true,
        ref_log: false,
        later_log: false,
    };
    let log = PackOptions {
        ref_log: true,
        ..live
    };
    println!("refs | make with ref files (ms) | first open with the log (ms) | next open (ms) | open after a kill (ms) | refs after");
    for n in ns {
        let dir = match &base {
            Some(b) => tempfile::tempdir_in(b).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let p = dir.path();
        let t = Instant::now();
        {
            let mut s = PackStore::open_with(p, live).unwrap();
            let mut refs = Vec::with_capacity(n);
            for i in 0..n {
                let body = format!("step result {i}");
                let id = Id::of_content(body.as_bytes());
                s.write(id, body.as_bytes()).unwrap();
                refs.push((format!("steps/{i:08x}/pinned"), None, id));
            }
            for chunk in refs.chunks(1_000) {
                s.set_refs(chunk).unwrap();
            }
        }
        let make = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        let s = PackStore::open_with(p, log).unwrap();
        let first = t.elapsed().as_secs_f64() * 1e3;
        assert!(s.ref_log());
        drop(s);
        let t = Instant::now();
        let s = PackStore::open_with(p, live).unwrap();
        let next = t.elapsed().as_secs_f64() * 1e3;
        drop(s);
        std::fs::remove_file(p.join("refs.snap")).unwrap();
        let t = Instant::now();
        let s = PackStore::open_with(p, live).unwrap();
        let killed = t.elapsed().as_secs_f64() * 1e3;
        let count = s.refs().unwrap().len();
        assert_eq!(count, n);
        println!("{n} | {make:.1} | {first:.1} | {next:.2} | {killed:.2} | {count}");
    }
}
