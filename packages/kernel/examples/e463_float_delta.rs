//! E463: float content as a delta against an earlier version of itself,
//! measured outside the store: each new version XORed (or subtracted, as
//! integers) with the version it replaces, then cut into byte planes and
//! compressed, against what the store can write today: zstd, E410's planes
//! ("V") and a frame with the earlier version as its context ("Q").
//!
//! `cargo run --release --example e463_float_delta -- [quick] [store]`
//! (`store` adds the series stored through a repo, option off and on)
//!
//! Series (all synthetic, generated here):
//! - `ckpt-f32`: 20 checkpoints of E410's 1M-parameter model, every weight
//!   nudged by N(0, 1e-4) a step (weights N(0, 0.02)), a tensor a content;
//! - `ckpt-f32-adam`: the same with steps of 1e-3 (a faster learning rate);
//! - `ckpt-bf16`: `ckpt-f32` rounded to bfloat16;
//! - `finetune-f32`: a fine-tune: 5% of the rows of each tensor change by
//!   N(0, 1e-3), the rest stay;
//! - `states-f64`: 40 states of a mass-spring chain (4,096 masses, f64
//!   positions and velocities), velocity Verlet, a state a content, as the
//!   compute crate's `run` streams them (E430);
//! - `vectors-f32`: a table of 2,000 unit vectors of 384 dimensions,
//!   re-embedded 10 times with a model that drifts a little (each vector
//!   moves by N(0, 0.002) a coordinate and is normalised again).
//!
//! Bytes are the sum over every version after the first (the first is
//! stored whole either way), zstd level 19 as repack. "chain" deltas each
//! version against the one before; "base 5" against the last of every
//! fifth version stored whole (the store's one-step rule: a frame's base
//! is never a frame). Every delta is decoded and checked equal.

use std::time::Instant;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn unit(&mut self) -> f64 {
        self.next() as f64 / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        (0..12).map(|_| self.unit()).sum::<f64>() - 6.0
    }
}

const LEVEL: i32 = 19;

fn z(b: &[u8]) -> usize {
    zstd::bulk::compress(b, LEVEL).unwrap().len()
}

fn zctx(b: &[u8], ctx: &[u8]) -> usize {
    let mut c = zstd::bulk::Compressor::with_dictionary(LEVEL, ctx).unwrap();
    c.compress(b).unwrap().len()
}

/// Byte planes of `w`-byte values (E410's split for w = 4).
fn planes(b: &[u8], w: usize) -> Vec<u8> {
    let n = b.len() / w;
    let mut out = vec![0u8; b.len()];
    for i in 0..n {
        for j in 0..w {
            out[j * n + i] = b[i * w + j];
        }
    }
    out[w * n..].copy_from_slice(&b[w * n..]);
    out
}

fn unplanes(p: &[u8], w: usize) -> Vec<u8> {
    let n = p.len() / w;
    let mut out = vec![0u8; p.len()];
    for i in 0..n {
        for j in 0..w {
            out[i * w + j] = p[j * n + i];
        }
    }
    out[w * n..].copy_from_slice(&p[w * n..]);
    out
}

fn xor(a: &[u8], base: &[u8]) -> Vec<u8> {
    a.iter()
        .zip(base.iter().chain(std::iter::repeat(&0)))
        .map(|(x, y)| x ^ y)
        .collect()
}

/// `a - base` as little-endian unsigned integers of `w` bytes (wrapping),
/// zigzagged so small negative differences have small high bytes.
fn sub(a: &[u8], base: &[u8], w: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len());
    let n = a.len() / w;
    for i in 0..n {
        let get = |s: &[u8]| -> u64 {
            let mut v = 0u64;
            for j in 0..w {
                v |= u64::from(*s.get(i * w + j).unwrap_or(&0)) << (8 * j);
            }
            v
        };
        let bits = 8 * w as u32;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let d = get(a).wrapping_sub(get(base)) & mask;
        // Sign-extend from `bits`, then zigzag.
        let sd = ((d << (64 - bits)) as i64) >> (64 - bits);
        let zz = ((sd << 1) ^ (sd >> 63)) as u64 & mask;
        for j in 0..w {
            out.push((zz >> (8 * j)) as u8);
        }
    }
    out.extend_from_slice(&a[n * w..]);
    out
}

fn unsub(d: &[u8], base: &[u8], w: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let n = d.len() / w;
    let bits = 8 * w as u32;
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    for i in 0..n {
        let get = |s: &[u8]| -> u64 {
            let mut v = 0u64;
            for j in 0..w {
                v |= u64::from(*s.get(i * w + j).unwrap_or(&0)) << (8 * j);
            }
            v
        };
        let zz = get(d);
        let sd = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
        let v = get(base).wrapping_add(sd as u64) & mask;
        for j in 0..w {
            out.push((v >> (8 * j)) as u8);
        }
    }
    out.extend_from_slice(&d[n * w..]);
    out
}

