//! The step cache (E428): a recorded or float step keyed by (function,
//! inputs, kind, platform) runs once per platform; a hit returns the
//! recorded output, and another platform's result sits beside it.

#[path = "common/float_wat.rs"]
mod float_wat;

use std::cell::Cell;

use float_wat::{bytes, inputs, wat};
use ikam_kernel::stepcache::{STEP_CACHE_REFS, StepKey, StepKind};
use ikam_kernel::{Arg, Error, Id, MemStore, Object, Repo, Run, Store};

fn key(func: Id, args: &[Arg], kind: StepKind, platform: &str) -> StepKey {
    StepKey::new(func, args.to_vec(), kind, platform)
}

fn cache_refs(repo: &Repo<MemStore>) -> usize {
    let refs = repo.store().refs().unwrap();
    refs.iter()
        .filter(|(n, _)| n.starts_with(STEP_CACHE_REFS))
        .count()
}

#[test]
fn a_second_run_on_one_platform_is_a_hit_and_another_platform_sits_beside_it() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"train: 400 steps of descent").unwrap().id;
    let data = repo.put_content(b"seeded data").unwrap().id;
    let args = [Arg::Whole(data)];
    let runs = Cell::new(0);
    let work = |out: &'static [u8]| {
        let runs = &runs;
        move || {
            runs.set(runs.get() + 1);
            Ok(out.to_vec())
        }
    };
    let a = key(func, &args, StepKind::Recorded, "x86-64-plain");
    let first = repo
        .step_cached(&a, None, Some(&mut work(b"weights a")))
        .unwrap();
    assert!(!first.hit);
    let again = repo
        .step_cached(&a, None, Some(&mut work(b"never run")))
        .unwrap();
    assert!(again.hit);
    assert_eq!((again.output, again.record), (first.output, first.record));
    assert_eq!(runs.get(), 1, "a hit runs nothing");

    let b = key(func, &args, StepKind::Recorded, "x86-64-v3-fma");
    let other = repo
        .step_cached(&b, None, Some(&mut work(b"weights b")))
        .unwrap();
    assert!(!other.hit);
    assert_eq!(runs.get(), 2);
    let entries = repo.step_cache_entries(&a).unwrap();
    let side: Vec<(&str, Id)> = (entries.iter())
        .map(|e| (e.platform.as_str(), e.run.output))
        .collect();
    assert_eq!(
        side,
        [
            ("x86-64-plain", first.output),
            ("x86-64-v3-fma", other.output)
        ]
    );
    assert_eq!(
        entries[1].run.props,
        [
            ("kind".to_string(), "recorded".to_string()),
            ("platform".to_string(), "x86-64-v3-fma".to_string())
        ]
    );
    assert_eq!(repo.step_records(&other.output).unwrap().len(), 1);

    // Nothing else holds the outputs: the cache's refs keep them, and their
    // inputs, through gc and repack.
    repo.gc().unwrap();
    repo.repack().unwrap();
    assert_eq!(repo.read_content(&first.output).unwrap(), b"weights a");
    assert_eq!(repo.read_content(&other.output).unwrap(), b"weights b");
    assert_eq!(repo.read_content(&data).unwrap(), b"seeded data");
    assert!(repo.fsck().unwrap().is_empty());
    assert!(
        repo.step_cached(&a, None, Some(&mut work(b"x")))
            .unwrap()
            .hit
    );
    assert_eq!(runs.get(), 2);
}

#[test]
fn the_kind_is_in_the_key_and_float_steps_run_in_the_kernel() {
    let mut repo = Repo::new(MemStore::default());
    let module = repo
        .put_content(&wat::parse_str(wat("dot")).unwrap())
        .unwrap()
        .id;
    let (x, y) = inputs("plain", 256);
    let x = repo.put_content(&bytes(&x)).unwrap().id;
    let y = repo.put_content(&bytes(&y)).unwrap().id;
    let args = [Arg::Whole(x), Arg::Whole(y)];
    let f = key(module, &args, StepKind::Float, "any");
    let first = repo.step_cached(&f, None, None).unwrap();
    assert!(!first.hit);
    let want = repo.apply_pinned(module, args.to_vec()).unwrap();
    assert_eq!(first.output, want, "the kernel ran it with floats pinned");
    assert!(repo.step_cached(&f, None, None).unwrap().hit);
    // The same function and inputs as work done elsewhere: another key.
    let r = key(module, &args, StepKind::Recorded, "any");
    assert_ne!(r.group(), f.group());
    let elsewhere = repo
        .step_cached(&r, None, Some(&mut || Ok(b"host".to_vec())))
        .unwrap();
    assert!(!elsewhere.hit);
    assert_eq!(cache_refs(&repo), 2);
    // A float step takes no outside work; a recorded one needs it.
    let other = key(module, &args, StepKind::Float, "other");
    assert!(matches!(
        repo.step_cached(&other, None, Some(&mut || Ok(vec![]))),
        Err(Error::Exec(_))
    ));
    let other = key(module, &args, StepKind::Recorded, "other");
    assert!(matches!(
        repo.step_cached(&other, None, None),
        Err(Error::Exec(_))
    ));
    assert!(repo.fsck_deep().unwrap().is_empty());
}

