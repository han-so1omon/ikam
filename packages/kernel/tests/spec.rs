//! Build specs (E511): parsing, composing, locking and storing.

use ikam_kernel::spec::{
    self, Fetch, Key, Loader, Local, Origin, RefKind, Spec, SpecKind, Ty, Value,
};
use ikam_kernel::{
    Arg, Edge, Edit, Error, Id, Kind, MemStore, Node, Object, Repo, Target, TreeEntry, node_key,
};

/// A registry in the shape search would declare (E510): defaults are
/// today's compiled-in values.
const KEYS: &[Key] = &[
    Key {
        name: "search.bm25.k1",
        ty: Ty::Float,
        default: "0.9",
        doc: "BM25 k1",
        since: "E324",
    },
    Key {
        name: "search.bm25.b",
        ty: Ty::Float,
        default: "0.4",
        doc: "BM25 b",
        since: "E324",
    },
    Key {
        name: "search.terms.stem",
        ty: Ty::Word(&["plain", "plural", "porter"]),
        default: "plain",
        doc: "stemmer",
        since: "",
    },
    Key {
        name: "search.query.drop",
        ty: Ty::Ref(RefKind::File),
        default: "none",
        doc: "words dropped from queries",
        since: "",
    },
    Key {
        name: "search.depth",
        ty: Ty::Int,
        default: "100",
        doc: "fused list depth",
        since: "",
    },
    Key {
        name: "search.corpora",
        ty: Ty::List(&Ty::Ref(RefKind::Corpus)),
        default: "[]",
        doc: "extra corpora",
        since: "",
    },
];

fn repo() -> Repo<MemStore> {
    Repo::new(MemStore::default())
}

