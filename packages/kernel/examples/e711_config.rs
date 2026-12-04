//! E711: reading settings from config nodes of a graph, against reading
//! the same settings from a file as the `--spec FILE` readers do.
//!
//! ```text
//! cargo run --release --example e711_config [NODES]
//! ```
//!
//! A store on disk (in the temp folder) holds one graph of NODES document
//! nodes (200,000 by default) and E501's six OfficeQA search specs as
//! `config/search/<name>` nodes. Measured: a read of one object (find the
//! node at the graph's root, check and lock it) on a store just opened and
//! on one already read, after an edit elsewhere in the graph, and the same
//! settings read from their file and locked; the lock ids of both; what a
//! config change costs as a graph (chunks written, chunks a diff reads);
//! a merge of two branches that change different objects; and what a
//! reader pays at start now that config is read by default: the shipped
//! layer built in memory and its default object read, with no config
//! branch (the store is not opened) and through an overlay on the store.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use ikam_kernel::config::{self, Kind};
use ikam_kernel::spec::{self, Key, Local, Origin, RefKind, SpecKind, Ty};
use ikam_kernel::{FsStore, MemStore, Node, Overlay, Repo, Store, Target};

// The search keys E501's specs set, as the server registers them (the
// binary's `searchspec::SEARCH_KEYS`; only the ones these specs use).
const KEYS: &[Key] = &[
    Key {
        name: "search.bm25.k1",
        ty: Ty::Float,
        default: "0.9",
        doc: "",
        since: "E501",
    },
    Key {
        name: "search.bm25.b",
        ty: Ty::Float,
        default: "0.4",
        doc: "",
        since: "E501",
    },
    Key {
        name: "search.terms.split",
        ty: Ty::List(&Ty::Word(&["letter-digit"])),
        default: "[]",
        doc: "",
        since: "E501",
    },
    Key {
        name: "search.query.drop",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "",
        since: "E501",
    },
    Key {
        name: "search.query.max_df",
        ty: Ty::Float,
        default: "1",
        doc: "",
        since: "E501",
    },
    Key {
        name: "search.rows.context",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "",
        since: "E501",
    },
];

const SEARCH: Kind = Kind {
    name: "search",
    spec: SpecKind::Build,
    keys: KEYS,
};

