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
//! branch's, and `diff` and `merge` work by object.
//!
//! On by default, over shipped defaults (as `/etc` over `/usr/lib`). The
//! binary ships one layer: `backup/default`, `serve/default` and
//! `mcp/default`, each with every key at its default (`spec::defaults`),
//! which is what each reader did with no spec. A reader given no `--spec
//! FILE` reads `config/<kind>/default` through that layer and the store's
//! `config` branch, so an object the store keeps replaces the shipped one,
//! `rm` brings the shipped one back, and `off` leaves every key at its
//! default. `--config NAME[@BRANCH]` reads another object, and flags still
//! win over either. `db serve` also serves every `search` object on the
//! branch, beside `--search-spec NAME=FILE` (a flag of the same name wins)
//! and `--search-config NAME[@BRANCH]`. The shipped layer is built in
//! memory and the store is read through an [`Overlay`], so reading config
//! writes nothing to the store; a store with no `config` branch is not
//! opened for it at all, and reads exactly as before.

use std::path::Path;

use ikam_kernel::backends::{PackOptions, PackStore};
use ikam_kernel::config::{self, Change, Kind, Merged, TEMPLATE};
use ikam_kernel::spec::{self, Lock, SpecKind};
use ikam_kernel::{FsStore, Id, MemStore, Overlay, Repo, Store};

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

/// Run `body` on the store at `dir`, a pack store or a store on disk,
/// opened and passed through `wrap` (an [`Overlay`] to write nothing).
macro_rules! on_store {
    ($dir:expr, $wrap:expr, |$r:ident| $body:expr) => {{
        let dir: &str = $dir;
        if is_pack_store(dir) {
            let mut $r = Repo::new($wrap(PackStore::open_with(dir, pack_opts()).map_err(err)?));
            $body
        } else {
            if !Path::new(dir).join("refs").is_dir() {
                return Err(format!("{dir}: no ikam store here"));
            }
            let mut $r = Repo::new($wrap(FsStore::open(dir).map_err(err)?));
            $body
        }
    }};
}

/// The object a reader reads when `--config` names no other.
pub const DEFAULT: &str = "default";

/// The kinds the binary ships a `default` object of. A `search` object is
/// a named search, served as it is, so none is shipped.
const SHIPPED: [&str; 3] = ["backup", "serve", "mcp"];

/// The shipped layer: each of [`SHIPPED`]'s kinds' `default` object with
/// every key at its default, built in `r`.
fn shipped<S: Store>(r: &mut Repo<S>) -> Result<Id, String> {
    let texts: Vec<(Kind, String)> = SHIPPED
        .iter()
        .map(|n| kind(n).map(|k| (*k, spec::defaults(k.keys))))
        .collect::<Result<_, _>>()?;
    let objects: Vec<(Kind, &str, &str)> = texts
        .iter()
        .map(|(k, t)| (*k, DEFAULT, t.as_str()))
        .collect();
    config::layer(r, &[], &objects).map_err(err)
}

/// Whether the store at `dir` has the branch, read without opening it:
/// both stores the binary opens keep each ref as a file under `refs/`
/// (`ref_log` off).
fn has_branch(dir: &str, branch: &str) -> bool {
    Path::new(dir).join("refs").join(branch).is_file()
}

/// `NAME[@BRANCH]`.
fn name_at(arg: &str) -> (&str, &str) {
    arg.split_once('@').unwrap_or((arg, config::BRANCH))
}

/// What a reader read: the object's lock, and whether the store's config
/// held it (false: the shipped default).
pub struct Read {
    pub lock: Lock,
    pub stored: bool,
}

/// What a reader given no `--spec FILE` reads: `config/<kind>/<NAME>`
/// (`default` on `config` unless `arg`, `--config NAME[@BRANCH]`, names
/// another), read through the shipped layer and the store's branch, and
/// locked. None when the store turned the default object off, so every
/// key keeps its default; a named object must be there.
pub fn read(store_dir: &str, kind_name: &str, arg: Option<&str>) -> Result<Option<Read>, String> {
    let k = kind(kind_name)?;
    let (name, branch) = name_at(arg.unwrap_or(DEFAULT));
    let got = if has_branch(store_dir, branch) {
        on_store!(store_dir, Overlay::new, |r| {
            let head = config::head(&r, branch).map_err(err)?;
            read_in(&mut r, k, name, head)?
        })
    } else if branch == config::BRANCH {
        read_in(&mut Repo::new(MemStore::default()), k, name, None)?
    } else {
        return Err(format!("no config branch {branch} in this store"));
    };
    let label = config::label(k.name, name).map_err(err)?;
    match got {
        Some(c) => Ok(Some(Read {
            lock: c
                .lock
                .ok_or_else(|| format!("{label}: a template is used, not read"))?,
            stored: c.layer > 0,
        })),
        None if arg.is_some() => Err(format!(
            "no {label} on {branch}: `ikam config put {} {name} FILE` keeps one",
            k.name
        )),
        None => Ok(None),
    }
}