/// A spec of `kind` with `body` under `spec`.
fn doc(kind: &str, body: &str) -> String {
    let mut out = format!("apiVersion: ikam/v1\nkind: {kind}\nspec:\n");
    for line in body.lines() {
        if !line.is_empty() {
            out.push_str("  ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn build(body: &str) -> String {
    doc("Build", body)
}

fn tpl(body: &str) -> String {
    doc("Template", body)
}

/// A whole spec as given, or `body` as a Build.
fn whole(text: &str, kind: &str) -> String {
    if text.starts_with("apiVersion:") {
        text.into()
    } else {
        doc(kind, text)
    }
}

fn lock(repo: &mut Repo<MemStore>, text: &str) -> Result<spec::Lock, ikam_kernel::Error> {
    spec::lock(repo, &whole(text, "Build"), Origin::Store, KEYS, &mut Local)
}

#[test]
fn empty_spec_locks_to_the_defaults() {
    let mut r = repo();
    let l = lock(&mut r, "").unwrap();
    assert_eq!(
        l.text,
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  search.bm25.b: 0.4\n  search.bm25.k1: 0.9\n  \
         search.corpora: []\n  search.depth: 100\n  search.query.drop: none\n  \
         search.terms.stem: plain\n"
    );
    assert_eq!(l.id, Id::of_content(l.text.as_bytes()));
    // Setting a key to its default is the same build.
    assert_eq!(
        lock(&mut r, "search.bm25.k1: 0.90 # same").unwrap().id,
        l.id
    );
    assert_ne!(lock(&mut r, "search.bm25.k1: 1.2").unwrap().id, l.id);
}

#[test]
fn parse_round_trips_and_keeps_comments_out() {
    let text = "# Lucene weights\nuse: template:t/search.yaml@main\nsearch.bm25.k1: 1.2  # Lucene\n\
                note: \"a # is kept \\\"quoted\\\"\"\nlist: [1, two, \"3\"]\nhole: ~\n\
                title: plain text is text\nempty:\n";
    let s = Spec::parse(&build(text)).unwrap();
    assert_eq!(
        s.entries["note"],
        Value::Str("a # is kept \"quoted\"".into())
    );
    assert_eq!(s.entries["hole"], Value::Unset);
    assert_eq!(s.entries["empty"], Value::Unset);
    assert_eq!(s.entries["title"], Value::Str("plain text is text".into()));
    assert_eq!(
        s.entries["list"],
        Value::List(vec![
            Value::Num(1.0),
            Value::Word("two".into()),
            Value::Str("3".into())
        ])
    );
    assert_eq!(Spec::parse(&s.text()).unwrap(), s);
    // Only plain YAML: one mapping, no anchors, aliases, tags or second
    // documents, each key once however it is written.
    for (bad, why) in [
        ("K1: 1.2", "bad key"),
        ("a.b: 1\na.b: 2", "set twice"),
        ("a:\n  b: 1\na.b: 2", "set twice"),
        ("a: [1", ""),
        ("a: -nan", "bad number"),
        ("a: 2026-11-29", "quote text"),
        ("a: &x 1\nb: *x", "anchors"),
        ("a: !!str 1", "tags"),
        ("- a\n- b", "a mapping"),
        ("a: {}", "empty mapping"),
        ("? [a]\n: 1", "a key is a name"),
        ("a: [[1]]", "plain values"),
        ("a: [1, ~]", "not ~"),
        ("use: [search.bm25.k1]", "use"),
    ] {
        let e = Spec::parse(&build(bad)).unwrap_err().to_string();
        assert!(e.contains(why), "{bad}: {e}");
    }
    assert_eq!(
        Spec::parse(&build("# only a comment\n")).unwrap(),
        Spec::default()
    );
}

#[test]
fn a_spec_is_laid_out_like_a_kubernetes_resource() {
    let text = "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: search-live\n  labels:\n    \
                corpus: officeqa\n    app.example/tier: \"2\"\n  annotations:\n    note: |\n      \
                tuned on Nov 28\n      see E501\nspec:\n  use: template:t/search.yaml@main\n  \
                search.bm25.k1: 1.2\n";
    let s = Spec::parse(text).unwrap();
    assert_eq!(s.kind, SpecKind::Build);
    assert_eq!(s.meta.name.as_deref(), Some("search-live"));
    assert_eq!(s.meta.labels["corpus"], "officeqa");
    assert_eq!(s.meta.labels["app.example/tier"], "2");
    assert_eq!(s.meta.annotations["note"], "tuned on Nov 28\nsee E501\n");
    assert_eq!(s.uses.len(), 1);
    assert_eq!(Spec::parse(&s.text()).unwrap(), s);
    // An empty body is `spec: {}`, `spec:` or no `spec` at all.
    for body in ["spec: {}\n", "spec:\n", ""] {
        let s = Spec::parse(&format!("apiVersion: ikam/v1\nkind: Build\n{body}")).unwrap();
        assert!(s.entries.is_empty() && s.uses.is_empty(), "{body}");
    }
    for (bad, why) in [
        ("", "starts with apiVersion: ikam/v1"),
        ("# only a comment\n", "starts with apiVersion"),
        ("kind: Build\nspec: {}", "starts with apiVersion"),
        ("apiVersion: ikam/v1\nspec: {}", "and a kind"),
        (
            "apiVersion: ikam/v2\nkind: Build",
            "reads apiVersion: ikam/v1",
        ),
        ("apiVersion: ikam/v1\nkind: build", "not one of Build, Load"),
        (
            "apiVersion: ikam/v1\nkind: Build\nkind: Load",
            "kind is set twice",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\nsearch.depth: 1",
            "unknown top-level key",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\nspec: [a]",
            "spec is a mapping",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: Search",
            "metadata.name",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  owner: me",
            "unknown metadata key",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  labels:\n    a: [1]",
            "metadata.labels.a",
        ),
        (
            "apiVersion: ikam/v1\nkind: Build\n---\nspec: {}",
            "one YAML document",
        ),
    ] {
        let e = Spec::parse(bad).unwrap_err().to_string();
        assert!(e.contains(why), "{bad}: {e}");
    }
}

#[test]
fn metadata_is_kept_beside_the_lock_not_in_its_identity() {
    let mut r = repo();
    let bare = lock(&mut r, "search.depth: 7\n").unwrap();
    let named = lock(
        &mut r,
        "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: shallow\n  labels:\n    \
         corpus: officeqa\nspec:\n  search:\n    depth: 7\n",
    )
    .unwrap();
    assert_eq!((named.id, &named.text), (bare.id, &bare.text));
    assert_eq!(named.kind, SpecKind::Build);
    assert_eq!(named.meta.name.as_deref(), Some("shallow"));
    let c = named.commit(&mut r, "shallow").unwrap();
    let Object::Commit(commit) = r.get(&c).unwrap() else {
        panic!()
    };
    let (_, meta) = spec::at_path(&r, commit.tree, "metadata").unwrap();
    let meta = String::from_utf8(r.read_content(&meta).unwrap()).unwrap();
    assert_eq!(
        meta,
        "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: shallow\n  labels:\n    \
         corpus: officeqa\n"
    );
}

#[test]
fn each_kind_is_used_the_way_it_says() {
    let mut r = repo();
    let f = r.put_content(b"a,b\n").unwrap().id;
    let source = format!("source.s.from: file:id:{f}\nsource.s.as: csv\n");
    // A Template is used, never locked.
    let e = lock(&mut r, &tpl("search.depth: 7\n"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("not locked itself"), "{e}");
    // Views, designs and outputs (E560) are read where they are drawn.
    for kind in ["View", "Design", "Output"] {
        let text = doc(kind, "title: t\n");
        assert_eq!(Spec::parse(&text).unwrap().kind.name(), kind);
        let e = lock(&mut r, &text).unwrap_err().to_string();
        assert!(e.contains("is read where it is drawn"), "{kind}: {e}");
    }
    // A Build names inputs as references; a Load names at least one source.
    let e = lock_sources(&mut r, &build(&source), Origin::Store)
        .unwrap_err()
        .to_string();
    assert!(e.contains("sources (s) go in a Load or a Case"), "{e}");
    let e = lock_sources(&mut r, "search.depth: 7\n", Origin::Store)
        .unwrap_err()
        .to_string();
    assert!(e.contains("a Load names at least one source"), "{e}");
    // A Case may do both.
    let l = lock_sources(
        &mut r,
        &doc("Case", &format!("{source}search.depth: 7\n")),
        Origin::Store,
    )
    .unwrap();
    assert_eq!((l.kind, l.sources.len()), (SpecKind::Case, 1));
    // `use: template:` takes a Template and `use: case:` a tree whose
    // case.yaml is a Case.
    let not_template = r
        .put_content(build("search.depth: 7\n").as_bytes())
        .unwrap()
        .id;
    let e = lock(&mut r, &format!("use: template:id:{not_template}\n"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("is a Build, not a Template"), "{e}");
    let case = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "case.yaml".into(),
                id: not_template,
            }],
        )
        .unwrap();
    let e = lock(&mut r, &format!("use: case:id:{case}\n"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("is a Build, not a Case"), "{e}");
}

#[test]
fn nested_and_dotted_keys_name_the_same_key() {
    let mut r = repo();
    let dotted = lock(&mut r, "search.bm25.k1: 1.2\nsearch.terms.stem: porter\n").unwrap();
    for text in [
        "search:\n  bm25:\n    k1: 1.2\n  terms:\n    stem: porter\n",
        "search:\n  terms.stem: porter # mixed\n  bm25.k1: 1.2\n",
        "{search: {bm25: {k1: 1.2}, terms: {stem: \"porter\"}}}",
        "search.terms.stem: 'porter'\nsearch:\n  bm25:\n    k1: 1.20\n",
    ] {
        assert_eq!(lock(&mut r, text).unwrap().id, dotted.id, "{text}");
    }
}

#[test]
fn a_lock_with_its_defaults_left_out_locks_to_itself() {
    // E714: a config commit keeps each lock with keys at their default
    // left out; a reader reads them at their default, and locking it
    // again gives the lock back.
    let mut r = repo();
    let stop = r.put_content(b"the\n").unwrap().id;
    let l = lock(
        &mut r,
        &format!("search.bm25.k1: 1.2\nsearch.bm25.b: 0.4\nsearch.query.drop: file:id:{stop}\n"),
    )
    .unwrap();
    let sparse = spec::sparse(&l.text, KEYS).unwrap();
    let set: Vec<String> = Spec::parse(&sparse).unwrap().entries.into_keys().collect();
    assert_eq!(set, ["search.bm25.k1", "search.query.drop"], "{sparse}");
    let again = lock(&mut r, &sparse).unwrap();
    assert_eq!((again.id, again.text), (l.id, l.text));
    // Every key at its default: nothing is set.
    let d = lock(&mut r, "").unwrap();
    let sparse = spec::sparse(&d.text, KEYS).unwrap();
    assert!(Spec::parse(&sparse).unwrap().entries.is_empty(), "{sparse}");
    assert_eq!(lock(&mut r, &sparse).unwrap().id, d.id);
}

#[test]
fn a_lock_is_a_spec_that_locks_to_itself() {
    let mut r = repo();
    let stop = r.put_content(b"the\n").unwrap().id;
    let docs = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "a.md".into(),
                id: stop,
            }],
        )
        .unwrap();
    let text = format!(
        "search:\n  query.drop: file:id:{stop}\n  corpora: [corpus:id:{docs}]\n  depth: 7\n\
         source.s.from: file:id:{stop}\nsource.s.as: csv\nsource.s.delimiter: \"\\t\"\n"
    );
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    assert!(Spec::parse(&l.text).is_ok(), "{}", l.text);
    assert!(
        l.text.contains("  source.s.delimiter: \"\\t\"\n"),
        "{}",
        l.text
    );
    let again = lock_sources(&mut r, &l.text, Origin::Store).unwrap();
    assert_eq!((again.id, again.text), (l.id, l.text));
}

