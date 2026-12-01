//! Laws of render chains (E566, E567): artifacts drawn from shared
//! fragments by steps in a graph. Every kind of fact behind a node or an
//! edge is edited here (a data point, a paragraph, an op's parameter, a
//! template, a WASM module, an edge added, removed or rewired, a node
//! added or removed, a decomposed artifact's words and layout, a linked
//! project's file), and after each edit:
//! - the redraw equals a cold draw of the same chain in a fresh store,
//!   byte for byte (same graph root, same artifact ids, same bytes);
//! - only artifacts that read the edited fact change;
//! - only nodes the edit reaches are looked at.

use std::collections::{BTreeMap, BTreeSet};

use ikam_kernel::artifacts::{self, Chain, Drawn, Work};
use ikam_kernel::share::{Right, Scope, Share};
use ikam_kernel::spec::{Loc, Local, Origin, Ref, Resolve};
use ikam_kernel::{
    Arg, Edge, Edit, Error, Id, Kind, MemStore, Node, Object, Repo, Target, node_key,
};

const SALES: &str = "region,q1,q2\nnorth,4,5\nsouth,6,7\neast,3,2\n";
const SUMMARY: &str = "# Quarter\n\nSales rose in the north.\n\nNotes for the team.\n";
const PAGE: &str =
    "<main><h1>Report</h1>\n{{intro}}{{table}}{{chart}}<p>Total: {{total}}</p></main>\n";
const CARD: &str = "<section><h2>{{name}}</h2><p>Q2: {{q2}}</p></section>\n";
const NOTE: &str = "<aside>{{intro}}</aside>\n";

const NODES: &str = r#"    sales: {from: file:data/sales.csv}
    header: {from: file:data/sales.csv, select: header}
    north: {from: file:data/sales.csv, select: "row:north"}
    intro_md: {from: file:notes/summary.md, select: "block:2"}
    page_design: {from: file:design/page.html}
    card_design: {from: file:design/card.html}
    note_design: {from: file:design/note.html}
    intro: {op: md-html, in: [intro_md]}
    table: {op: table-html, in: [sales]}
    chart: {op: svg-bars, with: {label: region, value: q2}, in: [sales]}
    total: {op: sum, with: {col: q2}, in: [sales]}
    north_q2: {op: field, with: {name: q2}, in: [header, north]}
    north_name: {op: field, with: {name: region}, in: [header, north]}
    page: {op: slots, in: [template=page_design, intro, table, chart, total]}
    card: {op: slots, in: [template=card_design, name=north_name, q2=north_q2]}
    note: {op: slots, in: [template=note_design, intro]}
"#;

const ARTIFACTS: &str = r#"    report: {node: page, to: out/report.html}
    north_card: {node: card, to: out/north.html}
    note: {node: note, to: out/note.html}
"#;

fn spec(nodes: &str, artifacts: &str) -> String {
    format!(
        "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: quarter\nspec:\n  node:\n{nodes}  artifact:\n{artifacts}"
    )
}

fn base() -> BTreeMap<String, Vec<u8>> {
    [
        ("data/sales.csv", SALES),
        ("notes/summary.md", SUMMARY),
        ("design/page.html", PAGE),
        ("design/card.html", CARD),
        ("design/note.html", NOTE),
    ]
    .into_iter()
    .map(|(p, s)| (p.to_string(), s.as_bytes().to_vec()))
    .collect()
}

/// A project: its store, its files at `main` and its chain's spec.
struct Project {
    repo: Repo<MemStore>,
    files: BTreeMap<String, Vec<u8>>,
    spec: String,
}

impl Project {
    fn new(files: BTreeMap<String, Vec<u8>>, spec: String) -> Project {
        let mut p = Project {
            repo: Repo::new(MemStore::default()),
            files: BTreeMap::new(),
            spec,
        };
        p.write(files);
        p
    }

    fn tree(&self) -> Option<Id> {
        let c = self.repo.resolve("main").ok()?;
        match self.repo.get(&c).unwrap() {
            Object::Commit(c) => Some(c.tree),
            _ => unreachable!(),
        }
    }

    fn write(&mut self, files: BTreeMap<String, Vec<u8>>) {
        let mut edits = Vec::new();
        for (path, bytes) in files {
            let id = self.repo.put_content(&bytes).unwrap().id;
            edits.push(Edit::Put {
                path: path.clone(),
                id,
            });
            self.files.insert(path, bytes);
        }
        let t = self.repo.edit_tree(self.tree(), &edits).unwrap();
        self.repo.commit("main", t, "files").unwrap();
    }

    fn edit(&mut self, path: &str, from: &str, to: &str) {
        let now = String::from_utf8(self.files[path].clone()).unwrap();
        assert!(now.contains(from), "{path} has no {from:?}");
        let mut f = BTreeMap::new();
        f.insert(path.to_string(), now.replacen(from, to, 1).into_bytes());
        self.write(f);
    }

    fn lower(&mut self) -> Id {
        let chain = Chain::parse(&self.spec).unwrap();
        artifacts::lower(&mut self.repo, &chain, &mut Local).unwrap()
    }

    fn read(&self, id: &Id) -> String {
        String::from_utf8(self.repo.read_content(id).unwrap()).unwrap()
    }

