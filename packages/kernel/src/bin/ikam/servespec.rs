//! `ikam live --spec FILE` and `ikam db serve --spec FILE` (E570): a
//! server's settings as a build spec (`ikam_kernel::spec`, E510 to E515),
//! kept with the project, versioned and shared like any other file, instead
//! of flags.
//!
//! ```yaml
//! # A copy open to anyone: each user name may fail its password 10 times,
//! # then once more every 6 s.
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: public-copy
//! spec:
//!   auth:
//!     fails:
//!       per: 10
//!       every: minute
//! ```
//!
//! Every key is off by default ([`SERVE_KEYS`]): an empty spec serves what
//! the server served before. An unknown key is refused. A flag given on the
//! command line as well wins over the spec. The spec is checked and locked
//! in memory (nothing is written to the store); its lock id is logged, so a
//! run names the settings it ran with. The same settings can be kept in
//! the store's own config graph instead (`ikam config put serve NAME
//! FILE`, then `--config NAME`; E711).

use std::path::Path;
use std::time::Duration;

use ikam_kernel::spec::{self, Key, Local, Spec, SpecKind, Ty, Value};
use ikam_kernel::{MemStore, Repo};

use crate::take_flag;
use crate::tokens::Rate;

/// The units `auth.fails.every` takes, with the flag's letter for each.
const EVERY: &[&str] = &["second", "minute", "hour"];

/// The keys a `live` or `db serve` spec may set, each with today's
/// behaviour as its default.
pub const SERVE_KEYS: &[Key] = &[
    Key {
        name: "auth.fails.per",
        ty: Ty::Int,
        default: "0",
        doc: "failed sign-ins each user name (or token) may make at once before every request naming it waits, the right password included; 0 counts none (`--auth-fails N/UNIT`)",
        since: "E570",
    },
    Key {
        name: "auth.fails.every",
        ty: Ty::Word(EVERY),
        default: "minute",
        doc: "after the first `per`, one more failed sign-in is allowed each this long divided by `per`",
        since: "E570",
    },
];

/// What a spec and the flags set.
#[derive(Debug, Default, PartialEq)]
pub struct Settings {
    /// E570: failed sign-ins allowed each name; none: not counted.
    pub auth_fails: Option<Rate>,
}

/// The refusal for `--auth-fails` (or `auth.fails`) on a server with no
/// password to count against.
pub const NEEDS_AUTH: &str =
    "--auth-fails counts failed sign-ins, so it needs IKAM_AUTH, which is not set";

/// Read, check and lock a serve spec (nothing is written to any store).
pub fn parse(path: &str, text: &str) -> Result<Settings, String> {
    let e = |m: String| format!("{path}: {m}");
    let parsed = Spec::parse(text).map_err(|x| e(x.to_string()))?;
    if parsed.kind != SpecKind::Build {
        return Err(e(format!(
            "a serve spec is kind: Build, not {}",
            parsed.kind.name()
        )));
    }
    if let Some(k) = parsed
        .entries
        .keys()
        .find(|k| !SERVE_KEYS.iter().any(|s| s.name == k.as_str()))
    {
        return Err(e(format!("unknown key {k}")));
    }
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    let mut scratch = Repo::new(MemStore::default());
    let lock = spec::lock(
        &mut scratch,
        text,
        spec::Origin::Disk(dir.to_path_buf()),
        SERVE_KEYS,
        &mut Local,
    )
    .map_err(|x| e(x.to_string()))?;
    say!("serve spec {path} locked as {}", lock.id.to_hex());
    settings(&lock).map_err(e)
}

/// A server's settings from its lock, read from a file or from the
/// store's config graph (`--config NAME`, E711).
pub fn settings(lock: &spec::Lock) -> Result<Settings, String> {
    let e = |m: String| m;
    let entries = Spec::parse(&lock.text)
        .map_err(|x| e(x.to_string()))?
        .entries;
    let per = match entries.get("auth.fails.per") {
        Some(Value::Num(n)) if *n < 0.0 || *n > u32::MAX as f64 => {
            return Err(e(format!("auth.fails.per: {n} is not 0 to {}", u32::MAX)));
        }
        Some(Value::Num(n)) => *n as u32,
        _ => 0,
    };
    let every = match entries.get("auth.fails.every") {
        Some(Value::Word(w)) => unit(w),
        _ => Duration::from_secs(60),
    };
    Ok(Settings {
        auth_fails: (per > 0).then_some(Rate { per, every }),
    })
}

