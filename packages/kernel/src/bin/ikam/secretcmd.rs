//! `ikam secret` (E952, E953): secrets kept as `config/secret/<name>`
//! nodes of the store's config graph whose text is only age ciphertext,
//! sealed to the recipients `config/secrets/default` names, and opened
//! only when a command is started with them.
//!
//! ```text
//! ikam secret keygen FILE            a new identity in FILE (owner only); prints its recipient
//! ikam secret put NAME [--branch B]  the value on stdin, sealed, as config/secret/NAME
//! ikam secret check [--branch B]     each secret opened with the identity; names only
//! ikam secret rekey [--branch B]     every secret sealed again to today's recipients, one commit
//! ikam secret exec [--env VAR=NAME]... [--file VAR=NAME]... [--broker SOCK] -- CMD [ARG]...
//! ikam secret serve --socket PATH    the Vault-style broker (E953)
//! ```
//!
//! How the identity is found, whether output is masked and where reads are
//! audited are config (`config/secrets/default`), not code: the identity
//! comes from an owner-only file, an environment variable, or a command
//! such as macOS's `security find-generic-password -w` (the Keychain).
//! A value never goes into the graph, a commit message, an event or an
//! error; `exec` passes it to the child's environment (`--env`), or
//! (E955, as systemd's credentials and Kubernetes' secret volumes) as a
//! file only its owner may read, named by the variable and removed when
//! the child ends (`--file`), so it is not in the child's environment;
//! and it masks the value in the child's output unless `secrets.mask` is
//! false.
//!
//! `serve` (E953) holds the identity in one process and answers `get NAME`
//! on a Unix socket in an owner-only folder, so a command started with
//! `--broker` never reads the identity itself.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use ikam_kernel::config;
use ikam_kernel::secret::{self, Identity, Masker, Recipient};
use ikam_kernel::spec::{self, Key, Spec, Ty};

use crate::configcmd;
use crate::take_flag;

/// `config/secrets/default`: how this store's secrets are sealed and read.
pub const SECRETS_KEYS: &[Key] = &[
    Key {
        name: "secrets.recipients",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the age recipients (age1..., comma separated) every secret is sealed to; public keys, safe to keep anywhere",
        since: "E952",
    },
    Key {
        name: "secrets.identity.from",
        ty: Ty::Word(&["file", "env", "command"]),
        default: "file",
        doc: "where a reader finds the identity that opens secrets: an owner-only file, an environment variable, or a command's output (such as the macOS Keychain's `security find-generic-password -w`)",
        since: "E956",
    },
    Key {
        name: "secrets.identity.file",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the identity file (from `ikam secret keygen`); refused if group or others may read it",
        since: "E952",
    },
    Key {
        name: "secrets.identity.env",
        ty: Ty::Str,
        default: "IKAM_SECRET_KEY",
        doc: "the environment variable holding the identity, with secrets.identity.from env",
        since: "E956",
    },
    Key {
        name: "secrets.identity.command",
        ty: Ty::Str,
        default: "\"\"",
        doc: "a command (run by /bin/sh) that prints the identity, with secrets.identity.from command",
        since: "E956",
    },
    Key {
        name: "secrets.mask",
        ty: Ty::Bool,
        default: "true",
        doc: "replace each value in the output of a command `ikam secret exec` started with ***",
        since: "E954",
    },
    Key {
        name: "secrets.audit",
        ty: Ty::Str,
        default: "\"\"",
        doc: "a file each read of a secret is appended to as one JSON line (time, how, name, command), never the value; empty for none",
        since: "E953",
    },
];

/// `config/secret/<name>`: one secret.
pub const SECRET_KEYS: &[Key] = &[Key {
    name: "secret.sealed",
    ty: Ty::Str,
    default: "\"\"",
    doc: "the value, bound to the secret's name and sealed to secrets.recipients as an age file, base64 (`ikam secret put`)",
    since: "E952",
}];

const USAGE: &str = "usage: ikam [--store DIR] secret keygen FILE
       ikam secret put NAME [--branch B]       (the value on stdin)
       ikam secret check [--branch B]
       ikam secret rekey [--branch B]
       ikam secret exec [--env VAR=NAME]... [--file VAR=NAME]... [--broker SOCK] -- CMD [ARG]...
       ikam secret serve --socket PATH";

