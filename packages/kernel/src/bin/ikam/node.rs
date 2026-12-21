//! `ikam node` (E942): one supervisor per machine that runs every service
//! and job the machine needs as a workload, each kept as config in the
//! store's own config graph (`config/workload/<name>`), not as one service
//! file per program.
//!
//! ```text
//! ikam [--store DIR] node run [--dir D] [--for SECS]
//! ikam [--store DIR] node check
//! ikam node status [--dir D]
//! ```
//!
//! A workload names a program (`workload.program`, run as is, or under
//! this same binary with `workload.runner: ikam`), how to restart it
//! (`workload.restart`: always, on-failure or never, waiting
//! `workload.backoff.min` seconds and doubling up to `workload.backoff.max`,
//! held after `workload.restarts_per_hour`), what it waits for
//! (`workload.needs`), and, for a job, how often it runs
//! (`workload.every`). The node starts workloads in the order their needs
//! give, keeps one process group each (so a program's own children stop
//! with it), writes each one's output to `<dir>/logs/<name>.log`, its pid to
//! `<dir>/run/<name>.pid` and every start and stop to
//! `<dir>/events.jsonl`, writes the time to `<dir>/alive` once a second
//! (so something outside can tell a hung node), and reads the config again every
//! `node.reload` seconds: a changed workload restarts, a removed one stops,
//! a new one starts. On SIGTERM or SIGINT it stops them in reverse order,
//! each with `workload.stop_grace` seconds before SIGKILL. A node that died
//! without stopping them finds their pid files when it starts again and
//! stops what is still running before it starts anything, so no workload
//! ever runs twice.
//!
//! Hang handling (E943): a workload's liveness probe
//! (`workload.health.*`: an http:// address or a command, how often, how
//! long it may take, how many failures in a row) restarts it when it stops
//! answering (with `workload.health.ready`, E968, what needs the workload
//! starts only after its first probe passes); the node writes a heartbeat
//! (`node.beat`) with its timeout
//! (`node.beat_timeout`) to `<dir>/alive`, and with `node.watchdog` a
//! watchdog process beside it kills a node whose heartbeat is too old, so
//! the service manager starts it again. `ikam node beat-serve --dir D
//! --listen IP:PORT` (E943) answers `GET /alive` on one given address with
//! 200 while that heartbeat is fresh and 503 when it is old or missing, so a
//! node on another machine can watch this one with an `http` check; it
//! tells nothing else.
//!
//! Listing (E968): the node keeps `<dir>/listing.json`: its name
//! (`node.name`, read again at each config reload), each workload's state and starts, and the projects its
//! workloads serve (`workload.serves.projects`) with the address of the
//! host serving them (`workload.serves.url`). With `--listing`, beat-serve
//! also answers `GET /node` with it and whether the heartbeat is fresh, so
//! a shared host's explorer can list every node's projects (`node NAME
//! URL` in its config). Names and states only: nothing from inside a
//! project, no programs, no environment.
//!
//! Not yet (E943-E948): health from the watch checks, state as a net, builds
//! as content, a shared grant, secrets by name.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ikam_kernel::spec::{self, Key, Spec, Ty, Value};

use crate::{take_flag, take_switch};

/// The values of `workload.runner`.
pub const RUNNERS: &[&str] = &["process", "ikam"];
/// The values of `workload.restart`.
pub const POLICIES: &[&str] = &["on-failure", "always", "never"];

/// The keys a `workload` object may set.
pub const WORKLOAD_KEYS: &[Key] = &[
    Key {
        name: "workload.runner",
        ty: Ty::Word(RUNNERS),
        default: "process",
        doc: "process runs workload.program as is; ikam runs this same ikam binary with workload.program as its arguments",
        since: "E942",
    },
    Key {
        name: "workload.program",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "the program and its arguments; a workload with none is off",
        since: "E942",
    },
    Key {
        name: "workload.dir",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the folder the program runs in; empty for the node's own",
        since: "E942",
    },
    Key {
        name: "workload.env",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "NAME=VALUE pairs set for the program",
        since: "E942",
    },
    Key {
        name: "workload.env_file",
        ty: Ty::Str,
        default: "\"\"",
        doc: "a file of NAME=VALUE lines read at each start and set after workload.env, for values such as a password that stay out of the config graph; only its owner may read it",
        since: "E946",
    },
    Key {
        name: "workload.env_clear",
        ty: Ty::Bool,
        default: "false",
        doc: "start the program with only workload.env, not the node's own environment",
        since: "E942",
    },
    Key {
        name: "workload.every",
        ty: Ty::Float,
        default: "0",
        doc: "seconds between runs of a job; 0 for a service, which runs until it stops",
        since: "E942",
    },
    Key {
        name: "workload.timeout",
        ty: Ty::Float,
        default: "0",
        doc: "seconds a run may take before the node stops it; 0 for no limit",
        since: "E942",
    },
    Key {
        name: "workload.restart",
        ty: Ty::Word(POLICIES),
        default: "on-failure",
        doc: "when a service that stopped starts again: on-failure (a non-zero exit or a signal), always, or never. Jobs run on their schedule instead",
        since: "E942",
    },
    Key {
        name: "workload.backoff.min",
        ty: Ty::Float,
        default: "1",
        doc: "seconds before the first restart; each restart soon after the last doubles it",
        since: "E942",
    },
    Key {
        name: "workload.backoff.max",
        ty: Ty::Float,
        default: "60",
        doc: "the longest wait between restarts; a run that lasted this long starts the wait from workload.backoff.min again",
        since: "E942",
    },
    Key {
        name: "workload.restarts_per_hour",
        ty: Ty::Int,
        default: "12",
        doc: "restarts in any hour after which the node holds the workload until its config changes or the node starts again; 0 for no limit",
        since: "E942",
    },
    Key {
        name: "workload.needs",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "workloads that must be up first: a service running, or a job or one-shot that last exited 0",
        since: "E942",
    },
    Key {
        name: "workload.stop_grace",
        ty: Ty::Float,
        default: "10",
        doc: "seconds between SIGTERM and SIGKILL when the node stops the workload",
        since: "E942",
    },
    Key {
        name: "workload.log_max",
        ty: Ty::Int,
        default: "1048576",
        doc: "bytes of output kept in logs/<name>.log before it moves to logs/<name>.log.1",
        since: "E942",
    },
    Key {
        name: "workload.health.every",
        ty: Ty::Float,
        default: "0",
        doc: "seconds between liveness probes of the running workload; 0 for none",
        since: "E943",
    },
    Key {
        name: "workload.health.http",
        ty: Ty::Str,
        default: "\"\"",
        doc: "an http:// address the probe asks; healthy when it answers below workload.health.http_below",
        since: "E943",
    },
    Key {
        name: "workload.health.http_below",
        ty: Ty::Int,
        default: "500",
        doc: "the probe's address is healthy when its status code is below this",
        since: "E943",
    },
    Key {
        name: "workload.health.command",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "a program and arguments the probe runs; healthy when it exits 0 in time",
        since: "E943",
    },
    Key {
        name: "workload.health.timeout",
        ty: Ty::Float,
        default: "5",
        doc: "seconds a probe may take; a slower one counts as a failure",
        since: "E943",
    },
    Key {
        name: "workload.health.failures",
        ty: Ty::Int,
        default: "3",
        doc: "failed probes in a row that restart the workload (as a failed exit, so workload.restart and its limits apply)",
        since: "E943",
    },
    Key {
        name: "workload.health.grace",
        ty: Ty::Float,
        default: "30",
        doc: "seconds after a start before probes begin",
        since: "E943",
    },
    Key {
        name: "workload.health.ready",
        ty: Ty::Bool,
        default: "false",
        doc: "count the workload as up for what needs it only once a probe has passed since it started; probes then begin at once, and failures before the first pass count only after workload.health.grace",
        since: "E968",
    },
    Key {
        name: "workload.serves.projects",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "projects this workload serves, named in the node's listing (<dir>/listing.json, and GET /node from beat-serve --listing)",
        since: "E968",
    },
    Key {
        name: "workload.serves.url",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the http(s):// address of the host serving workload.serves.projects, as other nodes should reach it",
        since: "E968",
    },
];

/// The keys a `node` object may set (`node/default`).
pub const NODE_KEYS: &[Key] = &[
    Key {
        name: "node.dir",
        ty: Ty::Str,
        default: "\"\"",
        doc: "where the node keeps logs, pid files and events; empty for <store>/node (`--dir`)",
        since: "E942",
    },
    Key {
        name: "node.tick",
        ty: Ty::Float,
        default: "0.2",
        doc: "seconds between the node's looks at its workloads",
        since: "E942",
    },
    Key {
        name: "node.reload",
        ty: Ty::Float,
        default: "5",
        doc: "seconds between reads of the workloads' config",
        since: "E942",
    },
    Key {
        name: "node.beat",
        ty: Ty::Float,
        default: "1",
        doc: "seconds between the node's writes of <dir>/alive, its heartbeat; 0 for none",
        since: "E943",
    },
    Key {
        name: "node.beat_timeout",
        ty: Ty::Float,
        default: "60",
        doc: "seconds after which a check outside the node should call it hung; written into <dir>/alive beside the time",
        since: "E943",
    },
    Key {
        name: "node.name",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the name the node gives itself in its listing (<dir>/listing.json)",
        since: "E968",
    },
    Key {
        name: "node.watchdog",
        ty: Ty::Bool,
        default: "false",
        doc: "start a watchdog process beside the node that kills the node when its heartbeat is older than node.beat_timeout, so the service manager starts it again",
        since: "E943",
    },
];

#[derive(Clone, Debug, PartialEq)]
pub enum Policy {
    OnFailure,
    Always,
    Never,
}

/// One workload, from its config object.
#[derive(Clone, Debug, PartialEq)]
pub struct Workload {
    pub name: String,
    pub ikam: bool,
    pub program: Vec<String>,
    pub dir: String,
    pub env: Vec<(String, String)>,
    pub env_file: String,
    pub env_clear: bool,
    pub every: f64,
    pub timeout: f64,
    pub restart: Policy,
    pub backoff_min: f64,
    pub backoff_max: f64,
    pub per_hour: usize,
    pub needs: Vec<String>,
    pub grace: f64,
    pub log_max: u64,
    pub health: Health,
    /// E968: the projects it serves (`workload.serves.projects`) and the
    /// address they are reached at (`workload.serves.url`).
    pub serves: Vec<String>,
    pub serves_url: String,
}

/// A workload's liveness probe (`workload.health.*`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Health {
    pub every: f64,
    pub http: String,
    pub http_below: u16,
    pub command: Vec<String>,
    pub timeout: f64,
    pub failures: usize,
    pub grace: f64,
    /// E968: up for its dependents only after a probe passed
    /// (`workload.health.ready`).
    pub ready: bool,
}

impl Health {
    fn on(&self) -> bool {
        self.every > 0.0 && (!self.http.is_empty() || !self.command.is_empty())
    }
}