#[test]
fn yaml_types_do_not_surprise() {
    let mut r = repo();
    let f = r.put_content(b"a;b\n").unwrap().id;
    let base = format!("source.s.from: file:id:{f}\nsource.s.as: csv\n");
    // YAML 1.2: `no` is a word, not false, so a bool key refuses it.
    let e = lock_sources(
        &mut r,
        &format!("{base}source.s.header: no\n"),
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("takes true or false"), "{e}");
    // A text key refuses a number; quoted, it is text.
    let e = lock_sources(
        &mut r,
        &format!("{base}source.s.delimiter: 1\n"),
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("quote it"), "{e}");
    // Plain or quoted, the same text is the same build.
    let plain = lock_sources(
        &mut r,
        &format!("{base}source.s.delimiter: ;\n"),
        Origin::Store,
    )
    .unwrap();
    let quoted = lock_sources(
        &mut r,
        &format!("{base}source.s.delimiter: \";\"\n"),
        Origin::Store,
    )
    .unwrap();
    assert_eq!(plain.id, quoted.id);
    assert_eq!(
        plain.sources["s"].params["delimiter"],
        Value::Str(";".into())
    );
}

#[test]
fn unknown_keys_and_wrong_types_are_refused() {
    let mut r = repo();
    let e = lock(&mut r, "search.bm25.k: 1").unwrap_err().to_string();
    assert!(e.contains("unknown keys: search.bm25.k"), "{e}");
    let e = lock(&mut r, "search.terms.stem: snowball")
        .unwrap_err()
        .to_string();
    assert!(e.contains("not one of plain, plural, porter"), "{e}");
    assert!(lock(&mut r, "search.depth: 1.5").is_err());
    assert!(lock(&mut r, "search.bm25.b: porter").is_err());
    assert!(lock(&mut r, "search.query.drop: corpus:a/b@main").is_err());
}

#[test]
fn templates_fill_in_order_and_holes_must_be_filled() {
    let mut r = repo();
    let template = r
        .put_content(tpl("search.bm25.k1: ~\nsearch.terms.stem: porter\n").as_bytes())
        .unwrap()
        .id;
    let base = format!("use: template:id:{template}\n");
    let e = lock(&mut r, &base).unwrap_err().to_string();
    assert!(e.contains("not filled in: search.bm25.k1"), "{e}");
    let l = lock(
        &mut r,
        &format!("{base}search.bm25.k1: 1.2\nsearch.terms.stem: plural\n"),
    )
    .unwrap();
    assert!(
        l.text.contains("search.bm25.k1: 1.2\n") && l.text.contains("search.terms.stem: plural\n")
    );
    assert!(
        l.origins
            .contains(&format!("use=template:id:{template} id:{template}"))
    );

    // A later `use` wins over an earlier one; a cycle is refused.
    let lucene = r
        .put_content(tpl("search.bm25.k1: 1.2\nsearch.bm25.b: 0.75\n").as_bytes())
        .unwrap()
        .id;
    let both = format!("use:\n  - template:id:{template}\n  - template:id:{lucene}\n");
    let l = lock(&mut r, &both).unwrap();
    assert!(
        l.text.contains("search.terms.stem: porter\n") && l.text.contains("search.bm25.b: 0.75\n")
    );
    let twice = format!("use: [template:id:{lucene}, template:id:{lucene}]\n");
    assert!(
        lock(&mut r, &twice)
            .unwrap_err()
            .to_string()
            .contains("cycle")
    );
}

#[test]
fn local_files_and_folders_are_ingested_and_named_by_content() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stop.txt"), "the\nof\n").unwrap();
    std::fs::create_dir_all(dir.path().join("docs/q1")).unwrap();
    std::fs::write(dir.path().join("docs/q1/a.md"), "# A\n").unwrap();
    std::fs::write(dir.path().join("docs/b.md"), "# B\n").unwrap();
    let text =
        build("search.query.drop: file:local:stop.txt\nsearch.corpora: [corpus:local:docs]\n");
    let mut r = repo();
    let l = spec::lock(
        &mut r,
        &text,
        Origin::Disk(dir.path().into()),
        KEYS,
        &mut Local,
    )
    .unwrap();
    let (kind, stop) = l.inputs["search.query.drop"];
    assert_eq!(
        (kind, r.read_content(&stop).unwrap()),
        (Kind::File, b"the\nof\n".to_vec())
    );
    assert!(
        l.text
            .contains(&format!("search.query.drop: file:id:{stop}\n"))
    );
    let (kind, docs) = l.inputs["search.corpora.0"];
    assert_eq!(kind, Kind::Tree);
    let (_, a) = spec::at_path(&r, docs, "q1/a.md").unwrap();
    assert_eq!(r.read_content(&a).unwrap(), b"# A\n");
    assert!(
        l.origins
            .contains("search.query.drop=file:local:stop.txt\n")
    );

    // The same bytes in the store, named by path, give the same build.
    let root = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "lists/stop.txt".into(),
                id: stop,
            }],
        )
        .unwrap();
    r.commit("main", root, "").unwrap();
    let by_path = format!(
        "search.query.drop: file:lists/stop.txt@main\nsearch.corpora: [corpus:id:{docs}]\n"
    );
    assert_eq!(lock(&mut r, &by_path).unwrap().id, l.id);
}

#[test]
fn a_missing_local_file_names_its_reference() {
    let dir = tempfile::tempdir().unwrap();
    let e = spec::lock(
        &mut repo(),
        &build("search.query.drop: file:local:missing.txt\n"),
        Origin::Disk(dir.path().into()),
        KEYS,
        &mut Local,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("file:local:missing.txt"), "{e}");
}