    fn artifact(&self, d: &Drawn, name: &str) -> String {
        self.read(&d.artifacts()[name].1)
    }
}

/// A cold draw of `p`'s chain over the same files in a fresh store.
fn cold(p: &Project) -> (Id, Drawn) {
    let mut q = Project::new(p.files.clone(), p.spec.clone());
    let root = q.lower();
    let (d, _) = artifacts::draw(&mut q.repo, root).unwrap();
    for (name, (_, id)) in d.artifacts() {
        assert_eq!(
            q.repo.read_content(&id).unwrap(),
            p.repo.read_content(&id).unwrap(),
            "{name}"
        );
    }
    (root, d)
}

/// Re-lower `p`, redraw from `old`, and check the laws: the redraw equals
/// a cold draw, and exactly the artifacts `expect` changed.
fn step(p: &mut Project, old: &Drawn, expect: &[&str]) -> (Drawn, Work) {
    let root = p.lower();
    let (d, w) = artifacts::redraw(&mut p.repo, old, root).unwrap();
    let (cold_root, c) = cold(p);
    assert_eq!(root, cold_root, "the same chain lowers to the same graph");
    assert_eq!(d.artifacts(), c.artifacts(), "a redraw equals a cold draw");
    let (full, _) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!(d.artifacts(), full.artifacts());
    let changed = artifacts::changed(old, &d);
    let expect: BTreeSet<String> = expect.iter().map(|s| s.to_string()).collect();
    assert_eq!(changed, expect, "artifacts changed");
    (d, w)
}

fn project() -> (Project, Drawn) {
    let mut p = Project::new(base(), spec(NODES, ARTIFACTS));
    let root = p.lower();
    let (d, w) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!(w.nodes, 19);
    assert_eq!(w.ran, 9, "each op runs once");
    (p, d)
}

#[test]
fn draws_artifacts_into_their_project() {
    let (mut p, d) = project();
    let report = p.artifact(&d, "report");
    assert!(report.starts_with("<main><h1>Report</h1>\n<p>Sales rose in the north.</p>\n<table>"));
    assert!(report.contains("<td>north</td><td>4</td><td>5</td>"));
    assert!(report.contains("<svg") && report.contains("<p>Total: 14</p>"));
    assert_eq!(
        p.artifact(&d, "north_card"),
        "<section><h2>north</h2><p>Q2: 5</p></section>\n"
    );
    // A second draw runs nothing: every step is in the ledger.
    let root = d.root().unwrap();
    let (again, w) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!((w.ran, w.reused), (0, 9));
    assert_eq!(again.artifacts(), d.artifacts());
    // Placed in the project, beside the chain graph that draws them.
    let t = p.tree();
    let tree = artifacts::place(&mut p.repo, t, &d, None, Some(".render/quarter")).unwrap();
    p.repo.commit("main", tree, "draw").unwrap();
    let at = |p: &Project, path: &str| ikam_kernel::spec::at_path(&p.repo, p.tree().unwrap(), path);
    let (k, id) = at(&p, "out/north.html").unwrap();
    assert_eq!((k, id), (Kind::File, d.artifacts()["north_card"].1));
    assert_eq!(at(&p, ".render/quarter").unwrap(), (Kind::Graph, root));
    assert_eq!(
        at(&p, "data/sales.csv").unwrap().1,
        Id::of_content(SALES.as_bytes())
    );
}

#[test]
fn a_data_point_edit_reaches_every_artifact_that_shows_it() {
    let (mut p, d) = project();
    // One fragment, many chains: the north row feeds the card only, the
    // whole table feeds the report, the intro feeds the report and the note.
    let frags = d.fragments();
    let north = Id::of_content(b"north,4,5\n");
    assert_eq!(frags[&north], BTreeSet::from(["north_card".to_string()]));
    let intro = Id::of_content(b"Sales rose in the north.\n\n");
    assert_eq!(
        frags[&intro],
        BTreeSet::from(["note".into(), "report".into()])
    );
    let note_before = d.artifacts()["note"].1;

    p.edit("data/sales.csv", "north,4,5", "north,4,9");
    let (d2, w) = step(&mut p, &d, &["north_card", "report"]);
    assert!(p.artifact(&d2, "report").contains("<p>Total: 18</p>"));
    assert_eq!(
        p.artifact(&d2, "north_card"),
        "<section><h2>north</h2><p>Q2: 9</p></section>\n"
    );
    assert_eq!(d2.artifacts()["note"].1, note_before);
    // Two sources moved; the name field came out the same, so the card's
    // name input stopped there; the note's nodes were never looked at.
    assert!(w.visited <= 11, "{w:?}");
    assert_eq!(
        w.ran, 7,
        "table, chart, total, both north fields (the name comes out the same), page, card: {w:?}"
    );
}

#[test]
fn a_paragraph_edit_redraws_its_readers_and_an_unread_one_nothing() {
    let (mut p, d) = project();
    p.edit(
        "notes/summary.md",
        "rose in the north",
        "rose in the north & east",
    );
    let (d2, w) = step(&mut p, &d, &["note", "report"]);
    assert!(p.artifact(&d2, "note").contains("north &amp; east"));
    assert_eq!(w.ran, 3, "intro, page and note: {w:?}");
    // A block no chain selects: the chain graph is the same, nothing runs.
    p.edit("notes/summary.md", "Notes for the team.", "Other notes.");
    let (_, w) = step(&mut p, &d2, &[]);
    assert_eq!(w.visited, 0);
}