/// Every key at its default, overlaid by `text`'s entries.
fn entries(keys: &[Key], text: &str) -> Result<BTreeMap<String, Value>, String> {
    let mut all = Spec::parse(&spec::defaults(keys))
        .map_err(|e| e.to_string())?
        .entries;
    for (k, v) in Spec::parse(text).map_err(|e| e.to_string())?.entries {
        if !matches!(v, Value::Unset) {
            all.insert(k, v);
        }
    }
    Ok(all)
}

fn num(e: &BTreeMap<String, Value>, k: &str) -> Result<f64, String> {
    match e.get(k) {
        Some(Value::Num(n)) if *n >= 0.0 && n.is_finite() => Ok(*n),
        Some(v) => Err(format!("{k}: {v} is not a number of 0 or more")),
        None => Err(format!("{k} is missing")),
    }
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) | Value::Word(s) => Some(s.clone()),
        Value::Num(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn strings(e: &BTreeMap<String, Value>, k: &str) -> Result<Vec<String>, String> {
    match e.get(k) {
        Some(Value::List(l)) => l
            .iter()
            .map(|v| text(v).ok_or_else(|| format!("{k}: {v} is not text")))
            .collect(),
        Some(Value::Unset) | None => Ok(Vec::new()),
        Some(v) => Err(format!("{k}: {v} is not a list")),
    }
}

impl Workload {
    /// The workload `name` from its object's text (a lock or a spec), or
    /// `None` when it names no program (an object turned off).
    pub fn parse(name: &str, spec_text: &str) -> Result<Option<Workload>, String> {
        let e = entries(WORKLOAD_KEYS, spec_text).map_err(|m| format!("workload {name}: {m}"))?;
        let at = |m: String| format!("workload {name}: {m}");
        let program = strings(&e, "workload.program").map_err(at)?;
        if program.is_empty() {
            return Ok(None);
        }
        let word = |k: &str, of: &[&str]| -> Result<String, String> {
            match e.get(k).and_then(text) {
                Some(w) if of.contains(&w.as_str()) => Ok(w),
                Some(w) => Err(at(format!("{k}: {w} is not one of {}", of.join(", ")))),
                None => Err(at(format!("{k} is missing"))),
            }
        };
        let mut env = Vec::new();
        for pair in strings(&e, "workload.env").map_err(at)? {
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| at(format!("workload.env: {pair:?} is not NAME=VALUE")))?;
            env.push((k.to_string(), v.to_string()));
        }
        let n = |k: &str| num(&e, k).map_err(at);
        let w = Workload {
            name: name.to_string(),
            ikam: word("workload.runner", RUNNERS)? == "ikam",
            program,
            dir: match e.get("workload.dir") {
                Some(v) => text(v).unwrap_or_default(),
                None => String::new(),
            },
            env,
            env_file: match e.get("workload.env_file") {
                Some(v) => text(v).unwrap_or_default(),
                None => String::new(),
            },
            env_clear: matches!(e.get("workload.env_clear"), Some(Value::Bool(true))),
            every: n("workload.every")?,
            timeout: n("workload.timeout")?,
            restart: match word("workload.restart", POLICIES)?.as_str() {
                "always" => Policy::Always,
                "never" => Policy::Never,
                _ => Policy::OnFailure,
            },
            backoff_min: n("workload.backoff.min")?,
            backoff_max: n("workload.backoff.max")?,
            per_hour: n("workload.restarts_per_hour")? as usize,
            needs: strings(&e, "workload.needs").map_err(at)?,
            grace: n("workload.stop_grace")?,
            log_max: n("workload.log_max")? as u64,
            health: Health {
                every: n("workload.health.every")?,
                http: e
                    .get("workload.health.http")
                    .and_then(text)
                    .unwrap_or_default(),
                http_below: n("workload.health.http_below")?.min(1000.0) as u16,
                command: strings(&e, "workload.health.command").map_err(at)?,
                timeout: n("workload.health.timeout")?,
                failures: (n("workload.health.failures")? as usize).max(1),
                grace: n("workload.health.grace")?,
                ready: matches!(e.get("workload.health.ready"), Some(Value::Bool(true))),
            },
            serves: strings(&e, "workload.serves.projects").map_err(at)?,
            serves_url: e
                .get("workload.serves.url")
                .and_then(text)
                .unwrap_or_default(),
        };
        if !w.serves.is_empty() {
            let lower = w.serves_url.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                return Err(at(
                    "workload.serves.projects is set but workload.serves.url is not an http(s):// address".into(),
                ));
            }
        }
        if w.health.ready && !w.health.on() {
            return Err(at(
                "workload.health.ready is set but no probe is (workload.health.every and an address or command)".into(),
            ));
        }
        if w.health.every > 0.0 && !w.health.on() {
            return Err(at(
                "workload.health.every is set but neither workload.health.http nor workload.health.command is".into(),
            ));
        }
        if w.backoff_max < w.backoff_min {
            return Err(at(
                "workload.backoff.max is less than workload.backoff.min".into()
            ));
        }
        if w.needs.contains(&w.name) {
            return Err(at("it needs itself".into()));
        }
        Ok(Some(w))
    }
}

/// `workloads` in an order that starts each after what it needs, or why
/// there is none (a need no workload meets, or a cycle).
pub fn order(workloads: Vec<Workload>) -> Result<Vec<Workload>, String> {
    let mut by: BTreeMap<String, Workload> = BTreeMap::new();
    for w in workloads {
        by.insert(w.name.clone(), w);
    }
    for w in by.values() {
        for n in &w.needs {
            if !by.contains_key(n) {
                return Err(format!(
                    "workload {} needs {n}, which is not a workload",
                    w.name
                ));
            }
        }
    }
    let mut out: Vec<Workload> = Vec::new();
    while !by.is_empty() {
        let ready: Vec<String> = by
            .values()
            .filter(|w| w.needs.iter().all(|n| out.iter().any(|o| &o.name == n)))
            .map(|w| w.name.clone())
            .collect();
        if ready.is_empty() {
            let left: Vec<&str> = by.keys().map(String::as_str).collect();
            return Err(format!(
                "workloads need each other in a cycle: {}",
                left.join(", ")
            ));
        }
        for name in ready {
            if let Some(w) = by.remove(&name) {
                out.push(w);
            }
        }
    }
    Ok(out)
}

/// The workloads kept in the store's config, in start order, with those
/// turned off left out.
pub fn load(store_dir: &str) -> Result<Vec<Workload>, String> {
    let mut out = Vec::new();
    for (name, text) in crate::configcmd::objects(store_dir, "workload")? {
        if let Some(w) = Workload::parse(&name, &text)? {
            out.push(w);
        }
    }
    order(out)
}

// ---- processes --------------------------------------------------------

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod sys {
    /// Sends `sig` to the process group `pid` leads; false when there is
    /// no such group.
    pub fn signal_group(pid: u32, sig: i32) -> bool {
        // SAFETY: killpg takes a plain process group id and signal number
        // and touches no memory of ours.
        unsafe { libc::killpg(pid as libc::pid_t, sig) == 0 }
    }
    /// Whether a process `pid` exists (ours or not).
    pub fn alive(pid: u32) -> bool {
        // SAFETY: kill with signal 0 only checks that `pid` exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    /// Sends `sig` to the one process `pid`.
    pub fn signal(pid: u32, sig: i32) -> bool {
        // SAFETY: kill takes a plain process id and signal number and
        // touches no memory of ours.
        unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
    }
    pub const TERM: i32 = libc::SIGTERM;
    pub const KILL: i32 = libc::SIGKILL;
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
mod sys {
    pub fn signal_group(_pid: u32, _sig: i32) -> bool {
        false
    }
    pub fn alive(_pid: u32) -> bool {
        false
    }
    pub fn signal(_pid: u32, _sig: i32) -> bool {
        false
    }
    pub const TERM: i32 = 15;
    pub const KILL: i32 = 9;
}

/// The command line of process `pid`, as `ps` shows it.
fn command_of(pid: u32) -> Option<String> {
    ps(pid, "command=")
}

/// When process `pid` started, as `ps` shows it: with the pid, what tells
/// the process a pid file names from one the system gave the pid to since.
fn started_at(pid: u32) -> Option<String> {
    ps(pid, "lstart=")
}

fn ps(pid: u32, field: &str) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", field, "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// A log that moves to `<path>.1` past `max` bytes.
struct Log {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
    max: u64,
}

impl Log {
    fn open(path: PathBuf, max: u64) -> Log {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Log {
            path,
            file,
            size,
            max,
        }
    }
    fn write(&mut self, line: &[u8]) {
        if self.max > 0 && self.size + line.len() as u64 > self.max && self.size > 0 {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&self.path, old);
            *self = Log::open(self.path.clone(), self.max);
        }
        if let Some(f) = &mut self.file
            && f.write_all(line).is_ok()
        {
            self.size += line.len() as u64;
        }
    }
}

/// The NAME=VALUE pairs of `path` (blank lines and `#` lines skipped), or
/// why not; refused when anyone but its owner may read it. Errors never
/// carry a value, so they can go to the event log.
fn env_file(path: &str) -> Result<Vec<(String, String)>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("workload.env_file {path}: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "workload.env_file {path}: mode {:o} lets others read it; chmod 600 it",
                mode & 0o777
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("workload.env_file {path}: {e}"))?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => out.push((k.trim().to_string(), v.to_string())),
            _ => {
                return Err(format!(
                    "workload.env_file {path}: line {} is not NAME=VALUE",
                    i + 1
                ));
            }
        }
    }
    Ok(out)
}

fn pipe_to(log: &Arc<Mutex<Log>>, from: impl std::io::Read + Send + 'static) {
    let log = Arc::clone(log);
    std::thread::spawn(move || {
        let mut r = BufReader::new(from);
        let mut line = Vec::new();
        while r
            .read_until(b'\n', &mut line)
            .map(|n| n > 0)
            .unwrap_or(false)
        {
            if let Ok(mut l) = log.lock() {
                l.write(&line);
            }
            line.clear();
        }
    });
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// What a workload is doing.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Not started yet: waiting for its needs, or for its first run.
    Waiting,
    Running,
    /// Stopped; starts again after its wait.
    Backoff,
    /// A job between runs.
    Idle,
    /// Stopped and not starting again (its policy, or it exited 0 under
    /// on-failure).
    Done,
    /// Restarted too often; waits for its config to change.
    Held,
}

impl State {
    fn name(&self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Running => "running",
            State::Backoff => "backoff",
            State::Idle => "idle",
            State::Done => "done",
            State::Held => "held",
        }
    }
}

struct Slot {
    w: Workload,
    child: Option<Child>,
    pid: u32,
    state: State,
    started: Instant,
    next: Instant,
    wait: f64,
    restarts: VecDeque<Instant>,
    starts: u64,
    last_ok: Option<bool>,
    last_exit: String,
    /// A probe under way, its answer to come.
    probe: Option<std::sync::mpsc::Receiver<bool>>,
    next_probe: Instant,
    fails: usize,
    /// E968: a probe has passed since the last start.
    ready: bool,
}

