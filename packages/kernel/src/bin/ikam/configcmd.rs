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
//! binary ships one layer: `backup/default`, `serve/default`,
//! `mcp/default` and `read/default` (E717, read by every command), each
//! with every key at its default (`spec::defaults`),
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
//!
//! E712: every commit on a branch keeps its objects locked beside the
//! graph, and a reader reads those (`config::locks`), not the graph, so a
//! reader's start does not grow with the store. A shipped `default` locks
//! as no spec, so a reader whose store keeps none reads none. A head with
//! no locks (written before E712, or under other keys) is read from the
//! graph as before.

use std::path::Path;

use ikam_kernel::backends::{PackOptions, PackStore};
use ikam_kernel::config::{self, Change, Kind, Merged, TEMPLATE};
use ikam_kernel::spec::{self, Spec, SpecKind};
use ikam_kernel::{FsStore, Id, Overlay, Repo, Store};

use crate::{err, is_pack_store, take_flag};

/// The kinds of object a store's config may hold, each with the keys of
/// the reader it configures.
pub const KINDS: &[Kind] = &[
    Kind::new("search", SpecKind::Build, crate::searchspec::SEARCH_KEYS),
    Kind::new("backup", SpecKind::Build, crate::backupcmd::BACKUP_KEYS),
    Kind::new("serve", SpecKind::Build, crate::servespec::SERVE_KEYS),
    Kind::new("mcp", SpecKind::Build, crate::mcpspec::MCP_KEYS),
    Kind::new("read", SpecKind::Build, READ_KEYS),
    Kind::new("workload", SpecKind::Build, crate::node::WORKLOAD_KEYS),
    Kind::new("node", SpecKind::Build, crate::node::NODE_KEYS),
    TEMPLATE,
];

/// The keys a `read` object may set (E717): how every command reads the
/// store.
pub const READ_KEYS: &[spec::Key] = &[
    spec::Key {
        name: "read.groups.cache",
        ty: spec::Ty::Int,
        default: "67108864",
        doc: "keep up to this many bytes of groups and related bases decoded whole, so a command decodes each once rather than once per member read; 0 decodes a group up to each member, as before E717 (`--group-cache BYTES`)",
        since: "E717",
    },
    spec::Key {
        name: "read.sizes",
        ty: spec::Ty::Word(SIZES),
        default: "kept",
        doc: "how ls and stats learn a file's length: read unpacks every file; recorded takes a group member's from its entry and a concat's from its arguments; kept also keeps every length worked out, and each file's as ingest or commit stores it (E720), in cache/sizes, as live does, and takes it from there next time. Recorded and kept lengths are not checked against the bytes; fsck checks those (`--sizes read|recorded|kept`)",
        since: "E719",
    },
    spec::Key {
        name: "read.trees",
        ty: spec::Ty::Word(TREES),
        default: "whole",
        doc: "how repack, and so ingest, stores a tree's entry ids: whole keeps every id, so reading looks nothing up; short cuts each id the store can resolve to its first 8 bytes, at about half the tree bytes (E721), and reading the tree then builds the ledger and looks each one up. Whole by default since E723. A store keeps the form its last repack chose; the next repack moves it (`--trees short|whole`)",
        since: "E722",
    },
];

/// The values of `read.sizes` (E719), trusting more from left to right.
pub const SIZES: &[&str] = &["read", "recorded", "kept"];

/// The values of `read.trees` (E722).
pub const TREES: &[&str] = &["short", "whole"];

/// `read.groups.cache`, `read.sizes` and `read.trees` from `read/default`
/// (the shipped default unless the store's config branch keeps one):
/// `Repo::group_cache`, how ls and stats learn lengths, and
/// `Repo::short_trees`.
pub fn read_options(store_dir: &str) -> Result<(usize, String, String), String> {
    let entries = match read(store_dir, "read", None)? {
        Some(r) => Spec::parse(&r.text).map_err(err)?.entries,
        None => Default::default(),
    };
    let cache = match entries.get(READ_KEYS[0].name) {
        Some(spec::Value::Num(n)) if *n >= 0.0 => *n as usize,
        _ => READ_KEYS[0].default.parse().map_err(err)?,
    };
    let sizes = match entries.get(READ_KEYS[1].name) {
        Some(spec::Value::Word(w)) if SIZES.contains(&w.as_str()) => w.clone(),
        _ => READ_KEYS[1].default.to_string(),
    };
    let trees = match entries.get(READ_KEYS[2].name) {
        Some(spec::Value::Word(w)) if TREES.contains(&w.as_str()) => w.clone(),
        _ => READ_KEYS[2].default.to_string(),
    };
    Ok((cache, sizes, trees))
}