fn unit(word: &str) -> Duration {
    match word {
        "second" => Duration::from_secs(1),
        "hour" => Duration::from_secs(3600),
        _ => Duration::from_secs(60),
    }
}

/// Take `--spec FILE` (or `--config NAME`, an object of the store's own
/// config graph, E711; `serve/default` with neither) and `--auth-fails
/// N/UNIT` out of `args`; the flag wins over the spec.
pub fn take(args: &mut Vec<String>, store_dir: &str) -> Result<Settings, String> {
    let spec_file = take_flag(args, "--spec");
    let from_graph = crate::configcmd::take(args, spec_file.is_some())?;
    let mut set = match (spec_file, from_graph) {
        (Some(path), _) => {
            let text = std::fs::read_to_string(&path).map_err(|x| format!("{path}: {x}"))?;
            parse(&path, &text)?
        }
        // E711: the store's config, over the shipped default.
        (None, name) => match crate::configcmd::read(store_dir, "serve", name.as_deref())? {
            Some(r) => {
                if r.stored {
                    let name = name.as_deref().unwrap_or(crate::configcmd::DEFAULT);
                    say!("serve config {name} locked as {}", r.lock.id.to_hex());
                }
                settings(&r.lock)?
            }
            None => Settings::default(),
        },
    };
    if let Some(i) = args.iter().position(|a| a == "--auth-fails") {
        let rate = args
            .get(i + 1)
            .ok_or("--auth-fails N/s, N/m or N/h")?
            .clone();
        args.drain(i..i + 2);
        set.auth_fails = Some(Rate::parse(&rate).map_err(|x| format!("--auth-fails: {x}"))?);
    }
    Ok(set)
}

/// The line a server logs at start for `rate`.
pub fn fails_line(rate: Rate) -> String {
    let gap = rate.every.as_secs_f64() / rate.per as f64;
    format!(
        "failed sign-ins: each name may fail {} times, then once every {gap:.1} s; past that it waits (429), the right password included (E570)",
        rate.per
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn a_spec_sets_what_the_flag_sets_and_the_flag_wins() {
        let set = parse(
            "s.yaml",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth:\n    fails:\n      per: 10\n      every: minute\n",
        )
        .unwrap();
        assert_eq!(set.auth_fails, Some(Rate::parse("10/m").unwrap()));
        let hour = parse(
            "s.yaml",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.per: 30\n  auth.fails.every: hour\n",
        )
        .unwrap();
        assert_eq!(hour.auth_fails, Some(Rate::parse("30/h").unwrap()));
        // Unset, empty or per 0: nothing counted, as before.
        for text in [
            "apiVersion: ikam/v1\nkind: Build\nspec: {}\n",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.every: second\n",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.per: 0\n",
        ] {
            assert_eq!(
                parse("s.yaml", text).unwrap(),
                Settings::default(),
                "{text}"
            );
        }
        for bad in [
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fail.per: 3\n",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.per: -1\n",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.per: 2.5\n",
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.every: day\n",
        ] {
            assert!(parse("s.yaml", bad).is_err(), "{bad}");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve.yaml");
        std::fs::write(
            &path,
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  auth.fails.per: 5\n",
        )
        .unwrap();
        let p = path.to_str().unwrap();
        let mut a = args(&format!("--spec {p} 8740"));
        assert_eq!(
            take(&mut a, "/nonexistent").unwrap().auth_fails,
            Rate::parse("5/m").ok()
        );
        assert_eq!(a, args("8740"));
        let mut a = args(&format!("--auth-fails 2/s --spec {p} --public"));
        assert_eq!(
            take(&mut a, "/nonexistent").unwrap().auth_fails,
            Rate::parse("2/s").ok()
        );
        assert_eq!(a, args("--public"));
        let mut a = args("--live");
        assert_eq!(take(&mut a, "/nonexistent").unwrap(), Settings::default());
        for bad in ["--auth-fails", "--auth-fails often", "--auth-fails 0/m"] {
            assert!(take(&mut args(bad), "/nonexistent").is_err(), "{bad}");
        }
        assert!(
            fails_line(Rate::parse("10/m").unwrap()).contains("10 times, then once every 6.0 s")
        );
    }
}