fn f32b(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn bf16b(v: &[f32]) -> Vec<u8> {
    v.iter()
        .flat_map(|x| {
            // Round to nearest even on the top 16 bits.
            let b = x.to_bits();
            let r = b.wrapping_add(0x7fff + ((b >> 16) & 1)) >> 16;
            (r as u16).to_le_bytes()
        })
        .collect()
}

/// A series: (name, value width, versions of each content).
type Series = (&'static str, usize, Vec<Vec<Vec<u8>>>);

fn series(quick: bool) -> Vec<Series> {
    let mut r = Lcg(463);
    let shapes = [65536usize, 262144, 262144, 262144, 131072, 65536, 1024, 256];
    let steps = if quick { 6 } else { 20 };
    let ckpt = |r: &mut Lcg, step: f64, rows_frac: f64| -> Vec<Vec<Vec<f32>>> {
        let mut w: Vec<Vec<f32>> = shapes
            .iter()
            .map(|&n| (0..n).map(|_| (r.normal() * 0.02) as f32).collect())
            .collect();
        let mut out: Vec<Vec<Vec<f32>>> = vec![Vec::new(); shapes.len()];
        for _ in 0..steps {
            for (t, o) in w.iter_mut().zip(&mut out) {
                let row = 256.min(t.len());
                for (ri, chunk) in t.chunks_mut(row).enumerate() {
                    let pick = rows_frac >= 1.0
                        || ((ri as u64).wrapping_mul(2654435761) % 1000) as f64 / 1000.0
                            < rows_frac;
                    if pick {
                        for x in chunk.iter_mut() {
                            *x += (r.normal() * step) as f32;
                        }
                    }
                }
                o.push(t.clone());
            }
        }
        out
    };
    let mut all: Vec<Series> = Vec::new();
    let a = ckpt(&mut r, 1e-4, 1.0);
    all.push((
        "ckpt-f32",
        4,
        a.iter()
            .map(|vs| vs.iter().map(|v| f32b(v)).collect())
            .collect(),
    ));
    all.push((
        "ckpt-bf16",
        2,
        a.iter()
            .map(|vs| vs.iter().map(|v| bf16b(v)).collect())
            .collect(),
    ));
    let b = ckpt(&mut r, 1e-3, 1.0);
    all.push((
        "ckpt-f32-adam",
        4,
        b.iter()
            .map(|vs| vs.iter().map(|v| f32b(v)).collect())
            .collect(),
    ));
    let c = ckpt(&mut r, 1e-3, 0.05);
    all.push((
        "finetune-f32",
        4,
        c.iter()
            .map(|vs| vs.iter().map(|v| f32b(v)).collect())
            .collect(),
    ));
    // A mass-spring chain, velocity Verlet.
    let n = 4096;
    let (mut x, mut v): (Vec<f64>, Vec<f64>) = (
        (0..n).map(|i| i as f64 + 0.1 * r.normal()).collect(),
        vec![0.0; n],
    );
    let (k, dt) = (1.0, 0.01);
    let force = |x: &[f64]| -> Vec<f64> {
        (0..x.len())
            .map(|i| {
                let l = if i > 0 { x[i] - x[i - 1] - 1.0 } else { 0.0 };
                let rr = if i + 1 < x.len() {
                    x[i + 1] - x[i] - 1.0
                } else {
                    0.0
                };
                k * (rr - l)
            })
            .collect()
    };
    let mut states = Vec::new();
    let mut f = force(&x);
    for _ in 0..(if quick { 10 } else { 40 }) {
        for _ in 0..10 {
            for i in 0..n {
                v[i] += 0.5 * dt * f[i];
                x[i] += dt * v[i];
            }
            f = force(&x);
            for i in 0..n {
                v[i] += 0.5 * dt * f[i];
            }
        }
        let s: Vec<u8> = x.iter().chain(&v).flat_map(|a| a.to_le_bytes()).collect();
        states.push(s);
    }
    all.push(("states-f64", 8, vec![states]));
    // Vectors re-embedded by a drifting model.
    let mut vecs: Vec<f32> = (0..2000 * 384).map(|_| r.normal() as f32).collect();
    let mut versions = Vec::new();
    for _ in 0..(if quick { 4 } else { 10 }) {
        for row in vecs.chunks_mut(384) {
            for a in row.iter_mut() {
                *a += (r.normal() * 0.002) as f32;
            }
            let nn = row.iter().map(|a| a * a).sum::<f32>().sqrt();
            row.iter_mut().for_each(|a| *a /= nn);
        }
        versions.push(f32b(&vecs));
    }
    all.push(("vectors-f32", 4, vec![versions]));
    all
}

fn main() {
    let quick = std::env::args().any(|a| a == "quick");
    println!(
        "| series | versions after the first | raw | zstd | planes (V) | frame on the earlier (Q) | XOR + planes, chain | XOR + planes, base 5 | sub + planes, chain | sub + planes, base 5 | XOR + planes + Q, chain |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    for (name, w, contents) in series(quick) {
        let t = Instant::now();
        let mut s = [0usize; 10];
        let mut versions = 0;
        for vs in &contents {
            for (i, cur) in vs.iter().enumerate().skip(1) {
                versions += 1;
                let prev = &vs[i - 1];
                let base5 = &vs[i - 1 - (i - 1) % 5];
                s[0] += cur.len();
                s[1] += z(cur);
                s[2] += z(&planes(cur, w));
                s[3] += zctx(cur, prev);
                let xp = planes(&xor(cur, prev), w);
                assert_eq!(&xor(&unplanes(&xp, w), prev), cur);
                s[4] += z(&xp);
                s[5] += z(&planes(&xor(cur, base5), w));
                let sp = planes(&sub(cur, prev, w), w);
                assert_eq!(&unsub(&unplanes(&sp, w), prev, w), cur);
                s[6] += z(&sp);
                let sb = sub(cur, base5, w);
                assert_eq!(&unsub(&sb, base5, w), cur);
                s[7] += z(&planes(&sb, w));
                s[8] += zctx(&xp, &planes(prev, w));
            }
        }
        let mb = |b: usize| {
            format!(
                "{:.2} MB ({:.0}%)",
                b as f64 / 1e6,
                100.0 * b as f64 / s[0] as f64
            )
        };
        println!(
            "| {name} | {versions} | {:.2} MB | {} | {} | {} | {} | {} | {} | {} | {} |",
            s[0] as f64 / 1e6,
            mb(s[1]),
            mb(s[2]),
            mb(s[3]),
            mb(s[4]),
            mb(s[5]),
            mb(s[6]),
            mb(s[7]),
            mb(s[8]),
        );
        eprintln!("{name}: {:.1} s", t.elapsed().as_secs_f64());
    }
    if std::env::args().any(|a| a == "store") {
        store(quick);
    }
}

/// The series through the store: every version committed, then one
/// repack, with E410's planes on and the float delta option off and on.
/// Stored bytes are every stored encoding (trees and commits too, the same
/// both ways); reads are every content of every version, median of 3.
fn store(quick: bool) {
    use ikam_kernel::{Edit, MemStore, Repo, Store};
    println!();
    println!(
        "| series | option | stored MB | of planes alone | F encodings | repack s | read all ms |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for (name, _, contents) in series(quick) {
        let mut plain = 0usize;
        for (label, deltas) in [
            ("planes (V), today", false),
            ("planes + float deltas (F)", true),
        ] {
            let mut repo = Repo::new(MemStore::default());
            repo.float_planes = true;
            repo.float_deltas = deltas;
            let mut all = Vec::new();
            for v in 0..contents[0].len() {
                let edits: Vec<_> = (contents.iter().enumerate())
                    .map(|(t, vs)| {
                        let id = repo.put_content(&vs[v]).unwrap().id;
                        all.push((id, vs[v].len()));
                        Edit::Put {
                            path: format!("t{t}"),
                            id,
                        }
                    })
                    .collect();
                let tree = repo.edit_tree(None, &edits).unwrap();
                repo.commit("main", tree, &format!("v{v}")).unwrap();
            }
            let t = Instant::now();
            repo.repack().unwrap();
            let repack_s = t.elapsed().as_secs_f64();
            let st = repo.store();
            let ids = st.ids().unwrap();
            let bytes: usize = ids.iter().map(|id| st.read(id).unwrap().len()).sum();
            let f = (ids.iter())
                .filter(|id| st.read(id).unwrap()[0] == b'F')
                .count();
            let mut reads: Vec<f64> = (0..3)
                .map(|_| {
                    let t = Instant::now();
                    for (id, len) in &all {
                        assert_eq!(repo.read_content(id).unwrap().len(), *len);
                    }
                    t.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            reads.sort_by(f64::total_cmp);
            assert!(repo.fsck_deep().unwrap().is_empty());
            if !deltas {
                plain = bytes;
            }
            println!(
                "| {name} | {label} | {:.2} | {:.0}% | {f} | {repack_s:.1} | {:.0} |",
                bytes as f64 / 1e6,
                100.0 * bytes as f64 / plain as f64,
                reads[1]
            );
        }
    }
}
