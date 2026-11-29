//! E466: an embedding table stored in ikam as a graph of pieces (row
//! blocks, optionally cut into column bands). On synthetic weights built
//! here: the stored table reads back as the file's tensor, embeddings from
//! it equal the file path's bit for bit (read whole or piece by piece), a
//! lookup reads only the pieces its tokens fall in, ids follow the table,
//! a changed row adds only its piece, and gc keeps a table a committed
//! spec links to.
#![cfg(feature = "embed")]

use std::path::Path;
use std::sync::{Arc, Mutex};

use candle_core::{DType, Device, Tensor};
use ikam_kernel::embed_graph::{
    EmbedGraph, Table, WordLlamaOptions, synthetic, wordllama, wordllama_table_spec,
};
use ikam_kernel::embed_table::{GraphRows, Rows, TableLayout, safetensors_table};
use ikam_kernel::{Id, MemStore, Node, Repo, SharedStore, Store, Target};

type S = SharedStore<MemStore>;

const VOCAB: usize = 300;
const DIMS: usize = 96;

fn folder(dtype: DType) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    synthetic::wordllama_folder(dir.path(), VOCAB, DIMS, dtype, "wl.safetensors").unwrap();
    dir
}

fn file_table(dir: &Path) -> (Vec<u8>, DType, usize, usize) {
    safetensors_table(
        &std::fs::read(dir.join("wl.safetensors")).unwrap(),
        "embedding",
    )
    .unwrap()
}

fn store_table(repo: &mut Repo<S>, dir: &Path, layout: &TableLayout) -> Id {
    let (bytes, dtype, rows, dims) = file_table(dir);
    repo.put_table(&bytes, rows, dims, dtype, layout).unwrap()
}

fn layout(rows: usize, bands: &[usize]) -> TableLayout {
    TableLayout {
        rows,
        bands: bands.to_vec(),
    }
}

fn o(dims: Option<usize>) -> WordLlamaOptions {
    WordLlamaOptions {
        dims,
        ..Default::default()
    }
}

fn texts() -> Vec<String> {
    let mut t: Vec<String> = (0..9)
        .map(|i| synthetic::words(i, 3 + 7 * i as usize, VOCAB))
        .collect();
    t.push(String::new());
    t.push("w0 unknown words".into());
    t.push(synthetic::words(99, 700, VOCAB)); // truncated at 512
    t
}

/// The table read whole into memory.
fn full(repo: &Repo<S>, spec: &[Node], dir: &Path) -> EmbedGraph {
    EmbedGraph::from_spec_with(spec, dir, &mut repo.table_resolver()).unwrap()
}

/// The table read piece by piece as lookups need them.
fn lazy(repo: &Arc<Mutex<Repo<S>>>, spec: &[Node], dir: &Path) -> (EmbedGraph, Arc<GraphRows<S>>) {
    let mut opened = None;
    let g = EmbedGraph::from_spec_with(spec, dir, &mut |root: &Id, cols| {
        let rows = Arc::new(GraphRows::open(repo.clone(), root, cols)?);
        opened = Some(rows.clone());
        Ok(Table::Rows(Box::new(rows)))
    })
    .unwrap();
    (g, opened.unwrap())
}

/// A second repo over the same store, for a piece-by-piece reader.
fn reader(repo: &Repo<S>) -> Arc<Mutex<Repo<S>>> {
    Arc::new(Mutex::new(Repo::new(repo.store().clone())))
}

fn stored(repo: &Repo<S>) -> usize {
    let s = repo.store();
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.read(i).unwrap().len())
        .sum()
}

fn f32s(t: &Tensor) -> Vec<Vec<f32>> {
    t.to_dtype(DType::F32).unwrap().to_vec2().unwrap()
}

fn file_tensor(dir: &Path) -> Tensor {
    let map = candle_core::safetensors::load(dir.join("wl.safetensors"), &Device::Cpu).unwrap();
    map["embedding"].clone()
}

