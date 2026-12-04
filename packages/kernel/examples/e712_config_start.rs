//! E712: what a reader pays at start to read its own config, from the
//! store's config branch against from a file, each in a process of its own.
//!
//! ```text
//! cargo run --release --example e712_config_start [NODES] [RUNS]
//! ```
//!
//! A store on disk (in the temp folder) holds NODES document objects
//! (200,000 by default) and a `config` branch with E501's six OfficeQA
//! search specs as `config/search/<name>` objects. Each read runs in a new
//! process, as a command does, RUNS times (41 by default) in turn; the
//! page cache is warm. Modes, median microseconds step by step:
//!
//! - `file`: the spec read from its file and locked, as `--search-spec`
//!   and `--spec` lock it on every read.
//! - `parse`: the file read and parsed only, unchecked: the least a file
//!   reader could do.
//! - `locks`: the binary's read since E712, step for step: the locks the
//!   branch's head keeps (`config::locks`), checked when they were
//!   committed, then verified against their ids as read.
//! - `graph`: E711's read: the head's graph, found and checked.
//! - `none`: a store with no config branch: one look for the ref, all
//!   the binary does before it reads every key at its default.
//!
//! Set `E712_KEEP` to keep the store.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use ikam_kernel::config::{self, Kind};
use ikam_kernel::spec::{self, Key, Local, Origin, RefKind, Spec, SpecKind, Ty};
use ikam_kernel::{FsStore, Id, MemStore, Node, Overlay, Repo, Store, Target};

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

const NAMES: [&str; 6] = ["all", "common", "context", "drop", "lucene", "split"];

fn us(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e6
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// One read in this process; prints `step=us` pairs.
fn child(mode: &str, dir: &Path, name: &str) {
    let t = Instant::now();
    let mut steps: Vec<(&str, f64)> = Vec::new();
    match mode {
        "file" => {
            let path = dir.join("specs").join(format!("{name}.yaml"));
            let s = Instant::now();
            let text = std::fs::read_to_string(&path).unwrap();
            steps.push(("read", us(s)));
            let s = Instant::now();
            let mut scratch = Repo::new(MemStore::default());
            let lock = spec::lock(
                &mut scratch,
                &text,
                Origin::Disk(dir.join("specs")),
                KEYS,
                &mut Local,
            )
            .unwrap();
            steps.push(("lock", us(s)));
            std::hint::black_box(lock);
        }
        "parse" => {
            let path = dir.join("specs").join(format!("{name}.yaml"));
            let s = Instant::now();
            let text = std::fs::read_to_string(&path).unwrap();
            steps.push(("read", us(s)));
            let s = Instant::now();
            std::hint::black_box(Spec::parse(&text).unwrap());
            steps.push(("parse", us(s)));
        }
        "locks" => {
            // As the binary's reader does: look for the branch and the
            // kind of store, open it read through an overlay, read the
            // head's locks and take the object's.
            let sd = dir.join("store");
            let s = Instant::now();
            let has = sd.join("refs").join(config::BRANCH).is_file();
            let pack = std::fs::read_dir(sd.join("packs")).is_ok_and(|mut d| d.next().is_some());
            assert!(has && !pack && sd.join("refs").is_dir());
            steps.push(("look", us(s)));
            let s = Instant::now();
            let r = Repo::new(Overlay::new(FsStore::open(sd.to_str().unwrap()).unwrap()));
            steps.push(("open", us(s)));
            let s = Instant::now();
            let locks = config::locks(r.store(), config::BRANCH, KINDS)
                .unwrap()
                .expect("the head keeps its locks");
            steps.push(("locks", us(s)));
            let s = Instant::now();
            let label = config::label("search", name).unwrap();
            let text = locks.get(&label).unwrap().unwrap();
            std::hint::black_box(Id::of_content(text.as_bytes()));
            steps.push(("get", us(s)));
        }
        "graph" => {
            let sd = dir.join("store");
            let s = Instant::now();
            let mut r = Repo::new(FsStore::open(sd.to_str().unwrap()).unwrap());
            steps.push(("open", us(s)));
            let s = Instant::now();
            let head = config::head(&r, config::BRANCH).unwrap().unwrap();
            steps.push(("head", us(s)));
            let s = Instant::now();
            let label = config::label("search", name).unwrap();
            std::hint::black_box(r.graph_node(&head, &label).unwrap());
            steps.push(("find", us(s)));
            let s = Instant::now();
            let got = config::get(&mut r, &[head], &SEARCH, name).unwrap();
            steps.push(("get", us(s)));
            std::hint::black_box(got.unwrap());
        }
        "none" => {
            let s = Instant::now();
            let has = dir.join("store").join("refs").join("none").is_file();
            steps.push(("ref", us(s)));
            assert!(!std::hint::black_box(has));
        }
        _ => panic!("mode {mode}"),
    }
    steps.push(("total", us(t)));
    let line: Vec<String> = steps.iter().map(|(k, v)| format!("{k}={v:.1}")).collect();
    println!("{}", line.join(" "));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--child") {
        child(&args[2], Path::new(&args[3]), &args[4]);
        return;
    }
    let n: usize = args.get(1).map_or(200_000, |s| s.parse().unwrap());
    let runs: usize = args.get(2).map_or(41, |s| s.parse().unwrap());
    let base = std::env::temp_dir().join(format!("ikam-e712-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let specs = base.join("specs");
    std::fs::create_dir_all(&specs).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("experiments/officeqa/specs");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), specs.join(e.file_name())).unwrap();
    }
    std::fs::write(specs.join("doc-context.tsv"), "t/c\tbulletin\n").unwrap();
    let sd = base.join("store");
    let mut r = Repo::new(FsStore::open(sd.to_str().unwrap()).unwrap());
    let docs: Vec<Node> = (0..n)
        .map(|i| Node {
            label: format!("doc/{i:07}"),
            target: Target::Inline(format!("page {i} of the corpus").into_bytes()),
            edges: vec![],
        })
        .collect();
    r.put_graph(docs).unwrap();
    let mut g = config::empty(&mut r).unwrap();
    for name in NAMES {
        g = config::import(
            &mut r,
            &[g],
            &SEARCH,
            name,
            &specs.join(format!("{name}.yaml")),
        )
        .unwrap();
    }
    config::commit(&mut r, config::BRANCH, g, KINDS, "E501 specs").unwrap();
    println!(
        "store: {} objects ({n} document nodes) and a config branch with {} objects",
        r.store().ids().unwrap().len(),
        NAMES.len()
    );
    drop(r);

    let exe = std::env::current_exe().unwrap();
    let mut out: std::collections::BTreeMap<(String, String), Vec<f64>> = Default::default();
    for i in 0..runs {
        let name = NAMES[i % NAMES.len()];
        for mode in ["file", "parse", "locks", "graph", "none"] {
            let t = Instant::now();
            let o = Command::new(&exe)
                .args(["--child", mode, base.to_str().unwrap(), name])
                .output()
                .unwrap();
            let wall = us(t);
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            out.entry((mode.into(), "process".into()))
                .or_default()
                .push(wall);
            for kv in String::from_utf8(o.stdout).unwrap().split_whitespace() {
                let (k, v) = kv.split_once('=').unwrap();
                out.entry((mode.into(), k.into()))
                    .or_default()
                    .push(v.parse().unwrap());
            }
        }
    }
    for ((mode, step), v) in out {
        println!("{mode:6} {step:8} {:9.1} us", median(v));
    }
    if std::env::var_os("E712_KEEP").is_none() {
        let _ = std::fs::remove_dir_all(&base);
    } else {
        println!("kept {}", base.display());
    }
}