#[test]
fn process_edits_redraw_what_they_reach() {
    let (mut p, d) = project();
    // An op's parameter: one fragment, the op's text.
    p.spec = spec(
        &NODES.replace("value: q2}", "value: q2, width: 300}"),
        ARTIFACTS,
    );
    let (d, w) = step(&mut p, &d, &["report"]);
    assert!(p.artifact(&d, "report").contains("width=\"300.0\""));
    assert_eq!((w.ran, w.visited), (2, 3), "chart and page: {w:?}");
    // Another op over the same input, as another parameter.
    p.spec = p
        .spec
        .replace("with: {col: q2}", "with: {col: q2, digits: 2}");
    let (d, _) = step(&mut p, &d, &["report"]);
    assert!(p.artifact(&d, "report").contains("<p>Total: 14.00</p>"));
    // A template: a design fragment in the corpus.
    p.edit("design/card.html", "<h2>{{name}}</h2>", "<h3>{{name}}</h3>");
    let (d, w) = step(&mut p, &d, &["north_card"]);
    assert_eq!(w.ran, 1);
    // A WASM module as a step, then the module itself edited.
    let mut f = BTreeMap::new();
    f.insert("ops/shout.wasm".to_string(), wat::parse_str(UPPER).unwrap());
    p.write(f);
    p.spec = p.spec.replace(
        "    card: {op: slots, in: [template=card_design, name=north_name,",
        "    shout: {module: file:ops/shout.wasm, in: [north_name]}\n    card: {op: slots, in: [template=card_design, name=shout,",
    );
    let (d, _) = step(&mut p, &d, &["north_card"]);
    assert!(p.artifact(&d, "north_card").contains("<h3>NORTH</h3>"));
    let mut f = BTreeMap::new();
    f.insert("ops/shout.wasm".to_string(), wat::parse_str(SAME).unwrap());
    p.write(f);
    let (d, _) = step(&mut p, &d, &["north_card"]);
    assert!(p.artifact(&d, "north_card").contains("<h3>north</h3>"));
}

#[test]
fn structure_edits_redraw_what_they_reach() {
    let (mut p, d) = project();
    // Rewire: the card reads another row.
    let rows = "    south: {from: file:data/sales.csv, select: \"row:south\"}\n    south_q2: {op: field, with: {name: q2}, in: [header, south]}\n";
    p.spec = spec(
        &format!("{NODES}{rows}").replace("q2=north_q2]", "q2=south_q2]"),
        ARTIFACTS,
    );
    let (d, _) = step(&mut p, &d, &["north_card"]);
    assert!(p.artifact(&d, "north_card").contains("Q2: 7"));
    // An edge added: the table reads the header and two rows.
    let nodes = format!("{NODES}{rows}").replace("q2=north_q2]", "q2=south_q2]");
    p.spec = spec(
        &nodes.replace(
            "table: {op: table-html, in: [sales]}",
            "table: {op: table-html, in: [header, north, south]}",
        ),
        ARTIFACTS,
    );
    let (d, _) = step(&mut p, &d, &["report"]);
    assert!(!p.artifact(&d, "report").contains("<td>east</td><td>3"));
    // An edge removed.
    p.spec = spec(
        &nodes.replace(
            "table: {op: table-html, in: [sales]}",
            "table: {op: table-html, in: [header, north]}",
        ),
        ARTIFACTS,
    );
    let (d, _) = step(&mut p, &d, &["report"]);
    assert!(!p.artifact(&d, "report").contains("<td>south</td><td>6"));
    // A node and an artifact added: an option over the same steps. Only
    // the new step runs; nothing else is looked at.
    let page_wide = "    wide_design: {from: file:design/page.html}\n    wide: {op: slots, in: [template=wide_design, intro, table, chart, total]}\n";
    let nodes = format!(
        "{}{page_wide}",
        nodes.replace(
            "table: {op: table-html, in: [sales]}",
            "table: {op: table-html, in: [header, north]}"
        )
    );
    let arts = format!("{ARTIFACTS}    wide: {{node: wide, to: out/wide.html}}\n");
    p.spec = spec(&nodes, &arts);
    let (d, w) = step(&mut p, &d, &["wide"]);
    assert_eq!(
        (w.ran, w.reused),
        (0, 1),
        "the same template and inputs: drawn already: {w:?}"
    );
    assert_eq!(d.artifacts()["wide"].1, d.artifacts()["report"].1);
    // A node and an artifact removed; placing removes its file.
    let t = p.tree();
    let before = artifacts::place(&mut p.repo, t, &d, None, None).unwrap();
    p.spec = spec(
        &nodes.replace(
            "    note: {op: slots, in: [template=note_design, intro]}\n",
            "",
        ),
        &arts.replace("    note: {node: note, to: out/note.html}\n", ""),
    );
    let (d2, w) = step(&mut p, &d, &["note"]);
    assert_eq!((w.visited, w.moved), (0, 2));
    let after = artifacts::place(&mut p.repo, Some(before), &d2, Some(&d), None).unwrap();
    assert!(ikam_kernel::spec::at_path(&p.repo, after, "out/note.html").is_err());
    assert!(ikam_kernel::spec::at_path(&p.repo, after, "out/report.html").is_ok());
}