/// `ikam secret ...`; `exec` exits as its command did.
pub fn secret_cmd(store: &str, args: &[String]) -> Result<ExitCode, String> {
    let (branch, args) = branch_flag(args);
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["keygen", file] => keygen(file),
        ["put", name] => put(store, name, &branch),
        ["check"] => check(store, &branch),
        ["rekey"] => rekey(store, &branch),
        ["exec", ..] => exec(store, &args[1..]),
        ["serve", "--socket", path] => serve(store, Path::new(path)),
        _ => Err(USAGE.into()),
    }
}

/// `--branch B` taken from before `--` only: what follows the separator is
/// `exec`'s command, passed on as it was given.
fn branch_flag(args: &[String]) -> (String, Vec<String>) {
    let dash = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut opts = args[..dash].to_vec();
    let branch = take_flag(&mut opts, "--branch").unwrap_or_else(|| config::BRANCH.into());
    opts.extend_from_slice(&args[dash..]);
    (branch, opts)
}

/// `config/secrets/default` read, every key at its default if absent.
struct Settings(std::collections::BTreeMap<String, spec::Value>);

impl Settings {
    fn read(store: &str) -> Result<Settings, String> {
        let entries = match configcmd::read(store, "secrets", None)? {
            Some(r) => Spec::parse(&r.text).map_err(|e| e.to_string())?.entries,
            None => Default::default(),
        };
        Ok(Settings(entries.into_iter().collect()))
    }

    fn get(&self, key: &str) -> String {
        let default = SECRETS_KEYS.iter().find(|k| k.name == key).map_or("", |k| k.default);
        let default = default.trim_matches('"');
        match self.0.get(key) {
            Some(spec::Value::Str(s) | spec::Value::Word(s)) => s.clone(),
            Some(spec::Value::Bool(b)) => b.to_string(),
            _ => default.to_string(),
        }
    }

    fn recipients(&self) -> Result<Vec<Recipient>, String> {
        let r: Vec<Recipient> = self
            .get("secrets.recipients")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
            .map(|(i, s)| {
                Recipient::parse(s).map_err(|e| format!("secrets.recipients entry {}: {e} (age1..., comma separated)", i + 1))
            })
            .collect::<Result<_, _>>()?;
        if r.is_empty() {
            return Err("config/secrets/default sets no secrets.recipients".into());
        }
        Ok(r)
    }

    fn identity(&self) -> Result<Identity, String> {
        let text = match self.get("secrets.identity.from").as_str() {
            "env" => {
                let var = self.get("secrets.identity.env");
                std::env::var(&var).map_err(|_| format!("{var} is not set"))?
            }
            "command" => {
                let cmd = self.get("secrets.identity.command");
                let out = Command::new("/bin/sh").args(["-c", &cmd]).stderr(Stdio::inherit()).output();
                let out = out.map_err(|e| format!("secrets.identity.command: {e}"))?;
                if !out.status.success() {
                    return Err(format!("secrets.identity.command exited {}", out.status));
                }
                String::from_utf8(out.stdout).map_err(|_| "secrets.identity.command: not text")?
            }
            _ => {
                let file = self.get("secrets.identity.file");
                if file.is_empty() {
                    return Err("config/secrets/default sets no secrets.identity.file".into());
                }
                owner_only(Path::new(&file))?;
                std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?
            }
        };
        Identity::parse(&text).map_err(|e| format!("identity: {e}"))
    }

    fn audit(&self, how: &str, name: &str, cmd: &str) {
        let file = self.get("secrets.audit");
        if file.is_empty() {
            return;
        }
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        let line = format!(
            "{{\"t\":{t:.3},\"how\":\"{how}\",\"name\":{},\"cmd\":{}}}\n",
            crate::json::quote(name),
            crate::json::quote(cmd)
        );
        let opened = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&file);
        if let Err(e) = opened.and_then(|mut f| f.write_all(line.as_bytes())) {
            eprintln!("warning: secrets.audit {file}: {e}");
        }
    }
}

/// Refused unless only its owner may read it (as ssh refuses a key).
fn owner_only(path: &Path) -> Result<(), String> {
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{}: group or others may read it (mode {:o}); chmod go-rwx it",
            path.display(),
            mode & 0o777
        ));
    }
    Ok(())
}

fn keygen(file: &str) -> Result<ExitCode, String> {
    let id = Identity::generate().map_err(|e| e.to_string())?;
    let r = id.recipient().encode();
    let text = format!("# ikam secret keygen (an age identity)\n# public key: {r}\n{}\n", id.encode());
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("{file}: {e}"))?;
    println!("{r}");
    Ok(ExitCode::SUCCESS)
}