impl Slot {
    fn new(w: Workload, now: Instant) -> Slot {
        Slot {
            w,
            child: None,
            pid: 0,
            state: State::Waiting,
            started: now,
            next: now,
            wait: 0.0,
            restarts: VecDeque::new(),
            starts: 0,
            last_ok: None,
            last_exit: String::new(),
            probe: None,
            next_probe: now,
            fails: 0,
            ready: false,
        }
    }
    fn up(&self) -> bool {
        let running = self.state == State::Running
            && self.w.every == 0.0
            && (!self.w.health.ready || self.ready);
        running || self.last_ok == Some(true)
    }
}

/// How a node runs.
pub struct Opts {
    pub dir: PathBuf,
    pub tick: Duration,
    pub reload: Duration,
    /// Between heartbeats (`node.beat`); zero for none.
    pub beat: Duration,
    /// Written beside each heartbeat for the outside check (`node.beat_timeout`).
    pub beat_timeout: f64,
    /// Start a watchdog beside the node (`node.watchdog`).
    pub watchdog: bool,
    /// The name in the node's listing (`node.name`).
    pub name: String,
    /// E968: reads `node.name` again at each config reload, so a new name
    /// needs no restart; none keeps `name`.
    pub reload_name: Option<Box<dyn Fn() -> Option<String>>>,
    /// Stop after this long (`--for`); none to run until a signal.
    pub run_for: Option<Duration>,
    /// At the end, leave the workloads running and their pid files in
    /// place, as a node that died would (for tests).
    pub abandon: bool,
}

/// What a run of the node did, per workload.
#[derive(Debug, Default)]
pub struct Summary {
    pub starts: BTreeMap<String, u64>,
    pub states: BTreeMap<String, String>,
    pub pids: BTreeMap<String, u32>,
    /// Processes left over by an earlier node, stopped before starting.
    pub reaped: Vec<String>,
}

struct Node {
    dir: PathBuf,
    events: Option<std::fs::File>,
    /// The heartbeat's timeout, when the node beats: a stop that waits
    /// out a long grace keeps beating, so a watchdog never takes a slow
    /// stop for a hung node.
    beat_timeout: Option<f64>,
    /// E968: the name in `<dir>/listing.json`.
    name: String,
}

impl Node {
    fn event(&mut self, workload: &str, what: &str, detail: &str) {
        let mut line = format!(
            "{{\"t\":{},\"workload\":{},\"event\":{}",
            now_ms(),
            crate::json::quote(workload),
            crate::json::quote(what)
        );
        if !detail.is_empty() {
            let _ = write!(line, ",\"detail\":{}", crate::json::quote(detail));
        }
        line.push_str("}\n");
        if let Some(f) = &mut self.events {
            let _ = f.write_all(line.as_bytes());
        }
    }
    fn pid_file(&self, name: &str) -> PathBuf {
        self.dir.join("run").join(format!("{name}.pid"))
    }
    /// Writes `<dir>/alive` as `<unix seconds> <timeout seconds>` while the
    /// loop turns, so a check outside the node, needing nothing but a shell,
    /// can tell a hung node from a running one (a crashed one the service
    /// manager restarts; a hung one it does not), with the timeout from config.
    fn beat(&self, timeout: f64) {
        let tmp = self.dir.join("alive.tmp");
        if std::fs::write(
            &tmp,
            format!("{} {}\n", now_ms() / 1000, timeout.ceil() as u64),
        )
        .is_ok()
        {
            let _ = std::fs::rename(tmp, self.dir.join("alive"));
        }
    }

    fn start(&mut self, s: &mut Slot, exe: &Path) {
        let (program, args): (String, &[String]) = if s.w.ikam {
            (exe.display().to_string(), &s.w.program[..])
        } else {
            (s.w.program[0].clone(), &s.w.program[1..])
        };
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !s.w.dir.is_empty() {
            cmd.current_dir(&s.w.dir);
        }
        if s.w.env_clear {
            cmd.env_clear();
        }
        cmd.envs(s.w.env.iter().map(|(k, v)| (k, v)));
        let now = Instant::now();
        if !s.w.env_file.is_empty() {
            match env_file(&s.w.env_file) {
                Ok(pairs) => {
                    cmd.envs(pairs);
                }
                Err(e) => {
                    s.started = now;
                    s.last_ok = Some(false);
                    s.last_exit = format!("could not start {program}: {e}");
                    let msg = s.last_exit.clone();
                    self.event(&s.w.name, "fail", &msg);
                    self.after_exit(s, false, now);
                    return;
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        s.started = now;
        match cmd.spawn() {
            Ok(mut child) => {
                let log = Arc::new(Mutex::new(Log::open(
                    self.dir.join("logs").join(format!("{}.log", s.w.name)),
                    s.w.log_max,
                )));
                if let Some(o) = child.stdout.take() {
                    pipe_to(&log, o);
                }
                if let Some(e) = child.stderr.take() {
                    pipe_to(&log, e);
                }
                s.pid = child.id();
                let since = started_at(s.pid).unwrap_or_default();
                let _ = std::fs::write(
                    self.pid_file(&s.w.name),
                    format!("{}\n{since}\n{}\n", s.pid, base(&program)),
                );
                s.child = Some(child);
                s.state = State::Running;
                s.starts += 1;
                let pid = s.pid.to_string();
                self.event(&s.w.name, "start", &format!("pid {pid}"));
            }
            Err(e) => {
                s.last_ok = Some(false);
                s.last_exit = format!("could not start {program}: {e}");
                let msg = s.last_exit.clone();
                self.event(&s.w.name, "fail", &msg);
                self.after_exit(s, false, now);
            }
        }
    }

    /// Stops `s`'s process group: SIGTERM, then SIGKILL after its grace.
    fn stop(&mut self, s: &mut Slot, why: &str) {
        let Some(mut child) = s.child.take() else {
            return;
        };
        sys::signal_group(s.pid, sys::TERM);
        let until = Instant::now() + Duration::from_secs_f64(s.w.grace);
        let mut status = None;
        let mut last_beat = Instant::now();
        while Instant::now() < until {
            if let Ok(Some(st)) = child.try_wait() {
                status = Some(st);
                break;
            }
            if let Some(t) = self.beat_timeout
                && last_beat.elapsed() >= Duration::from_secs(1)
            {
                last_beat = Instant::now();
                self.beat(t);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let killed = status.is_none();
        if killed {
            sys::signal_group(s.pid, sys::KILL);
            status = child.wait().ok();
        }
        // The leader is gone; stop anything it left in its group.
        sys::signal_group(s.pid, sys::KILL);
        let _ = std::fs::remove_file(self.pid_file(&s.w.name));
        s.last_exit = match status {
            Some(st) => st.to_string(),
            None => "unknown".into(),
        };
        let detail = format!(
            "{why}; {}{}",
            s.last_exit,
            if killed { " after SIGKILL" } else { "" }
        );
        self.event(&s.w.name, "stop", &detail);
    }

    fn after_exit(&mut self, s: &mut Slot, ok: bool, now: Instant) {
        s.last_ok = Some(ok);
        if s.w.every > 0.0 {
            let next = s.started + Duration::from_secs_f64(s.w.every);
            s.next = next.max(now);
            s.state = State::Idle;
            return;
        }
        let again = match s.w.restart {
            Policy::Always => true,
            Policy::Never => false,
            Policy::OnFailure => !ok,
        };
        if !again {
            s.state = State::Done;
            return;
        }
        while s
            .restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(3600))
        {
            s.restarts.pop_front();
        }
        if s.w.per_hour > 0 && s.restarts.len() >= s.w.per_hour {
            s.state = State::Held;
            let detail = format!("{} restarts in the last hour", s.restarts.len());
            self.event(&s.w.name, "held", &detail);
            return;
        }
        let ran = now.duration_since(s.started).as_secs_f64();
        s.wait = if s.wait == 0.0 || ran >= s.w.backoff_max {
            s.w.backoff_min
        } else {
            (s.wait * 2.0).min(s.w.backoff_max)
        };
        s.restarts.push_back(now);
        s.next = now + Duration::from_secs_f64(s.wait);
        s.state = State::Backoff;
    }

    /// Runs `s`'s liveness probe: takes a finished probe's answer, starts
    /// the next when due, and restarts the workload after
    /// `workload.health.failures` failures in a row. True when it restarted.
    /// A probe runs on its own thread, so a slow one never holds the node.
    fn health(&mut self, s: &mut Slot, now: Instant) -> bool {
        if let Some(rx) = &s.probe {
            let ok = match rx.try_recv() {
                Ok(ok) => ok,
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
            };
            s.probe = None;
            if ok {
                s.fails = 0;
                if s.w.health.ready && !s.ready {
                    s.ready = true;
                    self.event(&s.w.name, "ready", "");
                    return true;
                }
                return false;
            }
            // Not ready yet and still in its grace: starting up, not failing.
            if s.w.health.ready
                && !s.ready
                && now.duration_since(s.started).as_secs_f64() < s.w.health.grace
            {
                return false;
            }
            s.fails += 1;
            let detail = format!("{} of {}", s.fails, s.w.health.failures);
            self.event(&s.w.name, "probe-failed", &detail);
            if s.fails >= s.w.health.failures {
                s.fails = 0;
                self.stop(s, "unhealthy");
                self.after_exit(s, false, Instant::now());
                return true;
            }
            return false;
        }
        if now >= s.next_probe {
            s.next_probe = now + Duration::from_secs_f64(s.w.health.every);
            s.probe = Some(probe(&s.w.health));
        }
        false
    }

    /// Stops what an earlier node left running, from its pid files.
    fn reap(&mut self, grace: Duration) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir(self.dir.join("run")) else {
            return out;
        };
        for e in dir.flatten() {
            let path = e.path();
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".pid"))
                .map(str::to_string)
            else {
                continue;
            };
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let mut lines = body.lines();
            let pid: u32 = lines
                .next()
                .and_then(|p| p.trim().parse().ok())
                .unwrap_or(0);
            let since = lines.next().unwrap_or("").trim().to_string();
            let prog = lines.next().unwrap_or("").trim().to_string();
            // Only the process the file names, started when it says (or,
            // where ps gave no start, still running the same program): a
            // pid the system gave to something else since is left alone.
            let ours = pid > 0
                && sys::alive(pid)
                && if since.is_empty() {
                    !prog.is_empty() && command_of(pid).is_some_and(|c| c.contains(&prog))
                } else {
                    started_at(pid).is_some_and(|t| t == since)
                };
            if ours {
                sys::signal_group(pid, sys::TERM);
                let until = Instant::now() + grace;
                while sys::alive(pid) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                sys::signal_group(pid, sys::KILL);
                let detail = format!("pid {pid} left by an earlier node");
                self.event(&name, "reap", &detail);
                out.push(name);
            }
            let _ = std::fs::remove_file(&path);
        }
        out
    }

    fn write_status(&self, slots: &[Slot]) {
        let mut out = String::from("workload\tstate\tpid\tstarts\tlast exit\n");
        for s in slots {
            let pid = if s.child.is_some() {
                s.pid.to_string()
            } else {
                "-".into()
            };
            let _ = writeln!(
                out,
                "{}\t{}\t{pid}\t{}\t{}",
                s.w.name,
                s.state.name(),
                s.starts,
                if s.last_exit.is_empty() {
                    "-"
                } else {
                    &s.last_exit
                }
            );
        }
        let tmp = self.dir.join("status.tsv.tmp");
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(tmp, self.dir.join("status.tsv"));
        }
        let tmp = self.dir.join("listing.json.tmp");
        if std::fs::write(&tmp, listing(&self.name, slots)).is_ok() {
            let _ = std::fs::rename(tmp, self.dir.join("listing.json"));
        }
    }
}

