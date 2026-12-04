//! `ikam config` (E711): settings kept as nodes of the store's own config
//! graph (`ikam_kernel::config`), on a branch (`config` unless named),
//! instead of as files beside it.
//!
//! ```text
//! ikam [--store DIR] config ls [--branch B]
//! ikam config get KIND NAME[@BRANCH] [--lock]
//! ikam config put KIND NAME FILE [--branch B]
//! ikam config off|rm KIND NAME [--branch B]
//! ikam config check [--branch B]
//! ikam config branch NEW [FROM]
//! ikam config merge FROM [--into B]
//! ikam config diff A B
//! ```
//!
//! `put` reads a spec file into the node `config/<kind>/<name>`, its
//! `local:` files stored and named by content id, and leaves the file as
//! it is; `off` keeps the label with nothing in it, `rm` removes it. Each
//! writes a commit on the branch, so the config's history is the
//! branch's, and `diff` and `merge` work by object. Readers take
//! `--config NAME[@BRANCH]` where they took `--spec FILE` (`backup`,
//! `live`, `db serve`, `mcp`), and `db serve` takes `--search-config
//! NAME[@BRANCH]` where it took `--search-spec NAME=FILE`. A reader given
//! neither reads as before.

use std::path::Path;

use ikam_kernel::backends::{PackOptions, PackStore};
use ikam_kernel::config::{self, Change, Kind, Merged, TEMPLATE};
use ikam_kernel::spec::{Lock, SpecKind};
use ikam_kernel::{FsStore, Repo, Store};

use crate::{err, is_pack_store, take_flag};

/// The kinds of object a store's config may hold, each with the keys of
/// the reader it configures.
pub const KINDS: &[Kind] = &[
    Kind {
        name: "search",
        spec: SpecKind::Build,
        keys: crate::searchspec::SEARCH_KEYS,
    },
    Kind {
        name: "backup",
        spec: SpecKind::Build,
        keys: crate::backupcmd::BACKUP_KEYS,
    },
    Kind {
        name: "serve",
        spec: SpecKind::Build,
        keys: crate::servespec::SERVE_KEYS,
    },
    Kind {
        name: "mcp",
        spec: SpecKind::Build,
        keys: crate::mcpspec::MCP_KEYS,
    },
    TEMPLATE,
];

const USAGE: &str = "usage: ikam [--store DIR] config ls [--branch B]
       ikam config get KIND NAME[@BRANCH] [--lock]
       ikam config put KIND NAME FILE [--branch B]
       ikam config off|rm KIND NAME [--branch B]
       ikam config check [--branch B]
       ikam config branch NEW [FROM]
       ikam config merge FROM [--into B]
       ikam config diff A B";

fn kind(name: &str) -> Result<&'static Kind, String> {
    KINDS.iter().find(|k| k.name == name).ok_or_else(|| {
        let names: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
        format!("no config kind {name}: {}", names.join(", "))
    })
}

fn pack_opts() -> PackOptions {
    PackOptions {
        lazy_checkpoint: true,
        ref_log: false,
        filters: true,
    }
}

/// Run `f` on the store at `dir`, a pack store or a store on disk.
macro_rules! on_store {
    ($dir:expr, |$r:ident| $body:expr) => {{
        let dir: &str = $dir;
        if is_pack_store(dir) {
            let mut $r = Repo::new(PackStore::open_with(dir, pack_opts()).map_err(err)?);
            $body
        } else {
            if !Path::new(dir).join("refs").is_dir() {
                return Err(format!("{dir}: no ikam store here"));
            }
            let mut $r = Repo::new(FsStore::open(dir).map_err(err)?);
            $body
        }
    }};
}

/// `NAME[@BRANCH]`.
fn name_at(arg: &str) -> (&str, &str) {
    arg.split_once('@').unwrap_or((arg, config::BRANCH))
}

/// The object `config/<kind>/<NAME>` on the branch `arg` names, locked:
/// what a reader given `--config NAME[@BRANCH]` reads.
pub fn read(store_dir: &str, kind_name: &str, arg: &str) -> Result<Lock, String> {
    let k = kind(kind_name)?;
    let (name, branch) = name_at(arg);
    on_store!(store_dir, |r| read_in(&mut r, k, name, branch))
}

fn read_in<S: Store>(r: &mut Repo<S>, k: &Kind, name: &str, branch: &str) -> Result<Lock, String> {
    let label = config::label(k.name, name).map_err(err)?;
    let head = config::head(r, branch)
        .map_err(err)?
        .ok_or_else(|| format!("no config branch {branch} in this store"))?;
    let got = config::get(r, &[head], k, name)
        .map_err(err)?
        .ok_or_else(|| {
            format!(
                "no {label} on {branch}: `ikam config put {} {name} FILE` keeps one",
                k.name
            )
        })?;
    got.lock
        .ok_or_else(|| format!("{label}: a template is used, not read"))
}

/// `ikam config ...`.
pub fn config_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if args.is_empty() {
        return Err(USAGE.into());
    }
    let cmd = args.remove(0);
    on_store!(store_dir, |r| run(&mut r, &cmd, &mut args))
}

