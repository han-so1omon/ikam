//! Build specs (E511): parsing, composing, locking and storing.

use ikam_kernel::spec::{self, Key, Local, Origin, RefKind, Spec, Ty, Value};
use ikam_kernel::{Edit, Id, Kind, MemStore, Object, Repo};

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

fn lock(repo: &mut Repo<MemStore>, text: &str) -> Result<spec::Lock, ikam_kernel::Error> {
    spec::lock(repo, text, Origin::Store, KEYS, &mut Local)
}

#[test]
fn empty_spec_locks_to_the_defaults() {
    let mut r = repo();
    let l = lock(&mut r, "").unwrap();
    assert_eq!(
        l.text,
        "ikam-spec/1\nsearch.bm25.b=0.4\nsearch.bm25.k1=0.9\nsearch.corpora=[]\n\
         search.depth=100\nsearch.query.drop=none\nsearch.terms.stem=plain\n"
    );
    assert_eq!(l.id, Id::of_content(l.text.as_bytes()));
    // Setting a key to its default is the same build.
    assert_eq!(
        lock(&mut r, "search.bm25.k1 = 0.90 # same").unwrap().id,
        l.id
    );
    assert_ne!(lock(&mut r, "search.bm25.k1 = 1.2").unwrap().id, l.id);
}

#[test]
fn parse_round_trips_and_keeps_comments_out() {
    let text = "# Lucene weights\nuse template:t/search.spec@main\nsearch.bm25.k1 = 1.2  # Lucene\n\
                note = \"a # is kept \\\"quoted\\\"\"\nlist = [1, two, \"3\"]\nhole = ?\n";
    let s = Spec::parse(text).unwrap();
    assert_eq!(
        s.entries["note"],
        Value::Str("a # is kept \"quoted\"".into())
    );
    assert_eq!(s.entries["hole"], Value::Unset);
    assert_eq!(Spec::parse(&s.text()).unwrap(), s);
    for bad in [
        "K1 = 1.2",
        "a.b = 1\na.b = 2",
        "a = [1",
        "a = -nan",
        "a = x y",
        "a = \"x",
    ] {
        assert!(Spec::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn unknown_keys_and_wrong_types_are_refused() {
    let mut r = repo();
    let e = lock(&mut r, "search.bm25.k = 1").unwrap_err().to_string();
    assert!(e.contains("unknown keys: search.bm25.k"), "{e}");
    let e = lock(&mut r, "search.terms.stem = snowball")
        .unwrap_err()
        .to_string();
    assert!(e.contains("not one of plain, plural, porter"), "{e}");
    assert!(lock(&mut r, "search.depth = 1.5").is_err());
    assert!(lock(&mut r, "search.bm25.b = porter").is_err());
    assert!(lock(&mut r, "search.query.drop = corpus:a/b@main").is_err());
}

#[test]
fn templates_fill_in_order_and_holes_must_be_filled() {
    let mut r = repo();
    let template = r
        .put_content(b"search.bm25.k1 = ?\nsearch.terms.stem = porter\n")
        .unwrap()
        .id;
    let base = format!("use template:id:{template}\n");
    let e = lock(&mut r, &base).unwrap_err().to_string();
    assert!(e.contains("not filled in: search.bm25.k1"), "{e}");
    let l = lock(
        &mut r,
        &format!("{base}search.bm25.k1 = 1.2\nsearch.terms.stem = plural\n"),
    )
    .unwrap();
    assert!(
        l.text.contains("search.bm25.k1=1.2\n") && l.text.contains("search.terms.stem=plural\n")
    );
    assert!(
        l.origins
            .contains(&format!("use=template:id:{template} id:{template}"))
    );

    // A later `use` wins over an earlier one; a cycle is refused.
    let lucene = r
        .put_content(b"search.bm25.k1 = 1.2\nsearch.bm25.b = 0.75\n")
        .unwrap()
        .id;
    let both = format!("use template:id:{template}\nuse template:id:{lucene}\n");
    let l = lock(&mut r, &both).unwrap();
    assert!(
        l.text.contains("search.terms.stem=porter\n") && l.text.contains("search.bm25.b=0.75\n")
    );
    let twice = format!("use template:id:{lucene}\nuse template:id:{lucene}\n");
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
    let text = "search.query.drop = file:local:stop.txt\nsearch.corpora = [corpus:local:docs]\n";
    let mut r = repo();
    let l = spec::lock(
        &mut r,
        text,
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
            .contains(&format!("search.query.drop=file:id:{stop}\n"))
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
        "search.query.drop = file:lists/stop.txt@main\nsearch.corpora = [corpus:id:{docs}]\n"
    );
    assert_eq!(lock(&mut r, &by_path).unwrap().id, l.id);
}

#[test]
fn a_spec_not_read_from_disk_cannot_name_local_files() {
    let mut r = repo();
    let e = lock(&mut r, "search.query.drop = file:local:/etc/passwd")
        .unwrap_err()
        .to_string();
    assert!(e.contains("only in a spec read from disk"), "{e}");
    // Nor can a template it uses, even when the top spec came from disk.
    let t = r
        .put_content(b"search.query.drop = file:local:secret.txt\n")
        .unwrap()
        .id;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret.txt"), "x").unwrap();
    let text = format!("use template:id:{t}\n");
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
        "search.query.drop = file:share:lib/templates/stop.txt",
    )
    .unwrap_err();
    assert!(e.to_string().contains("resolve on a host"), "{e}");
}

#[test]
fn a_case_is_a_tree_with_its_spec_at_the_root() {
    let mut r = repo();
    let spec_id = r.put_content(b"search.terms.stem = porter\n").unwrap().id;
    let data = r.put_content(b"invoice,total\n1,10\n").unwrap().id;
    let case = r
        .edit_tree(
            None,
            &[
                Edit::Put {
                    path: "case.spec".into(),
                    id: spec_id,
                },
                Edit::Put {
                    path: "data/invoices.csv".into(),
                    id: data,
                },
            ],
        )
        .unwrap();
    let l = lock(&mut r, &format!("use case:id:{case}\nsearch.depth = 50\n")).unwrap();
    assert!(l.text.contains("search.terms.stem=porter\n") && l.text.contains("search.depth=50\n"));
    let not_case = r
        .edit_tree(
            None,
            &[Edit::Put {
                path: "x".into(),
                id: data,
            }],
        )
        .unwrap();
    assert!(lock(&mut r, &format!("use case:id:{not_case}\n")).is_err());
}

#[test]
fn a_lock_commits_with_its_inputs_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stop.txt"), "the\n").unwrap();
    let mut r = repo();
    let text = "search.bm25.k1 = 1.2\nsearch.query.drop = file:local:stop.txt\n";
    let l = spec::lock(
        &mut r,
        text,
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
        d.lines().filter(|l| !l.starts_with('#')).count(),
        KEYS.len()
    );
    assert!(d.contains("# BM25 k1 (E324); Float\nsearch.bm25.k1 = 0.9\n"));
    // The printed defaults are themselves a spec that locks to the defaults.
    let mut r = repo();
    assert_eq!(lock(&mut r, &d).unwrap().id, lock(&mut r, "").unwrap().id);
}
