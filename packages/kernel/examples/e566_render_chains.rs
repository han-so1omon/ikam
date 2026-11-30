//! E566/E567 bench: artifacts drawn as render chains over shared
//! fragments, and what one edit costs (synthetic project, no real data).
//!
//! A project of 200 sales rows, 20 paragraphs and some designs draws 61
//! artifacts: a report page in 10 design options (each a table, a bar
//! chart and a total over all rows, and a paragraph), 50 cards (one row
//! each, its name through a WASM step) and a deck joining the cards. Each
//! edit below changes one fact (a data point, a paragraph, an op's
//! parameter, a template, a WASM module, an edge, a node), and for each:
//! - redraw: re-lower the spec, then `redraw` from the last draw;
//! - full: `draw` of the new graph from nothing, after the redraw (every
//!   step is in the ledger, so this is the walk over all nodes);
//! - cold: a fresh store with the same files: lower and draw;
//! - copies: the same edit made by rewriting every artifact that shows the
//!   fact, kept as its own file in a store of plain copies.
//!
//! Checks after each edit: the redraw equals the cold draw (every artifact
//! id), and no artifact outside the edit's reach changed.
//!
//! Run: cargo run --release --example e566_render_chains [runs]
//! With `E566_KEEP=parts`, filled templates are kept as parts.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use ikam_kernel::artifacts::{self, Chain, Drawn};
use ikam_kernel::spec::Local;
use ikam_kernel::{Edit, Id, MemStore, Object, Repo};

const ROWS: usize = 200;
const CARDS: usize = 50;
const OPTIONS: usize = 10;
const PARAS: usize = 20;

struct Project {
    repo: Repo<MemStore>,
    files: BTreeMap<String, Vec<u8>>,
    spec: String,
}

fn tree(repo: &Repo<MemStore>) -> Option<Id> {
    let c = repo.resolve("main").ok()?;
    match repo.get(&c).unwrap() {
        Object::Commit(c) => Some(c.tree),
        _ => unreachable!(),
    }
}

fn write(repo: &mut Repo<MemStore>, files: &BTreeMap<String, Vec<u8>>) {
    let mut edits = Vec::new();
    for (path, bytes) in files {
        let id = repo.put_content(bytes).unwrap().id;
        edits.push(Edit::Put {
            path: path.clone(),
            id,
        });
    }
    let t = repo.edit_tree(tree(repo), &edits).unwrap();
    repo.commit("main", t, "files").unwrap();
}

/// `E566_KEEP=parts` keeps every `slots` op's output as parts (a render
/// of the template's pieces and its inputs) instead of new bytes.
fn lower(repo: &mut Repo<MemStore>, spec: &str) -> Id {
    let spec = match std::env::var("E566_KEEP").as_deref() {
        Ok("parts") => spec.replace("{op: slots, in:", "{op: slots, with: {keep: parts}, in:"),
        _ => spec.to_string(),
    };
    artifacts::lower(repo, &Chain::parse(&spec).unwrap(), &mut Local).unwrap()
}

fn files() -> BTreeMap<String, Vec<u8>> {
    let mut f = BTreeMap::new();
    let mut csv = String::from("region,q1,q2\n");
    for i in 0..ROWS {
        csv.push_str(&format!("r{i:03},{},{}\n", 10 + i % 17, 20 + (i * 7) % 31));
    }
    f.insert("data/sales.csv".into(), csv.into_bytes());
    let mut md = String::from("# Quarter\n\n");
    for i in 0..PARAS {
        md.push_str(&format!(
            "Paragraph {i}: sales in region group {i} moved as the table shows, and the notes say why.\n\n"
        ));
    }
    f.insert("notes/summary.md".into(), md.into_bytes());
    for k in 0..OPTIONS {
        f.insert(
            format!("design/option{k}.html"),
            format!(
                "<!doctype html>\n<html><head><style>main{{max-width:{}px}} h1{{font-weight:{}}}</style></head>\n<body><main class=\"option{k}\"><h1>Quarter</h1>\n{{{{intro}}}}<p>Total: {{{{total}}}}</p>\n{{{{chart}}}}{{{{table}}}}</main></body></html>\n",
                640 + 40 * k,
                300 + 100 * (k % 5)
            )
            .into_bytes(),
        );
    }
    f.insert(
        "design/card.html".into(),
        b"<section class=\"card\"><h2>{{name}}</h2><p>Q1 {{q1}}, Q2 {{q2}}</p></section>\n"
            .to_vec(),
    );
    f.insert("ops/shout.wasm".into(), wat::parse_str(UPPER).unwrap());
    f
}