#[test]
fn a_spec_not_read_from_disk_cannot_name_local_files() {
    let mut r = repo();
    let e = lock(&mut r, "search.query.drop: file:local:/etc/passwd")
        .unwrap_err()
        .to_string();
    assert!(e.contains("only in a spec read from disk"), "{e}");
    // Nor can a template it uses, even when the top spec came from disk.
    let t = r
        .put_content(tpl("search.query.drop: file:local:secret.txt\n").as_bytes())
        .unwrap()
        .id;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret.txt"), "x").unwrap();
    let text = build(&format!("use: template:id:{t}\n"));
    let e = spec::lock(
        &mut r,
        &text,
        Origin::Disk(dir.path().into()),
        KEYS,
        &mut Local,
    )
    .unwrap_err();
    assert!(
        e.to_string().contains("only in a spec read from disk"),
        "{e}"
    );
    let e = lock(
        &mut r,
        "search.query.drop: file:share:lib/templates/stop.txt",
    )
    .unwrap_err();
    assert!(e.to_string().contains("resolve on a host"), "{e}");
}

#[test]
fn a_case_is_a_tree_with_its_spec_at_the_root() {
    let mut r = repo();
    let spec_id = r
        .put_content(doc("Case", "search.terms.stem: porter\n").as_bytes())
        .unwrap()
        .id;
    let data = r.put_content(b"invoice,total\n1,10\n").unwrap().id;
    let case = r
        .edit_tree(
            None,
            &[
                Edit::Put {
                    path: "case.yaml".into(),
                    id: spec_id,
                },
                Edit::Put {
                    path: "data/invoices.csv".into(),
                    id: data,
                },
            ],
        )
        .unwrap();
    let l = lock(&mut r, &format!("use: case:id:{case}\nsearch.depth: 50\n")).unwrap();
    assert!(
        l.text.contains("search.terms.stem: porter\n") && l.text.contains("search.depth: 50\n")
    );
    let not_case = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "x".into(),
                id: data,
            }],
        )
        .unwrap();
    assert!(lock(&mut r, &format!("use: case:id:{not_case}\n")).is_err());
}

#[test]
fn a_lock_commits_with_its_inputs_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stop.txt"), "the\n").unwrap();
    let mut r = repo();
    let text = build("search.bm25.k1: 1.2\nsearch.query.drop: file:local:stop.txt\n");
    let l = spec::lock(
        &mut r,
        &text,
        Origin::Disk(dir.path().into()),
        KEYS,
        &mut Local,
    )
    .unwrap();
    let c = l.commit(&mut r, "officeqa").unwrap();
    assert_eq!(l.commit(&mut r, "officeqa").unwrap(), c);
    let Object::Commit(commit) = r.get(&c).unwrap() else {
        panic!()
    };
    let (_, lock_id) = spec::at_path(&r, commit.tree, "lock").unwrap();
    assert_eq!(lock_id, l.id);
    assert_eq!(r.read_content(&lock_id).unwrap(), l.text.as_bytes());
    let (_, stop) = spec::at_path(&r, commit.tree, "inputs/search.query.drop").unwrap();
    assert_eq!(r.read_content(&stop).unwrap(), b"the\n");
    r.gc().unwrap();
    assert!(r.fsck().unwrap().is_empty());
    assert_eq!(r.read_content(&stop).unwrap(), b"the\n");
}

#[test]
fn defaults_lists_every_key() {
    let d = spec::defaults(KEYS);
    assert_eq!(
        d.lines()
            .filter(|l| l.starts_with("  ") && !l.trim_start().starts_with('#'))
            .count(),
        KEYS.len()
    );
    assert!(
        d.starts_with("apiVersion: ikam/v1\nkind: Build\nspec:\n"),
        "{d}"
    );
    assert!(d.contains("  # BM25 k1 (E324); Float\n  search.bm25.k1: 0.9\n"));
    // The printed defaults are themselves a spec that locks to the defaults.
    let mut r = repo();
    assert_eq!(lock(&mut r, &d).unwrap().id, lock(&mut r, "").unwrap().id);
}

/// Loaders in the shape a component would declare: each names the keys it
/// reads under `source.<name>.`.
const LOADERS: &[Loader] = &[
    Loader {
        name: "csv",
        doc: "rows of delimited fields",
        keys: &[
            Key {
                name: "header",
                ty: Ty::Bool,
                default: "true",
                doc: "the first row names the columns",
                since: "",
            },
            Key {
                name: "delimiter",
                ty: Ty::Str,
                default: "\",\"",
                doc: "field separator",
                since: "",
            },
        ],
    },
    Loader {
        name: "lines",
        doc: "one entry per line",
        keys: &[Key {
            name: "lower",
            ty: Ty::Bool,
            default: "false",
            doc: "lower-case each line",
            since: "",
        }],
    },
];

fn lock_sources(
    repo: &mut Repo<MemStore>,
    text: &str,
    from: Origin,
) -> Result<spec::Lock, ikam_kernel::Error> {
    spec::lock_with(repo, &whole(text, "Load"), from, KEYS, LOADERS, &mut Local)
}

#[test]
fn a_source_says_where_and_how_and_its_keys_are_the_loaders() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("invoices.csv"), "invoice;total\n1;10\n").unwrap();
    let text = "source.invoices.from: file:local:invoices.csv\n\
                source.invoices.as: csv\n\
                source.invoices.delimiter: \";\"\n";
    let mut r = repo();
    let l = lock_sources(&mut r, text, Origin::Disk(dir.path().into())).unwrap();
    let s = &l.sources["invoices"];
    assert_eq!(s.loader, "csv");
    assert_eq!(s.input.0, Kind::File);
    assert_eq!(
        r.read_content(&s.input.1).unwrap(),
        b"invoice;total\n1;10\n"
    );
    // The loader's keys are filled with its defaults.
    assert_eq!(s.params["header"], Value::Bool(true));
    assert_eq!(s.params["delimiter"], Value::Str(";".into()));
    assert_eq!(s.params.len(), 2);
    for line in [
        "source.invoices.as: csv\n".to_string(),
        "source.invoices.delimiter: \";\"\n".to_string(),
        format!("source.invoices.from: file:id:{}\n", s.input.1),
        "source.invoices.header: true\n".to_string(),
    ] {
        assert!(l.text.contains(&line), "{line} in {}", l.text);
    }
    assert!(
        l.origins
            .contains("source.invoices.from=file:local:invoices.csv\n")
    );
    // The same bytes named in the store load the same build; the same
    // bytes read another way are another build.
    let by_id = format!(
        "source.invoices.from: file:id:{}\nsource.invoices.as: csv\n\
         source.invoices.delimiter: \";\"\n",
        s.input.1
    );
    assert_eq!(
        lock_sources(&mut r, &by_id, Origin::Store).unwrap().id,
        l.id
    );
    let as_lines = format!(
        "source.invoices.from: file:id:{}\nsource.invoices.as: lines\n",
        s.input.1
    );
    assert_ne!(
        lock_sources(&mut r, &as_lines, Origin::Store).unwrap().id,
        l.id
    );
}

