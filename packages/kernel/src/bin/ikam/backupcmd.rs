//! `ikam backup` (E579): back a store up into another store as numbered,
//! incremental snapshots of its refs (`ikam_kernel::backup`), list them and
//! restore one.
//!
//! ```text
//! ikam [--store SRC] backup --to DEST [--verify new|all|fsck|none] [--keep N]
//!                           [--repack] [--passes N] [--spec FILE | --config NAME]
//! ikam backup list --from DEST
//! ikam backup restore --from DEST [--snapshot N] --to NEWDIR [--prune]
//! ```
//!
//! The settings can be a build spec kept with the project instead of flags
//! (`--spec FILE`, [`BACKUP_KEYS`]), or an object of the store's own
//! config graph (`--config NAME`, `ikam config put backup NAME FILE`,
//! E711); a flag given as well wins:
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: nightly
//! spec:
//!   backup:
//!     to: ../backups/project
//!     keep: 30
//!     verify: new
//! ```

use std::path::Path;

use ikam_kernel::backup::{self, Options, Verify};
use ikam_kernel::spec::{self, Key, Local, Spec, SpecKind, Ty, Value};
use ikam_kernel::{FsStore, MemStore, Repo};

use crate::{err, is_pack_store, take_flag};

/// The keys a backup spec may set, each with the flags' default.
pub const BACKUP_KEYS: &[Key] = &[
    Key {
        name: "backup.to",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the backup store's directory (`--to`); relative to where ikam runs",
        since: "E579",
    },
    Key {
        name: "backup.verify",
        ty: Ty::Word(Verify::WORDS),
        default: "new",
        doc: "what a run reads back before it records a snapshot (`--verify`)",
        since: "E579",
    },
    Key {
        name: "backup.keep",
        ty: Ty::Int,
        default: "0",
        doc: "snapshots kept, newest first, then the rest collected; 0 keeps all (`--keep`)",
        since: "E579",
    },
    Key {
        name: "backup.repack",
        ty: Ty::Bool,
        default: "false",
        doc: "re-plan the backup's storage after the run (`--repack`)",
        since: "E579",
    },
    Key {
        name: "backup.passes",
        ty: Ty::Int,
        default: "3",
        doc: "most copy passes in a run before a failed check fails it (`--passes`)",
        since: "E579",
    },
];

/// A backup's settings: where to, and the run's options.
#[derive(Debug, Default)]
pub struct Settings {
    pub to: String,
    pub opts: Options,
}

/// Read, check and lock a backup spec (nothing is written to any store).
pub fn parse(path: &str, text: &str) -> Result<Settings, String> {
    let e = |m: String| format!("{path}: {m}");
    let parsed = Spec::parse(text).map_err(|x| e(x.to_string()))?;
    if parsed.kind != SpecKind::Build {
        return Err(e(format!(
            "a backup spec is kind: Build, not {}",
            parsed.kind.name()
        )));
    }
    if let Some(k) = parsed
        .entries
        .keys()
        .find(|k| !BACKUP_KEYS.iter().any(|b| b.name == k.as_str()))
    {
        return Err(e(format!("unknown key {k}")));
    }
    let dir = Path::new(path)
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let mut scratch = Repo::new(MemStore::default());
    let lock = spec::lock(
        &mut scratch,
        text,
        spec::Origin::Disk(dir),
        BACKUP_KEYS,
        &mut Local,
    )
    .map_err(|x| e(x.to_string()))?;
    settings(&lock.text).map_err(e)
}

/// A backup's settings from its lock's text, read from a file or from
/// the store's config graph (E711: `backup/default` unless `--config
/// NAME`).
pub fn settings(lock: &str) -> Result<Settings, String> {
    let entries = Spec::parse(lock).map_err(|x| x.to_string())?.entries;
    let num = |k: &str, d: usize| match entries.get(k) {
        Some(Value::Num(n)) => *n as usize,
        _ => d,
    };
    let defaults = Options::default();
    Ok(Settings {
        to: match entries.get("backup.to") {
            Some(Value::Str(s)) => s.clone(),
            _ => String::new(),
        },
        opts: Options {
            verify: match entries.get("backup.verify") {
                Some(Value::Word(w)) => Verify::parse(w).unwrap_or_default(),
                _ => Verify::default(),
            },
            keep: num("backup.keep", 0),
            repack: matches!(entries.get("backup.repack"), Some(Value::Bool(true))),
            passes: num("backup.passes", defaults.passes),
        },
    })
}