fn spec(extra_nodes: &str, extra_arts: &str, skip_card: Option<usize>) -> String {
    let mut n = String::from(
        "    sales: {from: file:data/sales.csv}\n    header: {from: file:data/sales.csv, select: header}\n    intro_md: {from: file:notes/summary.md, select: \"block:2\"}\n    card_design: {from: file:design/card.html}\n    intro: {op: md-html, in: [intro_md]}\n    table: {op: table-html, in: [sales]}\n    chart: {op: svg-bars, with: {label: region, value: q2}, in: [sales]}\n    total: {op: sum, with: {col: q2}, in: [sales]}\n",
    );
    let mut a = String::new();
    for k in 0..OPTIONS {
        n.push_str(&format!(
            "    o{k}_design: {{from: file:design/option{k}.html}}\n    o{k}: {{op: slots, in: [template=o{k}_design, intro, total, chart, table]}}\n"
        ));
        a.push_str(&format!(
            "    option{k}: {{node: o{k}, to: out/report-{k}.html}}\n"
        ));
    }
    let mut deck = Vec::new();
    for i in 0..CARDS {
        if skip_card == Some(i) {
            continue;
        }
        n.push_str(&format!(
            "    row{i}: {{from: file:data/sales.csv, select: \"row:r{i:03}\"}}\n    name{i}: {{op: field, with: {{name: region}}, in: [header, row{i}]}}\n    shout{i}: {{module: file:ops/shout.wasm, in: [name{i}]}}\n    q1_{i}: {{op: field, with: {{name: q1}}, in: [header, row{i}]}}\n    q2_{i}: {{op: field, with: {{name: q2}}, in: [header, row{i}]}}\n    card{i}: {{op: slots, in: [template=card_design, name=shout{i}, q1=q1_{i}, q2=q2_{i}]}}\n"
        ));
        a.push_str(&format!(
            "    card{i}: {{node: card{i}, to: out/cards/{i:02}.html}}\n"
        ));
        deck.push(format!("card{i}"));
    }
    n.push_str(&format!("    deck: {{join: [{}]}}\n", deck.join(", ")));
    a.push_str("    deck: {node: deck, to: out/deck.html}\n");
    format!(
        "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: quarter\nspec:\n  node:\n{n}{extra_nodes}  artifact:\n{a}{extra_arts}"
    )
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

#[derive(Default, Clone)]
struct Row {
    edit: &'static str,
    nodes: usize,
    visited: usize,
    ran: usize,
    changed: usize,
    redraw_ms: f64,
    lower_ms: f64,
    full_ms: f64,
    cold_ms: f64,
    bytes: usize,
    copy_bytes: usize,
    stale: usize,
    outside: usize,
}

fn run() -> (Vec<Row>, (usize, usize, f64, f64)) {
    let mut p = Project {
        repo: Repo::new(MemStore::default()),
        files: files(),
        spec: spec("", "", None),
    };
    write(&mut p.repo, &p.files);
    let b0 = p.repo.bytes_written;
    let t = Instant::now();
    let root = lower(&mut p.repo, &p.spec);
    let (mut d, _) = artifacts::draw(&mut p.repo, root).unwrap();
    let first_ms = ms(t);
    let chain_bytes = p.repo.bytes_written - b0;
    // Reading every artifact back, as a page server would.
    let t = Instant::now();
    let mut read = 0;
    for (_, id) in d.artifacts().values() {
        read += p.repo.read_content(id).unwrap().len();
    }
    let read_ms = ms(t);
    assert!(read > 0);
    // The same artifacts kept as plain copies.
    let mut copies = Repo::new(MemStore::default());
    let c0 = copies.bytes_written;
    for (_, id) in d.artifacts().values() {
        copies
            .put_content(&p.repo.read_content(id).unwrap())
            .unwrap();
    }
    let copy_store = copies.bytes_written - c0;

    type Change = Box<dyn Fn(&mut Project)>;
    let edit_file = |path: &'static str, from: &'static str, to: &'static str| -> Change {
        Box::new(move |p: &mut Project| {
            let s = String::from_utf8(p.files[path].clone()).unwrap();
            assert!(s.contains(from), "{path}: {from}");
            let mut f = BTreeMap::new();
            f.insert(path.to_string(), s.replacen(from, to, 1).into_bytes());
            p.files.extend(f.clone());
            write(&mut p.repo, &f);
        })
    };
    let set_spec = |s: String| -> Change { Box::new(move |p: &mut Project| p.spec = s.clone()) };
    let option = "    o10_design: {from: file:design/option3.html}\n    o10: {op: slots, in: [template=o10_design, intro, total, chart, table]}\n";
    let option_art = "    option10: {node: o10, to: out/report-10.html}\n";
    let edits: Vec<(&'static str, Change)> = vec![
        (
            "data point (one sales cell)",
            edit_file("data/sales.csv", "r007,17,38\n", "r007,17,99\n"),
        ),
        (
            "paragraph (the intro)",
            edit_file(
                "notes/summary.md",
                "Paragraph 0: sales",
                "Paragraph 0: sales and costs",
            ),
        ),
        (
            "op parameter (chart width)",
            set_spec(spec("", "", None).replace("value: q2}", "value: q2, width: 360}")),
        ),
        (
            "template (the card design)",
            edit_file("design/card.html", "<h2>{{name}}</h2>", "<h3>{{name}}</h3>"),
        ),
        (
            "template (one option's design)",
            edit_file(
                "design/option3.html",
                "class=\"option3\"",
                "class=\"option3 dense\"",
            ),
        ),
        (
            "WASM module (the name step)",
            Box::new(|p: &mut Project| {
                let mut f = BTreeMap::new();
                f.insert("ops/shout.wasm".to_string(), wat::parse_str(SAME).unwrap());
                p.files.extend(f.clone());
                write(&mut p.repo, &f);
            }),
        ),
        (
            "edge rewired (card 7 reads row 8)",
            set_spec(
                spec("", "", None)
                    .replace("value: q2}", "value: q2, width: 360}")
                    .replace(
                        "in: [header, row7]}\n    shout7",
                        "in: [header, row8]}\n    shout7",
                    ),
            ),
        ),
        (
            "node and artifact added (an option)",
            set_spec(
                spec(option, option_art, None)
                    .replace("value: q2}", "value: q2, width: 360}")
                    .replace(
                        "in: [header, row7]}\n    shout7",
                        "in: [header, row8]}\n    shout7",
                    ),
            ),
        ),
        (
            "node and artifact removed (card 49)",
            set_spec(
                spec(option, option_art, Some(49))
                    .replace("value: q2}", "value: q2, width: 360}")
                    .replace(
                        "in: [header, row7]}\n    shout7",
                        "in: [header, row8]}\n    shout7",
                    ),
            ),
        ),
    ];
    let mut rows = Vec::new();
    for (name, change) in edits {
        change(&mut p);
        let b = p.repo.bytes_written;
        let t = Instant::now();
        let root = lower(&mut p.repo, &p.spec);
        let lower_ms = ms(t);
        let old_root = d.root().unwrap();
        let t = Instant::now();
        let (nd, w) = artifacts::redraw(&mut p.repo, &d, root).unwrap();
        let redraw_ms = ms(t);
        let bytes = p.repo.bytes_written - b;
        let t = Instant::now();
        let (full, _) = artifacts::draw(&mut p.repo, root).unwrap();
        let full_ms = ms(t);
        assert_eq!(full.artifacts(), nd.artifacts());
        // Cold, in a fresh store.
        let mut q = Repo::new(MemStore::default());
        write(&mut q, &p.files);
        let t = Instant::now();
        let qroot = lower(&mut q, &p.spec);
        let (cold, _) = artifacts::draw(&mut q, qroot).unwrap();
        let cold_ms = ms(t);
        assert_eq!(qroot, root);
        let (na, ca) = (nd.artifacts(), cold.artifacts());
        let stale = na
            .keys()
            .chain(ca.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|k| na.get(*k) != ca.get(*k))
            .count();
        // Changed artifacts must lie in the reach of the nodes that changed.
        let changed = artifacts::changed(&d, &nd);
        let mut reach = BTreeSet::new();
        for (label, _, _) in p.repo.graph_diff(&old_root, &root).unwrap() {
            reach.extend(d.reach(&label));
            reach.extend(nd.reach(&label));
        }
        let outside = changed.iter().filter(|a| !reach.contains(*a)).count();
        // The same edit as plain copies: rewrite each artifact that changed.
        let cb = copies.bytes_written;
        for a in &changed {
            if let Some((_, id)) = na.get(a) {
                copies
                    .put_content(&p.repo.read_content(id).unwrap())
                    .unwrap();
            }
        }
        let copy_bytes = copies.bytes_written - cb;
        rows.push(Row {
            edit: name,
            nodes: w.nodes,
            visited: w.visited,
            ran: w.ran,
            changed: changed.len(),
            redraw_ms,
            lower_ms,
            full_ms,
            cold_ms,
            bytes,
            copy_bytes,
            stale,
            outside,
        });
        d = nd;
    }
    let _: &Drawn = &d;
    (rows, (chain_bytes, copy_store, first_ms, read_ms))
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let runs: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let results: Vec<_> = (0..runs).map(|_| run()).collect();
    let (rows0, (chain_bytes, copy_store, _, _)) = &results[0];
    let first = median(results.iter().map(|r| r.1.2).collect());
    let read = median(results.iter().map(|r| r.1.3).collect());
    println!(
        "first draw: {:.1} ms (lower + draw, cold); reading all artifacts back: {:.2} ms; written beyond the project's files: chain {} bytes (fragments, op texts, graph, ledger), plain copies of the artifacts {} bytes",
        first, read, chain_bytes, copy_store
    );
    println!(
        "| edit | nodes | looked at | ran | artifacts changed | lower ms | redraw ms | full ms (steps recorded) | cold ms | bytes written | copies bytes | stale | outside reach |"
    );
    println!(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for (i, r) in rows0.iter().enumerate() {
        let m = |f: &dyn Fn(&Row) -> f64| median(results.iter().map(|x| f(&x.0[i])).collect());
        println!(
            "| {} | {} | {} | {} | {} | {:.2} | {:.2} | {:.2} | {:.1} | {} | {} | {} | {} |",
            r.edit,
            r.nodes,
            r.visited,
            r.ran,
            r.changed,
            m(&|x| x.lower_ms),
            m(&|x| x.redraw_ms),
            m(&|x| x.full_ms),
            m(&|x| x.cold_ms),
            r.bytes,
            r.copy_bytes,
            r.stale,
            r.outside
        );
    }
}

/// Uppercases its single argument in place (tests/exec.rs).
const UPPER: &str = r#"
(module
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (func (export "alloc") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (if (i32.gt_u (i32.add (local.get $p) (local.get $n)) (i32.mul (memory.size) (i32.const 65536)))
      (then (drop (memory.grow (i32.add (i32.shr_u (local.get $n) (i32.const 16)) (i32.const 1))))))
    (global.set $heap (i32.add (local.get $p) (local.get $n)))
    (local.get $p))
  (func (export "run") (param $p i32) (param $n i32) (result i64)
    (local $i i32) (local $c i32)
    (local.set $i (i32.add (local.get $p) (i32.const 8)))
    (block $done (loop $next
      (br_if $done (i32.ge_u (local.get $i) (i32.add (local.get $p) (local.get $n))))
      (local.set $c (i32.load8_u (local.get $i)))
      (if (i32.and (i32.ge_u (local.get $c) (i32.const 97)) (i32.le_u (local.get $c) (i32.const 122)))
        (then (i32.store8 (local.get $i) (i32.sub (local.get $c) (i32.const 32)))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $next)))
    (i64.or
      (i64.shl (i64.extend_i32_u (i32.add (local.get $p) (i32.const 8))) (i64.const 32))
      (i64.extend_i32_u (i32.sub (local.get $n) (i32.const 8))))))
"#;

/// Returns its single argument as it is.
const SAME: &str = r#"
(module
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const 1024))
  (func (export "alloc") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (if (i32.gt_u (i32.add (local.get $p) (local.get $n)) (i32.mul (memory.size) (i32.const 65536)))
      (then (drop (memory.grow (i32.add (i32.shr_u (local.get $n) (i32.const 16)) (i32.const 1))))))
    (global.set $heap (i32.add (local.get $p) (local.get $n)))
    (local.get $p))
  (func (export "run") (param $p i32) (param $n i32) (result i64)
    (i64.or
      (i64.shl (i64.extend_i32_u (i32.add (local.get $p) (i32.const 8))) (i64.const 32))
      (i64.extend_i32_u (i32.sub (local.get $n) (i32.const 8))))))
"#;