/// E968: the node's read-only listing: its name, each workload's state and
/// starts, and the projects its workloads serve with the address each is
/// reached at and whether that workload is up. Names and states only:
/// nothing from inside a project, no programs, no environment.
fn listing(name: &str, slots: &[Slot]) -> String {
    use crate::json::quote;
    let work: Vec<String> = slots
        .iter()
        .map(|s| {
            format!(
                "{{\"name\":{},\"state\":{},\"starts\":{}}}",
                quote(&s.w.name),
                quote(s.state.name()),
                s.starts
            )
        })
        .collect();
    let mut projects = Vec::new();
    for s in slots {
        for p in &s.w.serves {
            projects.push(format!(
                "{{\"name\":{},\"url\":{},\"workload\":{},\"up\":{}}}",
                quote(p),
                quote(&s.w.serves_url),
                quote(&s.w.name),
                s.up()
            ));
        }
    }
    format!(
        "{{\"name\":{},\"workloads\":[{}],\"projects\":[{}]}}\n",
        quote(name),
        work.join(","),
        projects.join(",")
    )
}

/// Runs the node over the workloads `load` gives, read again every
/// `o.reload`, until a stop signal or `o.run_for`.
pub fn supervise(
    load: &mut dyn FnMut() -> Result<Vec<Workload>, String>,
    o: &Opts,
) -> Result<Summary, String> {
    for sub in ["run", "logs", "restart"] {
        std::fs::create_dir_all(o.dir.join(sub))
            .map_err(|e| format!("{}: {e}", o.dir.join(sub).display()))?;
    }
    let lock = o.dir.join("node.pid");
    if let Ok(body) = std::fs::read_to_string(&lock)
        && let Ok(pid) = body.trim().parse::<u32>()
        && pid != std::process::id()
        && sys::alive(pid)
        && command_of(pid).is_some_and(|c| c.contains("ikam"))
    {
        return Err(format!(
            "a node already runs over {} (pid {pid})",
            o.dir.display()
        ));
    }
    std::fs::write(&lock, format!("{}\n", std::process::id()))
        .map_err(|e| format!("{}: {e}", lock.display()))?;
    let events = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(o.dir.join("events.jsonl"))
        .ok();
    let mut node = Node {
        dir: o.dir.clone(),
        events,
        beat_timeout: (!o.beat.is_zero()).then_some(o.beat_timeout),
        name: o.name.clone(),
    };
    let exe = std::env::current_exe().map_err(|e| format!("this binary: {e}"))?;
    let mut summary = Summary::default();
    let first = load()?;
    // Leftovers get the longest grace any workload asks for (10 s with none).
    let grace = first
        .iter()
        .map(|w| w.grace)
        .reduce(f64::max)
        .unwrap_or(10.0);
    summary.reaped = node.reap(Duration::from_secs_f64(grace));
    let start = Instant::now();
    let mut slots: Vec<Slot> = first.into_iter().map(|w| Slot::new(w, start)).collect();
    node.event("", "node-start", &format!("{} workloads", slots.len()));
    let mut last_load = Instant::now();
    let beating = !o.beat.is_zero();
    if beating {
        node.beat(o.beat_timeout);
    }
    let mut dog = if o.watchdog && beating {
        start_watchdog(&mut node, &exe, &o.dir, o.beat)
    } else {
        None
    };
    let mut last_beat = Instant::now();
    loop {
        let now = Instant::now();
        if beating && now.duration_since(last_beat) >= o.beat {
            last_beat = now;
            node.beat(o.beat_timeout);
        }
        let over = o.run_for.is_some_and(|d| now.duration_since(start) >= d);
        if crate::auth::stopping() || over {
            break;
        }
        if now.duration_since(last_load) >= o.reload {
            last_load = now;
            match load() {
                Ok(new) => slots = reconcile(&mut node, slots, new, now),
                Err(m) => node.event("", "reload-refused", &m),
            }
            if let Some(name) = o.reload_name.as_ref().and_then(|f| f())
                && name != node.name
            {
                node.event("", "renamed", &name);
                node.name = name;
                node.write_status(&slots);
            }
        }
        let mut changed = restarts_asked(&mut node, &mut slots, now);
        for i in 0..slots.len() {
            let (done, rest) = slots.split_at_mut(i);
            let s = &mut rest[0];
            if let Some(child) = &mut s.child {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        s.child = None;
                        s.probe = None;
                        sys::signal_group(s.pid, sys::KILL);
                        let _ = std::fs::remove_file(node.pid_file(&s.w.name));
                        s.last_exit = st.to_string();
                        let detail = s.last_exit.clone();
                        node.event(&s.w.name, "exit", &detail);
                        node.after_exit(s, st.success(), now);
                        changed = true;
                    }
                    Ok(None) => {
                        if s.w.timeout > 0.0
                            && now.duration_since(s.started).as_secs_f64() > s.w.timeout
                        {
                            node.stop(s, "timeout");
                            node.after_exit(s, false, Instant::now());
                            changed = true;
                        } else if s.w.health.on() && node.health(s, now) {
                            changed = true;
                        }
                    }
                    Err(_) => {}
                }
                continue;
            }
            let due =
                matches!(s.state, State::Waiting | State::Backoff | State::Idle) && now >= s.next;
            let needs_up =
                s.w.needs
                    .iter()
                    .all(|n| done.iter().any(|d| &d.w.name == n && d.up()));
            if due && needs_up {
                node.start(s, &exe);
                s.probe = None;
                s.fails = 0;
                s.ready = false;
                s.next_probe = if s.w.health.ready {
                    s.started
                } else {
                    s.started + Duration::from_secs_f64(s.w.health.grace)
                };
                changed = true;
            }
        }
        if changed {
            node.write_status(&slots);
        }
        std::thread::sleep(o.tick);
    }
    for s in &slots {
        summary.starts.insert(s.w.name.clone(), s.starts);
        summary
            .states
            .insert(s.w.name.clone(), s.state.name().to_string());
        summary.pids.insert(s.w.name.clone(), s.pid);
    }
    if let Some(d) = &mut dog {
        let _ = d.kill();
        let _ = d.wait();
    }
    if o.abandon {
        // Children are not killed when a Child drops; the pid files stay.
        for s in &mut slots {
            s.child = None;
        }
        return Ok(summary);
    }
    let why = if crate::auth::stopping() {
        crate::auth::stop_signal()
    } else {
        "node stopping"
    };
    for s in slots.iter_mut().rev() {
        node.stop(s, why);
        s.state = State::Done;
    }
    node.write_status(&slots);
    node.event("", "node-stop", why);
    let _ = std::fs::remove_file(&lock);
    Ok(summary)
}

/// Restarts asked for with `ikam node restart NAME`, each a file
/// `<dir>/restart/NAME`: the workload stops if it runs and starts again at
/// once, whatever its policy and state (done or held included); the file
/// goes. A name the node does not run is logged and its file removed.
fn restarts_asked(node: &mut Node, slots: &mut [Slot], now: Instant) -> bool {
    let Ok(entries) = std::fs::read_dir(node.dir.join("restart")) else {
        return false;
    };
    let mut changed = false;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let _ = std::fs::remove_file(e.path());
        match slots.iter_mut().find(|s| s.w.name == name) {
            Some(s) => {
                node.event(&name, "restart-asked", s.state.name());
                if s.child.is_some() {
                    node.stop(s, "restart asked");
                }
                s.probe = None;
                s.state = State::Waiting;
                s.next = now;
                s.wait = 0.0;
                changed = true;
            }
            None => node.event(&name, "restart-refused", "no such workload"),
        }
    }
    changed
}

/// The slots for `new`: an unchanged workload keeps its slot and process,
/// a changed one stops and starts afresh, a removed one stops.
fn reconcile(node: &mut Node, mut old: Vec<Slot>, new: Vec<Workload>, now: Instant) -> Vec<Slot> {
    let mut out = Vec::with_capacity(new.len());
    for w in new {
        match old.iter().position(|s| s.w.name == w.name) {
            Some(i) if old[i].w == w => out.push(old.remove(i)),
            Some(i) => {
                let mut s = old.remove(i);
                node.stop(&mut s, "config changed");
                node.event(&w.name, "changed", "");
                out.push(Slot::new(w, now));
            }
            None => {
                node.event(&w.name, "added", "");
                out.push(Slot::new(w, now));
            }
        }
    }
    for mut s in old.into_iter().rev() {
        node.stop(&mut s, "removed from config");
        node.event(&s.w.name, "removed", "");
    }
    out
}

const USAGE: &str = "usage: ikam [--store DIR] node run [--dir D] [--for SECS]
       ikam [--store DIR] node check
       ikam [--store DIR] node status [--dir D]
       ikam [--store DIR] node restart NAME [--dir D]
       ikam node watchdog --dir D --pid PID [--every SECS]
       ikam node beat-serve --dir D --listen IP:PORT [--listing]";

/// `node.dir`, `node.tick` and `node.reload` from `node/default`.
struct Settings {
    dir: String,
    tick: f64,
    reload: f64,
    beat: f64,
    beat_timeout: f64,
    watchdog: bool,
    name: String,
}

fn settings(store_dir: &str) -> Result<Settings, String> {
    let text = match crate::configcmd::read(store_dir, "node", None)? {
        Some(r) => r.text,
        None => spec::defaults(NODE_KEYS),
    };
    let e = entries(NODE_KEYS, &text)?;
    let dir = e.get("node.dir").and_then(text_of).unwrap_or_default();
    Ok(Settings {
        dir,
        tick: num(&e, "node.tick")?,
        reload: num(&e, "node.reload")?,
        beat: num(&e, "node.beat")?,
        beat_timeout: num(&e, "node.beat_timeout")?,
        watchdog: matches!(e.get("node.watchdog"), Some(Value::Bool(true))),
        name: e.get("node.name").and_then(text_of).unwrap_or_default(),
    })
}

