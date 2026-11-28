//! E460: resemblance frames on write, with the base found by a sketch
//! index (super-features) or by the seed index.
//!
//!   cargo run --release --example e460_write_dedup -- CORPORA OPTIONS [repack] [runs=N] [weight=W] [level=L]
//!
//! CORPORA is a comma list of north-cases, north-multiformat, north-tables
//! (one commit of every file, planned at the north corpora's archive read
//! weight, as the bench's north stores are) and synthetic-history,
//! repo-history, structured, transcripts (one commit a snapshot, nested
//! trees, at the default read weight unless `weight=` is given). OPTIONS is
//! a comma list of rows: base, contexts (E448's `object_contexts`), frames
//! (`content_contexts`, bases from the seed index), sketch (the same,
//! bases from the sketch index), all (the three options). One JSON line per corpus
//! and row: bytes after ingest (and after repack with `repack`), "Q"
//! frames written, ingest and repack time (median of `runs`), every file
//! read back byte-exact, fsck clean.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use ikam_kernel::{Id, Kind, MemStore, Object, Repo, Store, TreeEntry};

type Snapshot = Vec<(String, Vec<u8>)>;

/// The bench's archive read weight for the north corpora (E099).
const ARCHIVE_READ_WEIGHT: f64 = 2.0 * 1e-9 * (0.04 / 3600.0) / (0.023 / 1e9);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn walk(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Snapshot {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if keep(&path) {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo_root())
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// The bench's corpora of these names, built the same way.
fn corpus(name: &str) -> Vec<Snapshot> {
    let kernel = Path::new(env!("CARGO_MANIFEST_DIR"));
    match name {
        "north-cases" => {
            let keep = [
                "md", "pdf", "docx", "xlsx", "pptx", "json", "jsonl", "log", "py", "html",
            ];
            vec![walk(&repo_root().join("tests/fixtures/cases"), &|p| {
                !p.to_string_lossy().contains("_image_tools")
                    && p.extension().is_some_and(|e| keep.iter().any(|k| e == *k))
            })]
        }
        "north-multiformat" => vec![walk(&kernel.join("fixtures/multiformat"), &|p| {
            p.extension().is_some_and(|e| e != "txt")
        })],
        "north-tables" => vec![walk(&kernel.join("fixtures/tables"), &|p| {
            p.extension().is_some_and(|e| e != "txt" && e != "py")
        })],
        "synthetic-history" => synthetic_history(),
        "repo-history" => git(&["rev-list", "--reverse", "5850f9a"])
            .lines()
            .map(|c| {
                let dir = tempfile::tempdir().unwrap();
                let cmd = format!(
                    "git archive {c} -- docs packages/ikam packages/modelado packages/interacciones | tar -x -C {}",
                    dir.path().display()
                );
                let ok = Command::new("sh")
                    .args(["-c", &cmd])
                    .current_dir(repo_root())
                    .status()
                    .unwrap()
                    .success();
                assert!(ok);
                walk(dir.path(), &|_| true)
            })
            .collect(),
        "structured" => structured(),
        "transcripts" => transcripts(),
        other => panic!("unknown corpus {other}"),
    }
}

fn synthetic_history() -> Vec<Snapshot> {
    let base =
        std::fs::read_to_string(repo_root().join("docs/ikam/ikam-sheet-specification.md")).unwrap();
    let mut versions = vec![base];
    for i in 1..=20usize {
        let mut lines: Vec<String> = versions.last().unwrap().lines().map(String::from).collect();
        let k = (i * 37) % lines.len();
        lines[k].push_str(&format!(" (edit {i})"));
        let mut v = lines.join("\n") + "\n";
        if i % 5 == 0 {
            v.push_str(&format!(
                "\n## Added section {i}\nNew text for revision {i}.\n"
            ));
        }
        versions.push(v);
    }
    versions
        .into_iter()
        .map(|v| vec![("doc.md".to_string(), v.into_bytes())])
        .collect()
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out + "\""
}

/// The bench's structured corpus (E040), as `examples/bench.rs` builds it.
fn structured() -> Vec<Snapshot> {
    let commits: Vec<String> = git(&["rev-list", "--reverse", "e4137ab"])
        .lines()
        .map(String::from)
        .collect();
    let (mut log, mut out) = (String::new(), Vec::new());
    for (i, c) in commits.iter().enumerate() {
        let meta = git(&["show", "-s", "--format=%aI%x09%an", c]);
        let (date, author) = meta.trim_end().split_once('\t').unwrap();
        for row in git(&["show", "--numstat", "--format=", c]).lines() {
            let mut f = row.splitn(3, '\t');
            let (added, deleted, path) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap());
            let num = |n: &str| {
                if n == "-" {
                    "null".into()
                } else {
                    n.to_string()
                }
            };
            log += &format!(
                "{{\"commit\":\"{c}\",\"date\":\"{date}\",\"author\":{},\"path\":{},\"added\":{},\"deleted\":{}}}\n",
                json_str(author),
                json_str(path),
                num(added),
                num(deleted)
            );
        }
        if (i + 1) % 4 != 0 && i + 1 != commits.len() {
            continue;
        }
        let mut inventory = String::from("path,mode,size,blob\n");
        let mut dirs: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for row in git(&["ls-tree", "-r", "-l", c]).lines() {
            let (meta, path) = row.split_once('\t').unwrap();
            let f: Vec<&str> = meta.split_whitespace().collect();
            let size: usize = f[3].parse().unwrap_or(0);
            let quoted = match path.contains([',', '"', '\n']) {
                true => format!("\"{}\"", path.replace('"', "\"\"")),
                false => path.to_string(),
            };
            inventory += &format!("{quoted},{},{},{}\n", f[0], f[3], f[2]);
            let d = dirs
                .entry(path.split('/').next().unwrap().to_string())
                .or_default();
            (d.0, d.1) = (d.0 + 1, d.1 + size);
        }
        let summary: Vec<String> = dirs
            .iter()
            .map(|(d, (n, b))| format!("  {}: {{\"files\": {n}, \"bytes\": {b}}}", json_str(d)))
            .collect();
        out.push(vec![
            ("inventory.csv".to_string(), inventory.into_bytes()),
            ("changes.ndjson".to_string(), log.clone().into_bytes()),
            (
                "summary.json".to_string(),
                format!("{{\n{}\n}}\n", summary.join(",\n")).into_bytes(),
            ),
        ]);
    }
    out
}

/// The bench's transcripts corpus (E055), as `examples/bench.rs` builds it.
fn transcripts() -> Vec<Snapshot> {
    let paths: Vec<String> = git(&[
        "ls-tree",
        "-r",
        "--name-only",
        "e4137ab",
        "packages/kernel/src",
    ])
    .lines()
    .map(String::from)
    .collect();
    let sources: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.clone(), git(&["show", &format!("e4137ab:{p}")])))
        .collect();
    let mut s = 0x0123_4567_89ab_cdefu64;
    let mut lcg = move || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (s >> 33) as usize
    };
    let numbered = |text: &str, from: usize, n: usize| -> String {
        text.lines()
            .enumerate()
            .skip(from)
            .take(n)
            .map(|(i, l)| format!("{:>6}\t{l}\n", i + 1))
            .collect()
    };
    let (mut log, mut parent, mut out) = (String::new(), String::from("null"), Vec::new());
    for step in 1..=300 {
        let (path, text) = &sources[lcg() % sources.len()];
        let lines = text.lines().count().max(1);
        let (input, result) = match lcg() % 10 {
            0..=2 => (
                format!("{{\"file_path\":{}}}", json_str(path)),
                numbered(text, 0, lines),
            ),
            3..=7 => {
                let from = lcg() % lines;
                let input = format!(
                    "{{\"file_path\":{},\"offset\":{},\"limit\":40}}",
                    json_str(path),
                    from + 1
                );
                (input, numbered(text, from, 40))
            }
            _ => {
                let line = text.lines().nth(lcg() % lines).unwrap_or("");
                let word = line
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .find(|w| w.len() > 3)
                    .unwrap_or("fn");
                let hits: String = sources
                    .iter()
                    .flat_map(|(p, t)| {
                        t.lines()
                            .enumerate()
                            .filter(|(_, l)| l.contains(word))
                            .map(move |(i, l)| format!("{p}:{}:{l}\n", i + 1))
                    })
                    .take(30)
                    .collect();
                (format!("{{\"pattern\":{}}}", json_str(word)), hits)
            }
        };
        let tool = if input.contains("pattern") {
            "Grep"
        } else {
            "Read"
        };
        for (kind, body) in [
            ("tool_use", format!("\"name\":\"{tool}\",\"input\":{input}")),
            ("tool_result", format!("\"content\":{}", json_str(&result))),
        ] {
            let uuid = format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:08x}{:04x}",
                lcg(),
                lcg() & 0xffff,
                lcg() & 0xffff,
                lcg() & 0xffff,
                lcg(),
                lcg() & 0xffff
            );
            log += &format!(
                "{{\"uuid\":\"{uuid}\",\"parentUuid\":{parent},\"type\":\"{kind}\",{body}}}\n"
            );
            parent = format!("\"{uuid}\"");
        }
        if step % 75 == 0 {
            let mut snap: Vec<(String, Vec<u8>)> = sources
                .iter()
                .map(|(p, t)| (p.clone(), t.clone().into_bytes()))
                .collect();
            snap.push(("session.jsonl".to_string(), log.clone().into_bytes()));
            out.push(snap);
        }
    }
    out
}