#[test]
fn direct_graph_edits_redraw_and_bad_graphs_are_refused() {
    let (mut p, d) = project();
    let root = d.root().unwrap();
    // Rewire the card's q2 input to the total, by editing the graph alone.
    let mut card = p.repo.graph_node(&root, "op/card").unwrap().unwrap();
    for e in &mut card.edges {
        if e.to == node_key("op/north_q2") {
            e.to = node_key("op/total");
        }
    }
    let mut edits = BTreeMap::new();
    edits.insert("op/card".to_string(), Some(card));
    let rewired = p.repo.graph_edit(&root, edits).unwrap();
    let (d2, w) = artifacts::redraw(&mut p.repo, &d, rewired).unwrap();
    assert_eq!(
        p.artifact(&d2, "north_card"),
        "<section><h2>north</h2><p>Q2: 14</p></section>\n"
    );
    assert_eq!((w.visited, w.ran), (2, 1), "{w:?}");
    let (full, _) = artifacts::draw(&mut p.repo, rewired).unwrap();
    assert_eq!(full.artifacts(), d2.artifacts());
    // A node removed that another still reads.
    let mut edits = BTreeMap::new();
    edits.insert("op/total".to_string(), None);
    let dangling = p.repo.graph_edit(&root, edits).unwrap();
    assert!(artifacts::redraw(&mut p.repo, &d, dangling).is_err());
    assert!(artifacts::draw(&mut p.repo, dangling).is_err());
    // A cycle.
    let n = |label: &str, to: &str| Node {
        label: label.into(),
        target: Target::Content(Arg::Whole(Id::of_content(b"md-html\n"))),
        edges: vec![Edge {
            to: node_key(to),
            label: "in/000".into(),
        }],
    };
    p.repo.put_content(b"md-html\n").unwrap();
    let cyc = p
        .repo
        .put_graph(vec![n("op/a", "op/b"), n("op/b", "op/a")])
        .unwrap();
    let e = artifacts::draw(&mut p.repo, cyc).unwrap_err().to_string();
    assert!(e.contains("cycle"), "{e}");
    // A spec that names a missing node, or a kind that is not Render.
    assert!(Chain::parse(&spec(NODES, "    x: {node: nope, to: out/x.html}\n")).is_err());
    assert!(Chain::parse(&p.spec.replace("kind: Render", "kind: Build")).is_err());
    assert!(
        Chain::parse(
            &p.spec
                .replace("in: [intro_md]", "in: [intro_md], select: whole")
        )
        .is_err()
    );
}

#[test]
fn a_decomposed_artifact_composes_back_and_takes_edits_to_words_and_layout() {
    let mut repo = Repo::new(MemStore::default());
    let html = "<!doctype html>\n<html><body><h1>Quarter</h1><p class=\"lead\">Sales rose.</p>\n<ul><li>north</li><li>south</li></ul></body></html>\n";
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"><text x=\"1\">north</text><rect width=\"5\"/></svg>\n";
    let mut nodes =
        artifacts::decompose(&mut repo, "page", "out/page.html", html.as_bytes()).unwrap();
    nodes
        .extend(artifacts::decompose(&mut repo, "chart", "out/chart.svg", svg.as_bytes()).unwrap());
    for (name, bytes) in [
        ("plain", &b"no markup here\n\njust two blocks\n"[..]),
        ("zero", &b"<p>a\0b</p>"[..]),
        ("empty", &b""[..]),
    ] {
        nodes.extend(artifacts::decompose(&mut repo, name, &format!("out/{name}"), bytes).unwrap());
    }
    let root = repo.put_graph(nodes).unwrap();
    let (d, _) = artifacts::draw(&mut repo, root).unwrap();
    let read =
        |repo: &Repo<MemStore>, d: &Drawn, n: &str| repo.read_content(&d.artifacts()[n].1).unwrap();
    assert_eq!(read(&repo, &d, "page"), html.as_bytes());
    assert_eq!(read(&repo, &d, "chart"), svg.as_bytes());
    assert_eq!(
        read(&repo, &d, "plain"),
        b"no markup here\n\njust two blocks\n"
    );
    assert_eq!(read(&repo, &d, "zero"), b"<p>a\0b</p>");
    assert_eq!(read(&repo, &d, "empty"), b"");
    // Drawn again: every join and compose is in the ledger.
    let (_, w) = artifacts::draw(&mut repo, root).unwrap();
    assert_eq!(w.ran, 0, "{w:?}");
    // The word "north" is one fragment in both artifacts.
    let north = Id::of_content(b"north\n");
    assert_eq!(
        d.fragments()[&north],
        BTreeSet::from(["chart".to_string(), "page".to_string()])
    );
    // A word edited: one text fragment.
    let label = (0..)
        .map(|i| format!("src/page_t{i:04}"))
        .find(|l| {
            repo.graph_node(&root, l).unwrap().unwrap().target
                == Target::Content(Arg::Whole(Id::of_content(b"Sales rose.\n")))
        })
        .unwrap();
    let new = repo.put_content(b"Sales rose again.\n").unwrap().id;
    let mut edits = BTreeMap::new();
    edits.insert(
        label.clone(),
        Some(Node {
            label: label.clone(),
            target: Target::Content(Arg::Whole(new)),
            edges: vec![],
        }),
    );
    let root2 = repo.graph_edit(&root, edits).unwrap();
    let (d2, w) = artifacts::redraw(&mut repo, &d, root2).unwrap();
    assert_eq!(
        artifacts::changed(&d, &d2),
        BTreeSet::from(["page".to_string()])
    );
    assert_eq!(
        read(&repo, &d2, "page"),
        html.replace("Sales rose.", "Sales rose again.").as_bytes()
    );
    assert_eq!(
        w.visited, 4,
        "the word, the text, the compose, the artifact: {w:?}"
    );
    // The layout edited: the skeleton fragment.
    let skel = repo
        .graph_node(&root2, "src/page_skeleton")
        .unwrap()
        .unwrap();
    let Target::Content(Arg::Whole(sid)) = skel.target else {
        unreachable!()
    };
    let s = String::from_utf8(repo.read_content(&sid).unwrap()).unwrap();
    let s = s.replace("class=\"lead\"", "class=\"lead wide\"");
    let new = repo.put_content(s.as_bytes()).unwrap().id;
    let mut edits = BTreeMap::new();
    edits.insert(
        "src/page_skeleton".to_string(),
        Some(Node {
            label: "src/page_skeleton".into(),
            target: Target::Content(Arg::Whole(new)),
            edges: vec![],
        }),
    );
    let root3 = repo.graph_edit(&root2, edits).unwrap();
    let (d3, _) = artifacts::redraw(&mut repo, &d2, root3).unwrap();
    assert_eq!(
        read(&repo, &d3, "page"),
        html.replace("Sales rose.", "Sales rose again.")
            .replace("class=\"lead\"", "class=\"lead wide\"")
            .as_bytes()
    );
    assert_eq!(
        artifacts::changed(&d2, &d3),
        BTreeSet::from(["page".to_string()])
    );
}