#[test]
fn a_stored_table_reads_back_as_the_file_tensor() {
    for dtype in [DType::F32, DType::F16, DType::BF16] {
        let dir = folder(dtype);
        let want = f32s(&file_tensor(dir.path()));
        let mut repo = Repo::new(SharedStore::new(MemStore::default()));
        // Whole rows; bands; a block size that leaves a short last block;
        // one block bigger than the table.
        for l in [
            layout(256, &[]),
            layout(64, &[16, 32, DIMS]),
            layout(7, &[]),
            layout(1000, &[50, DIMS]),
        ] {
            let root = store_table(&mut repo, dir.path(), &l);
            let meta = repo.table_meta(&root).unwrap();
            assert_eq!((meta.rows, meta.dims, meta.dtype), (VOCAB, DIMS, dtype));
            assert_eq!(meta.layout, l);
            let got = f32s(&repo.table_rows(&root, None).unwrap());
            assert!(got == want, "{dtype:?} {l:?}");
            for cols in [1, 16, 40, DIMS] {
                let got = f32s(&repo.table_rows(&root, Some(cols)).unwrap());
                let cut: Vec<Vec<f32>> = want.iter().map(|r| r[..cols].to_vec()).collect();
                assert!(got == cut, "{dtype:?} {l:?} cols {cols}");
            }
            let rows = GraphRows::open(reader(&repo), &root, None).unwrap();
            let ids: Vec<u32> = vec![0, 299, 7, 6, 64, 63, 7];
            let got = rows.gather(&ids).unwrap();
            for (t, &i) in ids.iter().enumerate() {
                assert!(
                    got[t * DIMS..][..DIMS] == want[i as usize][..],
                    "{l:?} row {i}"
                );
            }
            assert!(rows.gather(&[VOCAB as u32]).is_err(), "past the last row");
        }
        assert!(repo.fsck().unwrap().is_empty());
    }
}

