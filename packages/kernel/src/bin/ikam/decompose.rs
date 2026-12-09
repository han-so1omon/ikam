//! Decompositions of a graph (E622): many ways of breaking one graph
//! down, set side by side, scored, and swapped by configuration.
//!
//! Semantics is the compression mechanism: what a node is (its type, its
//! part, what it links to) says what it resembles, and nodes that resemble
//! each other compress together. A store usually has one fixed way of
//! cutting things up. Here a decomposition is a list of rules in the
//! studio spec (`studio.decompose.NAME.by`), read left to right, each
//! cutting the groups the rules before it made:
//!
//! - `whole`: one group; `node`: a group per node;
//! - `part`: the part a node belongs to (E620), or its folder outside any
//!   part, so each part packs as a graph of its own (the single-type
//!   baseline);
//! - `type`: the node's semantic type (E621: `place`, `operation`, `csv`);
//! - `folder` or `folder:N`: the first N folders of its label (1 if not
//!   given); `ext`: its extension;
//! - `component` or `component:REL|REL`: the nodes joined by links of
//!   those relations (any, if none named);
//! - `store`: as the store keeps a graph today, every fragment alone and
//!   the node lists cut in label order into chunks of about 16 KiB.
//!
//! Each may set `max` (a group over this many bytes is cut, in label
//! order, so one edit never repacks more), `cut: ir` (fragments in a
//! group are split into line templates and cells first, E192, so a
//! template is stored once for every table and number column in the
//! group) and `level` (zstd's). A new decomposition is a new list, with
//! no code. `studio.decompose.choose` picks the one in use: `pick` names
//! it, or `auto` takes the best on the last scoring, weighed by `weights`
//! (`bytes`, `edit`, `read`).
//!
//! Scores, for one graph: `packed`, the bytes of every group compressed;
//! `edit`, the bytes repacked when one node changes, on average over the
//! nodes; `read`, the bytes unpacked to load one part (or folder outside
//! any), on average over them. [`pack`] and [`unpack`] round-trip every
//! node and fragment byte for byte, so a score is a score of something
//! real.
//!
//! Off by default: nothing is scored or packed unless asked.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ikam_kernel::ir;
use ikam_kernel::spec::Value;

use crate::studiospec::{list, num, pairs, text};

/// Where decompositions are configured in a studio spec.
pub const LEAD: &str = "studio.decompose.";