const KINDS: &[Kind] = &[SEARCH, config::TEMPLATE];

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .map_or(200_000, |s| s.parse().unwrap());
    let base = std::env::temp_dir().join(format!("ikam-e711-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let specs = base.join("specs");
    std::fs::create_dir_all(&specs).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("experiments/officeqa/specs");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), specs.join(e.file_name())).unwrap();
    }
    // A stand-in for the per-document context table built from the corpus.
    std::fs::write(specs.join("doc-context.tsv"), "t/c\tbulletin\n").unwrap();
    let names = ["all", "common", "context", "drop", "lucene", "split"];
    let store_dir = base.join("store");
    let sd = store_dir.to_str().unwrap().to_string();

    // The graph: NODES documents, then the config objects put into it.
    let mut r = Repo::new(FsStore::open(&sd).unwrap());
    let t = Instant::now();
    let docs: Vec<Node> = (0..n)
        .map(|i| Node {
            label: format!("doc/{i:07}"),
            target: Target::Inline(format!("page {i} of the corpus").into_bytes()),
            edges: vec![],
        })
        .collect();
    let mut g = r.put_graph(docs).unwrap();
    println!("graph: {n} document nodes in {:.0} ms", ms(t));
    let objects_before = r.store().ids().unwrap().len();
    for name in names {
        g = config::import(
            &mut r,
            &[g],
            &SEARCH,
            name,
            &specs.join(format!("{name}.yaml")),
        )
        .unwrap();
    }
    let objects_after = r.store().ids().unwrap().len();
    config::commit(&mut r, config::BRANCH, g, KINDS, "E501 specs").unwrap();
    println!(
        "six objects put: {} new objects (chunks and the context table)",
        objects_after - objects_before
    );
    drop(r);

    // Lock ids: from the file (as `--search-spec` locks it) and the node.
    let mut same = 0;
    for name in names {
        let path = specs.join(format!("{name}.yaml"));
        let text = std::fs::read_to_string(&path).unwrap();
        let mut scratch = Repo::new(ikam_kernel::MemStore::default());
        let file = spec::lock(
            &mut scratch,
            &text,
            Origin::Disk(specs.clone()),
            KEYS,
            &mut Local,
        )
        .unwrap();
        let mut r = Repo::new(FsStore::open(&sd).unwrap());
        let head = config::head(&r, config::BRANCH).unwrap().unwrap();
        let node = config::get(&mut r, &[head], &SEARCH, name)
            .unwrap()
            .unwrap()
            .lock
            .unwrap();
        same += usize::from(file.id == node.id);
    }
    println!("lock ids equal, file and node: {same} of {}", names.len());

    // Reads. Cold: a store just opened, head resolved, one object read.
    let rounds = 21;
    let (mut cold, mut open) = (Vec::new(), Vec::new());
    let (mut cold_head, mut cold_find, mut cold_doc) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..rounds {
        let name = names[i % names.len()];
        let t = Instant::now();
        let mut r = Repo::new(FsStore::open(&sd).unwrap());
        open.push(ms(t));
        let t = Instant::now();
        let head = config::head(&r, config::BRANCH).unwrap().unwrap();
        cold_head.push(ms(t));
        let label = config::label("search", name).unwrap();
        let t2 = Instant::now();
        if i % 2 == 0 {
            r.graph_node(&head, &label).unwrap();
            cold_find.push(ms(t2));
        } else {
            // Any first read of a graph pays the same: the store's shared
            // dictionary is loaded on first use.
            r.graph_node(&head, &format!("doc/{:07}", i * 7)).unwrap();
            cold_doc.push(ms(t2));
        }
        let got = config::get(&mut r, &[head], &SEARCH, name).unwrap();
        assert!(got.is_some());
        cold.push(ms(t));
    }
    let mut r = Repo::new(FsStore::open(&sd).unwrap());
    let head = config::head(&r, config::BRANCH).unwrap().unwrap();
    let mut warm = Vec::new();
    for i in 0..rounds * 10 {
        let t = Instant::now();
        config::get(&mut r, &[head], &SEARCH, names[i % names.len()]).unwrap();
        warm.push(ms(t));
    }
    let mut find = Vec::new();
    for i in 0..rounds * 10 {
        let label = config::label("search", names[i % names.len()]).unwrap();
        let t = Instant::now();
        r.graph_node(&head, &label).unwrap();
        find.push(ms(t));
    }
    let mut file = Vec::new();
    for i in 0..rounds * 10 {
        let name = names[i % names.len()];
        let t = Instant::now();
        let path = specs.join(format!("{name}.yaml"));
        let text = std::fs::read_to_string(&path).unwrap();
        let mut scratch = Repo::new(ikam_kernel::MemStore::default());
        spec::lock(
            &mut scratch,
            &text,
            Origin::Disk(specs.clone()),
            KEYS,
            &mut Local,
        )
        .unwrap();
        file.push(ms(t));
    }

    // An edit elsewhere in the graph: the config reads the same, and the
    // read after it costs the same.
    let edit = BTreeMap::from([(
        format!("doc/{:07}", n / 2),
        Some(Node {
            label: format!("doc/{:07}", n / 2),
            target: Target::Inline(b"page edited".to_vec()),
            edges: vec![],
        }),
    )]);
    let t = Instant::now();
    let edited = r.graph_edit(&head, edit).unwrap();
    let edit_ms = ms(t);
    let mut after = Vec::new();
    for i in 0..rounds * 10 {
        let t = Instant::now();
        config::get(&mut r, &[edited], &SEARCH, names[i % names.len()]).unwrap();
        after.push(ms(t));
    }
    let a = config::get(&mut r, &[head], &SEARCH, "lucene")
        .unwrap()
        .unwrap()
        .lock
        .unwrap();
    let b = config::get(&mut r, &[edited], &SEARCH, "lucene")
        .unwrap()
        .unwrap()
        .lock
        .unwrap();
    assert_eq!(a.id, b.id);
    println!(
        "read one object (ms, median): opening the store {:.3}, then cold {:.3} (the branch head {:.3}, finding the node {:.3}; a document node instead {:.3}), warm {:.3} (of which finding the node {:.4}), after an edit elsewhere {:.3}; the same spec from its file {:.3}; the edit itself {:.2}",
        median(open),
        median(cold),
        median(cold_head),
        median(cold_find),
        median(cold_doc),
        median(warm),
        median(find),
        median(after),
        median(file),
        edit_ms
    );

    // A reader's start, config on by default: the shipped layer (here one
    // `default` object with every key at its default) built in memory and
    // read alone, as with no config branch, or over the store's branch
    // (where its first write looks up the store's derivations, which reads
    // the head of every stored object: E712).
    let shipped_text = spec::defaults(KEYS);
    let shipped = [(SEARCH, "default", shipped_text.as_str())];
    let mut alone = Vec::new();
    for _ in 0..rounds * 10 {
        let t = Instant::now();
        let mut m = Repo::new(MemStore::default());
        let l = config::layer(&mut m, &[], &shipped).unwrap();
        config::get(&mut m, &[l], &SEARCH, "default")
            .unwrap()
            .unwrap();
        alone.push(ms(t));
    }
    let mut over = Vec::new();
    for i in 0..rounds {
        let t = Instant::now();
        let mut o = Repo::new(Overlay::new(FsStore::open(&sd).unwrap()));
        let l = config::layer(&mut o, &[], &shipped).unwrap();
        let head = config::head(&o, config::BRANCH).unwrap().unwrap();
        config::get(&mut o, &[l, head], &SEARCH, names[i % names.len()]).unwrap();
        over.push(ms(t));
    }
    println!(
        "a reader's start (ms, median): shipped default alone {:.3}; over the store's branch, opened cold {:.3}",
        median(alone),
        median(over)
    );

    // A config change as a graph change.
    let before = r.store().ids().unwrap().len();
    let changed = config::put(
        &mut r,
        &[head],
        &SEARCH,
        "lucene",
        "apiVersion: ikam/v1\nkind: Build\nspec:\n  search.bm25.k1: 1.5\n  search.bm25.b: 0.75\n",
    )
    .unwrap();
    let written = r.store().ids().unwrap().len() - before;
    let (diff, chunks) = r.graph_diff_counted(&head, &changed, true).unwrap();
    let (_, unpruned) = r.graph_diff_counted(&head, &changed, false).unwrap();
    println!(
        "change one object: {written} objects written; diff finds {} node(s), reading {chunks} chunks ({unpruned} without pruning shared chunks); config::diff: {:?}",
        diff.len(),
        config::diff(&r, &head, &changed).unwrap()
    );

    // Branch and merge: two branches change different objects.
    config::branch(&mut r, "config-draft", config::BRANCH).unwrap();
    config::commit(&mut r, config::BRANCH, changed, KINDS, "lucene k1 1.5").unwrap();
    let off = config::off(&mut r, &head, "search", "all").unwrap();
    config::commit(&mut r, "config-draft", off, KINDS, "all off").unwrap();
    let t = Instant::now();
    let m = config::merge(&mut r, config::BRANCH, "config-draft", KINDS, "merge draft").unwrap();
    let merge_ms = ms(t);
    let merged = config::head(&r, config::BRANCH).unwrap().unwrap();
    let left: Vec<String> = config::names(&r, &[merged], "search")
        .unwrap()
        .into_keys()
        .collect();
    println!(
        "merge of two branches, different objects: {m:?} in {merge_ms:.2} ms; objects on: {left:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}
