//! E711: config kept in the graph it configures, read through layers.

use std::collections::BTreeMap;

use ikam_kernel::config::{self, Change, Merged, TEMPLATE};
use ikam_kernel::spec::{self, Key, Local, Origin, RefKind, SpecKind, Ty};
use ikam_kernel::{MemStore, Node, Overlay, Repo, Store, Target};

const KEYS: &[Key] = &[
    Key {
        name: "search.bm25.k1",
        ty: Ty::Float,
        default: "0.9",
        doc: "term saturation",
        since: "test",
    },
    Key {
        name: "search.bm25.b",
        ty: Ty::Float,
        default: "0.4",
        doc: "length normalisation",
        since: "test",
    },
    Key {
        name: "search.query.drop",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "words left out of queries",
        since: "test",
    },
];

const SEARCH: config::Kind = config::Kind {
    name: "search",
    spec: SpecKind::Build,
    keys: KEYS,
};

fn obj(body: &str) -> String {
    format!("apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: x\nspec:\n{body}")
}

fn repo() -> Repo<MemStore> {
    Repo::new(MemStore::default())
}

#[test]
fn an_object_reads_back_with_the_lock_id_of_the_same_file() {
    let mut r = repo();
    let text = obj("  search:\n    bm25:\n      k1: 1.2\n      b: 0.75\n");
    let g = config::empty(&mut r).unwrap();
    let g = config::put(&mut r, &[g], &SEARCH, "lucene", &text).unwrap();
    let got = config::get(&mut r, &[g], &SEARCH, "lucene")
        .unwrap()
        .unwrap();
    assert_eq!(got.label, "config/search/lucene");
    assert_eq!(got.text, text);
    let dir = std::env::temp_dir();
    let mut scratch = repo();
    let from_file = spec::lock(&mut scratch, &text, Origin::Disk(dir), KEYS, &mut Local).unwrap();
    assert_eq!(got.lock.unwrap().id, from_file.id);
    assert!(
        config::get(&mut r, &[g], &SEARCH, "other")
            .unwrap()
            .is_none()
    );
}

#[test]
fn bad_objects_are_refused_on_put_and_on_read() {
    let mut r = repo();
    let g = config::empty(&mut r).unwrap();
    for bad in [
        obj("  search.bm25.k9: 1\n"),
        obj("  search.bm25.k1: fast\n"),
        "apiVersion: ikam/v1\nkind: Load\nspec:\n  search.bm25.k1: 1\n".to_string(),
        "not: [a spec\n".to_string(),
    ] {
        assert!(
            config::put(&mut r, &[g], &SEARCH, "bad", &bad).is_err(),
            "{bad}"
        );
    }
    assert!(config::label("search", "../x").is_err());
    // A node written around `put` configures nothing.
    let label = config::label("search", "sneaky").unwrap();
    let node = Node {
        label: label.clone(),
        target: Target::Inline(obj("  search.bm25.k9: 1\n").into_bytes()),
        edges: vec![],
    };
    let g = r
        .graph_edit(&g, BTreeMap::from([(label, Some(node))]))
        .unwrap();
    assert!(config::get(&mut r, &[g], &SEARCH, "sneaky").is_err());
    let bad = config::verify(&mut r, &[g], &[SEARCH]).unwrap();
    assert_eq!(bad.len(), 1);
    assert!(bad[0].1.contains("k9"), "{bad:?}");
}

#[test]
fn the_project_layer_replaces_turns_off_or_shows_the_defaults() {
    let mut r = repo();
    let shipped = obj("  search.bm25.k1: 1.2\n");
    let defaults = config::layer(&mut r, &[], &[(SEARCH, "plain", &shipped)]).unwrap();
    let project = config::empty(&mut r).unwrap();
    let layers = [defaults, project];
    let got = config::get(&mut r, &layers, &SEARCH, "plain")
        .unwrap()
        .unwrap();
    assert_eq!((got.layer, got.text.as_str()), (0, shipped.as_str()));

    let mine = obj("  search.bm25.k1: 2\n");
    let project = config::put(&mut r, &layers, &SEARCH, "plain", &mine).unwrap();
    let layers = [defaults, project];
    let got = config::get(&mut r, &layers, &SEARCH, "plain")
        .unwrap()
        .unwrap();
    assert_eq!((got.layer, got.text.as_str()), (1, mine.as_str()));

    let project = config::off(&mut r, &project, "search", "plain").unwrap();
    assert!(
        config::get(&mut r, &[defaults, project], &SEARCH, "plain")
            .unwrap()
            .is_none()
    );
    assert!(
        config::names(&r, &[defaults, project], "search")
            .unwrap()
            .is_empty()
    );

    let project = config::remove(&mut r, &project, "search", "plain").unwrap();
    let got = config::get(&mut r, &[defaults, project], &SEARCH, "plain")
        .unwrap()
        .unwrap();
    assert_eq!(got.layer, 0);
    assert_eq!(project, config::empty(&mut r).unwrap());
}