/// Starts `ikam node watchdog` beside this node, as its own process group,
/// so a node that stops turning its loop is killed and started again by the
/// service manager. Logs to `<dir>/logs/watchdog.log`.
fn start_watchdog(node: &mut Node, exe: &Path, dir: &Path, every: Duration) -> Option<Child> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("logs").join("watchdog.log"))
        .ok();
    let mut cmd = Command::new(exe);
    cmd.args([
        "node".to_string(),
        "watchdog".to_string(),
        "--dir".to_string(),
        dir.display().to_string(),
        "--pid".to_string(),
        std::process::id().to_string(),
        "--every".to_string(),
        every.as_secs_f64().to_string(),
    ])
    .stdin(Stdio::null());
    match log.and_then(|f| f.try_clone().ok().map(|g| (f, g))) {
        Some((out, err)) => {
            cmd.stdout(out).stderr(err);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    match cmd.spawn() {
        Ok(c) => {
            node.event("", "watchdog-start", &format!("pid {}", c.id()));
            Some(c)
        }
        Err(e) => {
            node.event("", "watchdog-fail", &e.to_string());
            None
        }
    }
}

/// The watchdog's loop (`ikam node watchdog`): every `every`, reads the
/// heartbeat in `<dir>/alive`; when the beat is older than the timeout
/// written beside it, kills the node `pid` (SIGKILL: a hung process may not
/// answer SIGTERM) and returns. Returns too once the node is gone. What it
/// did goes to `<dir>/events.jsonl`.
pub fn watchdog(dir: &Path, pid: u32, every: Duration) -> String {
    let mut events = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("events.jsonl"))
        .ok();
    let mut note = |what: &str, detail: &str| {
        let line = format!(
            "{{\"t\":{},\"workload\":\"\",\"event\":{},\"detail\":{}}}\n",
            now_ms(),
            crate::json::quote(what),
            crate::json::quote(detail)
        );
        if let Some(f) = &mut events {
            let _ = f.write_all(line.as_bytes());
        }
    };
    loop {
        std::thread::sleep(every);
        if !sys::alive(pid) {
            return format!("node {pid} is gone");
        }
        let Some((t, limit)) = std::fs::read_to_string(dir.join("alive"))
            .ok()
            .and_then(|b| read_beat(&b))
        else {
            continue;
        };
        let age = (now_ms() / 1000).saturating_sub(t as u128);
        if age > limit as u128 {
            let detail = format!("heartbeat {age} s old, over {limit} s; killed node {pid}");
            sys::signal(pid, sys::KILL);
            note("watchdog-kill", &detail);
            return detail;
        }
    }
}

/// What `GET /alive` answers for the heartbeat text `beat` (None: no
/// file) at unix second `now`: the status and a one-line body.
fn beat_answer(beat: Option<&str>, now: u64) -> (u16, String) {
    match beat.and_then(read_beat) {
        None => (503, "no heartbeat\n".into()),
        Some((t, limit)) => {
            let age = now.saturating_sub(t);
            if age > limit {
                (
                    503,
                    format!("stale: heartbeat {age} s ago, timeout {limit} s\n"),
                )
            } else {
                (
                    200,
                    format!("ok: heartbeat {age} s ago, timeout {limit} s\n"),
                )
            }
        }
    }
}

/// E968: what `GET /node` answers: whether the heartbeat is fresh and the
/// node's listing (`<dir>/listing.json`), or 404 before the node wrote one.
fn node_answer(beat: Option<&str>, listing: Option<&str>, now: u64) -> (u16, String) {
    let Some(listing) = listing.map(str::trim).filter(|l| l.starts_with('{')) else {
        return (404, "no listing yet\n".into());
    };
    let alive = beat_answer(beat, now).0 == 200;
    (200, format!("{{\"alive\":{alive},\"node\":{listing}}}\n"))
}

/// `ikam node beat-serve`: answers on `listen`, one request at a time,
/// until stopped. Only a given address: an unspecified one (0.0.0.0, ::)
/// is refused, so the answer reaches no network that was not named. With
/// `listing` (`--listing`, E968) it also answers `GET /node` with the
/// node's listing.
pub fn beat_serve(dir: &Path, listen: &str, listing: bool) -> Result<(), String> {
    let addr: std::net::SocketAddr = listen
        .parse()
        .map_err(|_| format!("--listen {listen}: not IP:PORT"))?;
    if addr.ip().is_unspecified() {
        return Err(format!(
            "--listen {listen}: give the one address to answer on, not every address"
        ));
    }
    let listener = std::net::TcpListener::bind(addr).map_err(|e| format!("{listen}: {e}"))?;
    say!(
        "answering GET /alive{} on http://{listen}/ for {}",
        if listing { " and GET /node" } else { "" },
        dir.display()
    );
    answer_beats(dir, listener, listing);
    Ok(())
}

/// Answers `GET /alive` (and, with `listing`, `GET /node`) on `listener`
/// from `<dir>` until the process ends.
fn answer_beats(dir: &Path, listener: std::net::TcpListener, listing: bool) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let read = method == "GET" || method == "HEAD";
        let now = (now_ms() / 1000) as u64;
        let beat = || std::fs::read_to_string(dir.join("alive")).ok();
        let mut kind = "text/plain";
        let (code, body) = if read && path == "/alive" {
            beat_answer(beat().as_deref(), now)
        } else if read && listing && path == "/node" {
            let l = std::fs::read_to_string(dir.join("listing.json")).ok();
            let a = node_answer(beat().as_deref(), l.as_deref(), now);
            if a.0 == 200 {
                kind = "application/json";
            }
            a
        } else if listing {
            (404, "only GET /alive and GET /node\n".into())
        } else {
            (404, "only GET /alive\n".into())
        };
        let reason = match code {
            200 => "OK",
            404 => "Not Found",
            _ => "Service Unavailable",
        };
        let body = if method == "HEAD" { "" } else { body.as_str() };
        let _ = write!(
            stream,
            "HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

/// Starts one liveness probe on its own thread; its answer comes on the
/// returned channel (true for healthy), within `h.timeout` seconds.
fn probe(h: &Health) -> std::sync::mpsc::Receiver<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    let h = h.clone();
    std::thread::spawn(move || {
        let limit = Duration::from_secs_f64(h.timeout.max(0.01));
        let mut ok = true;
        if !h.http.is_empty() {
            ok = matches!(
                crate::watch::http_request("GET", &h.http, None, &[], b"", limit),
                Ok((code, _)) if code < h.http_below
            );
        }
        if ok && !h.command.is_empty() {
            ok = run_probe(&h.command, limit);
        }
        let _ = tx.send(ok);
    });
    rx
}