#[test]
fn a_template_can_say_how_and_the_spec_where() {
    let mut r = repo();
    let stop = r.put_content(b"The\nOf\n").unwrap().id;
    let profile = r
        .put_content(tpl("source.stop.as: lines\nsource.stop.lower: true\n").as_bytes())
        .unwrap()
        .id;
    let l = lock_sources(
        &mut r,
        &format!("use: template:id:{profile}\nsource.stop.from: file:id:{stop}\n"),
        Origin::Store,
    )
    .unwrap();
    assert_eq!(l.sources["stop"].loader, "lines");
    assert_eq!(l.sources["stop"].params["lower"], Value::Bool(true));
    let e = lock_sources(
        &mut r,
        &format!("use: template:id:{profile}\n"),
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("not filled in: source.stop.from"), "{e}");
}

#[test]
fn unknown_loaders_and_their_keys_are_refused() {
    let mut r = repo();
    let f = r.put_content(b"x\n").unwrap().id;
    let err = |r: &mut Repo<MemStore>, text: String| {
        lock_sources(r, &text, Origin::Store)
            .unwrap_err()
            .to_string()
    };
    let e = err(
        &mut r,
        format!("source.x.from: file:id:{f}\nsource.x.as: parquet\n"),
    );
    assert!(e.contains("no loader parquet (loaders: csv, lines)"), "{e}");
    let e = err(
        &mut r,
        format!("source.x.from: file:id:{f}\nsource.x.as: lines\nsource.x.delimiter: \",\"\n"),
    );
    assert!(e.contains("unknown keys: source.x.delimiter"), "{e}");
    let e = err(&mut r, format!("source.x.from: file:id:{f}\n"));
    assert!(e.contains("not filled in: source.x.as"), "{e}");
    let e = err(&mut r, "source.x.as: csv\n".into());
    assert!(e.contains("not filled in: source.x.from"), "{e}");
    // Quoted or plain, a loader's name is the same loader.
    let quoted = lock_sources(
        &mut r,
        &format!("source.x.from: file:id:{f}\nsource.x.as: \"csv\"\n"),
        Origin::Store,
    )
    .unwrap();
    assert_eq!(quoted.sources["x"].loader, "csv");
    // With no loaders given, a spec with sources is refused.
    let e = spec::lock(
        &mut r,
        &doc(
            "Load",
            &format!("source.x.from: file:id:{f}\nsource.x.as: csv\n"),
        ),
        Origin::Store,
        KEYS,
        &mut Local,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("no loader csv (loaders: none)"), "{e}");
}