#[test]
fn off_unless_asked_and_records_without_props_keep_their_bytes() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"cmd").unwrap().id;
    let arg = repo.put_content(b"in").unwrap().id;
    repo.record_step(func, vec![Arg::Whole(arg)], Some(b"out"), None)
        .unwrap();
    assert_eq!(cache_refs(&repo), 0, "recording a step caches nothing");

    let out = Id::of_content(b"out");
    let run = Run {
        output: out,
        func,
        args: vec![Arg::Whole(arg)],
        check: None,
        props: vec![],
    };
    // E441's layout: tag, output, function, args, then the check byte last.
    let enc = Object::Run(run.clone()).encode();
    assert_eq!(enc.len(), 1 + 32 + 32 + 4 + 33 + 1);
    assert_eq!(enc.last(), Some(&0));
    let with = Run {
        props: vec![("platform".into(), "p".into())],
        ..run
    };
    let enc = Object::Run(with.clone()).encode();
    assert_eq!(Object::decode(&enc).unwrap(), Object::Run(with));
    // An empty list would be a second encoding of no props.
    let mut empty = Object::Run(Run {
        output: out,
        func,
        args: vec![],
        check: None,
        props: vec![],
    })
    .encode();
    empty.extend_from_slice(&0u32.to_be_bytes());
    assert!(Object::decode(&empty).is_err());
}

#[test]
fn a_failed_run_records_nothing_and_bad_platform_names_are_refused() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"cmd").unwrap().id;
    let k = key(func, &[], StepKind::Recorded, "p");
    let failed = repo.step_cached(&k, None, Some(&mut || Err(Error::Exec("timed out".into()))));
    assert!(matches!(failed, Err(Error::Exec(_))));
    assert_eq!(cache_refs(&repo), 0);
    assert!(repo.step_cache_get(&k).unwrap().is_none());
    for bad in ["", "a/b", ".hidden", "sp ace"] {
        let k = key(func, &[], StepKind::Recorded, bad);
        assert!(matches!(k.ref_name(), Err(Error::InvalidName(_))), "{bad}");
    }
}

/// E671: inside a step batch, results are filed as before and found by
/// lookups, but their refs move together when the batch closes: the same
/// records as without one, kept through a gc inside the batch and through
/// a failure after they were filed.
#[test]
fn a_step_batch_moves_its_refs_when_it_closes() {
    fn keys(repo: &mut Repo<MemStore>, n: u8) -> Vec<StepKey> {
        let func = repo.put_content(b"one recorded step").unwrap().id;
        (0..n)
            .map(|i| {
                let d = repo.put_content(&[i; 16]).unwrap().id;
                key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned")
            })
            .collect()
    }
    let mut repo = Repo::new(MemStore::default());
    let ks = keys(&mut repo, 4);
    let runs = Cell::new(0);
    let records = repo
        .step_batch(|repo| {
            let mut out = Vec::new();
            for (i, k) in ks[..3].iter().enumerate() {
                let mut work = || {
                    runs.set(runs.get() + 1);
                    Ok(vec![i as u8; 8])
                };
                let c = repo.step_cached(k, None, Some(&mut work))?;
                assert!(!c.hit);
                out.push(c.record);
            }
            assert_eq!(cache_refs(repo), 0, "the refs wait for the batch");
            let mut never = || -> Result<Vec<u8>, Error> { panic!("a hit runs nothing") };
            let again = repo.step_cached(&ks[0], None, Some(&mut never))?;
            assert!(again.hit && again.record == out[0]);
            // A batch inside a batch joins it.
            repo.step_batch(|repo| {
                assert!(repo.step_cache_get(&ks[1])?.is_some());
                Ok::<_, Error>(())
            })?;
            assert_eq!(cache_refs(repo), 0);
            Ok::<_, Error>(out)
        })
        .unwrap();
    assert_eq!(runs.get(), 3);
    assert_eq!(cache_refs(&repo), 3);
    for (k, r) in ks.iter().zip(&records) {
        assert_eq!(repo.step_cache_get(k).unwrap().unwrap().0, *r);
    }
    // The same records as one ref at a time.
    let mut plain = Repo::new(MemStore::default());
    let pk = keys(&mut plain, 3);
    for (i, k) in pk.iter().enumerate() {
        let c = plain
            .step_cached(k, None, Some(&mut || Ok(vec![i as u8; 8])))
            .unwrap();
        assert_eq!(c.record, records[i]);
    }
    // gc inside a batch writes its refs first, and a failure keeps what
    // was filed before it.
    let failed = repo.step_batch(|repo| {
        repo.step_cached(&ks[3], None, Some(&mut || Ok(b"kept".to_vec())))?;
        let dropped = repo.gc()?;
        assert_eq!(cache_refs(repo), 4, "gc wrote the batch's ref ({dropped} dropped)");
        Err::<(), _>(Error::Exec("stopped".into()))
    });
    assert!(matches!(failed, Err(Error::Exec(_))));
    assert_eq!(cache_refs(&repo), 4);
    assert!(repo.step_cache_get(&ks[3]).unwrap().is_some());
    assert!(repo.fsck().unwrap().is_empty());
}