fn read_in<S: Store>(
    r: &mut Repo<S>,
    k: &Kind,
    name: &str,
    head: Option<Id>,
) -> Result<Option<config::Config>, String> {
    let mut layers = vec![shipped(r)?];
    layers.extend(head);
    config::get(r, &layers, k, name).map_err(err)
}

/// Every `search` object on the store's `config` branch, by name, locked:
/// the searches `db serve` serves with no flag. None without the branch.
pub fn searches(store_dir: &str) -> Result<Vec<(String, Lock)>, String> {
    if !has_branch(store_dir, config::BRANCH) {
        return Ok(Vec::new());
    }
    let k = kind("search")?;
    on_store!(store_dir, Overlay::new, |r| {
        let Some(head) = config::head(&r, config::BRANCH).map_err(err)? else {
            return Ok(Vec::new());
        };
        let layers = [shipped(&mut r)?, head];
        let mut out = Vec::new();
        for name in config::names(&r, &layers, k.name).map_err(err)?.into_keys() {
            if let Some(c) = config::get(&mut r, &layers, k, &name).map_err(err)?
                && let Some(lock) = c.lock
            {
                out.push((name, lock));
            }
        }
        Ok(out)
    })
}

/// `ikam config ...`.
pub fn config_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if args.is_empty() {
        return Err(USAGE.into());
    }
    let cmd = args.remove(0);
    // Reads see the shipped layer under the branch, built in memory.
    if matches!(cmd.as_str(), "ls" | "get" | "check") {
        on_store!(store_dir, Overlay::new, |r| run(&mut r, &cmd, &mut args))
    } else {
        on_store!(store_dir, std::convert::identity, |r| run(
            &mut r, &cmd, &mut args
        ))
    }
}

/// The branch's config graph alone, or an empty one: what a change is
/// checked against and written into.
fn layers<S: Store>(r: &mut Repo<S>, branch: &str) -> Result<Vec<Id>, String> {
    Ok(vec![match config::head(r, branch).map_err(err)? {
        Some(g) => g,
        None => config::empty(r).map_err(err)?,
    }])
}