fn sealed_text(name: &str, value: &[u8], to: &[Recipient]) -> Result<String, String> {
    use base64::Engine;
    let file = secret::seal(&secret::bind(name, value), to).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(file);
    Ok(format!("apiVersion: ikam/v1\nkind: Build\nspec:\n  secret.sealed: \"{b64}\"\n"))
}

fn put(store: &str, name: &str, branch: &str) -> Result<ExitCode, String> {
    config::label("secret", name).map_err(|e| e.to_string())?;
    let mut value = Vec::new();
    std::io::stdin().read_to_end(&mut value).map_err(|e| format!("stdin: {e}"))?;
    if value.last() == Some(&b'\n') {
        value.pop();
    }
    let to = Settings::read(store)?.recipients()?;
    let text = sealed_text(name, &value, &to)?;
    configcmd::put_texts(store, "secret", &[(name.into(), text)], branch, &format!("seal secret/{name}"))?;
    Ok(ExitCode::SUCCESS)
}

/// Every secret on `branch` with its sealed bytes.
fn sealed(store: &str, branch: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    use base64::Engine;
    let mut out = Vec::new();
    for (name, text) in configcmd::objects(store, "secret", branch)? {
        let spec = Spec::parse(&text).map_err(|e| format!("secret/{name}: {e}"))?;
        let Some(spec::Value::Str(b64)) = spec.entries.get("secret.sealed") else {
            return Err(format!("secret/{name}: no secret.sealed"));
        };
        let file = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| format!("secret/{name}: {e}"))?;
        out.push((name, file));
    }
    Ok(out)
}

fn open_one(name: &str, file: &[u8], id: &Identity) -> Result<Vec<u8>, String> {
    let plain = secret::open(file, id).map_err(|e| format!("secret/{name}: {e}"))?;
    secret::unbind(name, &plain).map_err(|e| format!("secret/{name}: {e}"))
}