#[test]
fn options_share_their_steps() {
    let mut files = base();
    let mut nodes = NODES.to_string();
    let mut arts = String::new();
    for k in 0..10 {
        files.insert(
            format!("design/option{k}.html"),
            PAGE.replace("<main>", &format!("<main class=\"o{k}\">"))
                .into_bytes(),
        );
        nodes.push_str(&format!(
            "    o{k}_design: {{from: file:design/option{k}.html}}\n    o{k}: {{op: slots, in: [template=o{k}_design, intro, table, chart, total]}}\n"
        ));
        arts.push_str(&format!(
            "    o{k}: {{node: o{k}, to: out/option{k}.html}}\n"
        ));
    }
    let mut p = Project::new(files, spec(&nodes, &arts));
    let root = p.lower();
    let (d, w) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!(
        w.ran,
        9 + 10,
        "the shared steps run once, one step per option: {w:?}"
    );
    assert_eq!(d.artifacts().len(), 10);
    // One data point: every option redraws, the shared steps once.
    p.edit("data/sales.csv", "east,3,2", "east,3,4");
    let all: Vec<String> = (0..10).map(|k| format!("o{k}")).collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    let (_, w) = step(&mut p, &d, &all);
    assert_eq!(
        w.ran,
        3 + 1 + 10,
        "table, chart, total, the report page (a node with no artifact here), each option: {w:?}"
    );
}

/// Resolves `share:acme/<share>/<path>` through a share of project "a";
/// anything else as [`Local`].
struct Linked<'a> {
    a: &'a Repo<MemStore>,
    share: Share,
}

impl Resolve<MemStore> for Linked<'_> {
    fn resolve(
        &mut self,
        repo: &mut Repo<MemStore>,
        r: &Ref,
        from: &Origin,
    ) -> Result<(Kind, Id), Error> {
        match &r.loc {
            Loc::Share { alias, share, path } if alias == "acme" && *share == self.share.name => {
                let bytes = self
                    .a
                    .share_read(&self.share, path, None)
                    .map_err(|e| Error::Spec(format!("{r}: refused ({e:?})")))?;
                Ok((Kind::File, repo.put_content(&bytes)?.id))
            }
            Loc::Share { .. } => Err(Error::Spec(format!("{r}: no such share"))),
            _ => Local.resolve(repo, r, from),
        }
    }
}