/// E671: a batch on stores that sync each ref move (files, packs with ref
/// files or the ref log) leaves every ref in place for the next process.
#[test]
fn a_step_batch_survives_a_reopen_on_disk_stores() {
    use ikam_kernel::FsStore;
    use ikam_kernel::backends::{PackOptions, PackStore};
    fn run<S: Store>(open: &dyn Fn(&std::path::Path) -> S) {
        let dir = tempfile::tempdir().unwrap();
        let (ks, records) = {
            let mut repo = Repo::new(open(dir.path()));
            let func = repo.put_content(b"one recorded step").unwrap().id;
            let ks: Vec<StepKey> = (0..20u8)
                .map(|i| {
                    let d = repo.put_content(&[i; 16]).unwrap().id;
                    key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned")
                })
                .collect();
            let records = repo
                .step_batch(|repo| {
                    (ks.iter().enumerate())
                        .map(|(i, k)| Ok(repo.step_cached(k, None, Some(&mut || Ok(vec![i as u8; 8])))?.record))
                        .collect::<Result<Vec<Id>, Error>>()
                })
                .unwrap();
            (ks, records)
        };
        let repo = Repo::new(open(dir.path()));
        for (k, r) in ks.iter().zip(&records) {
            assert_eq!(repo.step_cache_get(k).unwrap().unwrap().0, *r);
        }
        assert!(repo.fsck().unwrap().is_empty());
    }
    run(&|p| FsStore::open(p).unwrap());
    run(&|p| FsStore::open_deferred(p).unwrap());
    run(&|p| PackStore::open(p).unwrap());
    let live = PackOptions {
        lazy_checkpoint: true,
        filters: true,
        ..PackOptions::default()
    };
    run(&|p| PackStore::open_with(p, live).unwrap());
    let log = PackOptions {
        ref_log: true,
        ..live
    };
    run(&|p| PackStore::open_with(p, log).unwrap());
}

#[test]
fn step_put_files_a_miss_without_a_second_lookup() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"a step put").unwrap().id;
    let d = repo.put_content(b"its argument").unwrap().id;
    let k = key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned");
    assert!(repo.step_cache_get(&k).unwrap().is_none());
    let put = repo.step_put(&k, None, b"the output").unwrap();
    assert!(!put.hit);
    assert_eq!(put.output, Id::of_content(b"the output"));
    // The same record step_cached would have written, found by lookup.
    let mut never = || -> Result<Vec<u8>, Error> { panic!("a hit runs nothing") };
    let again = repo.step_cached(&k, None, Some(&mut never)).unwrap();
    assert!(again.hit && again.record == put.record);
    let mut other = Repo::new(MemStore::default());
    other.put_content(b"a step put").unwrap();
    other.put_content(b"its argument").unwrap();
    let mut work = || Ok(b"the output".to_vec());
    assert_eq!(other.step_cached(&k, None, Some(&mut work)).unwrap().record, put.record);
    // Filed twice outside a batch: refused, as set_ref refuses it.
    assert!(matches!(repo.step_put(&k, None, b"the output"), Err(Error::RefConflict(_))));
    // Inside a batch too, and the first result stays.
    let k2 = key(func, &[Arg::Whole(func)], StepKind::Recorded, "pinned");
    let first = repo
        .step_batch(|repo| {
            let a = repo.step_put(&k2, None, b"one")?;
            assert!(matches!(repo.step_put(&k2, None, b"two"), Err(Error::RefConflict(_))));
            Ok::<_, Error>(a)
        })
        .unwrap();
    assert_eq!(repo.step_cache_get(&k2).unwrap().unwrap().1.output, first.output);
    // A float step is the kernel's to run.
    let f = key(func, &[Arg::Whole(d)], StepKind::Float, "pinned");
    assert!(repo.step_put(&f, None, b"x").is_err());
}