#[test]
fn a_url_resolves_here_only_pinned_and_stored() {
    let body: &[u8] = b"a,b\n1,2\n";
    let id = repo().put_content(body).unwrap().id;
    let pinned =
        format!("source.w.from: file:url:https://example.com/w.csv#id={id}\nsource.w.as: csv\n");
    let mut r = repo();
    let e = lock_sources(&mut r, &pinned, Origin::Store)
        .unwrap_err()
        .to_string();
    assert!(e.contains("urls are fetched"), "{e}");
    r.put_content(body).unwrap();
    let l = lock_sources(&mut r, &pinned, Origin::Store).unwrap();
    assert_eq!(l.sources["w"].input, (Kind::File, id));
    assert!(l.origins.contains(&format!(
        "source.w.from=file:url:https://example.com/w.csv#id={id}\n"
    )));
    // Downloaded or read from disk, the same bytes are the same build.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("w.csv"), body).unwrap();
    let local = "source.w.from: file:local:w.csv\nsource.w.as: csv\n";
    assert_eq!(
        lock_sources(&mut r, local, Origin::Disk(dir.path().into()))
            .unwrap()
            .id,
        l.id
    );
    // An unpinned url never resolves here, and a url names a web host.
    let e = lock_sources(
        &mut r,
        "source.w.from: file:url:https://example.com/w.csv\nsource.w.as: csv\n",
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("urls are fetched"), "{e}");
    for bad in ["url:ftp://example.com/w", "url:https://", "url:https:///w"] {
        assert!(
            Spec::parse(&build(&format!("search.query.drop: file:{bad}\n"))).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_load_commits_what_the_loaders_make_and_names_its_lock() {
    let mut r = repo();
    let stop = r.put_content(b"The\nOf\n").unwrap().id;
    let text = format!(
        "source.stop.from: file:id:{stop}\nsource.stop.as: lines\nsource.stop.lower: true\n"
    );
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    // A toy `lines` loader: one file per line.
    let c = l
        .load(&mut r, "data/stop", "load stop words", |repo, name, src| {
            assert_eq!((name, src.loader.as_str()), ("stop", "lines"));
            let bytes = repo.read_content(&src.input.1)?;
            let lower = src.params["lower"] == Value::Bool(true);
            let entries = String::from_utf8_lossy(&bytes)
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    let line = if lower {
                        line.to_lowercase()
                    } else {
                        line.to_string()
                    };
                    Ok(TreeEntry {
                        name: format!("{i:04}"),
                        kind: Kind::File,
                        id: repo.put_content(line.as_bytes())?.id,
                    })
                })
                .collect::<Result<Vec<_>, Error>>()?;
            Ok((Kind::Tree, repo.put(&Object::tree(entries)?)?))
        })
        .unwrap();
    assert_eq!(spec::built_with(&r, &c).unwrap(), Some(l.id));
    let Object::Commit(commit) = r.get(&c).unwrap() else {
        panic!()
    };
    assert_eq!(
        commit.message,
        format!("load stop words\n\n{}{}", spec::SPEC_TRAILER, l.id)
    );
    let (_, first) = spec::at_path(&r, commit.tree, "stop/0000").unwrap();
    assert_eq!(r.read_content(&first).unwrap(), b"the");
    // The lock and what it read are kept beside the data.
    let specs = r.resolve("specs/data/stop").unwrap();
    let Object::Commit(kept) = r.get(&specs).unwrap() else {
        panic!()
    };
    assert_eq!(spec::at_path(&r, kept.tree, "lock").unwrap().1, l.id);
    assert_eq!(
        spec::at_path(&r, kept.tree, "inputs/source.stop.from")
            .unwrap()
            .1,
        stop
    );
    // A commit made by hand names no lock; a spec with no sources loads
    // nothing.
    let by_hand = r.commit("main", commit.tree, "by hand").unwrap();
    assert_eq!(spec::built_with(&r, &by_hand).unwrap(), None);
    let none = lock(&mut r, "").unwrap();
    assert!(
        none.load(&mut r, "x", "", |_, _, _| unreachable!())
            .is_err()
    );
    r.gc().unwrap();
    assert!(r.fsck().unwrap().is_empty());
}

// E516: a spec links to a behavior, feature or corpus, and lowering brings
// it into ikam format where the spec places it in the tree and its graphs.

/// A loader that keeps what it reads as it is.
fn as_is(
    _: &mut Repo<MemStore>,
    _: &str,
    src: &spec::Source,
    _: &std::collections::BTreeMap<String, (Kind, Id)>,
) -> Result<(Kind, Id), Error> {
    Ok(src.input)
}

fn lock_fetch(
    repo: &mut Repo<MemStore>,
    text: &str,
    from: Origin,
    fetch: impl FnMut(&str) -> Result<Vec<u8>, Error>,
) -> Result<spec::Lock, Error> {
    spec::lock_with(
        repo,
        &whole(text, "Load"),
        from,
        KEYS,
        LOADERS,
        &mut Fetch(fetch),
    )
}

/// A spec read from disk (it names no local files, so the folder is not
/// read).
fn disk() -> Origin {
    Origin::Disk(".".into())
}

fn head_tree(repo: &Repo<MemStore>, rf: &str) -> Id {
    let Object::Commit(c) = repo.get(&repo.resolve(rf).unwrap()).unwrap() else {
        panic!()
    };
    c.tree
}

#[test]
fn a_link_is_fetched_once_and_pinned_by_its_lock() {
    let body: &[u8] = b"a,b\n1,2\n";
    let link = "source.w.from: file:url:https://example.com/w.csv\nsource.w.as: csv\n";
    let mut r = repo();
    let mut calls = Vec::new();
    let l = lock_fetch(&mut r, link, disk(), |url| {
        calls.push(url.to_string());
        Ok(body.to_vec())
    })
    .unwrap();
    assert_eq!(calls, ["https://example.com/w.csv"]);
    let id = l.sources["w"].input.1;
    assert_eq!(r.read_content(&id).unwrap(), body);
    // The lock names the bytes; the origins keep the link.
    assert!(
        l.text.contains(&format!("source.w.from: file:id:{id}\n")),
        "{}",
        l.text
    );
    assert!(
        l.origins
            .contains("source.w.from=file:url:https://example.com/w.csv\n")
    );
    // Locking the lock again needs no network.
    let again = spec::lock_with(&mut r, &l.text, Origin::Store, KEYS, LOADERS, &mut Local).unwrap();
    assert_eq!(again.id, l.id);
    // A pinned link whose bytes are stored is not fetched again.
    let pinned =
        format!("source.w.from: file:url:https://example.com/w.csv#id={id}\nsource.w.as: csv\n");
    let p = lock_fetch(&mut r, &pinned, disk(), |_| unreachable!()).unwrap();
    assert_eq!(p.id, l.id);
    // New bytes at the link are a new build, and bytes that are not the
    // pinned ones are refused.
    let changed = lock_fetch(&mut repo(), link, disk(), |_| Ok(b"a,b\n3,4\n".to_vec())).unwrap();
    assert_ne!(changed.id, l.id);
    let e = lock_fetch(&mut repo(), &pinned, disk(), |_| Ok(b"other".to_vec()))
        .unwrap_err()
        .to_string();
    assert!(e.contains("not the pinned"), "{e}");
    // The downloader's refusal names the link.
    let e = lock_fetch(&mut repo(), link, disk(), |_| {
        Err(Error::Spec("host not allowed".into()))
    })
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("https://example.com/w.csv") && e.contains("host not allowed"),
        "{e}"
    );
    // Other references resolve as they do without fetching.
    let f = r.put_content(b"x\n").unwrap().id;
    let by_id = format!("source.w.from: file:id:{f}\nsource.w.as: lines\n");
    assert!(lock_fetch(&mut r, &by_id, Origin::Store, |_| unreachable!()).is_ok());
}

#[test]
fn a_shared_spec_never_makes_its_reader_download() {
    let body: &[u8] = b"a,b\n1,2\n";
    let id = repo().put_content(body).unwrap().id;
    let link = "source.w.from: file:url:https://example.com/w.csv\nsource.w.as: csv\n";
    let pinned =
        format!("source.w.from: file:url:https://example.com/w.csv#id={id}\nsource.w.as: csv\n");
    let mut r = repo();
    // Unpinned, or pinned to bytes not stored: refused, and the
    // downloader is never called.
    for text in [link.to_string(), pinned.clone()] {
        let e = lock_fetch(&mut r, &text, Origin::Store, |_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(e.contains("downloads nothing"), "{e}");
    }
    // Pinned to bytes that are stored, as a shared lock's inputs are, it
    // resolves to them.
    r.put_content(body).unwrap();
    let l = lock_fetch(&mut r, &pinned, Origin::Store, |_| unreachable!()).unwrap();
    assert_eq!(l.sources["w"].input, (Kind::File, id));
}

#[test]
fn lowering_places_sources_beside_what_the_tree_holds() {
    let mut r = repo();
    let keep = r.put_content(b"kept\n").unwrap().id;
    let tree = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "keep.txt".into(),
                id: keep,
            }],
        )
        .unwrap();
    r.commit("data", tree, "by hand").unwrap();
    let (a, b) = (
        r.put_content(b"a\n").unwrap().id,
        r.put_content(b"b\n").unwrap().id,
    );
    let text = format!(
        "source.a.from: file:id:{a}\nsource.a.as: lines\n\
         source.b.from: file:id:{b}\nsource.b.as: lines\nsource.b.at: nested/dir/b\n"
    );
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    assert_eq!(l.sources["a"].at.as_deref(), Some("a"));
    assert!(l.text.contains("  source.a.at: \"a\"\n"), "{}", l.text);
    l.lower(&mut r, "data", "", as_is).unwrap();
    let t = head_tree(&r, "data");
    assert_eq!(spec::at_path(&r, t, "keep.txt").unwrap().1, keep);
    assert_eq!(spec::at_path(&r, t, "a").unwrap().1, a);
    assert_eq!(spec::at_path(&r, t, "nested/dir/b").unwrap().1, b);
    // Placing a source at its own name is the default, the same build.
    let explicit = format!("{text}source.a.at: a\n");
    assert_eq!(
        lock_sources(&mut r, &explicit, Origin::Store).unwrap().id,
        l.id
    );
    // Somewhere else is another build; "" places it nowhere.
    let moved = format!("{text}source.a.at: \"\"\n");
    let m = lock_sources(&mut r, &moved, Origin::Store).unwrap();
    assert_ne!(m.id, l.id);
    assert_eq!(m.sources["a"].at, None);
    // A file in the way is refused, and so are sources that land on each
    // other.
    let through =
        format!("source.a.from: file:id:{a}\nsource.a.as: lines\nsource.a.at: keep.txt/a\n");
    let e = lock_sources(&mut r, &through, Origin::Store)
        .unwrap()
        .lower(&mut r, "data", "", as_is)
        .unwrap_err()
        .to_string();
    assert!(e.contains("keep.txt is a File, not a folder"), "{e}");
    for clash in ["source.b.at: a\n", "source.b.at: a/b\n"] {
        let clashing = text.replace("source.b.at: nested/dir/b\n", clash);
        let e = lock_sources(&mut r, &clashing, Origin::Store)
            .unwrap_err()
            .to_string();
        assert!(e.contains("overlap"), "{clash}: {e}");
    }
    r.gc().unwrap();
    assert!(r.fsck().unwrap().is_empty());
}

