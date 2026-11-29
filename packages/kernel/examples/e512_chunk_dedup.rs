//! E512: chunk-level dedup in the style of Xet storage against ikam's stored
//! bytes, on the same files.
//!
//! `cargo run --release --example e512_chunk_dedup -- NAME=DIR[,DIR...] ...`
//!
//! Each `DIR` is one version of a corpus, its files keyed by their path under
//! it (`.git` folders skipped). For each corpus it prints one JSON line:
//!
//! - `raw`: every file of every version;
//! - `file_dedup`: distinct whole files (what git-lfs or a plain content store
//!   keeps);
//! - `fixed_64k`: distinct 64 KiB blocks (fixed-size chunking);
//! - `cdc_64k`: distinct content-defined chunks with Xet's sizes (64 KiB
//!   target, 8 KiB minimum, 128 KiB maximum, a gear hash tested on its high
//!   bits); `cdc_64k_zstd3` those chunks compressed one by one with zstd 3,
//!   a stand-in for Xet's per-chunk LZ4;
//! - `cdc_8k`, `cdc_8k_zstd3`: the same with an 8 KiB target;
//! - `file_zstd19`: distinct files compressed one by one with zstd 19;
//! - `ikam`: one repository, each version committed as nested trees, planned
//!   at the north score's archive read weight and repacked: stored bytes of
//!   every object. Every distinct file must read back exactly and fsck must
//!   be clean, or the run stops.
//!
//! The hash step, the mask (top 16 bits zero at 64 KiB), the sizes and the
//! reset at each cut follow Xet's chunking spec; the gear table is this
//! file's own (splitmix64 from a fixed seed), not `rust-gearhash`'s default
//! that Xet uses, so the boundaries differ from Xet's while the chunk size
//! distribution is the same. Dedup is ideal (every repeated chunk found);
//! Xet's sampling and minimum dedup runs would find less. Sizes are
//! deterministic; the times are not.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use ikam_kernel::{Id, Kind, MemStore, Object, Repo, Store, TreeEntry};

/// The north score's archive read weight (`examples/bench.rs`,
/// `ARCHIVE_READ_WEIGHT`): 2 decodes a month at 1 ns a byte, CPU $0.04 an
/// hour, storage $0.023 a GB-month.
const ARCHIVE_READ_WEIGHT: f64 = 2.0 * 1e-9 * (0.04 / 3600.0) / (0.023 / 1e9);

fn gear() -> [u64; 256] {
    let mut s: u64 = 0x1ce4_e5b9_b4d3_a0e1;
    let mut t = [0u64; 256];
    for v in t.iter_mut() {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        *v = z ^ (z >> 31);
    }
    t
}

/// Content-defined chunk lengths of `data`: a cut where the gear hash's top
/// `log2(target)` bits are zero, once a chunk is `target / 8` long, and
/// always at `target * 2`.
fn cdc(data: &[u8], target: usize, table: &[u64; 256]) -> Vec<usize> {
    let bits = target.trailing_zeros();
    let mask = ((1u64 << bits) - 1) << (64 - bits);
    let (min, max) = (target / 8, target * 2);
    let (mut out, mut start, mut h) = (Vec::new(), 0usize, 0u64);
    for (i, &b) in data.iter().enumerate() {
        h = (h << 1).wrapping_add(table[b as usize]);
        let len = i + 1 - start;
        if (len >= min && h & mask == 0) || len >= max {
            out.push(len);
            start = i + 1;
            h = 0;
        }
    }
    if start < data.len() {
        out.push(data.len() - start);
    }
    out
}

fn fixed(data: &[u8], size: usize) -> Vec<usize> {
    data.chunks(size).map(<[u8]>::len).collect()
}

#[derive(Default)]
struct Dedup {
    seen: HashSet<[u8; 32]>,
    chunks: usize,
    bytes: usize,
    zstd3: usize,
}