#[test]
fn embeddings_from_a_stored_table_equal_the_file_path() {
    for dtype in [DType::F32, DType::F16] {
        let dir = folder(dtype);
        let owned = texts();
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut repo = Repo::new(SharedStore::new(MemStore::default()));
        let root = store_table(&mut repo, dir.path(), &layout(64, &[16, 64, DIMS]));
        let shared = reader(&repo);
        for dims in [None, Some(64), Some(16), Some(40)] {
            let file = wordllama(dir.path(), &o(dims)).unwrap();
            let want = file.embed(&texts, 5).unwrap();
            for narrow in [false, true] {
                let spec = wordllama_table_spec(dir.path(), &root, &o(dims), narrow).unwrap();
                let whole = full(&repo, &spec, dir.path());
                let (piecewise, _) = lazy(&shared, &spec, dir.path());
                assert_eq!(whole.dims(), dims.unwrap_or(DIMS));
                for batch in [0, 1, 5] {
                    for (name, g) in [("whole", &whole), ("piecewise", &piecewise)] {
                        let got = g.embed(&texts, batch).unwrap();
                        assert!(
                            got == want,
                            "{dtype:?} dims {dims:?} narrow {narrow} {name} batch {batch}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn a_lookup_reads_only_the_pieces_its_tokens_fall_in() {
    let dir = folder(DType::F16);
    let mut repo = Repo::new(SharedStore::new(MemStore::default()));
    // 300 rows in blocks of 16: 19 blocks of 3 bands, 57 pieces.
    let root = store_table(&mut repo, dir.path(), &layout(16, &[16, 48, DIMS]));
    let shared = Arc::new(Mutex::new(repo));
    let piece = |rows: usize, cols: usize| rows * cols * 2;

    // Narrow at 16: one band of each block a text's tokens fall in.
    let spec = wordllama_table_spec(dir.path(), &root, &o(Some(16)), true).unwrap();
    let (g, rows) = lazy(&shared, &spec, dir.path());
    assert_eq!(rows.reads(), (0, 0), "opening reads no piece");
    g.embed(&["w1 w2 w3 w15"], 0).unwrap();
    assert_eq!(rows.reads(), (1, piece(16, 16)));
    g.embed(&["w200 w1"], 0).unwrap();
    assert_eq!(rows.reads(), (2, 2 * piece(16, 16)));
    g.embed(&["w3 w201 w202"], 0).unwrap();
    assert_eq!(
        rows.reads(),
        (2, 2 * piece(16, 16)),
        "kept pieces are not read again"
    );
    // The short last block (rows 288..300).
    g.embed(&["w299"], 0).unwrap();
    assert_eq!(rows.reads(), (3, 2 * piece(16, 16) + piece(12, 16)));

    // Truncating after pooling needs every band of a block.
    let spec = wordllama_table_spec(dir.path(), &root, &o(Some(16)), false).unwrap();
    let (g, rows) = lazy(&shared, &spec, dir.path());
    g.embed(&["w1 w2"], 0).unwrap();
    assert_eq!(
        rows.reads(),
        (3, piece(16, 16) + piece(16, 32) + piece(16, 48))
    );
    // Narrow at 40 reads two bands of a block.
    let spec = wordllama_table_spec(dir.path(), &root, &o(Some(40)), true).unwrap();
    let (g, rows) = lazy(&shared, &spec, dir.path());
    g.embed(&["w1"], 0).unwrap();
    assert_eq!(rows.reads(), (2, piece(16, 16) + piece(16, 32)));
}

#[test]
fn ids_follow_the_table_and_specs_round_trip_through_a_store() {
    let dir = folder(DType::F32);
    let mut repo = Repo::new(SharedStore::new(MemStore::default()));
    let l = layout(64, &[16, DIMS]);
    let root = store_table(&mut repo, dir.path(), &l);
    let spec =
        |root: &Id, dims, narrow| wordllama_table_spec(dir.path(), root, &o(dims), narrow).unwrap();
    let id = |spec: &[Node], repo: &Repo<S>| full(repo, spec, dir.path()).id().to_string();

    let base = id(&spec(&root, Some(16), false), &repo);
    let shared = reader(&repo);
    let (piecewise, _) = lazy(&shared, &spec(&root, Some(16), false), dir.path());
    assert_eq!(
        piecewise.id(),
        base,
        "how the table is read is not part of the id"
    );
    let mut ids = vec![
        base.clone(),
        wordllama(dir.path(), &o(Some(16)))
            .unwrap()
            .id()
            .to_string(),
        id(&spec(&root, Some(16), true), &repo),
        id(&spec(&root, Some(32), true), &repo),
        id(&spec(&root, None, false), &repo),
    ];
    // The same numbers cut another way are another root, so another id
    // (a false difference, never a false sameness).
    let other_cut = store_table(&mut repo, dir.path(), &layout(32, &[]));
    ids.push(id(&spec(&other_cut, Some(16), false), &repo));
    // Other numbers.
    let dir2 = folder(DType::F32);
    let other = store_table(&mut repo, dir2.path(), &l);
    ids.push(id(&spec(&other, Some(16), false), &repo));
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");

    // A spec stored as a graph and read back builds the same embedder; the
    // spec links the table, so the table is in the spec's graph.
    let g = full(&repo, &spec(&root, Some(16), true), dir.path());
    let stored = repo.put_graph(g.spec()).unwrap();
    let back_nodes = repo.graph_nodes(&stored).unwrap();
    assert!(
        back_nodes
            .iter()
            .any(|n| n.target == Target::Object(root) && n.label == "01 lookup.table")
    );
    let back = full(&repo, &back_nodes, dir.path());
    assert_eq!(back.id(), g.id());
    let x = ["w1 w2 w3", "w9"];
    assert_eq!(back.embed(&x, 0).unwrap(), g.embed(&x, 0).unwrap());

    // Refused: no link, a link to another table, no store to read from,
    // a root that is not a table.
    let s = spec(&root, Some(16), true);
    let unlinked: Vec<Node> = s
        .iter()
        .filter(|n| !matches!(n.target, Target::Object(_)))
        .cloned()
        .collect();
    assert!(EmbedGraph::from_spec_with(&unlinked, dir.path(), &mut repo.table_resolver()).is_err());
    let mut mislinked = s.clone();
    for n in &mut mislinked {
        if matches!(n.target, Target::Object(_)) {
            n.target = Target::Object(other);
        }
    }
    assert!(
        EmbedGraph::from_spec_with(&mislinked, dir.path(), &mut repo.table_resolver()).is_err()
    );
    assert!(EmbedGraph::from_spec(&s, dir.path()).is_err());
    let not_table = repo.put_graph(Vec::new()).unwrap();
    assert!(
        EmbedGraph::from_spec_with(
            &spec(&not_table, Some(16), true),
            dir.path(),
            &mut repo.table_resolver()
        )
        .is_err()
    );
}

#[test]
fn bad_tables_are_refused() {
    let dir = folder(DType::F16);
    let (bytes, dtype, rows, dims) = file_table(dir.path());
    let mut repo = Repo::new(SharedStore::new(MemStore::default()));
    let put =
        |repo: &mut Repo<S>, b: &[u8], r, l: &TableLayout| repo.put_table(b, r, dims, dtype, l);
    assert!(
        put(&mut repo, &bytes[1..], rows, &layout(64, &[])).is_err(),
        "short bytes"
    );
    assert!(
        put(&mut repo, &bytes, rows - 1, &layout(64, &[])).is_err(),
        "wrong shape"
    );
    assert!(
        put(&mut repo, &bytes, rows, &layout(0, &[])).is_err(),
        "no rows a block"
    );
    assert!(
        put(&mut repo, &bytes, rows, &layout(64, &[16, 80])).is_err(),
        "bands short"
    );
    assert!(
        put(&mut repo, &bytes, rows, &layout(64, &[32, 16, DIMS])).is_err(),
        "unordered"
    );
    assert!(
        put(&mut repo, &bytes, rows, &layout(64, &[0, DIMS])).is_err(),
        "empty band"
    );

    let root = put(&mut repo, &bytes, rows, &layout(64, &[16, DIMS])).unwrap();
    let nodes = repo.graph_nodes(&root).unwrap();
    assert_eq!(nodes.len(), 1 + 5 * 2);
    // A missing piece, and a meta that disagrees with the pieces.
    let missing: Vec<Node> = nodes
        .iter()
        .filter(|n| n.label != "r000002.01")
        .cloned()
        .collect();
    let r = repo.put_graph(missing).unwrap();
    assert!(repo.table_rows(&r, None).is_err());
    let mut wrong = nodes.clone();
    for n in &mut wrong {
        if n.label == "meta"
            && let Target::Inline(t) = &n.target
        {
            let text = String::from_utf8(t.clone()).unwrap();
            n.target = Target::Inline(text.replace("rows=300", "rows=301").into_bytes());
        }
    }
    let r = repo.put_graph(wrong).unwrap();
    assert!(repo.table_rows(&r, None).is_err());
    let mut swapped = nodes.clone();
    let (a, b) = (
        swapped
            .iter()
            .position(|n| n.label == "r000000.00")
            .unwrap(),
        swapped
            .iter()
            .position(|n| n.label == "r000000.01")
            .unwrap(),
    );
    let t = swapped[a].target.clone();
    swapped[a].target = swapped[b].target.clone();
    swapped[b].target = t;
    let r = repo.put_graph(swapped).unwrap();
    assert!(
        repo.table_rows(&r, None).is_err(),
        "a piece of the wrong size"
    );
}

#[test]
fn a_changed_row_adds_only_its_piece() {
    let dir = folder(DType::F16);
    let (bytes, dtype, rows, dims) = file_table(dir.path());
    let mut repo = Repo::new(SharedStore::new(MemStore::default()));
    let l = layout(64, &[]);
    let v1 = repo.put_table(&bytes, rows, dims, dtype, &l).unwrap();
    let before = repo.store().ids().unwrap().len();
    let mut changed = bytes.clone();
    let row = 70; // block 1
    for b in &mut changed[row * dims * 2..][..dims * 2] {
        *b ^= 0x01;
    }
    let v2 = repo.put_table(&changed, rows, dims, dtype, &l).unwrap();
    assert_ne!(v1, v2);
    let (n1, n2) = (
        repo.graph_nodes(&v1).unwrap(),
        repo.graph_nodes(&v2).unwrap(),
    );
    let differ: Vec<&str> = n1
        .iter()
        .zip(&n2)
        .filter(|(a, b)| a != b)
        .map(|(a, _)| a.label.as_str())
        .collect();
    assert_eq!(differ, ["r000001.00"]);
    // One piece, and the few graph objects above it.
    let added = repo.store().ids().unwrap().len() - before;
    assert!((1..=4).contains(&added), "{added} objects added");

    // Planned pieces: the same root, and a changed piece stored as slices
    // of the one before it, so far fewer new bytes.
    let mut planned = Repo::new(SharedStore::new(MemStore::default()));
    assert_eq!(
        planned
            .put_table_planned(&bytes, rows, dims, dtype, &l)
            .unwrap(),
        v1
    );
    let one = stored(&planned);
    assert_eq!(
        planned
            .put_table_planned(&changed, rows, dims, dtype, &l)
            .unwrap(),
        v2
    );
    let plain_piece = stored(&repo) / 6; // about a piece's bytes
    assert!(stored(&planned) - one < plain_piece / 4);
    assert!(
        f32s(&planned.table_rows(&v2, None).unwrap()) == f32s(&repo.table_rows(&v2, None).unwrap())
    );
    assert!(planned.fsck().unwrap().is_empty());
}

#[test]
fn gc_keeps_a_table_a_committed_spec_links() {
    let dir = folder(DType::F16);
    let mut repo = Repo::new(SharedStore::new(MemStore::default()));
    let kept = store_table(&mut repo, dir.path(), &layout(64, &[]));
    let dir2 = folder(DType::F16);
    let dropped = store_table(&mut repo, dir2.path(), &layout(64, &[]));
    let g = full(
        &repo,
        &wordllama_table_spec(dir.path(), &kept, &o(None), false).unwrap(),
        dir.path(),
    );
    let spec = repo.put_graph(g.spec()).unwrap();
    repo.commit("heads/embedder", spec, "E466 embedder")
        .unwrap();
    let want = f32s(&repo.table_rows(&kept, None).unwrap());
    assert!(repo.gc().unwrap() > 0);
    assert!(f32s(&repo.table_rows(&kept, None).unwrap()) == want);
    assert!(repo.table_rows(&dropped, None).is_err(), "nothing links it");
    let back = full(&repo, &repo.graph_nodes(&spec).unwrap(), dir.path());
    assert_eq!(back.id(), g.id());
    assert!(repo.fsck().unwrap().is_empty());
}