#[test]
fn a_source_becomes_a_node_of_the_graph_it_is_placed_in() {
    let mut r = repo();
    // A graph already there: a tokenizer, and a search step whose
    // embedder slot points at a label nothing fills yet.
    let tok = r.put_content(b"tokenizer\n").unwrap().id;
    let graph = r
        .put_graph(vec![
            Node {
                label: "tokenizer".into(),
                target: Target::Content(Arg::Whole(tok)),
                edges: vec![],
            },
            Node {
                label: "search".into(),
                target: Target::None,
                edges: vec![Edge {
                    to: node_key("embedder"),
                    label: "embeds_with".into(),
                }],
            },
        ])
        .unwrap();
    let tree = r
        .put(
            &Object::tree(vec![TreeEntry {
                name: "pipeline".into(),
                kind: Kind::Graph,
                id: graph,
            }])
            .unwrap(),
        )
        .unwrap();
    r.commit("kb", tree, "by hand").unwrap();
    let table = r.put_content(b"embedding table\n").unwrap().id;
    let text = format!(
        "source.table.from: file:id:{table}\nsource.table.as: lines\n\
         source.table.graph: pipeline\nsource.table.label: embedder\n\
         source.table.edges.tokenizes_with: tokenizer\n"
    );
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    // A node sits in the graph, not also in the tree; one edge target is a
    // list of one.
    let s = &l.sources["table"];
    assert_eq!(s.at, None);
    let p = s.node.as_ref().unwrap();
    assert_eq!(
        (p.graph.as_str(), p.label.as_str()),
        ("pipeline", "embedder")
    );
    assert_eq!(p.edges["tokenizes_with"], ["tokenizer"]);
    let listed = text.replace("tokenizes_with: tokenizer", "tokenizes_with: [tokenizer]");
    assert_eq!(
        lock_sources(&mut r, &listed, Origin::Store).unwrap().id,
        l.id
    );
    l.lower(&mut r, "kb", "add the embedder", as_is).unwrap();
    let g = spec::at_path(&r, head_tree(&r, "kb"), "pipeline").unwrap();
    assert_eq!(g.0, Kind::Graph);
    let n = r.graph_node(&g.1, "embedder").unwrap().unwrap();
    assert_eq!(n.target, Target::Content(Arg::Whole(table)));
    assert_eq!(
        n.edges,
        [Edge {
            to: node_key("tokenizer"),
            label: "tokenizes_with".into()
        }]
    );
    // What was there stays, and the edge into the filled label now lands.
    assert!(r.graph_node(&g.1, "tokenizer").unwrap().is_some());
    let search = r.graph_node(&g.1, "search").unwrap().unwrap();
    assert_eq!(search.edges[0].to, node_key("embedder"));
    // An edge to a label the graph does not have refuses the lowering
    // and commits nothing.
    let before = r.resolve("kb").unwrap();
    let dangling = format!("{text}source.table.edges.scores_with: ranker\n");
    let e = lock_sources(&mut r, &dangling, Origin::Store)
        .unwrap()
        .lower(&mut r, "kb", "", as_is)
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("pipeline: embedder -scores_with-> ranker"),
        "{e}"
    );
    assert_eq!(r.resolve("kb").unwrap(), before);
    // A graph that is not there yet is made.
    let fresh = text
        .replace("graph: pipeline", "graph: graphs/new")
        .replace("source.table.edges.tokenizes_with: tokenizer\n", "");
    lock_sources(&mut r, &fresh, Origin::Store)
        .unwrap()
        .lower(&mut r, "kb", "", as_is)
        .unwrap();
    let g2 = spec::at_path(&r, head_tree(&r, "kb"), "graphs/new").unwrap();
    assert_eq!(g2.0, Kind::Graph);
    assert!(r.graph_node(&g2.1, "embedder").unwrap().is_some());
    // A label or edges with no graph, and two nodes with one label, are
    // refused when locking.
    let e = lock_sources(
        &mut r,
        &format!("source.t.from: file:id:{table}\nsource.t.as: lines\nsource.t.edges.x: y\n"),
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("name it in source.t.graph"), "{e}");
    let twice = format!(
        "{text}source.other.from: file:id:{table}\nsource.other.as: lines\n\
         source.other.graph: pipeline\nsource.other.label: embedder\n"
    );
    let e = lock_sources(&mut r, &twice, Origin::Store)
        .unwrap_err()
        .to_string();
    assert!(e.contains("both make node \"embedder\" of pipeline"), "{e}");
    r.gc().unwrap();
    assert!(r.fsck().unwrap().is_empty());
    assert_eq!(r.read_content(&table).unwrap(), b"embedding table\n");
}