const USAGE: &str = "usage: ikam [--store DIR] config ls [--branch B]
       ikam config get KIND NAME[@BRANCH] [--lock]
       ikam config put KIND NAME FILE [--branch B]
       ikam config apply DIR [--prune] [--branch B]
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
        // E678: a store that logs its later refs is opened with the log.
        later_log: false,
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
const SHIPPED: [&str; 4] = ["backup", "serve", "mcp", "read"];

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

/// The locks at the head of `branch`, read without opening the store:
/// through the head kept beside it (E714), else from its files as a loose
/// store keeps them (E713). None if neither has them, or on any error:
/// the caller then opens the store.
fn fast(dir: &str, branch: &str) -> Option<config::Locks> {
    let kept = config::kept_locks(Path::new(dir), branch, KINDS);
    kept.ok().flatten().or_else(|| {
        config::locks(&FsStore::at(dir), branch, KINDS)
            .ok()
            .flatten()
    })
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

/// What a reader read: the text of the object's lock, and its id. Read
/// from the locks a commit keeps (E714), the text leaves out every key at
/// its default; a reader takes those at their defaults, as from a spec
/// that does not set them, and locking it again gives the lock.
#[derive(Debug)]
pub struct Read {
    pub text: String,
    pub id: Id,
}

impl Read {
    fn kept(k: config::Kept) -> Read {
        Read {
            text: k.text.to_string(),
            id: k.id,
        }
    }

    fn whole(text: String) -> Read {
        Read {
            id: Id::of_content(text.as_bytes()),
            text,
        }
    }
}

/// What a reader given no `--spec FILE` reads: `config/<kind>/<NAME>`
/// (`default` on `config` unless `arg`, `--config NAME[@BRANCH]`, names
/// another), locked. None when the branch does not hold the default
/// object (the shipped one, every key at its default) or turned it off;
/// a named object must be there, but a shipped kind's `default` is.
///
/// E712: read from the locks the branch's head keeps ([`config::locks`]),
/// so no graph is read; a head without them is read from the graph,
/// through the shipped layer, as E711 did.
pub fn read(store_dir: &str, kind_name: &str, arg: Option<&str>) -> Result<Option<Read>, String> {
    let k = kind(kind_name)?;
    let (name, branch) = name_at(arg.unwrap_or(DEFAULT));
    let label = config::label(k.name, name).map_err(err)?;
    // The head's locks, read from the store's files as they are, before
    // anything opens the store (E713); else, or on any error, the store
    // opened to read, as before.
    let got = if let Some(l) = fast(store_dir, branch) {
        l.get(&label).map(|t| t.map(Read::kept))
    } else if has_branch(store_dir, branch) {
        on_store!(store_dir, Overlay::new, |r| {
            match config::locks(r.store(), branch, KINDS).map_err(err)? {
                Some(l) => l.get(&label).map(|t| t.map(Read::kept)),
                None => from_graph(&mut r, k, name, branch)?.map(|t| t.map(Read::whole)),
            }
        })
    } else if branch == config::BRANCH {
        None
    } else {
        return Err(format!("no config branch {branch} in this store"));
    };
    match got {
        Some(Some(read)) => Ok(Some(read)),
        None if name == DEFAULT && SHIPPED.contains(&k.name) => Ok(None),
        _ if arg.is_some() => Err(format!(
            "no {label} on {branch}: `ikam config put {} {name} FILE` keeps one",
            k.name
        )),
        _ => Ok(None),
    }
}

/// [`read`] from the branch's graph: the lock's text of the object the
/// branch holds, `Some(None)` when it turned it off, none when it does
/// not hold it.
fn from_graph<S: Store>(
    r: &mut Repo<S>,
    k: &Kind,
    name: &str,
    branch: &str,
) -> Result<Option<Option<String>>, String> {
    let Some(head) = config::head(r, branch).map_err(err)? else {
        return Ok(None);
    };
    let label = config::label(k.name, name).map_err(err)?;
    match config::find(r, &[head], &label).map_err(err)? {
        None => Ok(None),
        Some((_, None)) => Ok(Some(None)),
        Some(_) => {
            let layers = [shipped(r)?, head];
            let lock = config::get(r, &layers, k, name)
                .map_err(err)?
                .and_then(|c| c.lock)
                .ok_or_else(|| format!("{label}: a template is used, not read"))?;
            Ok(Some(Some(lock.text)))
        }
    }
}

/// Every `search` object on the store's `config` branch, by name, with
/// its lock's text: the searches `db serve` serves with no flag. None
/// without the branch.
pub fn searches(store_dir: &str) -> Result<Vec<(String, String)>, String> {
    objects(store_dir, "search")
}

/// Every object of kind `kind_name` on the store's `config` branch, by
/// name, as locked text (E942: the node's workloads; `searches` too).
pub fn objects(store_dir: &str, kind_name: &str) -> Result<Vec<(String, String)>, String> {
    let k = kind(kind_name)?;
    let named = |l: config::Locks| {
        l.of_kind(k.name)
            .into_iter()
            .map(|(n, t)| (n.to_string(), t.text.to_string()))
            .collect()
    };
    if let Some(l) = fast(store_dir, config::BRANCH) {
        return Ok(named(l));
    }
    if !has_branch(store_dir, config::BRANCH) {
        return Ok(Vec::new());
    }
    on_store!(store_dir, Overlay::new, |r| {
        if let Some(l) = config::locks(r.store(), config::BRANCH, KINDS).map_err(err)? {
            return Ok(named(l));
        }
        let Some(head) = config::head(&r, config::BRANCH).map_err(err)? else {
            return Ok(Vec::new());
        };
        let layers = [shipped(&mut r)?, head];
        let mut out = Vec::new();
        for name in config::names(&r, &layers, k.name).map_err(err)?.into_keys() {
            if let Some(c) = config::get(&mut r, &layers, k, &name).map_err(err)?
                && let Some(lock) = c.lock
            {
                out.push((name, lock.text));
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
        on_store!(store_dir, Overlay::new, |r| run(&mut r, &cmd, &mut args)
            .map(|_| ()))
    } else {
        on_store!(store_dir, std::convert::identity, |r| {
            if let Some(moved) = run(&mut r, &cmd, &mut args)? {
                // E714: the head readers read first; they read the store
                // when it is not kept.
                if let Err(e) = config::keep_head(r.store(), Path::new(store_dir), &moved) {
                    eprintln!("warning: {moved}: its head was not kept beside the store: {e}");
                }
            }
            Ok(())
        })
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

/// Run `cmd`; the branch it moved, if any.
fn run<S: Store>(
    r: &mut Repo<S>,
    cmd: &str,
    args: &mut Vec<String>,
) -> Result<Option<String>, String> {
    let branch = take_flag(args, "--branch").unwrap_or_else(|| config::BRANCH.into());
    let into = take_flag(args, "--into");
    let lock_too = {
        let before = args.len();
        args.retain(|a| a != "--lock");
        args.len() != before
    };
    let prune = {
        let before = args.len();
        args.retain(|a| a != "--prune");
        args.len() != before
    };
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match (cmd, a.as_slice()) {
        ("apply", [dir]) => {
            let (objects, kinds) = apply_tree(Path::new(dir))?;
            let l = layers(r, &branch)?;
            let mut root = l[0];
            for (k, name, file) in &objects {
                root = config::import(r, &[root], k, name, file).map_err(err)?;
            }
            let mut pruned = 0;
            if prune {
                for k in &kinds {
                    for name in config::names(r, &[root], k.name).map_err(err)?.into_keys() {
                        if !objects
                            .iter()
                            .any(|(o, n, _)| o.name == k.name && *n == name)
                        {
                            root = config::remove(r, &root, k.name, &name).map_err(err)?;
                            pruned += 1;
                        }
                    }
                }
            }
            let message = format!(
                "apply {} objects from {dir}{}",
                objects.len(),
                if prune {
                    format!(", {pruned} pruned")
                } else {
                    String::new()
                }
            );
            return commit(r, &branch, l[0], root, &message);
        }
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
            return commit(r, &branch, l[0], root, &format!("put {label} from {file}"));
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
            return commit(r, &branch, l[0], root, &format!("{cmd} {label}"));
        }
        ("check", []) => {
            let l = read_layers(r, &branch)?;
            let mut bad = config::verify(r, &l, KINDS).map_err(err)?;
            // E712: the locks readers read are the graph's, checked now.
            if let (Some(head), Some(stored)) = (
                config::head(r, &branch).map_err(err)?,
                config::locks(r.store(), &branch, KINDS).map_err(err)?,
            ) {
                let fresh = config::compile(r, &head, KINDS).map_err(err)?;
                if fresh.and_then(|t| config::Locks::parse(&t, KINDS)) != Some(stored) {
                    bad.push((
                        format!("{branch} locks"),
                        "differ from the graph's objects checked now; the next change rewrites them"
                            .into(),
                    ));
                }
            }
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
            return Ok(Some(new.to_string()));
        }
        ("merge", [from]) => {
            let into = into.unwrap_or(branch);
            match config::merge(r, &into, from, KINDS, &format!("merge {from} into {into}"))
                .map_err(err)?
            {
                Merged::UpToDate => println!("up to date"),
                Merged::FastForward(id) => {
                    println!("fast-forward to {}", id.to_hex());
                    return Ok(Some(into));
                }
                Merged::Commit(id) => {
                    println!("merged as {}", id.to_hex());
                    return Ok(Some(into));
                }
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
    Ok(None)
}

/// What an `apply` folder holds: each object's kind, name and file.
type Applied = Vec<(&'static Kind, String, std::path::PathBuf)>;

/// The objects of an `apply` folder, laid out as the graph is:
/// `DIR/<kind>/<name>.yaml` (or `.yml`) for `config/<kind>/<name>`, in
/// name order, with the kinds that have a folder. Hidden entries are
/// skipped; anything else out of that layout is refused, so that a
/// misplaced file is not quietly left out.
fn apply_tree(dir: &Path) -> Result<(Applied, Vec<&'static Kind>), String> {
    let sorted = |d: &Path| -> Result<Vec<std::path::PathBuf>, String> {
        let mut v: Vec<_> = std::fs::read_dir(d)
            .map_err(|e| format!("{}: {e}", d.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        v.sort();
        Ok(v)
    };
    let (mut objects, mut kinds) = (Vec::new(), Vec::new());
    for sub in sorted(dir)? {
        let label = sub
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !sub.is_dir() {
            return Err(format!(
                "{}: not a kind folder; objects go in <kind>/<name>.yaml",
                sub.display()
            ));
        }
        let k = kind(&label)?;
        kinds.push(k);
        for file in sorted(&sub)? {
            let ext = file.extension().map(|e| e.to_string_lossy().into_owned());
            let (Some("yaml" | "yml"), Some(stem)) = (ext.as_deref(), file.file_stem()) else {
                return Err(format!("{}: not a <name>.yaml object", file.display()));
            };
            objects.push((k, stem.to_string_lossy().into_owned(), file));
        }
    }
    // An empty kind folder is kept: with --prune it removes every object of
    // that kind, as a folder emptied by hand means.
    if kinds.is_empty() {
        return Err(format!("{}: no <kind> folders", dir.display()));
    }
    Ok((objects, kinds))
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
) -> Result<Option<String>, String> {
    if root == before && config::head(r, branch).map_err(err)?.is_some() {
        println!("unchanged");
        return Ok(None);
    }
    let id = config::commit(r, branch, root, KINDS, message).map_err(err)?;
    println!("{branch} {} {message}", id.to_hex());
    Ok(Some(branch.to_string()))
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
    use ikam_kernel::MemStore;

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
    fn apply_puts_a_folder_and_prunes_what_left_it() {
        let (dir, s) = store();
        let src = dir.join("deploy");
        let write = |rel: &str, body: &str| {
            let f = src.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(
                f,
                format!("apiVersion: ikam/v1\nkind: Build\nspec:\n{body}"),
            )
            .unwrap();
        };
        write(
            "workload/db.yaml",
            "  workload.program: [\"sleep\", \"30\"]\n",
        );
        write(
            "workload/web.yml",
            "  workload.program: [\"sleep\", \"30\"]\n  workload.needs: [db]\n",
        );
        write("backup/default.yaml", "  backup.keep: 9\n");
        let src_s = src.display().to_string();
        config_cmd(&s, &args(&format!("apply {src_s}"))).unwrap();
        let names = |k: &str| -> Vec<String> {
            objects(&s, k)
                .unwrap()
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        assert_eq!(names("workload"), ["db", "web"]);
        let b = read(&s, "backup", None).unwrap().unwrap();
        assert_eq!(crate::backupcmd::settings(&b.text).unwrap().opts.keep, 9);
        // What a running node reads at its next reload.
        let ws = crate::node::load(&s).unwrap();
        assert_eq!(ws.len(), 2);
        // A second apply of the same folder changes nothing.
        let head = config::head(&Repo::new(FsStore::open(&s).unwrap()), config::BRANCH).unwrap();
        config_cmd(&s, &args(&format!("apply {src_s}"))).unwrap();
        let again = config::head(&Repo::new(FsStore::open(&s).unwrap()), config::BRANCH).unwrap();
        assert_eq!(head, again);
        // Without --prune an object that left the folder stays; with it, it goes.
        std::fs::remove_file(src.join("workload/web.yml")).unwrap();
        config_cmd(&s, &args(&format!("apply {src_s}"))).unwrap();
        assert_eq!(names("workload"), ["db", "web"]);
        config_cmd(&s, &args(&format!("apply {src_s} --prune"))).unwrap();
        assert_eq!(names("workload"), ["db"]);
        // A kind with no folder is left as it was by --prune.
        std::fs::remove_dir_all(src.join("backup")).unwrap();
        config_cmd(&s, &args(&format!("apply {src_s} --prune"))).unwrap();
        assert!(read(&s, "backup", None).unwrap().is_some());
        // Out of layout: refused, nothing written.
        write("workload/notes.txt", "");
        let e = config_cmd(&s, &args(&format!("apply {src_s}"))).unwrap_err();
        assert!(e.contains("not a <name>.yaml"), "{e}");
        std::fs::remove_file(src.join("workload/notes.txt")).unwrap();
        // An emptied kind folder: --prune removes the last of that kind.
        std::fs::remove_file(src.join("workload/db.yaml")).unwrap();
        config_cmd(&s, &args(&format!("apply {src_s} --prune"))).unwrap();
        assert!(names("workload").is_empty());
        write("nokind/x.yaml", "");
        let e = config_cmd(&s, &args(&format!("apply {src_s}"))).unwrap_err();
        assert!(e.contains("no config kind nokind"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The named object, as `--config NAME[@BRANCH]` reads it.
    fn named(s: &str, kind: &str, arg: &str) -> Result<Read, String> {
        Ok(read(s, kind, Some(arg))?.expect("a named object or an error"))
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
        assert!(read(s, "backup", None).unwrap().is_none());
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
            let got = got.lock.unwrap();
            assert_eq!(got.id, none.id, "{name}");
            // So a reader reads it as no spec: its defaults, from the whole
            // lock or from the locks' text with every key left out (E714).
            let sparse = spec::sparse(&got.text, k.keys).unwrap();
            assert!(sparse.ends_with("spec: {}\n"), "{name}: {sparse}");
            for text in [&got.text, &sparse] {
                match name {
                    "backup" => assert_eq!(
                        format!("{:?}", crate::backupcmd::settings(text).unwrap()),
                        format!("{:?}", crate::backupcmd::Settings::default())
                    ),
                    "serve" => assert_eq!(
                        crate::servespec::settings(text).unwrap(),
                        crate::servespec::Settings::default()
                    ),
                    _ => {
                        let mut m = crate::mcpspec::settings(text, &got.id).unwrap();
                        m.id.clear();
                        assert_eq!(m, crate::mcpspec::McpSpec::default());
                    }
                }
            }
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
        // E712: the head keeps its objects' locks, which readers read; E714:
        // kept beside its ref, read from it.
        let fs = FsStore::open(&s).unwrap();
        let locks = config::locks(&fs, config::BRANCH, KINDS).unwrap();
        assert!(locks.is_some());
        let kept = config::kept_locks(Path::new(&s), config::BRANCH, KINDS).unwrap();
        assert_eq!(kept, locks);
        assert_eq!(fast(&s, config::BRANCH), locks);
        let before = files(&dir);
        let got = read(&s, "backup", None).unwrap().unwrap();
        let set = crate::backupcmd::settings(&got.text).unwrap();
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
        assert!(read(&s, "backup", None).unwrap().is_none());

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
        let from_graph = crate::backupcmd::settings(&lock.text).unwrap();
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
            let src = crate::searchspec::from_config(name, &lock.text).unwrap();
            let mut served = Repo::new(FsStore::open(&s).unwrap());
            let from_graph = crate::searchspec::put(&mut served, &src).unwrap();
            assert_eq!(from_graph.id, from_file.id, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_head_without_locks_is_read_from_its_graph() {
        let (dir, s) = store();
        let file = dir.join("b.yaml");
        let text = "apiVersion: ikam/v1\nkind: Build\nspec:\n  backup.keep: 30\n";
        std::fs::write(&file, text).unwrap();
        config_cmd(&s, &args(&format!("put backup default {}", file.display()))).unwrap();
        let fast = read(&s, "backup", None).unwrap().unwrap();
        // The same graph committed as E711 did: no locks beside it.
        let mut r = Repo::new(FsStore::open(&s).unwrap());
        let g = config::head(&r, config::BRANCH).unwrap().unwrap();
        let tree = ikam_kernel::Object::tree(vec![ikam_kernel::TreeEntry {
            name: config::ENTRY.into(),
            kind: ikam_kernel::Kind::Graph,
            id: g,
        }])
        .unwrap();
        let tree = r.put(&tree).unwrap();
        r.commit(config::BRANCH, tree, "as E711").unwrap();
        assert!(
            config::locks(r.store(), config::BRANCH, KINDS)
                .unwrap()
                .is_none()
        );
        drop(r);
        let slow = read(&s, "backup", None).unwrap().unwrap();
        // The graph gives the whole lock and the locks only its set keys
        // (E714): the same lock, read as the same settings.
        assert_eq!(slow.id, fast.id);
        assert_eq!(
            format!("{:?}", crate::backupcmd::settings(&slow.text).unwrap()),
            format!("{:?}", crate::backupcmd::settings(&fast.text).unwrap())
        );
        assert!(read(&s, "mcp", None).unwrap().is_none());
        assert!(read(&s, "backup", Some("nightly")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pack_store_keeps_its_head_beside_its_ref_too() {
        let (dir, s) = store();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut packed = Repo::new(PackStore::open_with(&s, pack_opts()).unwrap());
        let page = packed.put_content(b"a page").unwrap().id;
        let tree = packed
            .put(
                &ikam_kernel::Object::tree(vec![ikam_kernel::TreeEntry {
                    name: "page".into(),
                    kind: ikam_kernel::Kind::File,
                    id: page,
                }])
                .unwrap(),
            )
            .unwrap();
        packed.commit("main", tree, "a page").unwrap();
        drop(packed);
        assert!(is_pack_store(&s));
        let file = dir.join("b.yaml");
        let text = "apiVersion: ikam/v1\nkind: Build\nspec:\n  backup.keep: 30\n";
        std::fs::write(&file, text).unwrap();
        config_cmd(&s, &args(&format!("put backup default {}", file.display()))).unwrap();
        let kept = config::kept_locks(Path::new(&s), config::BRANCH, KINDS).unwrap();
        assert!(kept.is_some());
        assert_eq!(fast(&s, config::BRANCH), kept);
        let got = read(&s, "backup", None).unwrap().unwrap();
        assert_eq!(crate::backupcmd::settings(&got.text).unwrap().opts.keep, 30);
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
