//! E713: a reader's settings read from the store against the same settings
//! read from files, checked and unchecked, each in a process of its own.
//!
//! ```text
//! cargo run --release --example e713_config_read [NODES] [RUNS]
//! ```
//!
//! As E712's `e712_config_start`, with kinds the size of the binary's: a
//! `search` kind of 40 keys (E501's six and 34 more at their defaults),
//! and `backup`, `serve` and `mcp` kinds of 5, 2 and 6 keys, so the schema
//! a reader checks and the lock texts it reads are as long as the
//! binary's. Every mode first hashes a few bytes, timed alone as `cpu`:
//! a process's first hash checks the CPU's features, which ikam pays once
//! per process at its first hash wherever its config comes from. Every
//! mode ends with the settings in hand, as the binary's readers take them
//! (`Spec::parse` of the text, `values`). Modes, median microseconds step
//! by step:
//!
//! - `file`: E501's spec read from its file and locked, as `--spec FILE`
//!   does; checked.
//! - `parse`: the same file read and parsed only, unchecked.
//! - `compiled`: the object's lock, every key spelled out, read from a
//!   file of its own and parsed only, unchecked.
//! - `store`: E713's read: the locks the branch's head keeps, read from
//!   the store's files without opening the store, each object checked
//!   against its id, then the object's lock and its id.
//! - `kept`: the binary's read since E714: the ref and the head kept
//!   beside it, two files, the commit, tree and locks in it each checked
//!   against its id; each lock kept with its id and only its set keys.
//! - `none`: a store with no config branch: the binary's look before it
//!   takes every key at its default.
//!
//! `work` is the read and `faults` the pages it first touched; `warm` the
//! same read once more in the same process, as a reader that has read its
//! store already pays it. Set `E713_KEEP` to keep the store.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use ikam_kernel::config::{self, Kind};
use ikam_kernel::spec::{self, Key, Local, Origin, RefKind, Spec, SpecKind, Ty};
use ikam_kernel::{FsStore, Id, MemStore, Node, Repo, Store, Target};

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

/// `n` keys more at their defaults, under `prefix`.
fn padded(prefix: &str, base: &[Key], n: usize) -> &'static [Key] {
    let mut keys = base.to_vec();
    for i in 0..n {
        keys.push(Key {
            name: Box::leak(format!("{prefix}.pad.k{i:02}").into_boxed_str()),
            ty: Ty::Float,
            default: "1",
            doc: "",
            since: "E713",
        });
    }
    Box::leak(keys.into_boxed_slice())
}

/// The kinds, the binary's sizes: search, backup, serve, mcp, template.
fn kinds() -> Vec<Kind> {
    let kind = |name, keys| Kind::new(name, SpecKind::Build, keys);
    vec![
        kind("search", padded("search", KEYS, 40 - KEYS.len())),
        kind("backup", padded("backup", &[], 5)),
        kind("serve", padded("serve", &[], 2)),
        kind("mcp", padded("mcp", &[], 6)),
        config::TEMPLATE,
    ]
}

const NAMES: [&str; 6] = ["all", "common", "context", "drop", "lucene", "split"];

/// Page faults this process has taken: code and data first touched.
fn faults() -> f64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `u` is a valid rusage for the call to fill.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    u.ru_minflt as f64
}