fn layers<S: Store>(r: &mut Repo<S>, branch: &str) -> Result<Vec<ikam_kernel::Id>, String> {
    Ok(vec![match config::head(r, branch).map_err(err)? {
        Some(g) => g,
        None => config::empty(r).map_err(err)?,
    }])
}

fn run<S: Store>(r: &mut Repo<S>, cmd: &str, args: &mut Vec<String>) -> Result<(), String> {
    let branch = take_flag(args, "--branch").unwrap_or_else(|| config::BRANCH.into());
    let into = take_flag(args, "--into");
    let lock_too = {
        let before = args.len();
        args.retain(|a| a != "--lock");
        args.len() != before
    };
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match (cmd, a.as_slice()) {
        ("ls", []) => {
            let l = layers(r, &branch)?;
            for k in KINDS {
                for name in config::names(r, &l, k.name).map_err(err)?.keys() {
                    println!("config/{}/{name}", k.name);
                }
            }
        }
        ("get", [k, arg]) => {
            let k = kind(k)?;
            let (name, at) = name_at(arg);
            let l = layers(r, at)?;
            let got = config::get(r, &l, k, name)
                .map_err(err)?
                .ok_or_else(|| format!("no config/{}/{name} on {at}", k.name))?;
            print!("{}", got.text);
            if let (true, Some(lock)) = (lock_too, &got.lock) {
                println!("# lock {}", lock.id.to_hex());
                print!("{}", lock.text);
            }
        }
        ("put", [k, name, file]) => {
            let k = kind(k)?;
            let l = layers(r, &branch)?;
            let root = config::import(r, &l, k, name, Path::new(file)).map_err(err)?;
            let label = config::label(k.name, name).map_err(err)?;
            commit(r, &branch, l[0], root, &format!("put {label} from {file}"))?;
        }
        ("off" | "rm", [k, name]) => {
            kind(k)?;
            let l = layers(r, &branch)?;
            let root = if cmd == "off" {
                config::off(r, &l[0], k, name)
            } else {
                config::remove(r, &l[0], k, name)
            }
            .map_err(err)?;
            let label = config::label(k, name).map_err(err)?;
            commit(r, &branch, l[0], root, &format!("{cmd} {label}"))?;
        }
        ("check", []) => {
            let l = layers(r, &branch)?;
            let bad = config::verify(r, &l, KINDS).map_err(err)?;
            for (label, why) in &bad {
                println!("{label}: {why}");
            }
            if !bad.is_empty() {
                return Err(format!("{} config objects refused", bad.len()));
            }
            println!("ok");
        }
        ("branch", [new]) | ("branch", [new, _]) => {
            let from = a.get(1).copied().unwrap_or(&branch);
            let id = config::branch(r, new, from).map_err(err)?;
            println!("{new} at {}", id.to_hex());
        }
        ("merge", [from]) => {
            let into = into.unwrap_or(branch);
            match config::merge(r, &into, from, &format!("merge {from} into {into}"))
                .map_err(err)?
            {
                Merged::UpToDate => println!("up to date"),
                Merged::FastForward(id) => println!("fast-forward to {}", id.to_hex()),
                Merged::Commit(id) => println!("merged as {}", id.to_hex()),
                Merged::Conflicts(labels) => {
                    for l in &labels {
                        println!("conflict: {l}");
                    }
                    return Err(format!(
                        "{} objects changed differently on both sides",
                        labels.len()
                    ));
                }
            }
        }
        ("diff", [x, y]) => {
            let (gx, gy) = (graph_at(r, x)?, graph_at(r, y)?);
            for (label, change) in config::diff(r, &gx, &gy).map_err(err)? {
                let c = match change {
                    Change::Added => "added",
                    Change::Removed => "removed",
                    Change::Changed => "changed",
                    Change::TurnedOff => "off",
                    Change::TurnedOn => "on",
                };
                println!("{c:<8}{label}");
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

/// The config graph at a branch or commit.
fn graph_at<S: Store>(r: &Repo<S>, rev: &str) -> Result<ikam_kernel::Id, String> {
    if let Some(g) = config::head(r, rev).map_err(err)? {
        return Ok(g);
    }
    let id = r.resolve(rev).map_err(err)?;
    let ikam_kernel::Object::Commit(c) = r.get(&id).map_err(err)? else {
        return Err(format!("{rev}: not a config branch or commit"));
    };
    let ikam_kernel::Object::Tree(entries) = r.get(&c.tree).map_err(err)? else {
        return Err(format!("{rev}: not a config commit"));
    };
    entries
        .into_iter()
        .find(|e| e.name == config::ENTRY)
        .map(|e| e.id)
        .ok_or_else(|| format!("{rev}: not a config commit"))
}

fn commit<S: Store>(
    r: &mut Repo<S>,
    branch: &str,
    before: ikam_kernel::Id,
    root: ikam_kernel::Id,
    message: &str,
) -> Result<(), String> {
    if root == before && config::head(r, branch).map_err(err)?.is_some() {
        println!("unchanged");
        return Ok(());
    }
    let id = config::commit(r, branch, root, message).map_err(err)?;
    println!("{branch} {} {message}", id.to_hex());
    Ok(())
}

/// `--config NAME[@BRANCH]` taken out of `args`, if given, refused with
/// `--spec` (one or the other).
pub fn take(args: &mut Vec<String>, has_spec: bool) -> Result<Option<String>, String> {
    let Some(i) = args.iter().position(|a| a == "--config") else {
        return Ok(None);
    };
    let v = args
        .get(i + 1)
        .cloned()
        .ok_or("--config NAME[@BRANCH] (an object of the store's config graph)")?;
    args.drain(i..i + 2);
    if has_spec {
        return Err("--config NAME or --spec FILE, not both".into());
    }
    Ok(Some(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!(
            "ikam-config-cmd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        drop(FsStore::open(dir.to_str().unwrap()).unwrap());
        let s = dir.to_str().unwrap().to_string();
        (dir, s)
    }

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn a_backup_object_reads_like_its_file() {
        let (dir, s) = store();
        let file = dir.join("nightly.yaml");
        let text = "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: nightly\nspec:\n  backup:\n    to: \"../backups/p\"\n    keep: 30\n";
        std::fs::write(&file, text).unwrap();
        config_cmd(&s, &args(&format!("put backup nightly {}", file.display()))).unwrap();
        let from_file = crate::backupcmd::parse(file.to_str().unwrap(), text).unwrap();
        let lock = read(&s, "backup", "nightly").unwrap();
        let from_graph = crate::backupcmd::settings(&lock).unwrap();
        assert_eq!(from_file.to, from_graph.to);
        assert_eq!(from_file.opts.keep, from_graph.opts.keep);
        assert!(
            read(&s, "backup", "weekly")
                .unwrap_err()
                .contains("config put backup weekly")
        );
        assert!(read(&s, "backup", "nightly@draft").is_err());

        // A bad edit is refused and leaves the branch where it was.
        let bad = dir.join("bad.yaml");
        std::fs::write(&bad, text.replace("keep: 30", "keep: lots")).unwrap();
        assert!(config_cmd(&s, &args(&format!("put backup nightly {}", bad.display()))).is_err());
        config_cmd(&s, &args("check")).unwrap();

        // Off on a branch, then merged back.
        config_cmd(&s, &args("branch draft")).unwrap();
        config_cmd(&s, &args("off backup nightly --branch draft")).unwrap();
        assert!(read(&s, "backup", "nightly@draft").is_err());
        assert!(read(&s, "backup", "nightly").is_ok());
        config_cmd(&s, &args("merge draft")).unwrap();
        assert!(read(&s, "backup", "nightly").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn officeqa_search_specs_lock_to_the_same_ids_from_the_graph() {
        // E711: each of E501's specs, kept as a node, serves under the same
        // lock id as its file. The question-word list is the repository's;
        // the per-document context table is a stand-in (the real one is
        // built from the corpus and is not kept here).
        let (dir, s) = store();
        let specs = Path::new(env!("CARGO_MANIFEST_DIR")).join("experiments/officeqa/specs");
        let files = dir.join("specs");
        std::fs::create_dir_all(&files).unwrap();
        for e in std::fs::read_dir(&specs).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), files.join(e.file_name())).unwrap();
        }
        std::fs::write(files.join("doc-context.tsv"), "t/c\tbulletin\n").unwrap();
        let names = ["all", "common", "context", "drop", "lucene", "split"];
        for name in names {
            let file = files.join(format!("{name}.yaml"));
            config_cmd(&s, &args(&format!("put search {name} {}", file.display()))).unwrap();
        }
        std::fs::remove_dir_all(&files).unwrap();
        std::fs::create_dir_all(&files).unwrap();
        for e in std::fs::read_dir(&specs).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), files.join(e.file_name())).unwrap();
        }
        std::fs::write(files.join("doc-context.tsv"), "t/c\tbulletin\n").unwrap();
        for name in names {
            let file = files.join(format!("{name}.yaml"));
            let src = crate::searchspec::read(&format!("{name}={}", file.display())).unwrap();
            let mut a = Repo::new(ikam_kernel::MemStore::default());
            let from_file = crate::searchspec::put(&mut a, &src).unwrap();
            let lock = read(&s, "search", name).unwrap();
            assert_eq!(lock.id, from_file.id, "{name}");
            // Served from the store that holds the node and its inputs.
            let src = crate::searchspec::from_config(name, &lock).unwrap();
            let mut served = Repo::new(FsStore::open(&s).unwrap());
            let from_graph = crate::searchspec::put(&mut served, &src).unwrap();
            assert_eq!(from_graph.id, from_file.id, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_and_spec_are_one_or_the_other() {
        let mut a = args("--config nightly 8740");
        assert_eq!(take(&mut a, false).unwrap().as_deref(), Some("nightly"));
        assert_eq!(a, args("8740"));
        assert!(take(&mut args("--config nightly"), true).is_err());
        assert_eq!(take(&mut args("8740"), false).unwrap(), None);
    }
}