#[test]
fn linked_project_sources_read_only_their_share() {
    let mut a = Project::new(
        [
            ("pub/rates.csv", "region,rate\nnorth,2\nsouth,3\n"),
            ("priv/costs.csv", "region,cost\nnorth,9\n"),
        ]
        .into_iter()
        .map(|(p, s)| (p.to_string(), s.as_bytes().to_vec()))
        .collect(),
        String::new(),
    );
    let share = |a: &Project| Share {
        name: "rates".into(),
        from: "a".into(),
        to: "b".into(),
        commit: a.repo.resolve("main").unwrap(),
        scope: Scope::Path("pub".into()),
        right: Right::Read,
        expires: u64::MAX,
    };
    let nodes = format!(
        "{NODES}    rates: {{from: file:share:acme/rates/pub/rates.csv}}\n    rate_table: {{op: table-html, in: [rates]}}\n"
    );
    let arts = format!("{ARTIFACTS}    rates: {{node: rate_table, to: out/rates.html}}\n");
    let mut b = Project::new(base(), spec(&nodes, &arts));
    let chain = Chain::parse(&b.spec).unwrap();
    let mut linked = Linked {
        a: &a.repo,
        share: share(&a),
    };
    let root = artifacts::lower(&mut b.repo, &chain, &mut linked).unwrap();
    let (d, _) = artifacts::draw(&mut b.repo, root).unwrap();
    assert!(b.artifact(&d, "rates").contains("<td>south</td><td>3</td>"));
    // Outside the share's scope: refused, and nothing is drawn.
    let outside = Chain::parse(&b.spec.replace("pub/rates.csv", "priv/costs.csv")).unwrap();
    let e = artifacts::lower(&mut b.repo, &outside, &mut linked)
        .unwrap_err()
        .to_string();
    assert!(e.contains("refused"), "{e}");
    // The linked project edits its file; a share of the new commit redraws
    // the one artifact that reads it.
    a.edit("pub/rates.csv", "south,3", "south,4");
    let mut linked = Linked {
        a: &a.repo,
        share: share(&a),
    };
    let root2 = artifacts::lower(&mut b.repo, &chain, &mut linked).unwrap();
    let (d2, w) = artifacts::redraw(&mut b.repo, &d, root2).unwrap();
    assert_eq!(
        artifacts::changed(&d, &d2),
        BTreeSet::from(["rates".to_string()])
    );
    assert!(
        b.artifact(&d2, "rates")
            .contains("<td>south</td><td>4</td>")
    );
    assert_eq!(w.ran, 1);
    // A store-only resolver cannot read a share.
    assert!(artifacts::lower(&mut b.repo, &chain, &mut Local).is_err());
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

/// `keep: parts` on a `slots` op: the artifact is kept as a render of the
/// template's pieces and the drawn inputs, not as new bytes. The option
/// changes how it is stored, never what it says.
fn parts(nodes: &str) -> String {
    nodes.replace("{op: slots, in:", "{op: slots, with: {keep: parts}, in:")
}

#[test]
fn kept_as_parts_draws_the_same_bytes_and_writes_less() {
    let (bytes, d) = project();
    let mut p = Project::new(base(), spec(&parts(NODES), ARTIFACTS));
    let b0 = p.repo.bytes_written;
    let root = p.lower();
    let (dp, w) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!(w.ran, 9);
    assert_eq!(
        dp.artifacts(),
        d.artifacts(),
        "the same artifacts, the same ids"
    );
    for (name, (_, id)) in d.artifacts() {
        assert_eq!(p.read(&id), bytes.read(&id), "{name}");
    }
    let written = p.repo.bytes_written - b0;
    let mut q = Project::new(base(), spec(NODES, ARTIFACTS));
    let c0 = q.repo.bytes_written;
    let r = q.lower();
    artifacts::draw(&mut q.repo, r).unwrap();
    let plain = q.repo.bytes_written - c0;
    assert!(written < plain, "parts {written} bytes, plain {plain}");

    // Edits keep the laws: a data point, a template's words, a slot added
    // to a template, and the option itself turned off (nothing changes).
    let (d1, _) = step(&mut p, &dp, &[]);
    p.edit("data/sales.csv", "north,4,5", "north,4,9");
    let (d2, _) = step(&mut p, &d1, &["north_card", "report"]);
    assert!(p.artifact(&d2, "report").contains("<p>Total: 18</p>"));
    p.edit("design/card.html", "<h2>", "<h2 class=\"name\">");
    let (d3, w) = step(&mut p, &d2, &["north_card"]);
    assert_eq!(w.ran, 1);
    p.edit("design/note.html", "{{intro}}", "{{intro}}{{intro}}");
    let (d4, _) = step(&mut p, &d3, &["note"]);
    p.spec = spec(NODES, ARTIFACTS);
    let (d5, w) = step(&mut p, &d4, &[]);
    assert_eq!(w.ran, 3, "each slots op runs once as bytes");
    assert_eq!(
        p.artifact(&d5, "north_card"),
        "<section><h2 class=\"name\">north</h2><p>Q2: 9</p></section>\n"
    );

    // A template slot with no input is still refused, and so is a keep
    // that is neither bytes nor parts.
    let mut p = Project::new(base(), spec(&parts(NODES), ARTIFACTS));
    p.edit("design/card.html", "{{q2}}", "{{q3}}");
    let root = p.lower();
    let e = artifacts::draw(&mut p.repo, root)
        .err()
        .unwrap()
        .to_string();
    assert!(e.contains("slot q3 has no input"), "{e}");
    p.spec = spec(
        &NODES.replace(
            "{op: slots, in: [template=note",
            "{op: slots, with: {keep: some}, in: [template=note",
        ),
        ARTIFACTS,
    );
    let root = p.lower();
    let e = artifacts::draw(&mut p.repo, root)
        .err()
        .unwrap()
        .to_string();
    assert!(e.contains("keep \"some\" is bytes or parts"), "{e}");
}

const STYLE_A: &str = "<style>\nbody { color: #1a1a1a; }\n</style>";

fn styled(style: &str, words: &str) -> String {
    format!(
        "<!doctype html>\n<html><head>{style}</head><body><h1>{words}</h1><p>One line.</p></body></html>\n"
    )
}

#[test]
fn pages_share_their_design_and_one_edit_to_it_redraws_them_all() {
    let mut repo = Repo::new(MemStore::default());
    let mut design = artifacts::Design::default();
    let c = "<html><head><STYLE type=\"text/css\">\nh1 { color: #333; }\n</STYLE><style>\np { margin: 0; }\n</style></head><body><h1>Gamma</h1></body></html>\n";
    let pages = [
        ("a", styled(STYLE_A, "Alpha")),
        ("b", styled(STYLE_A, "Beta")),
        ("c", c.to_string()),
        ("d", "<p>No design here.</p>\n".to_string()),
    ];
    let mut nodes = Vec::new();
    for (name, html) in &pages {
        nodes.extend(
            artifacts::decompose_shared(
                &mut repo,
                name,
                &format!("out/{name}.html"),
                html.as_bytes(),
                &mut design,
            )
            .unwrap(),
        );
    }
    let labels: BTreeSet<String> = nodes.iter().map(|n| n.label.clone()).collect();
    for l in [
        "src/design_0",
        "src/design_1",
        "src/design_2",
        "join/a_skeleton",
        "src/a_skel00",
        "src/a_skel01",
        "src/d_skeleton",
    ] {
        assert!(labels.contains(l), "{l}: {labels:?}");
    }
    assert!(!labels.contains("src/design_3") && !labels.contains("src/a_skeleton"));
    let root = repo.put_graph(nodes).unwrap();
    let (d, _) = artifacts::draw(&mut repo, root).unwrap();
    let read =
        |repo: &Repo<MemStore>, d: &Drawn, n: &str| repo.read_content(&d.artifacts()[n].1).unwrap();
    for (name, html) in &pages {
        assert_eq!(read(&repo, &d, name), html.as_bytes(), "{name}");
    }
    // One edit to the shared design: both pages that read it, and no other.
    let edited = STYLE_A.replace("#1a1a1a", "#202830");
    let id = repo.put_content(edited.as_bytes()).unwrap().id;
    let mut edits = BTreeMap::new();
    edits.insert(
        "src/design_0".to_string(),
        Some(Node {
            label: "src/design_0".into(),
            target: Target::Content(Arg::Whole(id)),
            edges: vec![],
        }),
    );
    let root2 = repo.graph_edit(&root, edits).unwrap();
    let (d2, _) = artifacts::redraw(&mut repo, &d, root2).unwrap();
    assert_eq!(
        artifacts::changed(&d, &d2),
        BTreeSet::from(["a".to_string(), "b".to_string()])
    );
    let (full, _) = artifacts::draw(&mut repo, root2).unwrap();
    assert_eq!(d2.artifacts(), full.artifacts(), "a redraw equals a draw");
    assert_eq!(read(&repo, &d2, "b"), styled(&edited, "Beta").as_bytes());
    // A page added later finds the design the graph holds.
    let mut design = artifacts::Design::of(&repo.graph_nodes(&root2).unwrap());
    let e = styled(&edited, "Epsilon");
    let more = artifacts::decompose_shared(&mut repo, "e", "out/e.html", e.as_bytes(), &mut design)
        .unwrap();
    assert!(more.iter().all(|n| !n.label.starts_with(artifacts::DESIGN)));
    let skel = more.iter().find(|n| n.label == "join/e_skeleton").unwrap();
    assert!(skel.edges.iter().any(|x| x.to == node_key("src/design_0")));
    let f = styled("<style>\nbody { color: #444; }\n</style>", "Phi");
    let fresh =
        artifacts::decompose_shared(&mut repo, "f", "out/f.html", f.as_bytes(), &mut design)
            .unwrap();
    assert!(fresh.iter().any(|n| n.label == "src/design_3"));
}

const CHECKED: &str = "<!doctype html><html><head><style>\nbody { color: #1a1a1a; background-color: #fdfdfd; }\nblockquote { color: #bbb; }\na:hover, #add { color: #0645AD } /* #ffffff */\n@media print { body { color: #000; background: #fff; } }\n</style></head><body><p style=\"color: #777777; background: #777\">x</p><a href=\"#add\">a</a>\n<svg><rect fill=\"#e15759\"/></svg></body></html>\n";

#[test]
fn design_checks_are_a_node_whose_output_lists_defects() {
    let mut files = BTreeMap::new();
    files.insert(
        "design/palette.txt".to_string(),
        b"ink #1a1a1a\npaper #fdfdfd\nquiet #bbb\nlink #0645ad\nprint #000 #fff\n".to_vec(),
    );
    files.insert("site/page.html".to_string(), CHECKED.as_bytes().to_vec());
    let nodes = "    palette: {from: file:design/palette.txt}\n    page: {from: file:site/page.html}\n    check: {op: design-check, in: [palette, page]}\n";
    let arts = "    check: {node: check, to: checks/page.txt}\n";
    let mut p = Project::new(files, spec(nodes, arts));
    let root = p.lower();
    let (d, _) = artifacts::draw(&mut p.repo, root).unwrap();
    assert_eq!(
        p.artifact(&d, "check"),
        "4 defects\noff-system #777777 (2 uses)\noff-system #e15759 (1 use)\ncontrast 1.89 < 4.50: blockquote (#bbbbbb on #fdfdfd)\ncontrast 1.00 < 4.50: [style] (#777777 on #777777)\n"
    );
    // The palette takes the two colours: only the check changes.
    p.edit(
        "design/palette.txt",
        "link",
        "grey #777777 red #e15759\nlink",
    );
    let (d2, _) = step(&mut p, &d, &["check"]);
    assert_eq!(
        p.artifact(&d2, "check"),
        "2 defects\ncontrast 1.89 < 4.50: blockquote (#bbbbbb on #fdfdfd)\ncontrast 1.00 < 4.50: [style] (#777777 on #777777)\n"
    );
    // The page fixed: no defects.
    p.edit("site/page.html", "color: #bbb", "color: #1a1a1a");
    p.edit("site/page.html", "background: #777", "background: #fdfdfd");
    let (d3, _) = step(&mut p, &d2, &["check"]);
    // #777777 on the page's paper is 4.40, just short of AA.
    assert_eq!(
        p.artifact(&d3, "check"),
        "1 defect\ncontrast 4.40 < 4.50: [style] (#777777 on #fdfdfd)\n"
    );
    p.edit("site/page.html", "color: #777777", "color: #1a1a1a");
    let (d4, _) = step(&mut p, &d3, &["check"]);
    assert_eq!(p.artifact(&d4, "check"), "0 defects\n");
}

#[test]
fn hand_edits_to_a_decomposed_page_go_back_into_its_fragments() {
    let mut repo = Repo::new(MemStore::default());
    let mut design = artifacts::Design::default();
    let a = styled(STYLE_A, "Alpha");
    let b = styled(STYLE_A, "Beta");
    let c = "<html><body><h1>Gamma</h1>\n<p>Two lines.</p></body></html>\n";
    let mut nodes = Vec::new();
    for (name, html) in [("a", &a), ("b", &b)] {
        nodes.extend(
            artifacts::decompose_shared(
                &mut repo,
                name,
                &format!("out/{name}.html"),
                html.as_bytes(),
                &mut design,
            )
            .unwrap(),
        );
    }
    nodes.extend(artifacts::decompose(&mut repo, "c", "out/c.html", c.as_bytes()).unwrap());
    let root = repo.put_graph(nodes).unwrap();
    let (d, _) = artifacts::draw(&mut repo, root).unwrap();
    let read =
        |repo: &Repo<MemStore>, d: &Drawn, n: &str| repo.read_content(&d.artifacts()[n].1).unwrap();
    // Words and layout changed by hand on a page whose design is shared.
    let hand = a
        .replace("Alpha", "Alpha (draft)")
        .replace("<h1>", "<h1 class=\"wide\">");
    let edits = artifacts::absorb(&mut repo, &root, &d, "a", hand.as_bytes()).unwrap();
    let labels: BTreeSet<String> = edits.keys().cloned().collect();
    assert_eq!(
        labels,
        BTreeSet::from(["src/a_skel01".to_string(), "src/a_t0000".to_string()])
    );
    let root2 = repo.graph_edit(&root, edits).unwrap();
    let (d2, _) = artifacts::redraw(&mut repo, &d, root2).unwrap();
    assert_eq!(read(&repo, &d2, "a"), hand.as_bytes());
    assert_eq!(
        artifacts::changed(&d, &d2),
        BTreeSet::from(["a".to_string()])
    );
    // A plain decomposed page: its skeleton and a line of words.
    let hand_c = c
        .replace("Two lines.", "Two lines, edited.")
        .replace("<body>", "<body class=\"x\">");
    let edits = artifacts::absorb(&mut repo, &root2, &d2, "c", hand_c.as_bytes()).unwrap();
    assert!(
        edits.contains_key("src/c_skeleton") && edits.contains_key("src/c_t0001"),
        "{edits:?}"
    );
    let root3 = repo.graph_edit(&root2, edits).unwrap();
    let (d3, _) = artifacts::redraw(&mut repo, &d2, root3).unwrap();
    assert_eq!(read(&repo, &d3, "c"), hand_c.as_bytes());
    // Not taken back: a shared stylesheet, a new line of words, a page
    // that is no longer markup, and an artifact that is not a page.
    let style = a.replace("#1a1a1a", "#000000");
    let e = artifacts::absorb(&mut repo, &root, &d, "a", style.as_bytes()).unwrap_err();
    assert!(e.to_string().contains("src/design_0"), "{e}");
    let more = a.replace("<p>One line.</p>", "<p>One line.</p><p>And another.</p>");
    let e = artifacts::absorb(&mut repo, &root, &d, "a", more.as_bytes()).unwrap_err();
    assert!(e.to_string().contains("runs"), "{e}");
    assert!(artifacts::absorb(&mut repo, &root, &d, "a", b"plain words\n").is_err());
    let (mut p, pd) = project();
    let proot = pd.root().unwrap();
    let e = artifacts::absorb(&mut p.repo, &proot, &pd, "report", b"<main>x</main>\n").unwrap_err();
    assert!(e.to_string().contains("not a decomposed page"), "{e}");
}