#[test]
fn an_object_uses_a_template_from_the_layers_below() {
    let mut r = repo();
    let base = "apiVersion: ikam/v1\nkind: Template\nspec:\n  search.bm25.k1: 1.2\n  search.bm25.b: 0.75\n";
    let defaults = config::layer(&mut r, &[], &[(TEMPLATE, "lucene", base)]).unwrap();
    let project = config::empty(&mut r).unwrap();
    let mine = obj("  use: template:config/template/lucene\n  search.bm25.b: 0.5\n");
    let project = config::put(&mut r, &[defaults, project], &SEARCH, "tuned", &mine).unwrap();
    let got = config::get(&mut r, &[defaults, project], &SEARCH, "tuned")
        .unwrap()
        .unwrap();
    assert_eq!(got.uses, vec!["config/template/lucene".to_string()]);
    let lock = got.lock.unwrap();
    assert!(lock.text.contains("search.bm25.k1: 1.2"), "{}", lock.text);
    assert!(lock.text.contains("search.bm25.b: 0.5"), "{}", lock.text);
    let node = r.graph_node(&project, &got.label).unwrap().unwrap();
    assert_eq!(node.edges.len(), 1);
    assert_eq!(node.edges[0].label, "use");
    // Without the template below, the object is refused.
    let alone = config::empty(&mut r).unwrap();
    assert!(config::put(&mut r, &[alone], &SEARCH, "tuned", &mine).is_err());
}