const USAGE: &str = "usage: ikam [--store SRC] backup --to DEST [--verify new|all|fsck|none] [--keep N] [--repack] [--passes N] [--spec FILE | --config NAME[@BRANCH]]
       ikam backup list --from DEST
       ikam backup restore --from DEST [--snapshot N] --to NEWDIR [--prune]";

/// `ikam backup ...`; `store_dir` is the store being backed up.
pub fn backup_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    match args.first().map(String::as_str) {
        Some("list") => list(&take_flag(&mut args, "--from").ok_or(USAGE)?),
        Some("restore") => restore(&mut args),
        _ => run(store_dir, &mut args),
    }
}

fn run(store_dir: &str, args: &mut Vec<String>) -> Result<(), String> {
    let spec_file = take_flag(args, "--spec");
    let from_graph = crate::configcmd::take(args, spec_file.is_some())?;
    let mut set = match (spec_file, from_graph) {
        (Some(path), _) => {
            let text = std::fs::read_to_string(&path).map_err(|x| format!("{path}: {x}"))?;
            parse(&path, &text)?
        }
        // E711: the store's config, over the shipped default.
        (None, name) => match crate::configcmd::read(store_dir, "backup", name.as_deref())? {
            Some(r) => settings(&r.text)?,
            None => Settings::default(),
        },
    };
    if let Some(to) = take_flag(args, "--to") {
        set.to = to;
    }
    if let Some(v) = take_flag(args, "--verify") {
        set.opts.verify = Verify::parse(&v).ok_or("--verify new|all|fsck|none")?;
    }
    if let Some(n) = take_flag(args, "--keep") {
        set.opts.keep = n.parse().map_err(|_| "--keep N")?;
    }
    if let Some(n) = take_flag(args, "--passes") {
        set.opts.passes = n.parse().map_err(|_| "--passes N")?;
    }
    if let Some(i) = args.iter().position(|a| a == "--repack") {
        args.remove(i);
        set.opts.repack = true;
    }
    if !args.is_empty() || set.to.is_empty() {
        return Err(USAGE.into());
    }
    let src = open_existing(store_dir)?;
    if same_dir(store_dir, &set.to) {
        return Err("the backup goes into another store than the one backed up".into());
    }
    let mut dest = open_new(&set.to)?;
    let r = backup::backup(&src, &mut dest, &set.opts).map_err(err)?;
    println!(
        "snapshot={} refs={} objects={} bytes={} passes={} checked={} forgotten={} collected={}{}",
        r.snapshot,
        r.refs,
        r.objects,
        r.bytes,
        r.passes,
        r.checked,
        r.forgotten,
        r.collected,
        r.repacked
            .map_or(String::new(), |(b, a)| format!(" repacked={b}->{a}"))
    );
    Ok(())
}

fn list(from: &str) -> Result<(), String> {
    let backup = open_existing(from)?;
    for s in backup::snapshots(&backup).map_err(err)? {
        let info = |k: &str| s.info.get(k).map_or("?", String::as_str);
        println!(
            "{} taken={} refs={} objects={} bytes={}",
            s.n,
            info("taken"),
            s.refs.len(),
            info("objects"),
            info("bytes")
        );
    }
    Ok(())
}

fn restore(args: &mut Vec<String>) -> Result<(), String> {
    let from = take_flag(args, "--from").ok_or(USAGE)?;
    let to = take_flag(args, "--to").ok_or(USAGE)?;
    let n = take_flag(args, "--snapshot")
        .map(|n| n.parse().map_err(|_| "--snapshot N"))
        .transpose()?;
    let prune = args.iter().any(|a| a == "--prune");
    let backup = open_existing(&from)?;
    let mut dest = open_new(&to)?;
    let r = backup::restore(&backup, n, &mut dest, prune).map_err(err)?;
    println!(
        "snapshot={} refs={} objects={} checked={} collected={}",
        r.snapshot, r.refs, r.objects, r.checked, r.collected
    );
    Ok(())
}