/// The shipped layer under the branch's config graph: what readers read.
fn read_layers<S: Store>(r: &mut Repo<S>, branch: &str) -> Result<Vec<Id>, String> {
    let mut l = vec![shipped(r)?];
    l.extend(config::head(r, branch).map_err(err)?);
    Ok(l)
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
            let l = read_layers(r, &branch)?;
            for k in KINDS {
                for (name, layer) in config::names(r, &l, k.name).map_err(err)? {
                    let from = if layer == 0 { "shipped" } else { &branch };
                    println!("config/{}/{name}\t{from}", k.name);
                }
            }
        }
        ("get", [k, arg]) => {
            let k = kind(k)?;
            let (name, at) = name_at(arg);
            let l = read_layers(r, at)?;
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
            let l = read_layers(r, &branch)?;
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

    /// The named object's lock, as `--config NAME[@BRANCH]` reads it.
    fn named(s: &str, kind: &str, arg: &str) -> Result<Lock, String> {
        Ok(read(s, kind, Some(arg))?
            .expect("a named object or an error")
            .lock)
    }

    /// Every file under `dir` with its length and time of change: what a
    /// read must leave as it was.
    fn files(dir: &Path) -> Vec<(std::path::PathBuf, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.path());
                } else {
                    out.push((e.path(), m.len(), m.modified().unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    /// What each reader reads with no flag, as today's defaults.
    fn reads_as_before(s: &str) {
        let backup = read(s, "backup", None).unwrap().unwrap();
        assert!(!backup.stored);
        assert_eq!(
            format!("{:?}", crate::backupcmd::settings(&backup.lock).unwrap()),
            format!("{:?}", crate::backupcmd::Settings::default())
        );
        let mut a = args("8740");
        assert_eq!(
            crate::servespec::take(&mut a, s).unwrap(),
            crate::servespec::Settings::default()
        );
        assert_eq!(a, args("8740"));
        let mcp = crate::mcpspec::take(&mut Vec::new(), s).unwrap();
        assert_eq!(mcp.unwrap_or_default(), crate::mcpspec::McpSpec::default());
        assert!(searches(s).unwrap().is_empty());
    }

    #[test]
    fn a_store_with_no_config_reads_as_before_and_is_not_touched() {
        // A store on disk, and a folder with no store in it.
        let (dir, s) = store();
        let before = files(&dir);
        reads_as_before(&s);
        assert_eq!(files(&dir), before);
        reads_as_before(&format!("{s}-none"));
        assert!(!Path::new(&format!("{s}-none")).exists());
        std::fs::remove_dir_all(&dir).unwrap();

        // A pack store, held open the whole time: had a read opened it,
        // its LOCK would have refused.
        let (dir, s) = store();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut held = Repo::new(PackStore::open_with(&s, pack_opts()).unwrap());
        let page = held.put_content(b"a page").unwrap().id;
        let tree = held
            .put(
                &ikam_kernel::Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "page".into(),
                    kind: ikam_kernel::Kind::File,
                    id: page,
                }])
                .unwrap(),
            )
            .unwrap();
        held.commit("main", tree, "a page").unwrap();
        assert!(is_pack_store(&s));
        let before = files(&dir);
        reads_as_before(&s);
        assert_eq!(files(&dir), before);
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_shipped_defaults_lock_as_no_spec_and_show_in_the_listing() {
        for name in SHIPPED {
            let k = kind(name).unwrap();
            let mut r = Repo::new(MemStore::default());
            let l = shipped(&mut r).unwrap();
            let got = config::get(&mut r, &[l], k, DEFAULT).unwrap().unwrap();
            let mut scratch = Repo::new(MemStore::default());
            let none = spec::lock(
                &mut scratch,
                "apiVersion: ikam/v1\nkind: Build\nspec:\n",
                spec::Origin::Store,
                k.keys,
                &mut spec::Local,
            )
            .unwrap();
            assert_eq!(got.lock.unwrap().id, none.id, "{name}");
        }
        let (dir, s) = store();
        config_cmd(&s, &args("ls")).unwrap();
        config_cmd(&s, &args("get backup default")).unwrap();
        config_cmd(&s, &args("check")).unwrap();
        // Listing and reading wrote nothing: no branch was made.
        assert!(!has_branch(&s, config::BRANCH));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_store_config_replaces_the_shipped_default() {
        let (dir, s) = store();
        let put = |kind: &str, name: &str, body: &str| {
            let file = dir.join(format!("{kind}-{name}.yaml"));
            let text = format!("apiVersion: ikam/v1\nkind: Build\nspec:\n{body}");
            std::fs::write(&file, text).unwrap();
            config_cmd(&s, &args(&format!("put {kind} {name} {}", file.display()))).unwrap();
        };
        put(
            "backup",
            "default",
            "  backup.to: \"../b\"\n  backup.keep: 30\n",
        );
        put("serve", "default", "  auth.fails.per: 5\n");
        let before = files(&dir);
        let got = read(&s, "backup", None).unwrap().unwrap();
        assert!(got.stored);
        let set = crate::backupcmd::settings(&got.lock).unwrap();
        assert_eq!((set.to.as_str(), set.opts.keep), ("../b", 30));
        let serve = crate::servespec::take(&mut Vec::new(), &s).unwrap();
        assert_eq!(serve.auth_fails.map(|r| r.per), Some(5));
        // The mcp object is still the shipped one, read as no spec.
        let mcp = crate::mcpspec::take(&mut Vec::new(), &s).unwrap();
        assert_eq!(mcp.unwrap_or_default(), crate::mcpspec::McpSpec::default());
        // Reading through the shipped layer wrote nothing to the store.
        assert_eq!(files(&dir), before);

        // Off: every key at its default; rm: the shipped object again.
        config_cmd(&s, &args("off backup default")).unwrap();
        assert!(read(&s, "backup", None).unwrap().is_none());
        assert!(read(&s, "backup", Some("default")).is_err());
        config_cmd(&s, &args("rm backup default")).unwrap();
        assert!(!read(&s, "backup", None).unwrap().unwrap().stored);

        // Search objects on the branch are served with no flag.
        put("search", "tuned", "  search.bm25.k1: 1.5\n");
        let served: Vec<String> = searches(&s).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(served, vec!["tuned"]);
        config_cmd(&s, &args("off search tuned")).unwrap();
        assert!(searches(&s).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_backup_object_reads_like_its_file() {
        let (dir, s) = store();
        let file = dir.join("nightly.yaml");
        let text = "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: nightly\nspec:\n  backup:\n    to: \"../backups/p\"\n    keep: 30\n";
        std::fs::write(&file, text).unwrap();
        config_cmd(&s, &args(&format!("put backup nightly {}", file.display()))).unwrap();
        let from_file = crate::backupcmd::parse(file.to_str().unwrap(), text).unwrap();
        let lock = named(&s, "backup", "nightly").unwrap();
        let from_graph = crate::backupcmd::settings(&lock).unwrap();
        assert_eq!(from_file.to, from_graph.to);
        assert_eq!(from_file.opts.keep, from_graph.opts.keep);
        assert!(
            named(&s, "backup", "weekly")
                .unwrap_err()
                .contains("config put backup weekly")
        );
        assert!(named(&s, "backup", "nightly@draft").is_err());

        // A bad edit is refused and leaves the branch where it was.
        let bad = dir.join("bad.yaml");
        std::fs::write(&bad, text.replace("keep: 30", "keep: lots")).unwrap();
        assert!(config_cmd(&s, &args(&format!("put backup nightly {}", bad.display()))).is_err());
        config_cmd(&s, &args("check")).unwrap();

        // Off on a branch, then merged back.
        config_cmd(&s, &args("branch draft")).unwrap();
        config_cmd(&s, &args("off backup nightly --branch draft")).unwrap();
        assert!(named(&s, "backup", "nightly@draft").is_err());
        assert!(named(&s, "backup", "nightly").is_ok());
        config_cmd(&s, &args("merge draft")).unwrap();
        assert!(named(&s, "backup", "nightly").is_err());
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
            let lock = named(&s, "search", name).unwrap();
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