fn us(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e6
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// The settings of `name` read as `mode` reads them, each step timed.
fn read(mode: &str, dir: &Path, name: &str, kinds: &[Kind], steps: &mut Vec<(&'static str, f64)>) {
    // The text a reader takes its values from, read as each mode reads it.
    let text = match mode {
        "file" | "parse" | "compiled" => {
            let ext = if mode == "compiled" { "lock" } else { "yaml" };
            let path = dir.join("specs").join(format!("{name}.{ext}"));
            let s = Instant::now();
            let text = std::fs::read_to_string(&path).unwrap();
            steps.push(("read", us(s)));
            if mode == "file" {
                let s = Instant::now();
                let mut scratch = Repo::new(MemStore::default());
                let from = Origin::Disk(dir.join("specs"));
                let lock = spec::lock(&mut scratch, &text, from, kinds[0].keys, &mut Local);
                steps.push(("lock", us(s)));
                Some(lock.unwrap().text)
            } else {
                Some(text)
            }
        }
        "store" | "kept" => {
            let s = Instant::now();
            let at = dir.join("store");
            let locks = if mode == "kept" {
                config::kept_locks(&at, config::BRANCH, kinds)
            } else {
                config::locks(&FsStore::at(at), config::BRANCH, kinds)
            };
            let locks = locks.unwrap().expect("the head keeps its locks");
            steps.push(("locks", us(s)));
            let s = Instant::now();
            let label = config::label("search", name).unwrap();
            let kept = locks.get(&label).unwrap().unwrap();
            std::hint::black_box(kept.id);
            let text = kept.text.to_string();
            steps.push(("get", us(s)));
            Some(text)
        }
        "none" => {
            let s = Instant::now();
            let store = FsStore::at(dir.join("none"));
            assert!(
                config::locks(&store, config::BRANCH, kinds)
                    .unwrap()
                    .is_none()
            );
            assert!(!dir.join("none/refs").join(config::BRANCH).is_file());
            steps.push(("look", us(s)));
            None
        }
        _ => panic!("mode {mode}"),
    };
    if let Some(text) = text {
        let s = Instant::now();
        std::hint::black_box(Spec::parse(&text).unwrap());
        steps.push(("values", us(s)));
    }
}

/// One read in this process; prints `step=us` pairs.
fn child(mode: &str, dir: &Path, name: &str) {
    let kinds = kinds();
    let mut steps: Vec<(&str, f64)> = Vec::new();
    let s = Instant::now();
    std::hint::black_box(Id::of(b"cpu"));
    steps.push(("cpu", us(s)));
    let f0 = faults();
    let t = Instant::now();
    read(mode, dir, name, &kinds, &mut steps);
    steps.push(("work", us(t)));
    steps.push(("faults", faults() - f0));
    // Once more in the same process, its code and data now in place: what
    // a reader that has already read its store pays.
    let mut again = Vec::new();
    let t = Instant::now();
    read(mode, dir, name, &kinds, &mut again);
    steps.push(("warm", us(t)));
    let mut line: Vec<String> = steps.iter().map(|(k, v)| format!("{k}={v:.1}")).collect();
    line.extend(again.iter().map(|(k, v)| format!("{k}.warm={v:.1}")));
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
    let kinds = kinds();
    let base = std::env::temp_dir().join(format!("ikam-e713-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let specs = base.join("specs");
    std::fs::create_dir_all(&specs).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("experiments/officeqa/specs");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), specs.join(e.file_name())).unwrap();
    }
    std::fs::write(specs.join("doc-context.tsv"), "t/c\tbulletin\n").unwrap();
    let mut r = Repo::new(FsStore::open(base.join("store").to_str().unwrap()).unwrap());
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
        let file = specs.join(format!("{name}.yaml"));
        g = config::import(&mut r, &[g], &kinds[0], name, &file).unwrap();
    }
    config::commit(&mut r, config::BRANCH, g, &kinds, "E501 specs").unwrap();
    assert!(config::keep_head(r.store(), &base.join("store"), config::BRANCH).unwrap());
    let head = config::head(&r, config::BRANCH).unwrap().unwrap();
    let locks = config::compile(&mut r, &head, &kinds).unwrap().unwrap();
    println!(
        "store: {} objects ({n} document nodes), a config branch with {} objects; locks {} bytes, head kept {} bytes",
        r.store().ids().unwrap().len(),
        NAMES.len(),
        locks.len(),
        std::fs::metadata(base.join("store/heads").join(config::BRANCH))
            .unwrap()
            .len()
    );
    let graph = config::head(&r, config::BRANCH).unwrap().unwrap();
    for name in NAMES {
        // The whole lock, every key spelled out, as the graph gives it.
        let c = config::get(&mut r, &[graph], &kinds[0], name)
            .unwrap()
            .unwrap();
        let text = c.lock.unwrap().text;
        std::fs::write(specs.join(format!("{name}.lock")), text).unwrap();
    }
    drop(r);
    FsStore::open(base.join("none").to_str().unwrap()).unwrap();

    let exe = std::env::current_exe().unwrap();
    let mut out: std::collections::BTreeMap<(String, String), Vec<f64>> = Default::default();
    for i in 0..runs {
        let name = NAMES[i % NAMES.len()];
        for mode in ["file", "parse", "compiled", "store", "kept", "none"] {
            let t = Instant::now();
            let o = Command::new(&exe)
                .args(["--child", mode, base.to_str().unwrap(), name])
                .output()
                .unwrap();
            let wall = us(t);
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            let at = |k: &str| (mode.to_string(), k.to_string());
            out.entry(at("process")).or_default().push(wall);
            let mut cpu = 0.0;
            for kv in String::from_utf8(o.stdout).unwrap().split_whitespace() {
                let (k, v) = kv.split_once('=').unwrap();
                let v: f64 = v.parse().unwrap();
                if k == "cpu" {
                    cpu = v;
                }
                if k == "work" {
                    out.entry(at("work+cpu")).or_default().push(v + cpu);
                }
                out.entry(at(k)).or_default().push(v);
            }
        }
    }
    for ((mode, step), v) in out {
        println!("{mode:6} {step:9} {:9.1} us", median(v));
    }
    if std::env::var_os("E713_KEEP").is_none() {
        let _ = std::fs::remove_dir_all(&base);
    } else {
        println!("kept {}", base.display());
    }
}