#[test]
fn a_source_lowers_after_the_sources_it_needs_and_reads_their_output() {
    let mut r = repo();
    let (t, e) = (
        r.put_content(b"t\n").unwrap().id,
        r.put_content(b"e\n").unwrap().id,
    );
    let text = format!(
        "source.zeta.from: file:id:{t}\nsource.zeta.as: lines\n\
         source.alpha.from: file:id:{e}\nsource.alpha.as: lines\nsource.alpha.needs: [zeta]\n"
    );
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    let mut order = Vec::new();
    l.lower(&mut r, "out", "", |repo, name, src, needs| {
        order.push(name.to_string());
        if name == "alpha" {
            assert_eq!(needs.keys().collect::<Vec<_>>(), ["zeta"]);
            let made = repo.read_content(&needs["zeta"].1)?;
            assert_eq!(made, b"made from t\n");
        }
        let bytes = [b"made from ".as_slice(), &repo.read_content(&src.input.1)?].concat();
        Ok((Kind::File, repo.put_content(&bytes)?.id))
    })
    .unwrap();
    assert_eq!(order, ["zeta", "alpha"]);
    for (bad, says) in [
        ("source.alpha.needs: [beta]\n", "beta is not another source"),
        (
            "source.alpha.needs: [alpha]\n",
            "alpha is not another source",
        ),
        ("source.zeta.needs: [alpha]\n", "in a cycle: alpha, zeta"),
    ] {
        let text = format!(
            "source.zeta.from: file:id:{t}\nsource.zeta.as: lines\n\
             source.alpha.from: file:id:{e}\nsource.alpha.as: lines\n{bad}"
        );
        let text = if bad.starts_with("source.zeta") {
            format!("{text}source.alpha.needs: [zeta]\n")
        } else {
            text
        };
        let err = lock_sources(&mut r, &text, Origin::Store)
            .unwrap_err()
            .to_string();
        assert!(err.contains(says), "{bad}: {err}");
    }
}

#[test]
fn a_graph_reference_names_a_stored_graph() {
    let mut r = repo();
    let g = r
        .put_graph(vec![Node {
            label: "x".into(),
            target: Target::None,
            edges: vec![],
        }])
        .unwrap();
    let text = format!("source.g.from: graph:id:{g}\nsource.g.as: lines\n");
    let l = lock_sources(&mut r, &text, Origin::Store).unwrap();
    assert_eq!(l.sources["g"].input, (Kind::Graph, g));
    let e = lock_sources(
        &mut r,
        &text.replace("graph:id", "corpus:id"),
        Origin::Store,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("is a Graph, not a corpus"), "{e}");
}

#[test]
fn a_loader_cannot_take_a_placement_key() {
    const BAD: &[Loader] = &[Loader {
        name: "odd",
        doc: "",
        keys: &[Key {
            name: "at",
            ty: Ty::Str,
            default: "\"\"",
            doc: "",
            since: "",
        }],
    }];
    let mut r = repo();
    let f = r.put_content(b"x\n").unwrap().id;
    let e = spec::lock_with(
        &mut r,
        &doc(
            "Load",
            &format!("source.x.from: file:id:{f}\nsource.x.as: odd\n"),
        ),
        Origin::Store,
        KEYS,
        BAD,
        &mut Local,
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("loader odd: at names where a source goes"),
        "{e}"
    );
}

/// E713: a spec in the layout `Spec::text` writes reads line by line, and
/// what that reader takes reads the same through the YAML reader (a text
/// that opens with a comment goes there); what it does not take, it
/// leaves to the YAML reader, refusals included.
#[test]
fn the_written_layout_reads_as_yaml_reads_it() {
    let values = [
        "1",
        "1.2",
        "-1.5",
        "+3",
        ".5",
        "-.5",
        "1e3",
        "1_000",
        "0x10",
        ".inf",
        "-",
        "+",
        "nan",
        "inf",
        "yes",
        "no",
        "on",
        "true",
        "False",
        "~",
        "null",
        "plain",
        "letter-digit",
        "a:b",
        "a:",
        "file:id:00",
        "/x/y",
        "~x",
        "a~b",
        "_x",
        "x_",
        "-x",
        "--x",
        "---",
        "...",
        "a#b",
        "#x",
        "a b",
        "a ",
        " a",
        "'a'",
        "\"a\"",
        "&a",
        "*a",
        "!a",
        "%a",
        "@a",
        "`a",
        "?a",
        "|",
        ">",
        "{}",
        "[]",
        "[a]",
        "[a, b]",
        "[a,b]",
        "[a, ~]",
        "[a:b]",
        "[1, -2, x]",
        "[ a]",
        "[a, ]",
        "",
        "é",
        "a\tb",
    ];
    for kind in ["Build", "Lock", "Bogus"] {
        for v in values {
            for key in ["search.bm25.k1", "use", "Bad", "a..b"] {
                let text = format!("apiVersion: ikam/v1\nkind: {kind}\nspec:\n  {key}: {v}\n");
                let general = format!("# through YAML\n{text}");
                let (fast, yaml) = (Spec::parse(&text), Spec::parse(&general));
                assert_eq!(fast.is_ok(), yaml.is_ok(), "{text:?}: {fast:?} {yaml:?}");
                assert_eq!(fast.ok(), yaml.ok(), "{text:?}");
            }
        }
    }
    for text in [
        "apiVersion: ikam/v1\nkind: Lock\nspec: {}\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a: 1\n  a: 2\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a: 1\n  b: 2",
        "apiVersion: ikam/v2\nkind: Lock\nspec:\n  a: 1\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a: 1\n    b: 2\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a:\n    b: 2\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a: 1\n\n",
        "apiVersion: ikam/v1\nkind: Lock\nspec:\n  a: 1 # note\n",
        "apiVersion: ikam/v1\r\nkind: Lock\r\nspec:\r\n  a: 1\r\n",
    ] {
        let (fast, yaml) = (Spec::parse(text), Spec::parse(&format!("# y\n{text}")));
        assert_eq!(fast.is_ok(), yaml.is_ok(), "{text:?}: {fast:?} {yaml:?}");
        assert_eq!(fast.ok(), yaml.ok(), "{text:?}");
    }
    // Every lock reads back as the spec it locks.
    let mut r = repo();
    let lock = spec::lock(
        &mut r,
        "apiVersion: ikam/v1\nkind: Build\nspec:\n  search:\n    bm25: {k1: 1.5}\n",
        disk(),
        KEYS,
        &mut Local,
    )
    .unwrap();
    let read = Spec::parse(&lock.text).unwrap();
    assert_eq!(
        Some(read.clone()),
        Spec::parse(&format!("# y\n{}", lock.text)).ok()
    );
    assert_eq!(read.entries["search.bm25.k1"], Value::Num(1.5));
}