fn tree(repo: &mut Repo<MemStore>, files: &[(&str, &[u8])], times: &mut Vec<f64>) -> Id {
    let mut dirs: BTreeMap<&str, Vec<(&str, &[u8])>> = BTreeMap::new();
    let mut entries = Vec::new();
    for &(path, bytes) in files {
        match path.split_once('/') {
            Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, bytes)),
            None => {
                let t = Instant::now();
                let id = repo.put_content(bytes).unwrap().id;
                times.push(t.elapsed().as_secs_f64() * 1e6);
                entries.push(TreeEntry {
                    name: path.into(),
                    kind: Kind::File,
                    id,
                })
            }
        }
    }
    for (dir, files) in dirs {
        entries.push(TreeEntry {
            name: dir.into(),
            kind: Kind::Tree,
            id: tree(repo, &files, times),
        });
    }
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

fn cpu_ms() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6
}

fn stored(repo: &Repo<MemStore>) -> (usize, usize, usize) {
    let (mut all, mut q, mut qn) = (0, 0, 0);
    for id in repo.store().ids().unwrap() {
        let e = repo.store().read(&id).unwrap();
        all += e.len();
        if e.first() == Some(&b'Q') {
            (q, qn) = (q + e.len(), qn + 1);
        }
    }
    (all, qn, q)
}