fn check(store: &str, branch: &str) -> Result<ExitCode, String> {
    let id = Settings::read(store)?.identity()?;
    let mut bad = 0;
    for (name, file) in sealed(store, branch)? {
        match open_one(&name, &file, &id) {
            Ok(_) => println!("secret/{name}\tok"),
            Err(e) => {
                println!("{e}");
                bad += 1;
            }
        }
    }
    Ok(if bad == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn rekey(store: &str, branch: &str) -> Result<ExitCode, String> {
    let s = Settings::read(store)?;
    let (id, to) = (s.identity()?, s.recipients()?);
    let mut texts = Vec::new();
    for (name, file) in sealed(store, branch)? {
        let value = open_one(&name, &file, &id)?;
        texts.push((name.clone(), sealed_text(&name, &value, &to)?));
    }
    let n = texts.len();
    configcmd::put_texts(store, "secret", &texts, branch, &format!("rekey {n} secrets"))?;
    Ok(ExitCode::SUCCESS)
}

fn exec(store: &str, args: &[String]) -> Result<ExitCode, String> {
    let dash = args.iter().position(|a| a == "--").ok_or(USAGE)?;
    let (mut opts, cmd) = (args[..dash].to_vec(), &args[dash + 1..]);
    let program = cmd.first().ok_or(USAGE)?;
    let broker = take_flag(&mut opts, "--broker");
    let mut wanted = Vec::new();
    for (flag, as_file) in [("--env", false), ("--file", true)] {
        while let Some(pair) = take_flag(&mut opts, flag) {
            let (var, name) = pair.split_once('=').ok_or(format!("{flag} VAR=NAME"))?;
            if !var_name(var) {
                return Err(format!("{flag} {var}=...: a variable name is letters, digits and _, not starting with a digit"));
            }
            wanted.push((var.to_string(), name.to_string(), as_file));
        }
    }
    if !opts.is_empty() {
        return Err(USAGE.into());
    }
    let s = Settings::read(store)?;
    let base = Path::new(program).file_name().map_or(program.as_str(), |n| n.to_str().unwrap_or("?"));
    let mut values = Vec::new();
    match &broker {
        Some(sock) => {
            for (var, name, f) in &wanted {
                values.push((var, *f, ask(Path::new(sock), name)?));
                s.audit("broker", name, base);
            }
        }
        None if !wanted.is_empty() => {
            let id = s.identity()?;
            let all = sealed(store, config::BRANCH)?;
            for (var, name, f) in &wanted {
                let file = &all.iter().find(|(n, _)| n == name).ok_or(format!("no secret/{name}"))?.1;
                values.push((var, *f, open_one(name, file, &id)?));
                s.audit("identity", name, base);
            }
        }
        None => {}
    }
    let mask = s.get("secrets.mask") != "false";
    let mut child = Command::new(program);
    child.args(&cmd[1..]);
    let files = Files::new(values.iter().filter(|v| v.1).map(|(var, _, v)| (*var, v)))?;
    for (var, _, v) in values.iter().filter(|v| !v.1) {
        child.env(var, std::ffi::OsStr::from_bytes(v));
    }
    for (var, path) in &files.paths {
        child.env(var, path);
    }
    if mask {
        child.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = child.spawn().map_err(|e| format!("{program}: {e}"))?;
    let secrets: Vec<Vec<u8>> = values.into_iter().map(|(_, _, v)| v).collect();
    let pumps: Vec<_> = [
        child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>),
        child.stderr.take().map(|e| Box::new(e) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(i, r)| r.map(|r| (i, r)))
    .map(|(i, r)| {
        let m = Masker::new(&secrets);
        std::thread::spawn(move || pump(r, m, i == 0))
    })
    .collect();
    let status = child.wait().map_err(|e| format!("{program}: {e}"))?;
    for p in pumps {
        let _ = p.join();
    }
    drop(files);
    Ok(ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8))
}

/// A portable environment variable name; it is also the file's name under
/// `--file`, so it can never leave the private folder (no `/`, no `..`).
fn var_name(v: &str) -> bool {
    let mut c = v.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
}

/// E955: values as files in a fresh owner-only folder, removed on drop.
struct Files {
    dir: Option<std::path::PathBuf>,
    paths: Vec<(String, std::path::PathBuf)>,
}

impl Files {
    fn new<'a>(values: impl Iterator<Item = (&'a String, &'a Vec<u8>)>) -> Result<Files, String> {
        let mut f = Files { dir: None, paths: Vec::new() };
        for (var, v) in values {
            let dir = match &f.dir {
                Some(d) => d.clone(),
                None => {
                    let tag: [u8; 8] = rand_tag()?;
                    let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
                    let d = std::env::temp_dir().join(format!("ikam-secrets-{hex}"));
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&d)
                        .map_err(|e| format!("{}: {e}", d.display()))?;
                    f.dir = Some(d.clone());
                    d
                }
            };
            if !var_name(var) {
                return Err(format!("{var}: not a variable name"));
            }
            let path = dir.join(var);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| file.write_all(v))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            f.paths.push((var.clone(), path));
        }
        Ok(f)
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn rand_tag() -> Result<[u8; 8], String> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

/// Copies a child's stream to ours, masked.
fn pump(mut from: Box<dyn Read + Send>, mut m: Masker, stdout: bool) {
    let mut buf = [0u8; 8192];
    let write = |b: &[u8]| {
        let _ = if stdout { std::io::stdout().write_all(b) } else { std::io::stderr().write_all(b) };
    };
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 {
            break;
        }
        write(&m.push(&buf[..n]));
    }
    write(&m.finish());
}

/// E953: one `get NAME` asked of a broker.
fn ask(sock: &Path, name: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let mut s = UnixStream::connect(sock).map_err(|e| format!("broker {}: {e}", sock.display()))?;
    writeln!(s, "get {name}").map_err(|e| format!("broker: {e}"))?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).map_err(|e| format!("broker: {e}"))?;
    match line.trim_end().split_once(' ') {
        Some(("ok", b64)) => base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("broker: {e}")),
        Some(("err", why)) => Err(format!("broker: {why}")),
        _ => Err("broker: no answer".into()),
    }
}

