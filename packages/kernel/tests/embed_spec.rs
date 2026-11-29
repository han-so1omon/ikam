//! E469 follow-up: a WordLlama embedder's sum order as a build-spec key
//! (E511), so a lock lists it, `f64` by default, and each order locks to
//! its own id and builds its own embedder.
#![cfg(feature = "embed")]

use std::collections::BTreeSet;

use candle_core::DType;
use ikam_kernel::embed_graph::{
    SumOrder, WORDLLAMA_ORDER, WORDLLAMA_ORDER_KEY, WORDLLAMA_ORDERS, WordLlamaOptions, synthetic,
    wordllama,
};
use ikam_kernel::spec::{self, Local, Origin, Ty};
use ikam_kernel::{MemStore, Repo};

fn build(body: &str) -> String {
    let mut out = String::from("apiVersion: ikam/v1\nkind: Build\nspec:\n");
    for line in body.lines() {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn lock(body: &str) -> Result<spec::Lock, ikam_kernel::Error> {
    let mut repo = Repo::new(MemStore::default());
    spec::lock(
        &mut repo,
        &build(body),
        Origin::Store,
        &[WORDLLAMA_ORDER_KEY],
        &mut Local,
    )
}

#[test]
fn the_key_takes_every_order_and_defaults_to_f64() {
    assert_eq!(WORDLLAMA_ORDER_KEY.default, WORDLLAMA_ORDER.name());
    assert_eq!(WORDLLAMA_ORDER, SumOrder::Wide);
    match WORDLLAMA_ORDER_KEY.ty {
        Ty::Word(ws) => assert_eq!(ws, WORDLLAMA_ORDERS),
        t => panic!("{t:?}"),
    }
}

#[test]
fn a_lock_lists_the_order_and_each_order_is_its_own_build() {
    let dir = tempfile::tempdir().unwrap();
    synthetic::wordllama_folder(dir.path(), 300, 96, DType::F32, "wl.safetensors").unwrap();
    // An empty spec locks to the default, listed like any key.
    let empty = lock("").unwrap();
    assert!(
        empty.text.contains("embed.wordllama.order: f64"),
        "{}",
        empty.text
    );
    let mut o = WordLlamaOptions {
        order: None,
        ..Default::default()
    };
    o.set_order_from_lock(&empty).unwrap();
    assert_eq!(o.order, Some(SumOrder::Wide));
    let default_id = wordllama(dir.path(), &WordLlamaOptions::default())
        .unwrap()
        .id()
        .to_string();
    assert_eq!(wordllama(dir.path(), &o).unwrap().id(), default_id);
    let mut locks = BTreeSet::new();
    let mut embedders = BTreeSet::new();
    for w in WORDLLAMA_ORDERS {
        let dotted = lock(&format!("embed.wordllama.order: {w}")).unwrap();
        let nested = lock(&format!("embed:\n  wordllama:\n    order: {w}")).unwrap();
        assert_eq!(dotted.id, nested.id, "{w}: one key, two spellings");
        assert_eq!(dotted.id == empty.id, w == "f64", "{w}");
        assert!(locks.insert(dotted.id), "{w}: its own lock");
        let mut from_lock = WordLlamaOptions::default();
        from_lock.set_order_from_lock(&dotted).unwrap();
        let mut by_name = WordLlamaOptions::default();
        by_name.set_order(w).unwrap();
        assert_eq!(from_lock.order, by_name.order, "{w}");
        let id = wordllama(dir.path(), &from_lock).unwrap().id().to_string();
        assert!(embedders.insert(id), "{w}: its own embedder");
    }
    // A word that is no order is refused when locking.
    for w in ["fast", "kahan", "F64"] {
        assert!(lock(&format!("embed.wordllama.order: {w}")).is_err(), "{w}");
    }
}