/// Whether `argv` exits 0 within `limit`; a slower one is killed.
fn run_probe(argv: &[String], limit: Duration) -> bool {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                sys::signal_group(child.id(), sys::KILL);
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// `<unix seconds> <timeout seconds>` from `<dir>/alive`.
fn read_beat(b: &str) -> Option<(u64, u64)> {
    let mut it = b.split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn text_of(v: &Value) -> Option<String> {
    text(v)
}

fn node_dir(store_dir: &str, flag: Option<String>, kept: &str) -> PathBuf {
    match flag {
        Some(d) => PathBuf::from(d),
        None if !kept.is_empty() => PathBuf::from(kept),
        None => Path::new(store_dir).join("node"),
    }
}

/// `ikam node ...`.
pub fn node_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if args.is_empty() {
        return Err(USAGE.into());
    }
    let cmd = args.remove(0);
    let dir_flag = take_flag(&mut args, "--dir");
    let pid_flag = take_flag(&mut args, "--pid");
    let every_flag = take_flag(&mut args, "--every");
    let listen_flag = take_flag(&mut args, "--listen");
    let listing_flag = take_switch(&mut args, "--listing");
    let run_for = take_flag(&mut args, "--for")
        .map(|s| {
            s.parse::<f64>()
                .map_err(|_| format!("--for {s}: not seconds"))
        })
        .transpose()?;
    let target = if cmd == "restart" && !args.is_empty() {
        Some(args.remove(0))
    } else {
        None
    };
    if let Some(extra) = args.first() {
        return Err(format!("{extra}: not a node option\n{USAGE}"));
    }
    match cmd.as_str() {
        "restart" => {
            let name = target.ok_or("restart: NAME is needed")?;
            if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
                return Err(format!("{name}: not a workload name"));
            }
            let kept = settings(store_dir)?.dir;
            let dir = node_dir(store_dir, dir_flag, &kept);
            let running = std::fs::read_to_string(dir.join("node.pid"))
                .ok()
                .and_then(|b| b.trim().parse::<u32>().ok())
                .filter(|p| sys::alive(*p));
            if running.is_none() {
                return Err(format!("no node running over {}", dir.display()));
            }
            let ask = dir.join("restart").join(&name);
            std::fs::write(&ask, b"").map_err(|e| format!("{}: {e}", ask.display()))?;
            let until = Instant::now() + Duration::from_secs(30);
            while ask.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(50));
            }
            if ask.exists() {
                return Err(format!("{name}: the node has not taken the restart yet"));
            }
            println!("{name}: restart taken (see node status)");
            Ok(())
        }
        "check" => {
            let all = load(store_dir)?;
            if all.is_empty() {
                println!("no workloads (ikam config put workload NAME FILE keeps one)");
            }
            for (i, w) in all.iter().enumerate() {
                let kind = if w.every > 0.0 {
                    format!("job every {}s", w.every)
                } else {
                    "service".into()
                };
                let needs = if w.needs.is_empty() {
                    String::new()
                } else {
                    format!(", after {}", w.needs.join(", "))
                };
                println!(
                    "{}. {} ({kind}{needs}): {}",
                    i + 1,
                    w.name,
                    w.program.join(" ")
                );
            }
            Ok(())
        }
        "status" => {
            let kept = settings(store_dir)?.dir;
            let dir = node_dir(store_dir, dir_flag, &kept);
            let running = std::fs::read_to_string(dir.join("node.pid"))
                .ok()
                .and_then(|b| b.trim().parse::<u32>().ok())
                .filter(|p| sys::alive(*p));
            match running {
                Some(p) => println!("node running (pid {p}) over {}", dir.display()),
                None => println!("no node running over {}", dir.display()),
            }
            if let Some((t, limit)) = std::fs::read_to_string(dir.join("alive"))
                .ok()
                .and_then(|b| read_beat(&b))
            {
                let age = (now_ms() / 1000).saturating_sub(t as u128);
                let word = if age > limit as u128 { "hung?" } else { "ok" };
                println!("heartbeat {age} s ago (timeout {limit} s): {word}");
            }
            let mut s = String::new();
            if let Ok(mut f) = std::fs::File::open(dir.join("status.tsv")) {
                let _ = f.read_to_string(&mut s);
            }
            print!("{s}");
            Ok(())
        }
        "watchdog" => {
            let dir = PathBuf::from(dir_flag.ok_or("watchdog: --dir D is needed")?);
            let pid = pid_flag
                .and_then(|p| p.parse::<u32>().ok())
                .ok_or("watchdog: --pid PID is needed")?;
            let every = every_flag
                .and_then(|e| e.parse::<f64>().ok())
                .filter(|e| *e > 0.0)
                .unwrap_or(1.0);
            say!("{}", watchdog(&dir, pid, Duration::from_secs_f64(every)));
            Ok(())
        }
        "beat-serve" => {
            let dir = PathBuf::from(dir_flag.ok_or("beat-serve: --dir D is needed")?);
            let listen = listen_flag.ok_or("beat-serve: --listen IP:PORT is needed")?;
            beat_serve(&dir, &listen, listing_flag)
        }
        "run" => {
            let st = settings(store_dir)?;
            let (kept, tick, reload) = (st.dir.clone(), st.tick, st.reload);
            let dir = node_dir(store_dir, dir_flag, &kept);
            crate::auth::catch_stop_signals(false);
            let o = Opts {
                dir,
                tick: Duration::from_secs_f64(tick.max(0.01)),
                reload: Duration::from_secs_f64(reload.max(0.1)),
                beat: Duration::from_secs_f64(st.beat.max(0.0)),
                beat_timeout: st.beat_timeout,
                watchdog: st.watchdog,
                name: st.name.clone(),
                reload_name: {
                    let store = store_dir.to_string();
                    Some(Box::new(move || settings(&store).ok().map(|s| s.name)))
                },
                run_for: run_for.map(Duration::from_secs_f64),
                abandon: false,
            };
            let store = store_dir.to_string();
            let s = supervise(&mut || load(&store), &o)?;
            for (name, n) in &s.starts {
                say!(
                    "{name}: {n} starts, {}",
                    s.states.get(name).map(String::as_str).unwrap_or("-")
                );
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ikam-node-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn spec_of(body: &str) -> String {
        format!("apiVersion: ikam/v1\nkind: Build\nspec:\n{body}")
    }

    fn sh(name: &str, script: &str, more: &str) -> Workload {
        let body = format!(
            "  workload.program: [\"sh\", \"-c\", {}]\n{more}",
            crate::json::quote(script)
        );
        Workload::parse(name, &spec_of(&body)).unwrap().unwrap()
    }

    fn opts(d: &Path, secs: f64) -> Opts {
        Opts {
            dir: d.to_path_buf(),
            tick: Duration::from_millis(10),
            reload: Duration::from_secs(3600),
            beat: Duration::ZERO,
            beat_timeout: 60.0,
            watchdog: false,
            name: String::new(),
            reload_name: None,
            run_for: Some(Duration::from_secs_f64(secs)),
            abandon: false,
        }
    }

    #[test]
    fn heartbeat_carries_its_timeout_and_stops_when_the_node_does() {
        let d = dir("beat");
        let mut o = opts(&d, 0.3);
        o.beat = Duration::from_millis(50);
        o.beat_timeout = 6.5;
        run(vec![], &o);
        let text = std::fs::read_to_string(d.join("alive")).unwrap();
        let (t, limit) = read_beat(&text).unwrap();
        assert_eq!(limit, 7, "timeout written from config, rounded up");
        let now = (now_ms() / 1000) as u64;
        assert!(now.abs_diff(t) <= 2, "beat {t} is now ({now})");
        // A stopped node writes no more beats, so the file only ages.
        std::thread::sleep(Duration::from_millis(1100));
        let later = read_beat(&std::fs::read_to_string(d.join("alive")).unwrap()).unwrap();
        assert_eq!(later.0, t);
        // node.beat 0 writes none.
        let quiet = dir("nobeat");
        run(vec![], &opts(&quiet, 0.1));
        assert!(!quiet.join("alive").exists());
    }

    #[test]
    fn a_failing_probe_restarts_the_workload_and_a_passing_one_does_not() {
        let probe = |cmd: &str| {
            format!(
                "  workload.restart: always\n  workload.backoff.min: 0.01\n  workload.health.every: 0.05\n  workload.health.grace: 0\n  workload.health.failures: 2\n  workload.health.timeout: 1\n  workload.health.command: [\"sh\", \"-c\", {}]\n",
                crate::json::quote(cmd)
            )
        };
        let d = dir("probe-bad");
        let s = run(
            vec![sh("svc", "exec sleep 30", &probe("exit 1"))],
            &opts(&d, 1.0),
        );
        assert!(s.starts["svc"] >= 2, "restarted: {:?}", s.starts);
        let ev = events(&d);
        assert!(
            ev.iter()
                .any(|l| l.contains("\"probe-failed\"") && l.contains("2 of 2"))
        );
        assert!(
            ev.iter()
                .any(|l| l.contains("\"stop\"") && l.contains("unhealthy"))
        );

        let good = dir("probe-good");
        let s = run(
            vec![sh("svc", "exec sleep 30", &probe("exit 0"))],
            &opts(&good, 0.6),
        );
        assert_eq!(s.starts["svc"], 1);
        assert!(!events(&good).iter().any(|l| l.contains("probe-failed")));

        // A probe slower than its timeout counts as failed and is killed.
        let slow = dir("probe-slow");
        let body = probe("sleep 5").replace("timeout: 1", "timeout: 0.05");
        let s = run(vec![sh("svc", "exec sleep 30", &body)], &opts(&slow, 1.0));
        assert!(
            s.starts["svc"] >= 2,
            "slow probe restarted it: {:?}",
            s.starts
        );
    }

    #[test]
    fn health_every_needs_a_probe() {
        let e = Workload::parse(
            "w",
            &spec_of("  workload.program: [\"true\"]\n  workload.health.every: 5\n"),
        )
        .unwrap_err();
        assert!(
            e.contains("neither workload.health.http nor workload.health.command"),
            "{e}"
        );
    }

    #[test]
    fn beat_serve_answers_200_while_fresh_and_503_when_stale_or_missing() {
        assert_eq!(beat_answer(None, 100).0, 503);
        assert_eq!(beat_answer(Some("junk"), 100).0, 503);
        assert_eq!(beat_answer(Some("90 60"), 100).0, 200);
        assert_eq!(beat_answer(Some("30 60"), 100).0, 503);
        assert!(beat_serve(Path::new("."), "0.0.0.0:1", false).is_err());
        assert!(beat_serve(Path::new("."), "[::]:1", false).is_err());
        assert!(beat_serve(Path::new("."), "nowhere", false).is_err());
        // Over a socket: fresh, then stale, then another path.
        let d = dir("beat-serve");
        // Bound here and handed over, so no other test can take the port
        // between choosing it and listening on it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let dd = d.clone();
        std::thread::spawn(move || answer_beats(&dd, listener, false));
        let url = format!("http://{listen}/alive");
        let get = |u: &str| {
            for _ in 0..100 {
                if let Ok((code, body)) =
                    crate::watch::http_request("GET", u, None, &[], b"", Duration::from_secs(2))
                {
                    return (code, body);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("no answer from {u}");
        };
        let now = (now_ms() / 1000) as u64;
        std::fs::write(d.join("alive"), format!("{now} 60")).unwrap();
        assert_eq!(get(&url).0, 200);
        std::fs::write(d.join("alive"), format!("{} 60", now - 120)).unwrap();
        assert_eq!(get(&url).0, 503);
        assert_eq!(get(&format!("http://{listen}/")).0, 404);
    }

    #[test]
    fn the_listing_names_workloads_and_served_projects_and_beat_serve_answers_it() {
        // A project needs the address it is reached at.
        let e = Workload::parse(
            "h",
            &spec_of("  workload.program: [x]\n  workload.serves.projects: [a]\n"),
        )
        .unwrap_err();
        assert!(e.contains("workload.serves.url"), "{e}");
        let d = dir("listing");
        let mut o = opts(&d, 0.4);
        o.name = "example-node".into();
        let host = sh(
            "host",
            "sleep 5",
            "  workload.serves.projects: [a, b]\n  workload.serves.url: \"http://example-host:8750/\"\n",
        );
        let job = sh("job", "exit 0", "  workload.restart: never\n");
        run(vec![host, job], &o);
        let text = std::fs::read_to_string(d.join("listing.json")).unwrap();
        let j = crate::json::parse(&text).unwrap();
        assert_eq!(
            j.get("name").and_then(crate::json::Json::as_str),
            Some("example-node")
        );
        let names: Vec<&str> = j
            .get("workloads")
            .unwrap()
            .as_arr()
            .iter()
            .filter_map(|w| w.get("name").and_then(crate::json::Json::as_str))
            .collect();
        assert_eq!(names, ["host", "job"]);
        let projects = j.get("projects").unwrap().as_arr();
        assert_eq!(projects.len(), 2);
        assert_eq!(
            projects[1].get("url").and_then(crate::json::Json::as_str),
            Some("http://example-host:8750/")
        );
        assert_eq!(
            projects[0]
                .get("workload")
                .and_then(crate::json::Json::as_str),
            Some("host")
        );
        // Nothing but names and states: no program or environment.
        assert!(!text.contains("sleep") && !text.contains("env"), "{text}");
        // GET /node: 404 before a listing, then alive or not beside it.
        assert_eq!(node_answer(Some("90 60"), None, 100).0, 404);
        let (code, body) = node_answer(Some("90 60"), Some(&text), 100);
        assert_eq!(code, 200);
        let a = crate::json::parse(&body).unwrap();
        assert_eq!(a.get("alive"), Some(&crate::json::Json::Bool(true)));
        assert!(a.get("node").and_then(|n| n.get("projects")).is_some());
        let (_, body) = node_answer(Some("30 60"), Some(&text), 100);
        assert!(body.starts_with("{\"alive\":false"), "{body}");
        // Over a socket: only with --listing.
        let get = |u: &str| {
            for _ in 0..100 {
                if let Ok(r) =
                    crate::watch::http_request("GET", u, None, &[], b"", Duration::from_secs(2))
                {
                    return r;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("no answer from {u}");
        };
        std::fs::write(d.join("alive"), format!("{} 60", now_ms() / 1000)).unwrap();
        for listing in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let at = listener.local_addr().unwrap().to_string();
            let dd = d.clone();
            std::thread::spawn(move || answer_beats(&dd, listener, listing));
            let (code, body) = get(&format!("http://{at}/node"));
            if listing {
                assert_eq!(code, 200);
                assert!(String::from_utf8_lossy(&body).contains("example-node"));
            } else {
                assert_eq!(code, 404);
            }
            assert_eq!(get(&format!("http://{at}/alive")).0, 200);
        }
    }

    #[test]
    fn a_need_with_health_ready_waits_for_the_first_passing_probe() {
        let e = Workload::parse(
            "s",
            &spec_of("  workload.program: [x]\n  workload.health.ready: true\n"),
        )
        .unwrap_err();
        assert!(e.contains("workload.health.ready"), "{e}");
        for ready in [false, true] {
            let d = dir(if ready { "ready" } else { "unready" });
            let flag = d.join("listening");
            let out = d.join("out");
            let svc = sh(
                "svc",
                &format!("sleep 0.3; touch {}; sleep 30", flag.display()),
                &format!(
                    "  workload.health.every: 0.05\n  workload.health.grace: 5\n  workload.health.timeout: 1\n  workload.health.ready: {ready}\n  workload.health.command: [\"test\", \"-f\", {}]\n",
                    crate::json::quote(&flag.display().to_string())
                ),
            );
            let dep = sh(
                "dep",
                &format!("test -f {} && echo up > {}", flag.display(), out.display()),
                "  workload.restart: never\n  workload.needs: [svc]\n",
            );
            let o = opts(&d, 1.5);
            let s = run(vec![svc, dep], &o);
            let ran = std::fs::read_to_string(&out).unwrap_or_default();
            if ready {
                assert_eq!(ran, "up\n", "dep started after svc answered");
                let ev = std::fs::read_to_string(d.join("events.jsonl")).unwrap();
                assert!(ev.contains("\"event\":\"ready\""), "{ev}");
                assert!(
                    !ev.contains("probe-failed"),
                    "early misses are not failures: {ev}"
                );
            } else {
                assert_eq!(ran, "", "without ready, dep starts at once");
            }
            assert_eq!(s.starts.get("svc"), Some(&1));
        }
    }

    #[test]
    fn a_new_node_name_takes_effect_at_the_next_reload() {
        let d = dir("rename");
        let mut o = opts(&d, 0.6);
        o.reload = Duration::from_millis(50);
        o.name = "old".into();
        let name = Arc::new(Mutex::new("old".to_string()));
        let n = name.clone();
        o.reload_name = Some(Box::new(move || Some(n.lock().unwrap().clone())));
        let t = {
            let name = name.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                *name.lock().unwrap() = "new".into();
            })
        };
        run(vec![sh("w", "sleep 5", "")], &o);
        t.join().unwrap();
        let l =
            crate::json::parse(&std::fs::read_to_string(d.join("listing.json")).unwrap()).unwrap();
        assert_eq!(
            l.get("name").and_then(crate::json::Json::as_str),
            Some("new")
        );
        let ev = std::fs::read_to_string(d.join("events.jsonl")).unwrap();
        assert_eq!(ev.matches("\"renamed\"").count(), 1, "{ev}");
    }

    #[test]
    fn watchdog_kills_a_node_whose_heartbeat_is_stale_and_leaves_a_live_one() {
        let d = dir("dog");
        let fresh = |d: &Path| {
            std::fs::write(d.join("alive"), format!("{} 2\n", now_ms() / 1000)).unwrap();
        };
        // A live beat: the watchdog leaves the process, and returns once it is gone.
        let mut live = Command::new("sleep").arg("30").spawn().unwrap();
        fresh(&d);
        let pid = live.id();
        let dd = d.clone();
        let t = std::thread::spawn(move || watchdog(&dd, pid, Duration::from_millis(20)));
        std::thread::sleep(Duration::from_millis(200));
        assert!(sys::alive(pid));
        live.kill().unwrap();
        live.wait().unwrap();
        assert!(t.join().unwrap().contains("is gone"));

        // A stale beat (older than the 2 s written beside it): killed.
        let mut hung = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(d.join("alive"), format!("{} 2\n", now_ms() / 1000 - 100)).unwrap();
        let said = watchdog(&d, hung.id(), Duration::from_millis(20));
        assert!(said.contains("killed node"), "{said}");
        assert!(!hung.wait().unwrap().success());
        assert!(events(&d).iter().any(|l| l.contains("watchdog-kill")));
    }

    fn run(ws: Vec<Workload>, o: &Opts) -> Summary {
        let ws = order(ws).unwrap();
        supervise(&mut || Ok(ws.clone()), o).unwrap()
    }

    fn events(d: &Path) -> Vec<String> {
        std::fs::read_to_string(d.join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn wait_alive(pid: u32, alive: bool) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if sys::alive(pid) == alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn parses_with_defaults() {
        let w = sh("a", "true", "").clone();
        assert!(!w.ikam);
        assert_eq!(w.program, ["sh", "-c", "true"]);
        assert_eq!(w.restart, Policy::OnFailure);
        assert_eq!((w.backoff_min, w.backoff_max), (1.0, 60.0));
        assert_eq!(w.per_hour, 12);
        assert_eq!(w.every, 0.0);
        assert_eq!(w.grace, 10.0);
        let w = sh(
            "b",
            "true",
            "  workload.runner: ikam\n  workload.restart: always\n  workload.env: [\"A=1\", \"B=x=y\"]\n  workload.needs: [a]\n  workload.every: 2.5\n",
        );
        assert!(w.ikam);
        assert_eq!(w.restart, Policy::Always);
        assert_eq!(
            w.env,
            [("A".into(), "1".into()), ("B".into(), "x=y".into())]
        );
        assert_eq!(w.needs, ["a"]);
        assert_eq!(w.every, 2.5);
        // No program: the object is off.
        assert_eq!(
            Workload::parse("c", &spec_of("  workload.every: 1\n")).unwrap(),
            None
        );
        for bad in [
            "  workload.program: [x]\n  workload.restart: sometimes\n",
            "  workload.program: [x]\n  workload.env: [NOEQUALS]\n",
            "  workload.program: [x]\n  workload.backoff.min: 5\n  workload.backoff.max: 1\n",
            "  workload.program: [x]\n  workload.needs: [c]\n",
        ] {
            assert!(Workload::parse("c", &spec_of(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn orders_by_needs_and_finds_cycles() {
        let a = sh("a", "true", "  workload.needs: [b]\n");
        let b = sh("b", "true", "  workload.needs: [c]\n");
        let c = sh("c", "true", "");
        let names: Vec<String> = order(vec![a.clone(), b.clone(), c.clone()])
            .unwrap()
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert_eq!(names, ["c", "b", "a"]);
        let mut c2 = c.clone();
        c2.needs = vec!["a".into()];
        let e = order(vec![a.clone(), b, c2]).unwrap_err();
        assert!(e.contains("cycle"), "{e}");
        let e = order(vec![a]).unwrap_err();
        assert!(e.contains("needs b"), "{e}");
    }

    #[test]
    fn restarts_a_crash_and_leaves_its_sibling() {
        let d = dir("crash");
        let crash = sh(
            "crash",
            "sleep 0.05; exit 3",
            "  workload.backoff.min: 0.05\n  workload.backoff.max: 0.4\n  workload.restarts_per_hour: 0\n",
        );
        let steady = sh("steady", "exec sleep 30", "");
        let s = run(vec![crash, steady], &opts(&d, 1.5));
        let crashes = s.starts["crash"];
        assert!(crashes >= 3, "crash started {crashes} times");
        // Backoff doubles: 0.05, 0.1, 0.2, 0.4, 0.4 ... so about 5 in 1.5 s,
        // not 1.5/0.1 = 15.
        assert!(crashes <= 8, "crash started {crashes} times");
        assert_eq!(s.starts["steady"], 1, "the sibling never restarted");
        let ev = events(&d);
        let exits = ev
            .iter()
            .filter(|e| e.contains("\"crash\"") && e.contains("\"exit\""))
            .count();
        assert!(exits >= 2);
        assert!(ev.iter().any(|e| e.contains("exit status: 3")));
    }

    #[test]
    fn a_restart_asked_for_starts_a_done_or_running_workload_again() {
        let d = dir("restart-asked");
        // Exits 0 under on-failure, so it is done and would stay done.
        let done = sh("done", "exit 0", "  workload.restart: on-failure\n");
        let steady = sh("steady", "exec sleep 30", "");
        let ask = d.join("restart");
        let asker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            for n in ["done", "steady", "ghost"] {
                std::fs::write(ask.join(n), b"").unwrap();
            }
        });
        let s = run(vec![done, steady], &opts(&d, 1.5));
        asker.join().unwrap();
        assert_eq!(s.starts["done"], 2, "a done workload started again");
        assert_eq!(s.starts["steady"], 2, "a running one stopped and started");
        let ev = events(&d);
        assert!(
            ev.iter()
                .any(|e| e.contains("\"steady\"") && e.contains("restart asked"))
        );
        assert!(
            ev.iter()
                .any(|e| e.contains("\"ghost\"") && e.contains("restart-refused"))
        );
        assert_eq!(std::fs::read_dir(d.join("restart")).unwrap().count(), 0);
    }

    #[test]
    fn a_slow_stop_keeps_the_heartbeat_going() {
        let d = dir("slow-stop");
        // Ignores SIGTERM, so its stop waits out its whole grace.
        let slow = sh(
            "slow",
            "trap '' TERM; while true; do sleep 0.05; done",
            "  workload.stop_grace: 2.5\n",
        );
        let mut o = opts(&d, 0.5);
        o.beat = Duration::from_millis(200);
        o.beat_timeout = 1.0;
        let beat = d.join("alive");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        let watcher = std::thread::spawn(move || {
            // The longest the heartbeat file goes unchanged while the node
            // runs and stops.
            let mut last = None;
            let mut since = Instant::now();
            let mut worst = Duration::ZERO;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let m = std::fs::metadata(&beat).and_then(|m| m.modified()).ok();
                if m.is_some() && m != last {
                    last = m;
                    since = Instant::now();
                }
                worst = worst.max(since.elapsed());
                std::thread::sleep(Duration::from_millis(20));
            }
            worst
        });
        let t0 = Instant::now();
        run(vec![slow], &o);
        let took = t0.elapsed();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let worst = watcher.join().unwrap();
        assert!(
            took >= Duration::from_secs(2),
            "the stop waited its grace: {took:?}"
        );
        assert!(
            worst < Duration::from_millis(1800),
            "heartbeat paused {worst:?}"
        );
    }

    #[test]
    fn holds_after_too_many_restarts() {
        let d = dir("held");
        let w = sh(
            "flappy",
            "exit 1",
            "  workload.backoff.min: 0.01\n  workload.backoff.max: 0.01\n  workload.restarts_per_hour: 3\n",
        );
        let s = run(vec![w], &opts(&d, 0.8));
        // The first start and 3 restarts, then held.
        assert_eq!(s.starts["flappy"], 4);
        assert_eq!(s.states["flappy"], "held");
        assert!(events(&d).iter().any(|e| e.contains("\"held\"")));
        let status = std::fs::read_to_string(d.join("status.tsv")).unwrap();
        assert!(status.contains("flappy"), "{status}");
    }

    #[test]
    fn policies_never_and_on_failure_success() {
        let d = dir("policy");
        let once = sh("once", "exit 0", "  workload.backoff.min: 0.01\n");
        let never = sh("never", "exit 1", "  workload.restart: never\n");
        let always = sh(
            "always",
            "exit 0",
            "  workload.restart: always\n  workload.backoff.min: 0.01\n  workload.backoff.max: 0.02\n  workload.restarts_per_hour: 0\n",
        );
        let s = run(vec![once, never, always], &opts(&d, 0.5));
        assert_eq!(s.starts["once"], 1);
        assert_eq!(s.starts["never"], 1);
        assert!(s.starts["always"] >= 5, "{}", s.starts["always"]);
    }

    #[test]
    fn stop_kills_what_ignores_sigterm_and_its_children() {
        let d = dir("grace");
        // Ignores SIGTERM and starts a grandchild in its group.
        let w = sh(
            "stubborn",
            "trap '' TERM; sleep 60 & echo child $!; while true; do sleep 0.05; done",
            "  workload.stop_grace: 0.3\n",
        );
        let t = Instant::now();
        let s = run(vec![w], &opts(&d, 0.4));
        let took = t.elapsed().as_secs_f64();
        assert!(took < 2.0, "stopping took {took} s");
        let pid = s.pids["stubborn"];
        assert!(wait_alive(pid, false), "the workload still runs");
        let log = std::fs::read_to_string(d.join("logs/stubborn.log")).unwrap();
        let child: u32 = log
            .lines()
            .find_map(|l| l.strip_prefix("child "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(wait_alive(child, false), "its child still runs");
        assert!(events(&d).iter().any(|e| e.contains("after SIGKILL")));
        assert!(!d.join("run/stubborn.pid").exists());
    }

    #[test]
    fn a_node_that_died_does_not_leave_a_second_copy() {
        let d = dir("reap");
        let w = sh("svc", "exec sleep 30", "  workload.stop_grace: 0.5\n");
        let mut o = opts(&d, 0.2);
        o.abandon = true;
        let first = run(vec![w.clone()], &o);
        let old = first.pids["svc"];
        assert!(sys::alive(old));
        assert!(d.join("run/svc.pid").exists());
        // The next node stops the leftover before starting its own.
        let second = run(vec![w], &opts(&d, 0.3));
        assert_eq!(second.reaped, ["svc"]);
        // The old copy is this test's child, not a dead node's, so reap it
        // here as the system would.
        // SAFETY: waitpid on our own child pid, with no status buffer.
        unsafe { libc::waitpid(old as libc::pid_t, std::ptr::null_mut(), 0) };
        assert!(wait_alive(old, false), "the old copy still runs");
        assert_ne!(second.pids["svc"], old);
        assert!(wait_alive(second.pids["svc"], false));
    }

    #[test]
    fn leaves_a_reused_pid_alone() {
        let d = dir("reused");
        std::fs::create_dir_all(d.join("run")).unwrap();
        // A pid that runs something else than the file says.
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(
            d.join("run/x.pid"),
            format!("{}\nMon Jan  1 00:00:00 2001\nsleep\n", other.id()),
        )
        .unwrap();
        let s = run(vec![], &opts(&d, 0.05));
        assert!(s.reaped.is_empty());
        assert!(sys::alive(other.id()));
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn jobs_run_on_their_schedule_after_their_needs() {
        let d = dir("job");
        let out = d.join("ticks");
        // A one-shot (a job that runs once in the test) is up once it exits 0.
        let setup = sh("setup", "sleep 0.2", "  workload.every: 100\n");
        let job = sh(
            "tick",
            &format!("echo x >> {}", out.display()),
            "  workload.every: 0.2\n  workload.needs: [setup]\n",
        );
        let s = run(vec![job, setup], &opts(&d, 1.25));
        let ticks = std::fs::read_to_string(&out).unwrap().lines().count();
        // setup takes 0.2 s, then a run every 0.2 s until 1.25 s: about 5.
        assert!((4..=6).contains(&ticks), "{ticks} runs");
        assert_eq!(s.starts["setup"], 1);
        let ev = events(&d);
        let first_tick = ev
            .iter()
            .position(|e| e.contains("\"tick\"") && e.contains("\"start\""))
            .unwrap();
        let setup_exit = ev
            .iter()
            .position(|e| e.contains("\"setup\"") && e.contains("\"exit\""))
            .unwrap();
        assert!(
            setup_exit < first_tick,
            "the job started before what it needs"
        );
    }

    #[test]
    fn a_timeout_stops_a_run() {
        let d = dir("timeout");
        let w = sh(
            "slow",
            "exec sleep 30",
            "  workload.timeout: 0.1\n  workload.restart: never\n  workload.stop_grace: 0.1\n",
        );
        let s = run(vec![w], &opts(&d, 0.5));
        assert_eq!(s.starts["slow"], 1);
        assert_eq!(s.states["slow"], "done");
        assert!(events(&d).iter().any(|e| e.contains("timeout")));
    }

    #[test]
    fn reload_restarts_changed_stops_removed_starts_new() {
        let d = dir("reload");
        let a = sh("a", "exec sleep 30", "");
        let b = sh("b", "exec sleep 30", "");
        let a2 = sh("a", "exec sleep 31", "");
        let c = sh("c", "exec sleep 30", "");
        let t = Instant::now();
        let mut load = move || {
            Ok(if t.elapsed() < Duration::from_millis(300) {
                vec![a.clone(), b.clone()]
            } else {
                vec![a2.clone(), c.clone()]
            })
        };
        let mut o = opts(&d, 0.8);
        o.reload = Duration::from_millis(100);
        let s = supervise(&mut load, &o).unwrap();
        assert_eq!(s.starts["a"], 1, "a's new config started once");
        assert_eq!(s.starts["c"], 1);
        assert!(!s.starts.contains_key("b"));
        let ev = events(&d);
        for what in ["\"changed\"", "\"removed\"", "\"added\""] {
            assert!(ev.iter().any(|e| e.contains(what)), "{what}");
        }
    }

    #[test]
    fn config_applied_to_a_running_node_takes_effect() {
        // The owner, Dec 18: configs "should be configurable before runtime
        // or at runtime, like k8s": a folder applied while the node runs.
        let store = dir("applied");
        let s = store.join("store").to_str().unwrap().to_string();
        drop(ikam_kernel::FsStore::open(&s).unwrap());
        let src = store.join("deploy");
        let write = |name: &str, secs: u32| {
            let f = src.join(format!("workload/{name}.yaml"));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(
                f,
                spec_of(&format!("  workload.program: [\"sleep\", \"{secs}\"]\n")),
            )
            .unwrap();
        };
        let apply = |extra: &str| {
            let mut a = vec!["apply".to_string(), src.display().to_string()];
            a.extend(extra.split_whitespace().map(str::to_string));
            crate::configcmd::config_cmd(&s, &a).unwrap();
        };
        write("db", 30);
        apply(""); // before runtime
        let s2 = s.clone();
        let mut load = move || load(&s2);
        let mut o = opts(&store.join("node"), 1.2);
        o.reload = Duration::from_millis(100);
        let later = {
            let (src, s) = (src.clone(), s.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                std::fs::write(
                    src.join("workload/web.yaml"),
                    spec_of("  workload.program: [\"sleep\", \"30\"]\n  workload.needs: [db]\n"),
                )
                .unwrap();
                std::fs::remove_file(src.join("workload/db.yaml")).ok();
                std::fs::write(
                    src.join("workload/db.yaml"),
                    spec_of("  workload.program: [\"sleep\", \"31\"]\n"),
                )
                .unwrap();
                let a = ["apply", src.to_str().unwrap(), "--prune"].map(str::to_string);
                crate::configcmd::config_cmd(&s, &a).unwrap();
            })
        };
        let sum = supervise(&mut load, &o).unwrap();
        later.join().unwrap();
        assert_eq!(sum.starts["web"], 1, "applied at runtime, started once");
        let ev = events(&store.join("node"));
        let db_starts = ev
            .iter()
            .filter(|e| e.contains("\"workload\":\"db\"") && e.contains("\"event\":\"start\""))
            .count();
        assert_eq!(db_starts, 2, "changed at runtime, restarted once");
        assert_eq!(sum.starts["db"], 1, "the changed workload counts afresh");
        assert!(ev.iter().any(|e| e.contains("\"added\"")));
        assert!(ev.iter().any(|e| e.contains("\"changed\"")));
    }

    #[test]
    fn env_file_sets_values_kept_out_of_config_and_refuses_an_open_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("envfile");
        let f = d.join("secret.env");
        std::fs::write(&f, "# kept out of the graph\n\nSECRET=a:b:c\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let more = format!(
            "  workload.restart: never\n  workload.env_file: {}\n",
            crate::json::quote(&f.display().to_string())
        );
        let w = sh("reads", "echo got $SECRET", &more);
        assert_eq!(w.env_file, f.display().to_string());
        let s = run(vec![w.clone()], &opts(&d, 0.3));
        assert_eq!(s.starts["reads"], 1);
        let log = std::fs::read_to_string(d.join("logs/reads.log")).unwrap();
        assert!(log.contains("got a:b:c"), "{log}");
        // Readable by others: refused at start, and the value is not logged.
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        let d2 = dir("envfile-open");
        let s = run(vec![w], &opts(&d2, 0.3));
        assert_eq!(s.starts.get("reads").copied().unwrap_or(0), 0);
        let ev = events(&d2).join("\n");
        assert!(ev.contains("chmod 600"), "{ev}");
        assert!(!ev.contains("a:b:c"), "{ev}");
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    #[test]
    fn logs_rotate() {
        let d = dir("logs");
        let w = sh(
            "chatty",
            "for i in $(seq 1 200); do echo line-$i; done",
            "  workload.log_max: 1000\n  workload.restart: never\n",
        );
        run(vec![w], &opts(&d, 0.5));
        let now = std::fs::metadata(d.join("logs/chatty.log")).unwrap().len();
        let old = std::fs::metadata(d.join("logs/chatty.log.1"))
            .unwrap()
            .len();
        assert!(now <= 1000 && old <= 1000, "{now} {old}");
        let tail = std::fs::read_to_string(d.join("logs/chatty.log")).unwrap();
        assert!(tail.ends_with("line-200\n"));
    }

    #[test]
    fn restart_latency() {
        // E942's measure: from a crash to the next start, at backoff 0.
        let d = dir("latency");
        let w = sh(
            "c",
            "exit 1",
            "  workload.backoff.min: 0\n  workload.backoff.max: 0\n  workload.restarts_per_hour: 0\n",
        );
        let s = run(vec![w], &opts(&d, 1.0));
        let ev = events(&d);
        let t = |e: &String| -> u128 {
            e.split("\"t\":")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let mut gaps = Vec::new();
        let mut last_exit = None;
        for e in &ev {
            if e.contains("\"exit\"") {
                last_exit = Some(t(e));
            } else if e.contains("\"start\"")
                && let Some(x) = last_exit.take()
            {
                gaps.push(t(e) - x);
            }
        }
        gaps.sort();
        let median = gaps[gaps.len() / 2];
        println!(
            "E942 restart: {} starts in 1 s, median exit-to-start {median} ms",
            s.starts["c"]
        );
        assert!(median <= 50, "{median} ms");
    }

    #[test]
    fn workloads_come_from_the_config_graph() {
        let store = dir("store");
        let s = store.to_str().unwrap().to_string();
        drop(ikam_kernel::FsStore::open(&s).unwrap());
        let args = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
        let put = |name: &str, body: &str| {
            let f = store.join(format!("{name}.yaml"));
            std::fs::write(&f, spec_of(body)).unwrap();
            crate::configcmd::config_cmd(
                &s,
                &args(&format!("put workload {name} {}", f.display())),
            )
            .unwrap();
        };
        put(
            "web",
            "  workload.program: [\"sleep\", \"30\"]\n  workload.needs: [db]\n",
        );
        put(
            "db",
            "  workload:\n    program: [\"sleep\", \"30\"]\n    stop_grace: 2\n",
        );
        let ws = load(&s).unwrap();
        let names: Vec<&str> = ws.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["db", "web"]);
        assert_eq!(ws[0].grace, 2.0);
        // Off: kept, but runs nothing.
        crate::configcmd::config_cmd(&s, &args("off workload db")).unwrap();
        let e = load(&s).unwrap_err();
        assert!(e.contains("needs db"), "{e}");
        crate::configcmd::config_cmd(&s, &args("rm workload web")).unwrap();
        assert!(load(&s).unwrap().is_empty());
    }
}