/// E680: notes filed with a step's record read back from it, are not part
/// of the key, and name nothing gc keeps.
#[test]
fn step_notes_read_back_and_keep_nothing() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"a noted step").unwrap().id;
    let hint = repo.put_content(b"named only by a note").unwrap().id;
    let k = key(func, &[Arg::Whole(func)], StepKind::Recorded, "pinned");
    let notes = [("a.hint".to_string(), hint.to_hex()), ("b".to_string(), "two words".to_string())];
    let put = repo.step_put_noted(&k, None, b"noted output", &notes).unwrap();
    let (record, run) = repo.step_cache_get(&k).unwrap().unwrap();
    assert_eq!(record, put.record);
    assert_eq!(run.note("a.hint"), Some(hint.to_hex().as_str()));
    assert_eq!(run.note("b"), Some("two words"));
    assert_eq!((run.note("kind"), run.note("c")), (None, None));
    assert!(run.props.iter().any(|(k, v)| k == "note.b" && v == "two words"));
    // Another handle's record of the same key, with no notes, is the same
    // step to a lookup.
    let mut plain = Repo::new(MemStore::default());
    plain.put_content(b"a noted step").unwrap();
    plain.step_put(&k, None, b"noted output").unwrap();
    assert_eq!(plain.step_cache_get(&k).unwrap().unwrap().1.output, put.output);
    // A bad name, a value of two lines or a name twice: refused.
    let k2 = key(func, &[Arg::Whole(hint)], StepKind::Recorded, "pinned");
    for bad in [
        vec![("a/b".to_string(), "x".to_string())],
        vec![("".to_string(), "x".to_string())],
        vec![("a".to_string(), "x\ny".to_string())],
        vec![("a".to_string(), "x".to_string()), ("a".to_string(), "y".to_string())],
    ] {
        assert!(matches!(repo.step_put_noted(&k2, None, b"x", &bad), Err(Error::InvalidName(_))));
    }
    // gc keeps the record and its output, not what a note names.
    repo.gc().unwrap();
    assert_eq!(repo.read_content(&put.output).unwrap(), b"noted output");
    assert!(repo.step_cache_get(&k).unwrap().is_some());
    assert!(!repo.has_content(&hint).unwrap());
}

/// E673: a handle keeps the lookups it made and the steps it filed, so a
/// repeated lookup reads no ref; a record that is gone is looked up again,
/// gc drops what was kept, and 0 keeps nothing.
#[test]
fn a_handle_keeps_its_step_lookups() {
    use ikam_kernel::FsStore;
    let dir = tempfile::tempdir().unwrap();
    let mut repo = Repo::new(FsStore::open(dir.path()).unwrap());
    let func = repo.put_content(b"a kept step").unwrap().id;
    let d = repo.put_content(b"its argument").unwrap().id;
    let k = key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned");
    let filed = repo.step_put(&k, None, b"kept output").unwrap();
    let name = k.ref_name().unwrap();
    let path = dir.path().join("refs").join(&name);
    assert!(path.exists());
    // Without its ref file, this handle still finds the step it filed; a
    // new handle, which kept nothing, does not.
    let moved = path.with_extension("away");
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(repo.step_cache_get(&k).unwrap().unwrap().0, filed.record);
    let fresh = Repo::new(FsStore::open(dir.path()).unwrap());
    assert!(fresh.step_cache_get(&k).unwrap().is_none());
    std::fs::rename(&moved, &path).unwrap();
    // A new handle keeps what it looked up.
    assert_eq!(fresh.step_cache_get(&k).unwrap().unwrap().0, filed.record);
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(fresh.step_cache_get(&k).unwrap().unwrap().0, filed.record);
    // Off, every lookup reads the ref.
    let mut off = Repo::new(FsStore::open(dir.path()).unwrap());
    off.step_keep = 0;
    assert!(off.step_cache_get(&k).unwrap().is_none());
    std::fs::rename(&moved, &path).unwrap();
    assert!(off.step_cache_get(&k).unwrap().is_some());
    // gc drops what was kept: with the ref gone, gc drops the record, and
    // the lookup misses.
    std::fs::remove_file(&path).unwrap();
    repo.gc().unwrap();
    assert!(repo.step_cache_get(&k).unwrap().is_none());
    // A kept lookup whose record another handle's gc dropped is looked up again.
    let mut a = Repo::new(FsStore::open(dir.path()).unwrap());
    let filed = a.step_put(&k, None, b"kept output").unwrap();
    let mut b = Repo::new(FsStore::open(dir.path()).unwrap());
    std::fs::remove_file(&path).unwrap();
    b.gc().unwrap();
    assert!(!a.store().has(&filed.record));
    assert!(a.step_cache_get(&k).unwrap().is_none());
    // At the limit, every kept lookup is dropped at once.
    let mut m = Repo::new(MemStore::default());
    m.step_keep = 2;
    let ks: Vec<StepKey> = (0..3u8)
        .map(|i| {
            let d = m.put_content(&[i; 4]).unwrap().id;
            key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned")
        })
        .collect();
    for (i, k) in ks.iter().enumerate() {
        m.step_put(k, None, &[i as u8]).unwrap();
    }
    for k in &ks {
        assert!(m.step_cache_get(k).unwrap().is_some());
    }
}