impl Dedup {
    fn add(&mut self, data: &[u8], lens: &[usize], compress: bool) {
        let mut at = 0;
        for &n in lens {
            let c = &data[at..at + n];
            at += n;
            if self.seen.insert(*blake3::hash(c).as_bytes()) {
                self.chunks += 1;
                self.bytes += n;
                if compress {
                    self.zstd3 += zstd::bulk::compress(c, 3).unwrap().len();
                }
            }
        }
    }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        if p.is_dir() {
            walk(root, &p, out);
        } else if p.is_file() {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            out.push((rel, std::fs::read(&p).unwrap()));
        }
    }
}

/// Nested trees, one per directory (as `examples/bench.rs` stores a checkout).
fn tree(repo: &mut Repo<MemStore>, files: &[(&str, &[u8])]) -> Id {
    let mut dirs: BTreeMap<&str, Vec<(&str, &[u8])>> = BTreeMap::new();
    let mut entries = Vec::new();
    for &(path, bytes) in files {
        match path.split_once('/') {
            Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, bytes)),
            None => entries.push(TreeEntry {
                name: path.into(),
                kind: Kind::File,
                id: repo.put_content(bytes).unwrap().id,
            }),
        }
    }
    for (dir, files) in dirs {
        let id = tree(repo, &files);
        entries.push(TreeEntry {
            name: dir.into(),
            kind: Kind::Tree,
            id,
        });
    }
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

fn main() {
    let table = gear();
    for arg in std::env::args().skip(1) {
        let (name, dirs) = arg.split_once('=').expect("NAME=DIR[,DIR...]");
        let versions: Vec<Vec<(String, Vec<u8>)>> = dirs
            .split(',')
            .map(|d| {
                let mut files = Vec::new();
                walk(Path::new(d), Path::new(d), &mut files);
                files
            })
            .collect();
        let (mut raw, mut nfiles) = (0usize, 0usize);
        let mut distinct: BTreeMap<Id, &[u8]> = BTreeMap::new();
        let (mut fx, mut c64, mut c8) = (Dedup::default(), Dedup::default(), Dedup::default());
        for files in &versions {
            for (_, b) in files {
                raw += b.len();
                nfiles += 1;
                distinct.insert(Id::of_content(b), b);
                fx.add(b, &fixed(b, 64 << 10), false);
                c64.add(b, &cdc(b, 64 << 10, &table), true);
                c8.add(b, &cdc(b, 8 << 10, &table), true);
            }
        }
        let file_dedup: usize = distinct.values().map(|b| b.len()).sum();
        let file_zstd19: usize = distinct
            .values()
            .map(|b| zstd::bulk::compress(b, 19).unwrap().len())
            .sum();

        let mut repo = Repo::new(MemStore::default());
        repo.read_weight = ARCHIVE_READ_WEIGHT;
        for files in &versions {
            let view: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            let root = tree(&mut repo, &view);
            repo.commit("main", root, "").unwrap();
        }
        let t = Instant::now();
        repo.repack().unwrap();
        let repack_ms = t.elapsed().as_millis();
        let exact = distinct
            .iter()
            .all(|(id, b)| repo.read_content(id).unwrap() == *b);
        let fsck = repo.fsck().unwrap().is_empty();
        assert!(exact && fsck, "{name}: verification failed");
        let store = repo.store();
        let ikam: usize = store
            .ids()
            .unwrap()
            .iter()
            .map(|id| store.read(id).unwrap().len())
            .sum();
        println!(
            "{{\"corpus\":\"{name}\",\"versions\":{},\"files\":{nfiles},\"raw\":{raw},\
             \"file_dedup\":{file_dedup},\"fixed_64k\":{},\"cdc_64k\":{},\"cdc_64k_chunks\":{},\
             \"cdc_64k_zstd3\":{},\"cdc_8k\":{},\"cdc_8k_chunks\":{},\"cdc_8k_zstd3\":{},\
             \"file_zstd19\":{file_zstd19},\"ikam\":{ikam},\"ikam_repack_ms\":{repack_ms}}}",
            versions.len(),
            fx.bytes,
            c64.bytes,
            c64.chunks,
            c64.zstd3,
            c8.bytes,
            c8.chunks,
            c8.zstd3,
        );
    }
}