/// E953: the broker. The socket's folder must be the owner's alone, as
/// ssh-agent's is; that folder is the access rule.
fn serve(store: &str, sock: &Path) -> Result<ExitCode, String> {
    let dir = sock.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    owner_only(dir).map_err(|e| format!("the socket's folder: {e}"))?;
    let s = Settings::read(store)?;
    let id = s.identity()?;
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock).map_err(|e| format!("{}: {e}", sock.display()))?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    eprintln!("serving secrets on {}", sock.display());
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let mut line = String::new();
        if BufReader::new(&conn).read_line(&mut line).is_err() {
            continue;
        }
        let answer = match line.trim_end().split_once(' ') {
            Some(("get", name)) => {
                let got = sealed(store, config::BRANCH).and_then(|all| {
                    let (_, file) = all.iter().find(|(n, _)| n == name).ok_or(format!("no secret/{name}"))?;
                    open_one(name, file, &id)
                });
                s.audit(if got.is_ok() { "serve" } else { "serve-refused" }, name, "");
                match got {
                    Ok(v) => {
                        use base64::Engine;
                        format!("ok {}\n", base64::engine::general_purpose::STANDARD.encode(v))
                    }
                    Err(e) => format!("err {e}\n"),
                }
            }
            _ => "err expected: get NAME\n".into(),
        };
        let _ = conn.write_all(answer.as_bytes());
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ikam-secretcmd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        d
    }

    #[test]
    fn settings_fall_back_to_the_kinds_defaults() {
        let s = Settings(Default::default());
        assert_eq!(s.get("secrets.identity.from"), "file");
        assert_eq!(s.get("secrets.identity.env"), "IKAM_SECRET_KEY");
        assert_eq!(s.get("secrets.identity.command"), "");
        assert_eq!(s.get("secrets.mask"), "true");
        assert!(s.recipients().unwrap_err().contains("no secrets.recipients"));
    }

    #[test]
    fn recipients_are_comma_separated_and_a_bad_one_is_named() {
        let a = Identity::generate().expect("key").recipient().encode();
        let b = Identity::generate().expect("key").recipient().encode();
        let mut m = std::collections::BTreeMap::new();
        m.insert("secrets.recipients".to_string(), spec::Value::Str(format!("{a}, {b}")));
        assert_eq!(Settings(m.clone()).recipients().expect("two").len(), 2);
        m.insert("secrets.recipients".to_string(), spec::Value::Str(format!("{a},age1nope")));
        assert!(Settings(m).recipients().unwrap_err().contains("entry 2"));
    }

    #[test]
    fn files_others_may_read_are_refused() {
        let d = tmp("mode");
        let f = d.join("id.txt");
        std::fs::write(&f, b"x").expect("write");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(owner_only(&f).unwrap_err().contains("chmod go-rwx"));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert!(owner_only(&f).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn values_given_as_files_are_owner_only_and_gone_after() {
        let (var, value) = ("DB_FILE".to_string(), b"e955-canary".to_vec());
        let files = Files::new([(&var, &value)].into_iter()).expect("files");
        let (_, path) = &files.paths[0];
        assert_eq!(std::fs::read(path).expect("read"), value);
        let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(path), 0o600);
        assert_eq!(mode(path.parent().expect("dir")), 0o700);
        let dir = path.parent().expect("dir").to_path_buf();
        drop(files);
        assert!(!dir.exists());
    }

    #[test]
    fn file_names_cannot_leave_the_private_folder() {
        for bad in ["../x", "/tmp/x", "a/b", "..", "", "1A", "A-B"] {
            assert!(!var_name(bad), "{bad}");
            let v = b"x".to_vec();
            assert!(Files::new([(&bad.to_string(), &v)].into_iter()).is_err(), "{bad}");
        }
        assert!(var_name("DB_FILE") && var_name("_x1"));
        let err = exec("/nonexistent", &["--file".into(), "../x=db".into(), "--".into(), "true".into()]).unwrap_err();
        assert!(err.contains("variable name"), "{err}");
    }

    #[test]
    fn options_after_the_separator_belong_to_the_command() {
        let args = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let (b, rest) = branch_flag(&args(&["exec", "--", "prog", "--branch", "kept"]));
        assert_eq!(b, config::BRANCH);
        assert_eq!(rest, args(&["exec", "--", "prog", "--branch", "kept"]));
        let (b, rest) = branch_flag(&args(&["check", "--branch", "dev"]));
        assert_eq!((b.as_str(), rest), ("dev", args(&["check"])));
    }

    #[test]
    fn a_secret_opens_only_under_its_own_name() {
        let id = Identity::generate().expect("key");
        let sealed = secret::seal(&secret::bind("db", b"pw"), &[id.recipient()]).expect("seal");
        assert_eq!(open_one("db", &sealed, &id).expect("open"), b"pw");
        assert!(open_one("other", &sealed, &id).is_err());
    }
}