/// One node, as the decompositions see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rec {
    pub label: String,
    /// E621: its semantic type.
    pub ty: String,
    /// Its part (E620), or its folder when it is in none.
    pub part: String,
    /// Its links: relation and the label linked to.
    pub links: Vec<(String, String)>,
    /// The node itself (label and edges) as bytes.
    pub node: Vec<u8>,
    /// Its fragment's bytes, and its content id where it has one (the
    /// store keeps a shared fragment once).
    pub frag: Vec<u8>,
    pub frag_id: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Rule {
    Whole,
    Node,
    Part,
    Type,
    Ext,
    Folder(usize),
    Component(Vec<String>),
    Store,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decomp {
    pub name: String,
    pub by: Vec<Rule>,
    pub max: Option<usize>,
    pub ir: bool,
    pub level: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choose {
    pub pick: String,
    pub weights: Vec<(String, f64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub decomps: Vec<Decomp>,
    pub choose: Choose,
}

fn rule(key: &str, w: &str) -> Result<Rule, String> {
    let (head, arg) = w.split_once(':').map_or((w, None), |(a, b)| (a, Some(b)));
    Ok(match (head, arg) {
        ("whole", None) => Rule::Whole,
        ("node", None) => Rule::Node,
        ("part", None) => Rule::Part,
        ("type", None) => Rule::Type,
        ("ext", None) => Rule::Ext,
        ("store", None) => Rule::Store,
        ("folder", None) => Rule::Folder(1),
        ("folder", Some(n)) => Rule::Folder(
            n.parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("{key}: folder:N takes a whole number, 1 or more"))?,
        ),
        ("component", None) => Rule::Component(Vec::new()),
        ("component", Some(rs)) => Rule::Component(rs.split('|').map(str::to_string).collect()),
        _ => {
            return Err(format!(
                "{key}: {w} is not one of whole, node, part, type, ext, folder[:N], \
                 component[:REL|REL], store"
            ));
        }
    })
}

type Fields<'a> = BTreeMap<String, (String, &'a Value)>;

fn choose(f: Fields) -> Result<Choose, String> {
    let mut c = Choose {
        pick: "store".into(),
        weights: vec![
            ("bytes".into(), 1.0),
            ("edit".into(), 1.0),
            ("read".into(), 1.0),
        ],
    };
    for (field, (key, v)) in f {
        match field.as_str() {
            "pick" => c.pick = text(v).ok_or_else(|| format!("{key}: a name"))?,
            "weights" => {
                c.weights = pairs(&key, v)?
                    .into_iter()
                    .map(|(k, w)| {
                        let w: f64 = w.parse().map_err(|_| format!("{key}: {k}={w}"))?;
                        match k.as_str() {
                            "bytes" | "edit" | "read" => Ok((k, w)),
                            _ => Err(format!("{key}: {k} is not bytes, edit or read")),
                        }
                    })
                    .collect::<Result<_, String>>()?
            }
            _ => return Err(format!("{key}: not one of pick, weights")),
        }
    }
    Ok(c)
}

fn decomp(name: &str, f: Fields) -> Result<Decomp, String> {
    let mut d = Decomp {
        name: name.to_string(),
        by: Vec::new(),
        max: None,
        ir: false,
        level: 3,
    };
    for (field, (key, v)) in f {
        match field.as_str() {
            "by" => {
                d.by = list(&key, v)?
                    .iter()
                    .map(|w| rule(&key, w))
                    .collect::<Result<_, _>>()?
            }
            "max" => d.max = Some(num(&key, v)? as usize),
            "level" => d.level = num(&key, v)? as i32,
            "cut" => match text(v).as_deref() {
                Some("ir") => d.ir = true,
                Some("plain") => d.ir = false,
                _ => return Err(format!("{key}: ir or plain")),
            },
            "off" => {}
            _ => return Err(format!("{key}: not one of by, max, cut, level, off")),
        }
    }
    if d.by.is_empty() {
        return Err(format!("{LEAD}{name}.by: at least one rule"));
    }
    if d.by.contains(&Rule::Store) && d.by.len() > 1 {
        return Err(format!("{LEAD}{name}.by: store stands alone"));
    }
    Ok(d)
}

/// The decompositions and the choice in a studio spec's entries.
pub fn load(all: &BTreeMap<String, Value>) -> Result<Spec, String> {
    let mut by_name: BTreeMap<String, Fields> = BTreeMap::new();
    for (k, v) in all
        .range(LEAD.to_string()..)
        .take_while(|(k, _)| k.starts_with(LEAD))
    {
        let Some((name, field)) = k[LEAD.len()..].split_once('.') else {
            return Err(format!("{k}: keys are {LEAD}<name>.<field>"));
        };
        by_name
            .entry(name.to_string())
            .or_default()
            .insert(field.to_string(), (k.clone(), v));
    }
    let mut c = choose(BTreeMap::new())?;
    let mut decomps = Vec::new();
    for (name, f) in by_name {
        if name == "choose" {
            c = choose(f)?;
        } else if !matches!(f.get("off"), Some((_, Value::Bool(true)))) {
            decomps.push(decomp(&name, f)?);
        }
    }
    if c.pick != "auto" && !decomps.iter().any(|d| d.name == c.pick) {
        return Err(format!(
            "{LEAD}choose.pick: {} is not auto or a decomposition",
            c.pick
        ));
    }
    Ok(Spec { decomps, choose: c })
}

fn ext(label: &str) -> &str {
    let last = label.rsplit('/').next().unwrap_or(label);
    last.rsplit_once('.').map_or("", |(_, e)| e)
}

/// The first `n` folders of `label`.
fn folder(label: &str, n: usize) -> String {
    let mut end = 0;
    for (i, _) in label.match_indices('/').take(n) {
        end = i + 1;
    }
    label[..end].to_string()
}

/// Union-find over the links whose relation is in `rels` (any if empty):
/// each node's component, as the index of the least label in it.
fn components(recs: &[Rec], rels: &[String]) -> Vec<usize> {
    let at: HashMap<&str, usize> = recs
        .iter()
        .enumerate()
        .map(|(i, r)| (r.label.as_str(), i))
        .collect();
    let mut up: Vec<usize> = (0..recs.len()).collect();
    fn find(up: &mut [usize], mut x: usize) -> usize {
        while up[x] != x {
            up[x] = up[up[x]];
            x = up[x];
        }
        x
    }
    for (i, r) in recs.iter().enumerate() {
        for (rel, to) in &r.links {
            if !rels.is_empty() && !rels.contains(rel) {
                continue;
            }
            if let Some(&j) = at.get(to.as_str()) {
                let (a, b) = (find(&mut up, i), find(&mut up, j));
                up[a.max(b)] = a.min(b);
            }
        }
    }
    (0..recs.len()).map(|i| find(&mut up, i)).collect()
}

/// The groups `d` cuts `recs` (in label order) into, each a list of
/// indices in label order.
pub fn groups(d: &Decomp, recs: &[Rec]) -> Vec<Vec<usize>> {
    let comps: Vec<Option<Vec<usize>>> =
        d.by.iter()
            .map(|r| match r {
                Rule::Component(rels) => Some(components(recs, rels)),
                _ => None,
            })
            .collect();
    let mut by_key: BTreeMap<Vec<String>, Vec<usize>> = BTreeMap::new();
    for (i, r) in recs.iter().enumerate() {
        let key =
            d.by.iter()
                .zip(&comps)
                .map(|(rule, comp)| match rule {
                    Rule::Whole | Rule::Store => String::new(),
                    Rule::Node => r.label.clone(),
                    Rule::Part => r.part.clone(),
                    Rule::Type => r.ty.clone(),
                    Rule::Ext => ext(&r.label).to_string(),
                    Rule::Folder(n) => folder(&r.label, *n),
                    Rule::Component(_) => recs[comp.as_ref().expect("made")[i]].label.clone(),
                })
                .collect();
        by_key.entry(key).or_default().push(i);
    }
    let mut out = Vec::new();
    for g in by_key.into_values() {
        let Some(max) = d.max else {
            out.push(g);
            continue;
        };
        let mut run = Vec::new();
        let mut size = 0;
        for i in g {
            let n = recs[i].node.len() + recs[i].frag.len();
            if !run.is_empty() && size + n > max {
                out.push(std::mem::take(&mut run));
                size = 0;
            }
            run.push(i);
            size += n;
        }
        if !run.is_empty() {
            out.push(run);
        }
    }
    out
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn short() -> String {
    "a packed group is cut short".into()
}

fn get_bytes<'a>(b: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let n = u32::from_le_bytes(b.get(..4).ok_or_else(short)?.try_into().unwrap()) as usize;
    let out = b.get(4..4 + n).ok_or_else(short)?;
    *b = &b[4 + n..];
    Ok(out)
}

/// The IR's options for fragments cut into templates and cells.
fn ir_options() -> ir::Options {
    ir::Options {
        columns: true,
        numbers: true,
        prose: true,
        ..Default::default()
    }
}

/// One group as bytes, before compression: the nodes, then the fragments
/// (as they are, or cut by the IR).
fn frame(d: &Decomp, recs: &[Rec], g: &[usize]) -> Vec<u8> {
    let mut out = vec![u8::from(d.ir)];
    out.extend_from_slice(&(g.len() as u32).to_le_bytes());
    for &i in g {
        put_bytes(&mut out, recs[i].label.as_bytes());
        put_bytes(&mut out, &recs[i].node);
    }
    if d.ir {
        let files: Vec<(String, Vec<u8>)> = g
            .iter()
            .map(|&i| (recs[i].label.clone(), recs[i].frag.clone()))
            .collect();
        out.extend_from_slice(&ir::pack(&ir::encode(&files, ir_options())));
    } else {
        for &i in g {
            put_bytes(&mut out, &recs[i].frag);
        }
    }
    out
}

fn zstd(b: &[u8], level: i32) -> Vec<u8> {
    zstd::bulk::compress(b, level).expect("zstd compresses any bytes")
}

/// A graph packed by one decomposition: each group compressed.
#[derive(Clone, Debug, PartialEq)]
pub struct Packed {
    pub groups: Vec<Vec<u8>>,
}

/// `recs` packed by `d` (`store` packs as one group: it measures the store
/// as it is rather than laying a graph out).
pub fn pack(d: &Decomp, recs: &[Rec]) -> Packed {
    Packed {
        groups: groups(d, recs)
            .iter()
            .map(|g| zstd(&frame(d, recs, g), d.level))
            .collect(),
    }
}

/// One node back from a pack: its label, node bytes and fragment.
pub type Unpacked = (String, Vec<u8>, Vec<u8>);

/// Every node back from a pack, in label order.
pub fn unpack(p: &Packed) -> Result<Vec<Unpacked>, String> {
    let mut out = Vec::new();
    for g in &p.groups {
        let raw = zstd::stream::decode_all(&g[..]).map_err(|e| e.to_string())?;
        let mut b = &raw[..];
        let ir_cut = *b.first().ok_or_else(short)? == 1;
        let n = u32::from_le_bytes(b.get(1..5).ok_or_else(short)?.try_into().unwrap()) as usize;
        b = &b[5..];
        let mut nodes = Vec::with_capacity(n);
        for _ in 0..n {
            let label =
                String::from_utf8(get_bytes(&mut b)?.to_vec()).map_err(|e| e.to_string())?;
            nodes.push((label, get_bytes(&mut b)?.to_vec()));
        }
        let frags: Vec<Vec<u8>> = if ir_cut {
            let parts = ir::unpack(b).map_err(|e| e.to_string())?;
            ir::decode(&parts)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|(_, f)| f)
                .collect()
        } else {
            (0..n)
                .map(|_| get_bytes(&mut b).map(<[u8]>::to_vec))
                .collect::<Result<_, _>>()?
        };
        if frags.len() != n {
            return Err("a packed group lost a fragment".into());
        }
        out.extend(nodes.into_iter().zip(frags).map(|((l, nb), f)| (l, nb, f)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Whether `recs` packed by `d` unpack to every node and fragment as it
/// was, byte for byte.
pub fn round_trips(d: &Decomp, recs: &[Rec]) -> Result<(), String> {
    let back = unpack(&pack(d, recs))?;
    if back.len() != recs.len() {
        return Err(format!("{} nodes came back of {}", back.len(), recs.len()));
    }
    match back
        .iter()
        .zip(recs)
        .find(|((l, nb, f), r)| *l != r.label || *nb != r.node || *f != r.frag)
    {
        Some((_, r)) => Err(format!("{} came back changed", r.label)),
        None => Ok(()),
    }
}

/// How one decomposition does on one graph.
#[derive(Clone, Debug, PartialEq)]
pub struct Score {
    pub name: String,
    pub groups: usize,
    pub raw: usize,
    pub packed: usize,
    pub edit: f64,
    pub read: f64,
    pub ms: f64,
}

/// Bytes a group costs in the directory that finds it (its key and id).
const ENTRY: usize = 40;

/// The node lists' chunk size in the `store` measure.
const CHUNK: usize = 16 * 1024;

/// What a measure gives: packed bytes, groups, the read cost of each
/// unit, and the mean edit cost.
type Measured = (usize, usize, Vec<f64>, f64);

/// The store as it is: each distinct fragment compressed alone, and the
/// node lists cut in label order into chunks.
fn score_store(d: &Decomp, recs: &[Rec], units: &[Vec<usize>]) -> Measured {
    let mut frag_cost: HashMap<[u8; 32], usize> = HashMap::new();
    let mut each = vec![0usize; recs.len()];
    let mut packed = 0;
    for (i, r) in recs.iter().enumerate() {
        let id = r
            .frag_id
            .unwrap_or_else(|| *ikam_kernel::Id::of_content(&r.frag).as_bytes());
        each[i] = *frag_cost.entry(id).or_insert_with(|| {
            let c = zstd(&r.frag, d.level).len() + ENTRY;
            packed += c;
            c
        });
    }
    let mut chunk_of = vec![0usize; recs.len()];
    let mut chunks: Vec<usize> = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (i, r) in recs.iter().enumerate() {
        size += r.node.len();
        if size >= CHUNK || i + 1 == recs.len() {
            let raw: Vec<u8> = recs[start..=i]
                .iter()
                .flat_map(|r| r.node.clone())
                .collect();
            chunk_of[start..=i].fill(chunks.len());
            chunks.push(zstd(&raw, d.level).len() + ENTRY);
            start = i + 1;
            size = 0;
        }
    }
    packed += chunks.iter().sum::<usize>();
    let edit = (0..recs.len())
        .map(|i| (each[i] + chunks[chunk_of[i]]) as f64)
        .sum::<f64>()
        / recs.len().max(1) as f64;
    let read = units
        .iter()
        .map(|u| {
            let cs: BTreeSet<usize> = u.iter().map(|&i| chunk_of[i]).collect();
            let frags: usize = u.iter().map(|&i| each[i]).sum();
            (frags + cs.iter().map(|&c| chunks[c]).sum::<usize>()) as f64
        })
        .collect();
    (packed, chunks.len() + frag_cost.len(), read, edit)
}

/// The units a read is scored over: every part (or folder outside one).
fn units(recs: &[Rec]) -> Vec<Vec<usize>> {
    let mut m: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, r) in recs.iter().enumerate() {
        m.entry(r.part.as_str()).or_default().push(i);
    }
    m.into_values().collect()
}

/// Score `d` on `recs` (in label order).
pub fn score(d: &Decomp, recs: &[Rec]) -> Score {
    let t = std::time::Instant::now();
    let units = units(recs);
    let raw: usize = recs.iter().map(|r| r.node.len() + r.frag.len()).sum();
    let (packed, groups, read, edit) = if d.by == [Rule::Store] {
        score_store(d, recs, &units)
    } else {
        let gs = groups(d, recs);
        let mut group_of = vec![0usize; recs.len()];
        let mut cost = Vec::with_capacity(gs.len());
        for (gi, g) in gs.iter().enumerate() {
            for &i in g {
                group_of[i] = gi;
            }
            cost.push(zstd(&frame(d, recs, g), d.level).len() + ENTRY);
        }
        let edit = group_of.iter().map(|&g| cost[g] as f64).sum::<f64>() / recs.len().max(1) as f64;
        let read = units
            .iter()
            .map(|u| {
                let gs: BTreeSet<usize> = u.iter().map(|&i| group_of[i]).collect();
                gs.iter().map(|&g| cost[g]).sum::<usize>() as f64
            })
            .collect();
        (cost.iter().sum(), gs.len(), read, edit)
    };
    let read = read.iter().sum::<f64>() / read.len().max(1) as f64;
    Score {
        name: d.name.clone(),
        groups,
        raw,
        packed,
        edit,
        read,
        ms: t.elapsed().as_secs_f64() * 1000.0,
    }
}

/// The decomposition `choose` takes from `scores`: the one it names, or
/// with `auto` the least weighed sum of each score over the best of its
/// kind.
pub fn best<'a>(scores: &'a [Score], choose: &Choose) -> Option<&'a Score> {
    if choose.pick != "auto" {
        return scores.iter().find(|s| s.name == choose.pick);
    }
    let low = |f: fn(&Score) -> f64| scores.iter().map(f).fold(f64::INFINITY, f64::min).max(1.0);
    let (b, e, r) = (low(|s| s.packed as f64), low(|s| s.edit), low(|s| s.read));
    let w = |k: &str| {
        choose
            .weights
            .iter()
            .find(|(n, _)| n == k)
            .map_or(0.0, |(_, w)| *w)
    };
    let weigh = |s: &Score| {
        w("bytes") * s.packed as f64 / b + w("edit") * s.edit / e + w("read") * s.read / r
    };
    scores.iter().min_by(|x, y| weigh(x).total_cmp(&weigh(y)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(label: &str, ty: &str, part: &str, links: &[(&str, &str)], frag: &str) -> Rec {
        Rec {
            label: label.into(),
            ty: ty.into(),
            part: part.into(),
            links: links
                .iter()
                .map(|(r, t)| (r.to_string(), t.to_string()))
                .collect(),
            node: format!("{label}\n").into_bytes(),
            frag: frag.as_bytes().to_vec(),
            frag_id: None,
        }
    }

    fn sample() -> Vec<Rec> {
        let mut recs = vec![
            rec("a/p/x", "place", "a/", &[], "place x 1\n"),
            rec(
                "a/t/go",
                "transition",
                "a/",
                &[("consumes", "a/p/x")],
                "transition go pure: x -> y\n",
            ),
            rec(
                "b/data.csv",
                "csv",
                "b/",
                &[],
                "Site,Q3\nNorth,165\nHill,81\n",
            ),
            rec(
                "b/more.csv",
                "csv",
                "b/",
                &[],
                "Site,Q3\nNorth,170\nHill,90\n",
            ),
            rec(
                "c/op/sum",
                "operation",
                "c/",
                &[("reads", "b/data.csv")],
                "sum\ncol=Q3\nin=data\n",
            ),
        ];
        recs.sort_by(|a, b| a.label.cmp(&b.label));
        recs
    }

    fn d(name: &str, by: Vec<Rule>, ir: bool) -> Decomp {
        Decomp {
            name: name.into(),
            by,
            max: None,
            ir,
            level: 3,
        }
    }

    #[test]
    fn rules_cut_groups_and_every_pack_round_trips() {
        let recs = sample();
        let names = |g: Vec<Vec<usize>>| -> Vec<Vec<String>> {
            g.iter()
                .map(|g| g.iter().map(|&i| recs[i].label.clone()).collect())
                .collect()
        };
        assert_eq!(groups(&d("w", vec![Rule::Whole], false), &recs).len(), 1);
        assert_eq!(groups(&d("n", vec![Rule::Node], false), &recs).len(), 5);
        assert_eq!(
            names(groups(&d("t", vec![Rule::Type], false), &recs))[0],
            ["b/data.csv", "b/more.csv"]
        );
        // Linked by `reads`: the operation and the data it reads.
        let linked = names(groups(
            &d("c", vec![Rule::Component(vec!["reads".into()])], false),
            &recs,
        ));
        assert!(
            linked.contains(&vec!["b/data.csv".to_string(), "c/op/sum".to_string()]),
            "{linked:?}"
        );
        // Rules compose: part, then type.
        assert_eq!(
            groups(&d("pt", vec![Rule::Part, Rule::Type], false), &recs).len(),
            4
        );
        assert_eq!(folder("a/b/c", 1), "a/");
        assert_eq!(folder("a/b/c", 5), "a/b/");
        assert_eq!(folder("top", 1), "");
        let mut max = d("m", vec![Rule::Whole], false);
        max.max = Some(40);
        assert!(groups(&max, &recs).len() > 1);
        let want: Vec<Unpacked> = recs
            .iter()
            .map(|r| (r.label.clone(), r.node.clone(), r.frag.clone()))
            .collect();
        for dec in [
            d("w", vec![Rule::Whole], false),
            d("t", vec![Rule::Type], true),
            d("pt", vec![Rule::Part, Rule::Type], true),
            max,
        ] {
            assert_eq!(unpack(&pack(&dec, &recs)).unwrap(), want, "{}", dec.name);
        }
    }

    #[test]
    fn scores_are_weighed_and_a_pick_is_swapped_by_name() {
        let recs = sample();
        let ds = [
            d("store", vec![Rule::Store], false),
            d("whole", vec![Rule::Whole], false),
            d("node", vec![Rule::Node], false),
        ];
        let scores: Vec<Score> = ds.iter().map(|x| score(x, &recs)).collect();
        let s = |n: &str| scores.iter().find(|x| x.name == n).unwrap();
        // One group compresses best and costs most to edit.
        assert!(s("whole").packed < s("node").packed);
        assert!(s("whole").edit > s("node").edit);
        let mut c = Choose {
            pick: "node".into(),
            weights: vec![("bytes".into(), 1.0)],
        };
        assert_eq!(best(&scores, &c).unwrap().name, "node");
        c.pick = "auto".into();
        assert_eq!(best(&scores, &c).unwrap().name, "whole");
        c.weights = vec![("edit".into(), 1.0)];
        assert_ne!(best(&scores, &c).unwrap().name, "whole");
    }
}