#[test]
fn an_imported_file_needs_no_file_beside_it_and_keeps_its_lock_id() {
    let dir = std::env::temp_dir().join(format!("ikam-e711-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("words.txt"), "what\nwhich\n").unwrap();
    std::fs::write(dir.join("words.txt.bak"), "old\n").unwrap();
    let text = obj("  search.query.drop: file:local:words.txt\n");
    std::fs::write(dir.join("drop.yaml"), &text).unwrap();
    let mut scratch = repo();
    let from_file = spec::lock(
        &mut scratch,
        &text,
        Origin::Disk(dir.clone()),
        KEYS,
        &mut Local,
    )
    .unwrap();

    let mut r = repo();
    let g = config::empty(&mut r).unwrap();
    let g = config::import(&mut r, &[g], &SEARCH, "drop", &dir.join("drop.yaml")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let got = config::get(&mut r, &[g], &SEARCH, "drop").unwrap().unwrap();
    assert!(!got.text.contains("local:"), "{}", got.text);
    assert_eq!(got.lock.unwrap().id, from_file.id);
}

#[test]
fn config_is_branched_diffed_and_merged_by_object() {
    let mut r = repo();
    let g = config::empty(&mut r).unwrap();
    let g = config::put(&mut r, &[g], &SEARCH, "a", &obj("  search.bm25.k1: 1\n")).unwrap();
    let g = config::put(&mut r, &[g], &SEARCH, "b", &obj("  search.bm25.k1: 1\n")).unwrap();
    let c0 = config::commit(&mut r, "config", g, "start").unwrap();
    assert_eq!(
        config::branch(&mut r, "config-draft", "config").unwrap(),
        c0
    );

    // Each branch changes a different object.
    let ours = config::put(&mut r, &[g], &SEARCH, "a", &obj("  search.bm25.k1: 2\n")).unwrap();
    config::commit(&mut r, "config", ours, "a to 2").unwrap();
    let theirs = config::off(&mut r, &g, "search", "b").unwrap();
    let theirs = config::put(
        &mut r,
        &[theirs],
        &SEARCH,
        "c",
        &obj("  search.bm25.b: 1\n"),
    )
    .unwrap();
    config::commit(&mut r, "config-draft", theirs, "b off, c added").unwrap();
    assert_eq!(
        config::diff(&r, &g, &theirs).unwrap(),
        vec![
            ("config/search/b".to_string(), Change::TurnedOff),
            ("config/search/c".to_string(), Change::Added)
        ]
    );
    let Merged::Commit(_) = config::merge(&mut r, "config", "config-draft", "merge").unwrap()
    else {
        panic!("not a merge commit")
    };
    let head = config::head(&r, "config").unwrap().unwrap();
    let names: Vec<String> = config::names(&r, &[head], "search")
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(names, vec!["a", "c"]);
    let a = config::get(&mut r, &[head], &SEARCH, "a").unwrap().unwrap();
    assert!(a.text.contains("k1: 2"));

    // Both branches change the same object differently: refused.
    config::branch(&mut r, "config-other", "config").unwrap();
    assert!(config::branch(&mut r, "config-other", "config").is_err());
    let x = config::put(&mut r, &[head], &SEARCH, "a", &obj("  search.bm25.k1: 3\n")).unwrap();
    config::commit(&mut r, "config", x, "a to 3").unwrap();
    let y = config::put(&mut r, &[head], &SEARCH, "a", &obj("  search.bm25.k1: 4\n")).unwrap();
    config::commit(&mut r, "config-other", y, "a to 4").unwrap();
    let before = r.resolve("config").unwrap();
    assert_eq!(
        config::merge(&mut r, "config", "config-other", "m").unwrap(),
        Merged::Conflicts(vec!["config/search/a".into()])
    );
    assert_eq!(r.resolve("config").unwrap(), before);
}

#[test]
fn config_nodes_share_a_graph_with_other_nodes() {
    let mut r = repo();
    let mut nodes: Vec<Node> = (0..5000)
        .map(|i| Node {
            label: format!("doc/{i:06}"),
            target: Target::Inline(format!("page {i}").into_bytes()),
            edges: vec![],
        })
        .collect();
    nodes.push(Node {
        label: "zeta".into(),
        target: Target::None,
        edges: vec![],
    });
    let g = r.put_graph(nodes).unwrap();
    let text = obj("  search.bm25.k1: 1.2\n");
    let g2 = config::put(&mut r, &[g], &SEARCH, "live", &text).unwrap();
    let got = config::get(&mut r, &[g2], &SEARCH, "live")
        .unwrap()
        .unwrap();
    assert_eq!(got.text, text);
    assert_eq!(
        config::diff(&r, &g, &g2).unwrap(),
        vec![("config/search/live".to_string(), Change::Added)]
    );
    assert_eq!(r.graph_diff(&g, &g2).unwrap().len(), 1);
    assert!(config::verify(&mut r, &[g2], &[SEARCH]).unwrap().is_empty());
}

#[test]
fn a_shipped_layer_reads_over_a_store_without_writing_to_it() {
    // The store's own config: one object on the `config` branch.
    let mut r = repo();
    let g = config::empty(&mut r).unwrap();
    let mine = obj("  search.bm25.k1: 2\n");
    let g = config::put(&mut r, &[g], &SEARCH, "mine", &mine).unwrap();
    config::commit(&mut r, config::BRANCH, g, "mine").unwrap();
    let store = r.into_store();
    let ids = store.ids().unwrap();
    let refs = store.refs().unwrap();

    // A reader: the shipped layer built over it, both read, a branch moved.
    let mut o = Repo::new(Overlay::new(store));
    let shipped = obj("  search.bm25.k1: 1.2\n");
    let defaults = config::layer(&mut o, &[], &[(SEARCH, "plain", &shipped)]).unwrap();
    let head = config::head(&o, config::BRANCH).unwrap().unwrap();
    let layers = [defaults, head];
    let plain = config::get(&mut o, &layers, &SEARCH, "plain")
        .unwrap()
        .unwrap();
    assert_eq!((plain.layer, plain.text.as_str()), (0, shipped.as_str()));
    let got = config::get(&mut o, &layers, &SEARCH, "mine")
        .unwrap()
        .unwrap();
    assert_eq!((got.layer, got.text.as_str()), (1, mine.as_str()));
    let off = config::off(&mut o, &head, "search", "mine").unwrap();
    config::commit(&mut o, config::BRANCH, off, "off").unwrap();
    let now = config::head(&o, config::BRANCH).unwrap().unwrap();
    assert!(
        config::get(&mut o, &[defaults, now], &SEARCH, "mine")
            .unwrap()
            .is_none()
    );

    let store = o.into_store().base;
    assert_eq!(store.ids().unwrap(), ids);
    assert_eq!(store.refs().unwrap(), refs);
}