fn options(repo: &mut Repo<MemStore>, row: &str) {
    match row {
        "base" => {}
        "contexts" => repo.object_contexts = true,
        "frames" | "sketch" => {
            repo.content_contexts = true;
            repo.sketch_bases = row == "sketch";
        }
        "all" => {
            repo.object_contexts = true;
            repo.content_contexts = true;
            repo.sketch_bases = true;
        }
        other => panic!("unknown row {other}"),
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

struct Run {
    ingest: (usize, usize, usize),
    indexes: (usize, usize),
    read_ms: f64,
    repacked: Option<(usize, usize)>,
    ingest_ms: f64,
    ingest_cpu: f64,
    put_us: f64,
    repack_ms: f64,
    repack_cpu: f64,
    exact: bool,
    fsck: bool,
}

fn run(snapshots: &[Snapshot], row: &str, weight: f64, level: i32, repack: bool) -> Run {
    let mut repo = Repo::new(MemStore::default());
    repo.read_weight = weight;
    repo.frame_level = level;
    options(&mut repo, row);

    let (t, c) = (Instant::now(), cpu_ms());
    let mut times = Vec::new();
    for s in snapshots {
        let files: Vec<(&str, &[u8])> = s.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        let flat: Vec<(String, &[u8])> = files
            .iter()
            .map(|(n, b)| (n.replace('/', "|"), *b))
            .collect();
        // A north corpus is one flat tree (as the bench's north stores);
        // a history is nested trees, a commit a snapshot.
        let root = match snapshots.len() {
            1 => {
                let flat: Vec<(&str, &[u8])> = flat.iter().map(|(n, b)| (n.as_str(), *b)).collect();
                tree(&mut repo, &flat, &mut times)
            }
            _ => tree(&mut repo, &files, &mut times),
        };
        repo.commit("main", root, "").unwrap();
    }
    let (ingest_ms, ingest_cpu) = (t.elapsed().as_secs_f64() * 1e3, cpu_ms() - c);
    let ingest = stored(&repo);
    let indexes = (repo.seed_index_entries(), repo.sketch_index_entries());

    // A cold read of every distinct file once, after ingest.
    let distinct: BTreeMap<Id, &Vec<u8>> = snapshots
        .iter()
        .flatten()
        .map(|(_, b)| (Id::of_content(b), b))
        .collect();
    let t = Instant::now();
    for id in distinct.keys() {
        std::hint::black_box(repo.read_content(id).unwrap());
    }
    let read_ms = t.elapsed().as_secs_f64() * 1e3;
    let (mut repack_ms, mut repack_cpu, mut repacked) = (0.0, 0.0, None);
    if repack {
        let (t, c) = (Instant::now(), cpu_ms());
        repo.repack().unwrap();
        (repack_ms, repack_cpu) = (t.elapsed().as_secs_f64() * 1e3, cpu_ms() - c);
        let s = stored(&repo);
        repacked = Some((s.0, s.1));
    }
    let exact = snapshots
        .iter()
        .flatten()
        .all(|(_, b)| repo.read_content(&Id::of_content(b)).unwrap() == *b);
    let fsck = repo.fsck().unwrap().is_empty();
    Run {
        ingest,
        indexes,
        read_ms,
        repacked,
        ingest_ms,
        ingest_cpu,
        put_us: median(times),
        repack_ms,
        repack_cpu,
        exact,
        fsck,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |k: &str| {
        args.iter()
            .find_map(|a| a.strip_prefix(k).map(String::from))
    };
    let runs: usize = flag("runs=").map_or(1, |v| v.parse().unwrap());
    let repack = args.iter().any(|a| a == "repack");
    let weight = flag("weight=").map(|w| w.parse::<f64>().unwrap());
    let level: i32 = flag("level=").map_or(3, |v| v.parse().unwrap());
    for name in args[0].split(',') {
        let snapshots = corpus(name);
        let input: usize = snapshots.iter().flatten().map(|(_, b)| b.len()).sum();
        let files = snapshots.iter().map(|s| s.len()).sum::<usize>();
        let w = weight.unwrap_or(match name.starts_with("north") {
            true => ARCHIVE_READ_WEIGHT,
            false => ikam_kernel::DEFAULT_READ_WEIGHT,
        });
        for row in args[1].split(',') {
            let all: Vec<Run> = (0..runs)
                .map(|_| run(&snapshots, row, w, level, repack))
                .collect();
            let r = &all[0];
            assert!(
                all.iter()
                    .all(|x| x.ingest == r.ingest && x.repacked == r.repacked)
            );
            let m = |f: fn(&Run) -> f64| median(all.iter().map(f).collect());
            let rp = r.repacked.map_or("null".into(), |(b, q)| {
                format!("{{\"bytes\":{b},\"frames\":{q}}}")
            });
            println!(
                "{{\"corpus\":\"{name}\",\"row\":\"{row}\",\"weight\":{w:.6},\"files\":{files},\"snapshots\":{},\"input\":{input},\"ingest\":{},\"frames\":{},\"frame_bytes\":{},\"level\":{level},\"seed_entries\":{},\"sketch_entries\":{},\"repack\":{rp},\"ingest_ms\":{:.1},\"ingest_cpu_ms\":{:.1},\"put_us_p50\":{:.1},\"read_all_ms\":{:.1},\"repack_ms\":{:.1},\"repack_cpu_ms\":{:.1},\"exact\":{},\"fsck\":{},\"runs\":{runs}}}",
                snapshots.len(),
                r.ingest.0,
                r.ingest.1,
                r.ingest.2,
                r.indexes.0,
                r.indexes.1,
                m(|x| x.ingest_ms),
                m(|x| x.ingest_cpu),
                m(|x| x.put_us),
                m(|x| x.read_ms),
                m(|x| x.repack_ms),
                m(|x| x.repack_cpu),
                all.iter().all(|x| x.exact),
                all.iter().all(|x| x.fsck),
            );
        }
    }
}