/// A store on disk that is there already (opening one creates it).
fn open_existing(dir: &str) -> Result<Repo<FsStore>, String> {
    if is_pack_store(dir) {
        return Err(format!(
            "{dir} is a pack store; backups read and write stores on disk"
        ));
    }
    if !Path::new(dir).join("refs").is_dir() {
        return Err(format!("{dir}: no ikam store here"));
    }
    Ok(Repo::new(FsStore::open(dir).map_err(err)?))
}

/// The store a run writes: objects are made durable together when its
/// refs move (`FsStore::open_deferred`, E227), not one at a time.
fn open_new(dir: &str) -> Result<Repo<FsStore>, String> {
    if is_pack_store(dir) {
        return Err(format!(
            "{dir} is a pack store; backups read and write stores on disk"
        ));
    }
    Ok(Repo::new(FsStore::open_deferred(dir).map_err(err)?))
}

fn same_dir(a: &str, b: &str) -> bool {
    match (Path::new(a).canonicalize(), Path::new(b).canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn a_spec_sets_what_flags_set_and_refuses_unknown_keys() {
        let set = parse(
            "b.yaml",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  backup:\n    to: \"/b\"\n    keep: 7\n    verify: fsck\n    repack: true\n",
        )
        .unwrap();
        assert_eq!(set.to, "/b");
        assert_eq!(
            (
                set.opts.keep,
                set.opts.verify,
                set.opts.repack,
                set.opts.passes
            ),
            (7, Verify::Fsck, true, 3)
        );
        let empty = parse("b.yaml", "apiVersion: ikam/v1\nkind: Build\nspec: {}\n").unwrap();
        assert_eq!(
            (empty.to.as_str(), empty.opts.keep, empty.opts.verify),
            ("", 0, Verify::New)
        );
        assert!(
            parse(
                "b.yaml",
                "apiVersion: ikam/v1\nkind: Build\nspec:\n  backup.kept: 3\n"
            )
            .is_err()
        );
    }

    #[test]
    fn back_up_list_and_restore_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest, out) = (
            dir.path().join("src"),
            dir.path().join("dest"),
            dir.path().join("out"),
        );
        let files = dir.path().join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("a.txt"), "first version\n".repeat(200)).unwrap();
        let s = src.to_str().unwrap();
        let mut repo = Repo::new(FsStore::open(s).unwrap());
        let tree = ikam_kernel::snapshot::snapshot(&mut repo, &files, &src).unwrap();
        repo.commit("main", tree, "one").unwrap();
        let to = format!("--to {}", dest.display());
        backup_cmd(s, &args(&to)).unwrap();
        assert!(
            backup_cmd(s, &args(&format!("--to {s}"))).is_err(),
            "not into itself"
        );
        assert!(backup_cmd(s, &args("--keep 2")).is_err(), "--to is needed");
        let from = format!("--from {}", dest.display());
        backup_cmd(s, &args(&format!("list {from}"))).unwrap();
        backup_cmd(
            s,
            &args(&format!("restore {from} --to {} --prune", out.display())),
        )
        .unwrap();
        let back = Repo::new(FsStore::open(&out).unwrap());
        let got = dir.path().join("got");
        let t = ikam_kernel::snapshot::tree_of(&back, &back.resolve("main").unwrap()).unwrap();
        ikam_kernel::snapshot::checkout(&back, &t, &got).unwrap();
        assert_eq!(
            std::fs::read(got.join("a.txt")).unwrap(),
            "first version\n".repeat(200).into_bytes()
        );
        assert!(
            backup_cmd(s, &args(&format!("restore {from} --to {}", out.display()))).is_err(),
            "into a store with refs"
        );
    }
}