#[test]
fn written_content_has_the_ids_of_put_content() {
    let mut repo = Repo::new(MemStore::default());
    for bytes in [&b""[..], b"x", &[7u8; 5000], &vec![3u8; 300 << 10]] {
        let id = Id::of_content(bytes);
        assert_eq!(Id::of_content_written(|b| b.extend_from_slice(bytes)), id);
        let put = repo.put_content_written(|b| b.extend_from_slice(bytes)).unwrap();
        assert_eq!(put.id, id);
        assert_eq!(repo.read_content(&id).unwrap(), bytes);
        // Again: here already, nothing written.
        assert!(matches!(repo.put_content_written(|b| b.extend_from_slice(bytes)).unwrap().form, ikam_kernel::Form::Existing));
    }
}

#[test]
fn step_put_stored_files_stored_content_only() {
    let mut repo = Repo::new(MemStore::default());
    let func = repo.put_content(b"stored outputs").unwrap().id;
    let d = repo.put_content(b"an argument").unwrap().id;
    let k = key(func, &[Arg::Whole(d)], StepKind::Recorded, "pinned");
    let missing = Id::of_content(b"never stored");
    assert!(matches!(repo.step_put_stored(&k, None, missing), Err(Error::NotFound(_))));
    assert!(repo.step_cache_get(&k).unwrap().is_none());
    let out = repo.put_content(b"the output").unwrap().id;
    let filed = repo.step_put_stored(&k, None, out).unwrap();
    assert_eq!(filed.output, out);
    assert_eq!(repo.step_cache_get(&k).unwrap().unwrap().1.output, out);
    let other = key(func, &[Arg::Whole(d)], StepKind::Float, "pinned");
    assert!(repo.step_put_stored(&other, None, out).is_err());
}

#[test]
fn a_step_batch_holds_object_writes_on_a_store_that_syncs_each() {
    use ikam_kernel::FsStore;
    let dir = tempfile::tempdir().unwrap();
    let placed = |id: &Id| {
        let hex = id.to_hex();
        dir.path().join("objects").join(&hex[..2]).join(&hex[2..]).exists()
    };
    let mut repo = Repo::new(FsStore::open(dir.path()).unwrap());
    let func = repo.put_content(b"held writes").unwrap().id;
    assert!(placed(&func));
    let mut inside = Id::of_content(b"");
    let k = key(func, &[Arg::Whole(func)], StepKind::Recorded, "pinned");
    repo.step_batch(|repo| {
        inside = repo.put_content(b"written in a batch").unwrap().id;
        // Readable at once, durable (in place) when the batch closes.
        assert!(repo.has_content(&inside)?);
        assert!(!placed(&inside));
        repo.step_put_stored(&k, None, inside)?;
        Ok::<_, Error>(())
    })
    .unwrap();
    assert!(placed(&inside));
    // A batch that files nothing releases what it wrote too.
    let mut alone = inside;
    repo.step_batch(|repo| {
        alone = repo.put_content(b"no step filed").unwrap().id;
        Ok::<_, Error>(())
    })
    .unwrap();
    assert!(placed(&alone));
    // Each write is durable at once again after the batch.
    let after = repo.put_content(b"after the batch").unwrap().id;
    assert!(placed(&after));
    let repo = Repo::new(FsStore::open(dir.path()).unwrap());
    assert_eq!(repo.step_cache_get(&k).unwrap().unwrap().1.output, inside);
    assert!(repo.fsck().unwrap().is_empty());
    // A deferred store stays deferred.
    let mut store = FsStore::open_deferred(dir.path()).unwrap();
    assert!(store.hold_writes(true).unwrap());
}
