//! `ikam watch SPEC` (E781 to E784; nothing runs unless it is started):
//! health checks, alert rules and scheduled jobs, set by a build spec, with
//! each alert's state and each job's runs kept as firings of two Petri nets
//! (`net.rs`) on the watcher's own store.
//!
//! ```yaml
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: example
//! spec:
//!   watch:
//!     every: 60
//!     check:
//!       reads:
//!         kind: http
//!         url: http://127.0.0.1:8740/db/app/scan?prefix=t/&limit=1
//!         auth_env: APP_IKAM_AUTH
//!       writes:
//!         kind: db-write
//!         url: http://127.0.0.1:8740
//!         db: health
//!       collect:
//!         kind: job
//!         job: collect
//!         stale_after: 7200
//!     job:
//!       collect:
//!         run: [/path/to/collect.sh]
//!         every: 900
//!     notify:
//!       outbox:
//!         kind: file
//!         path: /path/to/alerts.jsonl
//! ```
//!
//! - **Checks** (`watch.check.<name>.*`) each give ok or failing with a
//!   short detail: `http` (a GET whose status must be in `expect`),
//!   `db-write` (append a canary to `db` on an `ikam db serve`, then read it
//!   back), `db-progress` (a database's head, or the count under `prefix`,
//!   must change within `stale_after` seconds), `pid` (the process in a pid
//!   file is alive), `file-age` (a file changed within `max_age` seconds),
//!   `disk-free` (at least `min_free` bytes free), `job` (a job's last run
//!   succeeded, and one succeeded within `stale_after`) and `command` (a
//!   program exits 0). A check runs each `every` seconds (default: each
//!   tick) with a `timeout`.
//! - **Alert rule:** a check fires after `fail_after` failing results in a
//!   row (default 2) and recovers on its first ok. Its state is the `alerts`
//!   net: one token per check in `ok`, `failing` or `firing`; each change is
//!   a firing whose output is the evidence (the detail and the count), so
//!   `ikam watch SPEC history` is the alert history and replays to the
//!   marking.
//! - **Jobs** (`watch.job.<name>.*`) run `run` (a program and its
//!   arguments, no shell) every `every` seconds with a `timeout`. Their
//!   state is the `jobs` net: one token per job in `ready`, `running` or
//!   `failed`; a run that exits non-zero or times out leaves its token in
//!   `failed`, a state a `job` check fires on. Each run's exit, seconds and
//!   last output bytes are its firing's output.
//! - **Notify** (`watch.notify.<name>.*`): `command` (runs `run` with the
//!   alert in `IKAM_WATCH_TITLE`, `IKAM_WATCH_MESSAGE`, `IKAM_WATCH_CHECK`,
//!   `IKAM_WATCH_STATE` and on stdin; this is how to reach ntfy, mail or a
//!   desktop notification), `file` (appends a JSON line) and `http` (a POST
//!   to a plain-http address). What a channel says is data: `text.firing`,
//!   `text.repeat` and `text.recovered` are each notice's line, `title.*`
//!   the title of one notice and `title.many` of several, as templates with
//!   `{watch}`, `{check}`, `{state}`, `{detail}`, `{since}`, `{at}` and
//!   `{took}` (`{failing}` and `{recovered}` in `title.many`; `{{` and `}}`
//!   for braces). `detail: false` leaves `{detail}` empty, and an empty
//!   value drops the `: ` before it. A check's `notify` lists channels
//!   (default: all); `repeat` resends while it fires. A failed delivery is
//!   tried again next tick.
//! - **Subscribe** (`watch.subscribe.<name>.*`, E961, `watchsub.rs`): a
//!   reader of the notices kept as a numbered feed on the record, sent as
//!   digests through a channel, with a cursor that moves only once the
//!   channel took them.
//! - **Feed endpoint** (`watch.feed.*`, E964, `watchfeed.rs`): `GET
//!   /feed?since=N` for signed-in readers, read only and rate limited.
//!
//! The state is kept in memory first and written to the store after, so a
//! store that stops taking writes delays the record, never the alert: the
//! watcher fires its own `watch-state` alert and brings the nets level with
//! memory once writes work again. Keep its store on another disk than the
//! store it watches. Secrets are named, never written: `auth_env` names an
//! environment variable holding `user:password`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ikam_kernel::backends::PackStore;
use ikam_kernel::net::Net;
use ikam_kernel::spec::{self, Key, Local, Spec, SpecKind, Ty, Value};
use ikam_kernel::{Db, Event};
use ikam_kernel::{Error, Id, MemStore, Repo, Store};

use crate::json::quote;

/// The alert state of each check.
pub const ALERT_NET: &str = "net alerts 1
place ok colored
place failing colored
place firing colored
transition add pure: -> ok
transition strike pure: ok -> failing
transition clear pure: failing -> ok
transition fire pure: failing -> firing
transition recover pure: firing -> ok
";

/// The run state of each job.
pub const JOB_NET: &str = "net jobs 1
place ready colored
place running colored
place failed colored
transition add pure: -> ready
transition start cmd run: ready -> running
transition retry cmd run: failed -> running
transition succeed pure: running -> ready
transition fail pure: running -> failed
";

const CHECK_KINDS: &[&str] = &[
    "http",
    "db-write",
    "db-progress",
    "pid",
    "file-age",
    "disk-free",
    "job",
    "command",
];
const NOTIFY_KINDS: &[&str] = &["command", "file", "http"];

macro_rules! key {
    ($n:expr, $t:expr, $d:expr, $doc:expr) => {
        Key {
            name: $n,
            ty: $t,
            default: $d,
            doc: $doc,
            since: "E781",
        }
    };
}

const TOP: &[Key] = &[
    key!("watch.every", Ty::Int, "60", "seconds between ticks"),
    key!(
        "watch.squash_every",
        Ty::Int,
        "0",
        "seconds between squashes of the record's earlier versions (0: never)"
    ),
    key!(
        "watch.ref",
        Ty::Str,
        "\"\"",
        "the ref the state is kept on (default watch/<metadata.name>)"
    ),
];
const CHECK: &[Key] = &[
    key!(
        "kind",
        Ty::Word(CHECK_KINDS),
        "http",
        "what the check looks at"
    ),
    key!(
        "url",
        Ty::Str,
        "\"\"",
        "http: the address; db-*: the server, http://host:port"
    ),
    key!(
        "expect",
        Ty::List(&Ty::Int),
        "[200]",
        "http: statuses that count as ok"
    ),
    key!(
        "auth_env",
        Ty::Str,
        "\"\"",
        "an environment variable holding user:password"
    ),
    key!("db", Ty::Str, "\"\"", "db-*: the database name"),
    key!(
        "key",
        Ty::Str,
        "watch/canary",
        "db-write: the key the canary is written to"
    ),
    key!(
        "prefix",
        Ty::Str,
        "\"\"",
        "db-progress: count keys under it (default: the head)"
    ),
    key!(
        "stale_after",
        Ty::Int,
        "0",
        "db-progress, job: seconds without progress or success"
    ),
    key!(
        "path",
        Ty::Str,
        "\"\"",
        "pid, file-age, disk-free: the file or folder"
    ),
    key!(
        "max_age",
        Ty::Int,
        "0",
        "file-age: seconds since the file changed"
    ),
    key!("min_free", Ty::Int, "0", "disk-free: bytes"),
    key!("job", Ty::Str, "\"\"", "job: the job's name"),
    key!(
        "run",
        Ty::List(&Ty::Str),
        "[]",
        "command: the program and its arguments"
    ),
    key!("timeout", Ty::Int, "10", "seconds a probe may take"),
    key!(
        "every",
        Ty::Int,
        "0",
        "seconds between runs of this check (0: each tick)"
    ),
    key!(
        "fail_after",
        Ty::Int,
        "2",
        "failing results in a row before it fires"
    ),
    key!(
        "repeat",
        Ty::Int,
        "0",
        "seconds between reminders while it fires (0: none)"
    ),
    key!(
        "notify",
        Ty::List(&Ty::Str),
        "[]",
        "channels to tell (default: all)"
    ),
];
const NOTIFY: &[Key] = &[
    key!("kind", Ty::Word(NOTIFY_KINDS), "file", "how to deliver"),
    key!(
        "run",
        Ty::List(&Ty::Str),
        "[]",
        "command: the program and its arguments"
    ),
    key!("path", Ty::Str, "\"\"", "file: the file to append to"),
    key!(
        "url",
        Ty::Str,
        "\"\"",
        "http: a plain-http address to POST to"
    ),
    key!(
        "auth_env",
        Ty::Str,
        "\"\"",
        "http: an environment variable holding user:password"
    ),
    key!(
        "detail",
        Ty::Bool,
        "true",
        "send the check's detail (false: {detail} is left empty)"
    ),
    key!(
        "text.firing",
        Ty::Str,
        "\"{check} failing since {since}: {detail}\"",
        "a notice's line when its check starts failing"
    ),
    key!(
        "text.repeat",
        Ty::Str,
        "\"{check} still failing since {since}: {detail}\"",
        "a reminder's line while it fails"
    ),
    key!(
        "text.recovered",
        Ty::Str,
        "\"{check} recovered after {took} (failing since {since}): {detail}\"",
        "a notice's line when its check works again"
    ),
    key!(
        "title.firing",
        Ty::Str,
        "\"{watch}: {check} failing\"",
        "the title of one failing notice"
    ),
    key!(
        "title.repeat",
        Ty::Str,
        "\"{watch}: {check} still failing\"",
        "the title of one reminder"
    ),
    key!(
        "title.recovered",
        Ty::Str,
        "\"{watch}: {check} recovered\"",
        "the title of one recovery"
    ),
    key!(
        "title.many",
        Ty::Str,
        "\"{watch}: {failing} failing, {recovered} recovered\"",
        "the title of several notices sent as one"
    ),
];
const JOB: &[Key] = &[
    key!(
        "run",
        Ty::List(&Ty::Str),
        "[]",
        "the program and its arguments (no shell)"
    ),
    key!("every", Ty::Int, "900", "seconds between starts"),
    key!("timeout", Ty::Int, "0", "seconds a run may take (0: every)"),
    key!(
        "log",
        Ty::Str,
        "\"\"",
        "a file each run's output is appended to"
    ),
];

#[derive(Clone, Debug, PartialEq)]
pub enum Probe {
    Http {
        url: String,
        expect: Vec<u16>,
        auth: Option<String>,
    },
    DbWrite {
        url: String,
        db: String,
        key: String,
        auth: Option<String>,
    },
    DbProgress {
        url: String,
        db: String,
        prefix: String,
        auth: Option<String>,
        stale: u64,
    },
    Pid(PathBuf),
    FileAge(PathBuf, u64),
    DiskFree(PathBuf, u64),
    Job(String, u64),
    Command(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckSpec {
    pub name: String,
    pub probe: Probe,
    pub timeout: u64,
    pub every: u64,
    pub fail_after: u32,
    pub repeat: u64,
    pub notify: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Channel {
    Command(Vec<String>),
    File(PathBuf),
    Http(String, Option<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NotifySpec {
    pub name: String,
    pub channel: Channel,
    pub detail: bool,
    /// What the channel says (E921): templates from the spec.
    pub text: Wording,
}

/// A channel's templates, one per notice state and one per title.
#[derive(Clone, Debug, PartialEq)]
pub struct Wording {
    pub firing: String,
    pub repeat: String,
    pub recovered: String,
    pub title_firing: String,
    pub title_repeat: String,
    pub title_recovered: String,
    pub title_many: String,
}

impl Wording {
    /// The key table's defaults, for channels made in code.
    #[cfg(test)]
    pub fn defaults() -> Wording {
        let d = |k: &str| {
            let raw = NOTIFY.iter().find(|x| x.name == k).unwrap().default;
            raw.trim_matches('"').to_string()
        };
        Wording {
            firing: d("text.firing"),
            repeat: d("text.repeat"),
            recovered: d("text.recovered"),
            title_firing: d("title.firing"),
            title_repeat: d("title.repeat"),
            title_recovered: d("title.recovered"),
            title_many: d("title.many"),
        }
    }

    fn line(&self, state: &str) -> &str {
        match state {
            "firing" => &self.firing,
            "recovered" => &self.recovered,
            _ => &self.repeat,
        }
    }

    fn title(&self, state: &str) -> &str {
        match state {
            "firing" => &self.title_firing,
            "recovered" => &self.title_recovered,
            _ => &self.title_repeat,
        }
    }
}

const NOTICE_VARS: &[&str] = &["watch", "check", "state", "detail", "since", "at", "took"];
const MANY_VARS: &[&str] = &["watch", "failing", "recovered"];

/// Fill a template's `{name}`s from `vars` (`{{` and `}}` are braces). An
/// empty value drops a `: ` just before it. Names not in `vars` are an error,
/// so a spec's templates are checked when it is read.
pub(crate) fn fill(t: &str, vars: &[(&str, String)]) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = t;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let r = &rest[i..];
        if r.starts_with("{{") || r.starts_with("}}") {
            out.push_str(&r[..1]);
            rest = &r[2..];
            continue;
        }
        if r.starts_with('}') {
            return Err(format!("a lone }} in {t:?}"));
        }
        let end = r.find('}').ok_or_else(|| format!("an open {{ in {t:?}"))?;
        let name = &r[1..end];
        let v = vars
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
            .ok_or_else(|| format!("{{{name}}} is not a value here (in {t:?})"))?;
        if v.is_empty() && out.ends_with(": ") {
            out.truncate(out.len() - 2);
        }
        out.push_str(v);
        rest = &r[end + 1..];
    }
    out.push_str(rest);
    Ok(out.trim_end().to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobSpec {
    pub name: String,
    pub run: Vec<String>,
    pub every: u64,
    pub timeout: u64,
    pub log: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WatchSpec {
    pub name: String,
    pub lock: Id,
    pub every: u64,
    pub squash_every: u64,
    pub reference: String,
    pub checks: Vec<CheckSpec>,
    pub notify: Vec<NotifySpec>,
    pub jobs: Vec<JobSpec>,
    /// Readers of the notice feed (E961): none unless the spec names one.
    pub subscribe: Vec<crate::watchsub::SubSpec>,
    /// The signed-in read endpoint on the feed (E964): none unless set.
    pub feed: Option<crate::watchfeed::FeedSpec>,
}

fn group_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The checks, channels and jobs a spec names: (group, name).
fn groups(parsed: &Spec) -> Result<Vec<(&'static str, String)>, String> {
    let mut groups: BTreeMap<(&'static str, String), ()> = BTreeMap::new();
    for k in parsed.entries.keys() {
        let mut parts = k.splitn(4, '.');
        let (Some("watch"), Some(g), Some(n), Some(_)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let g = match g {
            "check" => "check",
            "notify" => "notify",
            "job" => "job",
            "subscribe" => "subscribe",
            _ => continue,
        };
        if !group_name_ok(n) {
            return Err(format!("watch.{g}.{n}: names are [A-Za-z0-9_-], up to 64"));
        }
        groups.insert((g, n.to_string()), ());
    }
    Ok(groups.into_keys().collect())
}

/// The keys a spec with these groups may set. Each group's names are
/// leaked once per spec read (a few hundred bytes, read once per start).
fn group_keys(groups: &[(&'static str, String)]) -> Vec<Key> {
    let mut keys: Vec<Key> = TOP.to_vec();
    keys.extend_from_slice(crate::watchfeed::FEED);
    for (g, n) in groups {
        let set = match *g {
            "check" => CHECK,
            "notify" => NOTIFY,
            "subscribe" => crate::watchsub::SUBSCRIBE,
            _ => JOB,
        };
        for k in set {
            let name: &'static str =
                Box::leak(format!("watch.{g}.{n}.{}", k.name).into_boxed_str());
            keys.push(Key { name, ..*k });
        }
    }
    keys
}

/// Read, check and lock a watch spec (nothing is written to any store).
pub fn parse(path: &str, text: &str) -> Result<WatchSpec, String> {
    let e = |m: String| format!("{path}: {m}");
    let parsed = Spec::parse(text).map_err(|x| e(x.to_string()))?;
    if parsed.kind != SpecKind::Build {
        return Err(e(format!(
            "a watch spec is kind: Build, not {}",
            parsed.kind.name()
        )));
    }
    let groups = groups(&parsed).map_err(e)?;
    let keys = group_keys(&groups);
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    let mut scratch = Repo::new(MemStore::default());
    let lock = spec::lock(
        &mut scratch,
        text,
        spec::Origin::Disk(dir.to_path_buf()),
        &keys,
        &mut Local,
    )
    .map_err(|x| e(x.to_string()))?;
    let v = Spec::parse(&lock.text)
        .map_err(|x| e(x.to_string()))?
        .entries;
    let name = parsed.meta.name.clone().unwrap_or_else(|| "main".into());
    let mut out = WatchSpec {
        reference: match text_of(&v, "watch.ref") {
            r if r.is_empty() => format!("watch/{name}"),
            r => r,
        },
        name,
        lock: lock.id,
        every: int(&v, "watch.every").max(1),
        squash_every: int(&v, "watch.squash_every"),
        checks: Vec::new(),
        notify: Vec::new(),
        jobs: Vec::new(),
        subscribe: Vec::new(),
        feed: crate::watchfeed::feed(&v).map_err(e)?,
    };
    for (g, n) in &groups {
        let at = |k: &str| format!("watch.{g}.{n}.{k}");
        let set = |k: &str| parsed.entries.contains_key(&at(k));
        match *g {
            "check" => {
                if !set("kind") {
                    return Err(e(format!("{} is not set", at("kind"))));
                }
                out.checks.push(check(&v, n, &at).map_err(e)?);
            }
            "notify" => {
                if !set("kind") {
                    return Err(e(format!("{} is not set", at("kind"))));
                }
                out.notify.push(notify(&v, n, &at).map_err(e)?);
            }
            "subscribe" => out
                .subscribe
                .push(crate::watchsub::sub(&v, n, &at).map_err(e)?),
            _ => out.jobs.push(job(&v, n, &at).map_err(e)?),
        }
    }
    for c in &out.checks {
        if let Probe::Job(j, _) = &c.probe
            && !out.jobs.iter().any(|x| &x.name == j)
        {
            return Err(e(format!("check {}: no job {j}", c.name)));
        }
        if let Some(m) = c
            .notify
            .iter()
            .find(|m| !out.notify.iter().any(|x| &x.name == *m))
        {
            return Err(e(format!("check {}: no notify channel {m}", c.name)));
        }
    }
    for s in &out.subscribe {
        if !out.notify.iter().any(|x| x.name == s.via) {
            return Err(e(format!(
                "subscribe {}: no notify channel {}",
                s.name, s.via
            )));
        }
    }
    Ok(out)
}

fn int(v: &BTreeMap<String, Value>, k: &str) -> u64 {
    match v.get(k) {
        Some(Value::Num(n)) if *n > 0.0 => *n as u64,
        _ => 0,
    }
}

fn text_of(v: &BTreeMap<String, Value>, k: &str) -> String {
    match v.get(k) {
        Some(Value::Str(s) | Value::Word(s)) => s.clone(),
        _ => String::new(),
    }
}

fn list(v: &BTreeMap<String, Value>, k: &str) -> Vec<String> {
    match v.get(k) {
        Some(Value::List(l)) => l
            .iter()
            .map(|x| match x {
                Value::Str(s) | Value::Word(s) => s.clone(),
                Value::Num(n) if n.fract() == 0.0 => format!("{}", *n as i64),
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn need(s: String, what: &str) -> Result<String, String> {
    if s.is_empty() {
        Err(format!("{what} is not set"))
    } else {
        Ok(s)
    }
}

fn check(
    v: &BTreeMap<String, Value>,
    n: &str,
    at: &dyn Fn(&str) -> String,
) -> Result<CheckSpec, String> {
    let s = |k: &str| text_of(v, &at(k));
    let auth = Some(s("auth_env")).filter(|a| !a.is_empty());
    let url = || need(s("url"), &at("url"));
    let probe = match s("kind").as_str() {
        "http" => {
            let u = url()?;
            plain_http(&u)?;
            let expect = list(v, &at("expect"))
                .iter()
                .map(|x| {
                    x.parse::<u16>()
                        .map_err(|_| format!("{}: {x} is not a status", at("expect")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Probe::Http {
                url: u,
                expect,
                auth,
            }
        }
        "db-write" => Probe::DbWrite {
            url: url()?,
            db: need(s("db"), &at("db"))?,
            key: s("key"),
            auth,
        },
        "db-progress" => Probe::DbProgress {
            url: url()?,
            db: need(s("db"), &at("db"))?,
            prefix: s("prefix"),
            auth,
            stale: positive(int(v, &at("stale_after")), &at("stale_after"))?,
        },
        "pid" => Probe::Pid(need(s("path"), &at("path"))?.into()),
        "file-age" => Probe::FileAge(
            need(s("path"), &at("path"))?.into(),
            positive(int(v, &at("max_age")), &at("max_age"))?,
        ),
        "disk-free" => Probe::DiskFree(
            need(s("path"), &at("path"))?.into(),
            positive(int(v, &at("min_free")), &at("min_free"))?,
        ),
        "job" => Probe::Job(need(s("job"), &at("job"))?, int(v, &at("stale_after"))),
        _ => {
            let run = list(v, &at("run"));
            if run.is_empty() {
                return Err(format!("{} is not set", at("run")));
            }
            Probe::Command(run)
        }
    };
    if let Probe::DbWrite { url, .. } | Probe::DbProgress { url, .. } = &probe {
        plain_http(url)?;
    }
    Ok(CheckSpec {
        name: n.into(),
        probe,
        timeout: int(v, &at("timeout")).max(1),
        every: int(v, &at("every")),
        fail_after: (int(v, &at("fail_after")) as u32).max(1),
        repeat: int(v, &at("repeat")),
        notify: list(v, &at("notify")),
    })
}

fn positive(x: u64, what: &str) -> Result<u64, String> {
    if x == 0 {
        Err(format!("{what} must be set above 0"))
    } else {
        Ok(x)
    }
}

fn notify(
    v: &BTreeMap<String, Value>,
    n: &str,
    at: &dyn Fn(&str) -> String,
) -> Result<NotifySpec, String> {
    let s = |k: &str| text_of(v, &at(k));
    let channel = match s("kind").as_str() {
        "command" => {
            let run = list(v, &at("run"));
            if run.is_empty() {
                return Err(format!("{} is not set", at("run")));
            }
            Channel::Command(run)
        }
        "http" => {
            let u = need(s("url"), &at("url"))?;
            plain_http(&u)?;
            Channel::Http(u, Some(s("auth_env")).filter(|a| !a.is_empty()))
        }
        _ => Channel::File(need(s("path"), &at("path"))?.into()),
    };
    let detail = !matches!(v.get(&at("detail")), Some(Value::Bool(false)));
    let text = Wording {
        firing: s("text.firing"),
        repeat: s("text.repeat"),
        recovered: s("text.recovered"),
        title_firing: s("title.firing"),
        title_repeat: s("title.repeat"),
        title_recovered: s("title.recovered"),
        title_many: s("title.many"),
    };
    let probe: Vec<(&str, String)> = NOTICE_VARS.iter().map(|k| (*k, "x".into())).collect();
    for (k, t) in [
        ("text.firing", &text.firing),
        ("text.repeat", &text.repeat),
        ("text.recovered", &text.recovered),
        ("title.firing", &text.title_firing),
        ("title.repeat", &text.title_repeat),
        ("title.recovered", &text.title_recovered),
    ] {
        fill(t, &probe).map_err(|m| format!("{}: {m}", at(k)))?;
    }
    let probe: Vec<(&str, String)> = MANY_VARS.iter().map(|k| (*k, "x".into())).collect();
    fill(&text.title_many, &probe).map_err(|m| format!("{}: {m}", at("title.many")))?;
    Ok(NotifySpec {
        name: n.into(),
        channel,
        detail,
        text,
    })
}

fn job(
    v: &BTreeMap<String, Value>,
    n: &str,
    at: &dyn Fn(&str) -> String,
) -> Result<JobSpec, String> {
    let run = list(v, &at("run"));
    if run.is_empty() {
        return Err(format!("{} is not set", at("run")));
    }
    let every = positive(int(v, &at("every")), &at("every"))?;
    let log = Some(text_of(v, &at("log")))
        .filter(|l| !l.is_empty())
        .map(PathBuf::from);
    Ok(JobSpec {
        name: n.into(),
        run,
        every,
        timeout: int(v, &at("timeout")),
        log,
    })
}

// ---------------------------------------------------------------- probes

/// What one run of a check found.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub ok: bool,
    pub detail: String,
    /// db-progress: the head or count read.
    pub value: Option<u64>,
}

impl Sample {
    fn ok(detail: impl Into<String>) -> Sample {
        Sample {
            ok: true,
            detail: detail.into(),
            value: None,
        }
    }
    fn fail(detail: impl Into<String>) -> Sample {
        Sample {
            ok: false,
            detail: one_line(&detail.into(), 200),
            value: None,
        }
    }
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max).collect();
    if flat.chars().count() > max {
        out.push('…');
    }
    out
}

fn plain_http(url: &str) -> Result<(), String> {
    if url.starts_with("http://") {
        Ok(())
    } else {
        Err(format!(
            "{url}: only http:// addresses are read here (use a command for https)"
        ))
    }
}

pub(crate) fn auth_header(env: Option<&str>) -> Result<Option<String>, String> {
    let Some(name) = env else { return Ok(None) };
    match std::env::var(name) {
        Ok(v) if v.contains(':') => Ok(Some(format!(
            "Basic {}",
            crate::json::base64_encode(v.as_bytes())
        ))),
        Ok(_) => Err(format!("{name} is not user:password")),
        Err(_) => Err(format!("{name} is not set")),
    }
}

/// One HTTP/1.1 request over a plain connection: status and body.
pub fn http_request(
    method: &str,
    url: &str,
    auth: Option<&str>,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("only http:// addresses")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr_text = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    let addr = addr_text
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host}: no address"))?;
    let mut s = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {}\r\n", one_line(v, 400)));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())
        .map_err(|e| format!("send: {e}"))?;
    s.write_all(body).map_err(|e| format!("send: {e}"))?;
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(format!("read: {e}")),
        }
        if Instant::now() > deadline || buf.len() > 4 << 20 {
            break;
        }
    }
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no answer")?;
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .ok_or("no status")?;
    let mut body = buf[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = unchunk(&body);
    }
    Ok((status, body))
}

fn unchunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[..i]).trim(), 16).unwrap_or(0);
        if n == 0 || b.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + n]);
        b = &b[(i + 4 + n).min(b.len())..];
    }
    out
}

fn status_detail(status: u16, body: &[u8]) -> String {
    format!(
        "http {status}: {}",
        one_line(&String::from_utf8_lossy(body), 160)
    )
}

/// The number after `"field":` in a JSON answer.
fn json_num(body: &[u8], field: &str) -> Option<u64> {
    let t = String::from_utf8_lossy(body);
    let i = t.find(&format!("\"{field}\":"))? + field.len() + 3;
    t[i..]
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Run one probe. `progress` is what a db-progress check last saw: the
/// value and when it last changed.
pub fn probe(c: &CheckSpec, now: u64, progress: Option<(u64, u64)>, jobs: &JobView) -> Sample {
    let t = Duration::from_secs(c.timeout);
    match &c.probe {
        Probe::Http { url, expect, auth } => {
            let a = match auth_header(auth.as_deref()) {
                Ok(a) => a,
                Err(e) => return Sample::fail(e),
            };
            match http_request("GET", url, a.as_deref(), &[], b"", t) {
                Ok((s, _)) if expect.contains(&s) => Sample::ok(format!("http {s}")),
                Ok((s, b)) => Sample::fail(status_detail(s, &b)),
                Err(e) => Sample::fail(e),
            }
        }
        Probe::DbWrite { url, db, key, auth } => db_write(url, db, key, auth.as_deref(), now, t),
        Probe::DbProgress {
            url,
            db,
            prefix,
            auth,
            stale,
        } => {
            let a = match auth_header(auth.as_deref()) {
                Ok(a) => a,
                Err(e) => return Sample::fail(e),
            };
            let (route, field) = if prefix.is_empty() {
                ("head".to_string(), "head")
            } else {
                (
                    format!("count?prefix={}", crate::http::enc(prefix)),
                    "count",
                )
            };
            let got = http_request(
                "GET",
                &format!("{url}/db/{db}/{route}"),
                a.as_deref(),
                &[],
                b"",
                t,
            );
            let value = match got {
                Ok((200, b)) => match json_num(&b, field) {
                    Some(v) => v,
                    None => return Sample::fail(format!("no {field} in the answer")),
                },
                Ok((s, b)) => return Sample::fail(status_detail(s, &b)),
                Err(e) => return Sample::fail(e),
            };
            let changed = match progress {
                Some((v, at)) if v == value => at,
                _ => now,
            };
            let age = now.saturating_sub(changed);
            let mut s = if age <= *stale {
                Sample::ok(format!("{field} {value}"))
            } else {
                Sample::fail(format!(
                    "{field} {value}, unchanged for {age} s (limit {stale} s)"
                ))
            };
            s.value = Some(value);
            s
        }
        Probe::Pid(path) => pid_alive(path),
        Probe::FileAge(path, max) => match std::fs::metadata(path).and_then(|m| m.modified()) {
            Ok(m) => {
                let age = SystemTime::now()
                    .duration_since(m)
                    .map_or(0, |d| d.as_secs());
                if age <= *max {
                    Sample::ok(format!("changed {age} s ago"))
                } else {
                    Sample::fail(format!("unchanged for {age} s (limit {max} s)"))
                }
            }
            Err(e) => Sample::fail(format!("{}: {e}", path.display())),
        },
        Probe::DiskFree(path, min) => match crate::diskguard::free_bytes(path) {
            Some(f) if f >= *min => Sample::ok(format!("{f} bytes free")),
            Some(f) => Sample::fail(format!("{f} bytes free (want {min})")),
            None => Sample::fail("free space unknown on this system"),
        },
        Probe::Job(name, stale) => jobs.sample(name, *stale, now),
        Probe::Command(run) => match run_program(run, t, None) {
            Ok(r) if r.code == Some(0) => Sample::ok("exit 0"),
            Ok(r) => Sample::fail(format!("{}: {}", r.verdict(), one_line(&r.tail(), 160))),
            Err(e) => Sample::fail(e),
        },
    }
}

fn db_write(url: &str, db: &str, key: &str, auth: Option<&str>, now: u64, t: Duration) -> Sample {
    let a = match auth_header(auth) {
        Ok(a) => a,
        Err(e) => return Sample::fail(e),
    };
    let nonce = format!("{now}-{}", std::process::id());
    let ev = [Event::upsert(
        key,
        nonce.as_bytes(),
        &format!("watch-{nonce}"),
    )];
    let body = crate::dbserve::encode_events(&ev);
    let ct = [("Content-Type", crate::dbserve::EVENTS)];
    match http_request(
        "POST",
        &format!("{url}/db/{db}/append"),
        a.as_deref(),
        &ct,
        &body,
        t,
    ) {
        Ok((200, _)) => {}
        Ok((s, b)) => return Sample::fail(format!("write: {}", status_detail(s, &b))),
        Err(e) => return Sample::fail(format!("write: {e}")),
    }
    let get = format!("{url}/db/{db}/get?key={}", crate::http::enc(key));
    match http_request("GET", &get, a.as_deref(), &[], b"", t) {
        Ok((200, b)) if b == nonce.as_bytes() => Sample::ok("written and read back"),
        Ok((200, _)) => Sample::fail("read back another value"),
        Ok((s, b)) => Sample::fail(format!("read back: {}", status_detail(s, &b))),
        Err(e) => Sample::fail(format!("read back: {e}")),
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn pid_alive(path: &Path) -> Sample {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return Sample::fail(format!("{}: {e}", path.display())),
    };
    let Ok(pid) = text.trim().parse::<i32>() else {
        return Sample::fail("the pid file holds no pid");
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    let eperm = std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if r == 0 || eperm {
        Sample::ok(format!("pid {pid} alive"))
    } else {
        Sample::fail(format!("pid {pid} is gone"))
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn pid_alive(_: &Path) -> Sample {
    Sample::fail("pid checks run on Linux and macOS only")
}

// ---------------------------------------------------------------- programs

/// How a program ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Ran {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub seconds: f64,
    pub output: Vec<u8>,
}

impl Ran {
    fn verdict(&self) -> String {
        match (self.timed_out, self.code) {
            (true, _) => "timed out".into(),
            (_, Some(c)) => format!("exit {c}"),
            _ => "killed by a signal".into(),
        }
    }
    fn tail(&self) -> String {
        let s = String::from_utf8_lossy(&self.output);
        let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(3)..].join(" | ")
    }
}

/// Run `argv` (no shell), with `env` and stdin text for a notification,
/// killed after `timeout`; its output (stdout then stderr) is kept.
pub fn run_program(
    argv: &[String],
    timeout: Duration,
    notice: Option<(&[(&str, String)], &str)>,
) -> Result<Ran, String> {
    let started = Instant::now();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if notice.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    if let Some((env, _)) = notice {
        for (k, v) in env {
            cmd.env(k, v);
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", argv[0]))?;
    if let (Some((_, text)), Some(mut stdin)) = (notice, child.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
    }
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut out);
            }
            out
        })
    };
    let out = pipe(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let err = pipe(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let mut timed_out = false;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break s,
            None if started.elapsed() > timeout => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().map_err(|e| e.to_string())?;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let mut output = out.join().unwrap_or_default();
    output.extend(err.join().unwrap_or_default());
    Ok(Ran {
        code: status.code(),
        timed_out,
        seconds: started.elapsed().as_secs_f64(),
        output,
    })
}

// ---------------------------------------------------------------- state

/// The jobs' state as checks read it: place and last success.
#[derive(Default)]
pub struct JobView {
    pub place: HashMap<String, String>,
    pub last_ok: HashMap<String, u64>,
    pub started: HashMap<String, u64>,
    /// Jobs whose last finished run failed. A run that is under way keeps
    /// the last verdict, so a job that fails each run does not clear its
    /// alert each time it starts again (E784).
    pub failed: std::collections::HashSet<String>,
}

impl JobView {
    fn sample(&self, name: &str, stale: u64, now: u64) -> Sample {
        let place = self.place.get(name).map_or("ready", String::as_str);
        if self.failed.contains(name) {
            return Sample::fail(format!("job {name}: its last run failed"));
        }
        if stale > 0 {
            // Never run since the watcher started: count from its start.
            let ok = self
                .last_ok
                .get(name)
                .or(self.started.get(name))
                .copied()
                .unwrap_or(now);
            let age = now.saturating_sub(ok);
            if age > stale {
                return Sample::fail(format!(
                    "job {name}: no successful run for {age} s (limit {stale} s)"
                ));
            }
        }
        Sample::ok(format!("job {name}: {place}"))
    }
}

/// One check's alert state, kept in memory first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Alert {
    pub place: String,
    pub strikes: u32,
    pub since: u64,
    pub detail: String,
    pub last_sent: u64,
}

/// A message for the notify channels.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub check: String,
    /// `firing`, `recovered` or `repeat`.
    pub state: &'static str,
    pub detail: String,
    pub since: u64,
    /// When the notice was made; for `recovered`, when the check came back.
    pub at: u64,
    pub channels: Vec<String>,
}

/// Apply one sample to an alert; returns the notice it calls for.
pub fn step(a: &mut Alert, c: &CheckSpec, s: &Sample, now: u64) -> Option<Notice> {
    let notice = |state, a: &Alert| Notice {
        check: c.name.clone(),
        state,
        detail: a.detail.clone(),
        since: a.since,
        at: now,
        channels: c.notify.clone(),
    };
    a.detail = s.detail.clone();
    if s.ok {
        a.strikes = 0;
        let was = std::mem::replace(&mut a.place, "ok".into());
        if was == "firing" {
            let n = notice("recovered", a);
            a.since = now;
            return Some(n);
        }
        if was != "ok" {
            a.since = now;
        }
        return None;
    }
    a.strikes += 1;
    if a.place == "ok" || a.place.is_empty() {
        a.place = "failing".into();
        a.since = now;
    }
    if a.place == "failing" && a.strikes >= c.fail_after {
        a.place = "firing".into();
        a.last_sent = now;
        return Some(notice("firing", a));
    }
    if a.place == "firing" && c.repeat > 0 && now.saturating_sub(a.last_sent) >= c.repeat {
        a.last_sent = now;
        return Some(notice("repeat", a));
    }
    None
}

/// The shortest run of transitions moving a token from `from` to `to` in a
/// net whose transitions each take one colored input and give one output.
fn path(net: &Net, from: &str, to: &str) -> Option<Vec<String>> {
    let mut seen = vec![from.to_string()];
    let mut queue = VecDeque::from([(from.to_string(), Vec::new())]);
    while let Some((at, how)) = queue.pop_front() {
        if at == to {
            return Some(how);
        }
        for t in &net.transitions {
            let (Some(i), Some(o)) = (t.inputs.first(), t.outputs.first()) else {
                continue;
            };
            if i.place == at && !seen.contains(&o.place) {
                seen.push(o.place.clone());
                let mut h = how.clone();
                h.push(t.name.clone());
                queue.push_back((o.place.clone(), h));
            }
        }
    }
    None
}

/// The watcher's record: two nets and a few keys on one database.
pub struct Record<S: Store> {
    pub repo: Repo<S>,
    pub db: Db,
    pub alerts: Net,
    pub jobs: Net,
    reference: String,
    seq: u64,
    dirty: bool,
}

impl<S: Store> Record<S> {
    pub fn open(mut repo: Repo<S>, reference: &str) -> Result<Record<S>, Error> {
        let alerts = Net::parse(ALERT_NET)?;
        let jobs = Net::parse(JOB_NET)?;
        let db = match repo.resolve(reference) {
            Ok(c) => repo.db_at(&c)?,
            Err(_) => {
                let db = repo.db_empty()?;
                let db = repo.net_init_sum(&db, &alerts)?;
                repo.net_init_sum(&db, &jobs)?
            }
        };
        Ok(Record {
            repo,
            db,
            alerts,
            jobs,
            reference: reference.into(),
            seq: 0,
            dirty: false,
        })
    }

    /// The place `token` holds in `net`, if any.
    pub fn place(&self, net: &Net, token: &str) -> Result<Option<String>, Error> {
        for p in &net.places {
            let k = format!("net/{}/m/{}/{token}", net.name, p.name);
            if let Some(v) = self.repo.db_get(&self.db, &k)?
                && v != b"0"
            {
                return Ok(Some(p.name.clone()));
            }
        }
        Ok(None)
    }

    fn fire(
        &mut self,
        jobs: bool,
        t: &str,
        token: &str,
        output: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.seq += 1;
        let key = format!("{t}-{token}-{}-{}", now_secs(), self.seq);
        let net = if jobs { &self.jobs } else { &self.alerts };
        let (db, _) = match output {
            Some(o) => self
                .repo
                .net_fire_output(&self.db, net, t, Some(token), &key, o)?,
            None => self.repo.net_fire(&self.db, net, t, Some(token), &key)?,
        };
        self.db = db;
        self.dirty = true;
        Ok(())
    }

    /// Move `token` to `to`, adding it first if the net has none; the
    /// last firing carries `output`.
    pub fn bring(&mut self, jobs: bool, token: &str, to: &str, output: &[u8]) -> Result<(), Error> {
        let net = if jobs { &self.jobs } else { &self.alerts };
        let first = if jobs { "ready" } else { "ok" };
        let at = match self.place(net, token)? {
            Some(p) => p,
            None => {
                self.fire(jobs, "add", token, None)?;
                first.to_string()
            }
        };
        let net = if jobs { &self.jobs } else { &self.alerts };
        let steps =
            path(net, &at, to).ok_or_else(|| Error::Exec(format!("no way from {at} to {to}")))?;
        let n = steps.len();
        for (i, t) in steps.iter().enumerate() {
            self.fire(jobs, t, token, (i + 1 == n).then_some(output))?;
        }
        Ok(())
    }

    pub fn put(&mut self, key: &str, value: &str) -> Result<(), Error> {
        if self.repo.db_get(&self.db, key)?.as_deref() == Some(value.as_bytes()) {
            return Ok(());
        }
        self.seq += 1;
        let idem = format!("{key}@{}-{}", now_secs(), self.seq);
        self.db = self
            .repo
            .db_append(&self.db, &[Event::upsert(key, value.as_bytes(), &idem)])?;
        self.dirty = true;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self
            .repo
            .db_get(&self.db, key)?
            .map(|v| String::from_utf8_lossy(&v).into()))
    }

    pub fn commit(&mut self, message: &str) -> Result<bool, Error> {
        if !self.dirty {
            return Ok(false);
        }
        self.repo.db_commit(&self.reference, &self.db, message)?;
        self.dirty = false;
        Ok(true)
    }
}

/// Evidence kept as a firing's output.
fn evidence(a: &Alert, now: u64) -> Vec<u8> {
    format!(
        "{{\"at\":{now},\"strikes\":{},\"since\":{},\"detail\":{}}}",
        a.strikes,
        a.since,
        quote(&a.detail)
    )
    .into_bytes()
}

// ---------------------------------------------------------------- delivery

/// How long from `from` to `to`, in whole minutes rounded up, or hours
/// and minutes.
fn took(from: u64, to: u64) -> String {
    let m = to.saturating_sub(from).div_ceil(60);
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// The values a notice's templates can name.
fn notice_vars(spec: &WatchSpec, n: &Notice, detail: bool) -> Vec<(&'static str, String)> {
    let date = |t: u64| crate::live::iso_date(UNIX_EPOCH + Duration::from_secs(t));
    vec![
        ("watch", spec.name.clone()),
        ("check", n.check.clone()),
        ("state", n.state.to_string()),
        (
            "detail",
            if detail {
                n.detail.clone()
            } else {
                String::new()
            },
        ),
        ("since", date(n.since)),
        ("at", date(n.at)),
        ("took", took(n.since, n.at)),
    ]
}

/// One notice as a line, from the channel's template for its state.
pub(crate) fn notice_line(spec: &WatchSpec, n: &Notice, ch: &NotifySpec) -> String {
    let vars = notice_vars(spec, n, ch.detail);
    // Templates are checked when the spec is read; a failure here is a
    // channel made in code with a bad one, so say what it was.
    fill(ch.text.line(n.state), &vars).unwrap_or_else(|e| format!("{} {}: {e}", n.check, n.state))
}

/// The title and message for what one tick has for one channel. Several
/// notices go as one message (an outage that fails five checks at once is
/// one push, not five; E784): the `title.many` template and one line each.
fn summary(spec: &WatchSpec, ns: &[Notice], ch: &NotifySpec) -> (String, String) {
    let lines: Vec<String> = ns.iter().map(|n| notice_line(spec, n, ch)).collect();
    let title = if let [n] = ns {
        fill(ch.text.title(n.state), &notice_vars(spec, n, ch.detail))
    } else {
        let failing = ns.iter().filter(|n| n.state != "recovered").count();
        let vars = [
            ("watch", spec.name.clone()),
            ("failing", failing.to_string()),
            ("recovered", (ns.len() - failing).to_string()),
        ];
        fill(&ch.text.title_many, &vars)
    };
    (
        title.unwrap_or_else(|e| format!("{}: {e}", spec.name)),
        lines.join("\n"),
    )
}

fn deliver(spec: &WatchSpec, ns: &[Notice], ch: &NotifySpec) -> Result<(), String> {
    let t = Duration::from_secs(20);
    match &ch.channel {
        Channel::File(p) => {
            let mut text = String::new();
            for n in ns {
                text.push_str(&format!(
                    "{{\"at\":{},\"watch\":{},\"check\":{},\"state\":{},\"since\":{},\"message\":{}}}\n",
                    now_secs(),
                    quote(&spec.name),
                    quote(&n.check),
                    quote(n.state),
                    n.since,
                    quote(&notice_line(spec, n, ch))
                ));
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| format!("{}: {e}", p.display()))
        }
        Channel::Command(run) => {
            let (title, message) = summary(spec, ns, ch);
            let checks: Vec<&str> = ns.iter().map(|n| n.check.as_str()).collect();
            let state = if ns.iter().any(|n| n.state != "recovered") {
                "firing"
            } else {
                "recovered"
            };
            let env = [
                ("IKAM_WATCH_TITLE", title),
                ("IKAM_WATCH_MESSAGE", message.clone()),
                ("IKAM_WATCH_CHECK", checks.join(",")),
                ("IKAM_WATCH_STATE", state.to_string()),
            ];
            let r = run_program(run, t, Some((&env, &message)))?;
            if r.code == Some(0) {
                Ok(())
            } else {
                Err(r.verdict())
            }
        }
        Channel::Http(url, auth) => {
            let (title, message) = summary(spec, ns, ch);
            let a = auth_header(auth.as_deref())?;
            match http_request(
                "POST",
                url,
                a.as_deref(),
                &[("Title", &title)],
                message.as_bytes(),
                t,
            )? {
                (s, _) if (200..300).contains(&s) => Ok(()),
                (s, b) => Err(status_detail(s, &b)),
            }
        }
    }
}

// ---------------------------------------------------------------- the loop

/// A job run's result, sent back from its thread.
struct Done {
    job: String,
    ran: Result<Ran, String>,
}

pub struct Watcher<S: Store> {
    pub spec: WatchSpec,
    pub rec: Record<S>,
    pub alerts: BTreeMap<String, Alert>,
    pub jobs: JobView,
    progress: HashMap<String, (u64, u64)>,
    next_check: HashMap<String, u64>,
    next_job: HashMap<String, u64>,
    outbox: Vec<(Notice, String)>,
    store_error: Option<String>,
    /// The notice feed and its readers' cursors (E961).
    pub subs: crate::watchsub::Subs,
    /// What the read endpoint answers from (E964).
    pub view: Option<std::sync::Arc<std::sync::Mutex<crate::watchfeed::View>>>,
}

impl<S: Store> Watcher<S> {
    /// Read the record's state into memory. A job left `running` by a
    /// watcher that stopped is marked failed.
    pub fn open(spec: WatchSpec, repo: Repo<S>) -> Result<Watcher<S>, Error> {
        let mut rec = Record::open(repo, &spec.reference)?;
        let now = now_secs();
        let mut alerts = BTreeMap::new();
        for c in &spec.checks {
            let place = rec
                .place(&rec.alerts.clone(), &c.name)?
                .unwrap_or_else(|| "ok".into());
            let num = |k: &str| -> Result<u64, Error> {
                Ok(rec
                    .get(&format!("w/{k}/{}", c.name))?
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0))
            };
            let a = Alert {
                place,
                strikes: num("strikes")? as u32,
                since: num("since")?,
                // A check already firing counts as just sent, so `repeat`
                // waits its whole time after a restart.
                last_sent: now,
                ..Alert::default()
            };
            alerts.insert(c.name.clone(), a);
        }
        let mut progress = HashMap::new();
        for c in &spec.checks {
            if let Some(v) = rec.get(&format!("w/progress/{}", c.name))?
                && let Some((a, b)) = v.split_once(' ')
                && let (Ok(a), Ok(b)) = (a.parse(), b.parse())
            {
                progress.insert(c.name.clone(), (a, b));
            }
        }
        let mut jobs = JobView::default();
        for j in &spec.jobs {
            let mut place = rec
                .place(&rec.jobs.clone(), &j.name)?
                .unwrap_or_else(|| "ready".into());
            if place == "running" {
                rec.bring(
                    true,
                    &j.name,
                    "failed",
                    b"{\"verdict\":\"the watcher stopped during the run\"}",
                )?;
                place = "failed".into();
            }
            if place == "failed" {
                jobs.failed.insert(j.name.clone());
            }
            jobs.place.insert(j.name.clone(), place);
            jobs.started.insert(j.name.clone(), now);
            if let Some(v) = rec
                .get(&format!("w/job-ok/{}", j.name))?
                .and_then(|v| v.parse().ok())
            {
                jobs.last_ok.insert(j.name.clone(), v);
            }
        }
        let mut subs = crate::watchsub::Subs::load(&spec, &rec)?;
        subs.write(&mut rec)?;
        let view = match &spec.feed {
            Some(f) => {
                let mut v = crate::watchfeed::View::default();
                v.update(&crate::watchsub::recent(&rec, f.keep)?, &alerts, f.keep);
                Some(std::sync::Arc::new(std::sync::Mutex::new(v)))
            }
            None => None,
        };
        rec.commit("watch: opened")?;
        Ok(Watcher {
            spec,
            rec,
            alerts,
            jobs,
            progress,
            next_check: HashMap::new(),
            next_job: HashMap::new(),
            outbox: Vec::new(),
            store_error: None,
            subs,
            view,
        })
    }

    /// Run the checks that are due (all of them with `all`), update the
    /// alerts and write them down; returns the notices to deliver.
    pub fn tick_checks(&mut self, now: u64, all: bool) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut changed = Vec::new();
        for c in self.spec.checks.clone() {
            if !all && self.next_check.get(&c.name).is_some_and(|t| *t > now) {
                continue;
            }
            self.next_check
                .insert(c.name.clone(), now + c.every.max(self.spec.every));
            let s = probe(&c, now, self.progress.get(&c.name).copied(), &self.jobs);
            if let Some(v) = s.value {
                let at = match self.progress.get(&c.name) {
                    Some((old, at)) if *old == v => *at,
                    _ => now,
                };
                self.progress.insert(c.name.clone(), (v, at));
            }
            let a = self.alerts.entry(c.name.clone()).or_default();
            let before = (a.place.clone(), a.strikes);
            if let Some(n) = step(a, &c, &s, now) {
                notices.push(n);
            }
            if before != (a.place.clone(), a.strikes) || s.value.is_some() {
                changed.push(c.name.clone());
            }
        }
        self.persist(&changed, now);
        notices
    }

    /// Bring the record level with memory for `names`; a store that fails
    /// raises the watcher's own `watch-state` alert. Nothing is committed
    /// until [`Watcher::save`].
    fn persist(&mut self, names: &[String], now: u64) {
        let r = self.write_alerts(names, now);
        self.note(r, now);
    }

    fn write_alerts(&mut self, names: &[String], now: u64) -> Result<(), Error> {
        for name in names {
            let a = self.alerts[name].clone();
            let at = self.rec.place(&self.rec.alerts.clone(), name)?;
            if at.as_deref() != Some(a.place.as_str()) {
                self.rec.bring(false, name, &a.place, &evidence(&a, now))?;
            }
            self.rec
                .put(&format!("w/strikes/{name}"), &a.strikes.to_string())?;
            self.rec
                .put(&format!("w/since/{name}"), &a.since.to_string())?;
            if let Some((v, t)) = self.progress.get(name) {
                self.rec
                    .put(&format!("w/progress/{name}"), &format!("{v} {t}"))?;
            }
        }
        Ok(())
    }

    /// Jobs whose place on record differs from memory (a write that failed)
    /// are moved there.
    fn write_jobs(&mut self) -> Result<(), Error> {
        for j in self.spec.jobs.clone() {
            let want = self.jobs.place[&j.name].clone();
            if self.rec.place(&self.rec.jobs.clone(), &j.name)?.as_deref() != Some(want.as_str()) {
                let out = b"{\"verdict\":\"recorded after the store came back\"}";
                self.rec.bring(true, &j.name, &want, out)?;
            }
        }
        Ok(())
    }

    /// A failed write raises `watch-state`; one that works says nothing
    /// until a commit does.
    fn note(&mut self, r: Result<(), Error>, now: u64) {
        if let Err(e) = r {
            self.store_result(Err(e.to_string()), now);
        }
    }

    /// Commit what changed since the last commit: at most one commit a tick
    /// (E782).
    pub fn save(&mut self, now: u64) {
        let r = self
            .subs
            .write(&mut self.rec)
            .and_then(|()| self.rec.commit(&format!("watch at {now}")).map(|_| ()));
        self.store_result(r.map_err(|e| e.to_string()), now);
    }

    fn store_result(&mut self, r: Result<(), String>, now: u64) {
        let all: Vec<String> = Vec::new();
        match (r, self.store_error.take()) {
            (Ok(()), None) => {}
            (Ok(()), Some(e)) => {
                // What memory holds and the record missed is written first;
                // the store counts as back once that is committed.
                let names: Vec<String> = self.alerts.keys().cloned().collect();
                let caught_up = self
                    .write_alerts(&names, now)
                    .and_then(|()| self.write_jobs())
                    .and_then(|()| self.subs.write(&mut self.rec))
                    .and_then(|()| self.rec.commit("watch: caught up").map(|_| ()));
                if caught_up.is_err() {
                    self.store_error = Some(e);
                    return;
                }
                say!("{} watch state: writes work again", crate::live::stamp());
                let n = Notice {
                    check: "watch-state".into(),
                    state: "recovered",
                    detail: e,
                    since: now,
                    at: now,
                    channels: all,
                };
                self.queue(n);
            }
            (Err(e), was) => {
                say!("{} watch state: {e}", crate::live::stamp());
                if was.is_none() {
                    let detail = one_line(&e, 200);
                    self.queue(Notice {
                        check: "watch-state".into(),
                        state: "firing",
                        detail,
                        since: now,
                        at: now,
                        channels: all,
                    });
                }
                self.store_error = Some(was.unwrap_or(e));
            }
        }
    }

    pub fn queue(&mut self, n: Notice) {
        self.subs.add(&self.spec, &n);
        for ch in &self.spec.notify {
            // A channel a subscription names takes digests, not each notice,
            // unless a check names it.
            let owned = self.spec.subscribe.iter().any(|s| s.via == ch.name);
            if (n.channels.is_empty() && !owned) || n.channels.contains(&ch.name) {
                self.outbox.push((n.clone(), ch.name.clone()));
            }
        }
    }

    /// Send what waits; what fails waits for the next tick (at most 200).
    pub fn flush(&mut self) -> usize {
        let pending = std::mem::take(&mut self.outbox);
        let mut left = Vec::new();
        for ch in &self.spec.notify {
            let mine: Vec<Notice> = pending
                .iter()
                .filter(|(_, c)| *c == ch.name)
                .map(|(n, _)| n.clone())
                .collect();
            if mine.is_empty() {
                continue;
            }
            if let Err(e) = deliver(&self.spec, &mine, ch) {
                say!("{} notify {}: {e}", crate::live::stamp(), ch.name);
                left.extend(mine.into_iter().map(|n| (n, ch.name.clone())));
            }
        }
        let n = left.len();
        left.drain(..n.saturating_sub(200));
        self.outbox = left;
        n
    }

    /// Show readers of the endpoint the new notices and the open checks
    /// (E964).
    pub fn publish(&self) {
        if let (Some(v), Some(f)) = (&self.view, &self.spec.feed) {
            let mut v = v.lock().unwrap_or_else(|p| p.into_inner());
            v.update(&self.subs.feed, &self.alerts, f.keep);
        }
    }

    /// Send the digests that are due (E961); returns how many went.
    pub fn flush_subs(&mut self, now: u64) -> usize {
        if !crate::watchsub::on(&self.spec) {
            return 0;
        }
        self.subs
            .flush(&self.spec, &self.alerts, now, &crate::watchsub::send)
    }

    /// Start each job that is due and not running.
    fn start_jobs(&mut self, now: u64, tx: &mpsc::Sender<Done>) {
        for j in self.spec.jobs.clone() {
            if self.next_job.get(&j.name).is_some_and(|t| *t > now)
                || self.jobs.place[&j.name] == "running"
            {
                continue;
            }
            self.next_job.insert(j.name.clone(), now + j.every);
            self.jobs.place.insert(j.name.clone(), "running".into());
            let r = self.rec.bring(true, &j.name, "running", b"");
            self.note(r, now);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let timeout = Duration::from_secs(if j.timeout > 0 { j.timeout } else { j.every });
                let ran = run_program(&j.run, timeout, None);
                if let (Some(log), Ok(r)) = (&j.log, &ran) {
                    let head = format!("--- {} {}\n", crate::live::stamp(), r.verdict());
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(log)
                        .and_then(|mut f| f.write_all(head.as_bytes()).and(f.write_all(&r.output)));
                }
                let _ = tx.send(Done { job: j.name, ran });
            });
        }
    }

    fn finish_job(&mut self, d: Done, now: u64) {
        let (ok, out) = match &d.ran {
            Ok(r) => {
                let tail = String::from_utf8_lossy(&r.output[r.output.len().saturating_sub(512)..])
                    .to_string();
                (
                    r.code == Some(0) && !r.timed_out,
                    format!(
                        "{{\"verdict\":{},\"seconds\":{:.1},\"tail\":{}}}",
                        quote(&r.verdict()),
                        r.seconds,
                        quote(&tail)
                    ),
                )
            }
            Err(e) => (false, format!("{{\"verdict\":{}}}", quote(e))),
        };
        let to = if ok { "ready" } else { "failed" };
        self.jobs.place.insert(d.job.clone(), to.into());
        if ok {
            self.jobs.failed.remove(&d.job);
        } else {
            self.jobs.failed.insert(d.job.clone());
        }
        if ok {
            self.jobs.last_ok.insert(d.job.clone(), now);
        }
        let r = (|| -> Result<(), Error> {
            self.rec.bring(true, &d.job, to, out.as_bytes())?;
            if ok {
                self.rec
                    .put(&format!("w/job-ok/{}", d.job), &now.to_string())?;
            }
            Ok(())
        })();
        self.note(r, now);
    }

    /// One turn: finished jobs recorded, due jobs started, due checks run,
    /// one commit, notices sent; then wait until a job finishes or
    /// something is due.
    fn turn(&mut self, tx: &mpsc::Sender<Done>, rx: &mpsc::Receiver<Done>) {
        let now = now_secs();
        while let Ok(d) = rx.try_recv() {
            self.finish_job(d, now);
        }
        self.start_jobs(now, tx);
        for n in self.tick_checks(now, false) {
            say!(
                "{} {} {}: {}",
                crate::live::stamp(),
                n.check,
                n.state,
                n.detail
            );
            self.queue(n);
        }
        self.save(now);
        self.publish();
        self.flush();
        self.flush_subs(now);
        let next = self
            .next_check
            .values()
            .chain(self.next_job.values())
            .min()
            .copied()
            .unwrap_or(now + self.spec.every);
        let until = Instant::now() + Duration::from_secs(next.saturating_sub(now_secs()).max(1));
        while Instant::now() < until {
            if let Ok(d) = rx.recv_timeout(Duration::from_secs(1)) {
                self.finish_job(d, now_secs());
                break;
            }
        }
    }

    pub fn status_json(&self) -> String {
        let checks: Vec<String> = self
            .alerts
            .iter()
            .map(|(k, a)| {
                format!(
                    "{}:{{\"state\":{},\"strikes\":{},\"since\":{}}}",
                    quote(k),
                    quote(&a.place),
                    a.strikes,
                    a.since
                )
            })
            .collect();
        let jobs: Vec<String> = self
            .spec
            .jobs
            .iter()
            .map(|j| {
                let ok = self
                    .jobs
                    .last_ok
                    .get(&j.name)
                    .map_or("null".into(), |t| t.to_string());
                format!(
                    "{}:{{\"state\":{},\"last_ok\":{ok}}}",
                    quote(&j.name),
                    quote(&self.jobs.place[&j.name])
                )
            })
            .collect();
        format!(
            "{{\"checks\":{{{}}},\"jobs\":{{{}}}}}",
            checks.join(","),
            jobs.join(",")
        )
    }
}

impl Watcher<PackStore> {
    /// Run forever. With `watch.squash_every`, the record's earlier
    /// versions are dropped and its packs compacted that often; every
    /// firing stays (E782).
    pub fn run(mut self) -> ! {
        let (tx, rx) = mpsc::channel();
        let every = self.spec.squash_every;
        let mut squash_at = now_secs() + every;
        loop {
            self.turn(&tx, &rx);
            if every > 0 && now_secs() >= squash_at {
                self = self.squash(now_secs());
                squash_at = now_secs() + every;
            }
        }
    }

    /// Drop the history before the record's head and what only it reached
    /// (as `ikam db squash` does for a database), then compact the packs.
    /// Reads stay the same. A failure raises `watch-state`.
    pub fn squash(mut self, now: u64) -> Self {
        self.save(now);
        let t = Instant::now();
        let Watcher {
            spec,
            rec,
            alerts,
            jobs,
            progress,
            next_check,
            next_job,
            outbox,
            store_error,
            subs,
            view,
        } = self;
        let Record {
            mut repo,
            db,
            alerts: an,
            jobs: jn,
            reference,
            seq,
            dirty,
        } = rec;
        let pruned = repo.squash_refs(&reference).and_then(|_| repo.gc());
        let mut store = repo.into_store();
        let packed = store.sync().and_then(|()| store.compact().map(|_| ()));
        let rec = Record {
            repo: Repo::new(store),
            db,
            alerts: an,
            jobs: jn,
            reference,
            seq,
            dirty,
        };
        let mut w = Watcher {
            spec,
            rec,
            alerts,
            jobs,
            progress,
            next_check,
            next_job,
            outbox,
            store_error,
            subs,
            view,
        };
        match pruned.and_then(|n| packed.map(|()| n)) {
            Ok(n) => say!(
                "{} watch: squashed, {n} objects dropped in {:.1} s",
                crate::live::stamp(),
                t.elapsed().as_secs_f64()
            ),
            Err(e) => w.store_result(Err(format!("squash: {e}")), now),
        }
        w
    }
}

/// The watcher's own store: a pack store (one append file, not a file per
/// object; E782), in a folder no other store uses. One process holds it.
pub(crate) fn open_store(dir: &str) -> Result<Repo<PackStore>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let empty = std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    if !empty && !crate::is_pack_store(dir) {
        return Err(format!(
            "{dir} holds another store: give `watch` a folder of its own with --store"
        ));
    }
    match PackStore::open(dir) {
        Ok(s) => Ok(Repo::new(s)),
        Err(Error::RefConflict(_)) => Err(format!(
            "{dir}: a watcher is running on this store; its outbox and log show what it sees"
        )),
        Err(e) => Err(format!("{dir}: {e}")),
    }
}

/// `ikam [--store DIR] watch SPEC [--once] | status | history`.
pub fn watch_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let usage = "usage: ikam [--store DIR] watch SPEC [--once | status | history]";
    let path = args.first().ok_or(usage)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let spec = parse(path, &text)?;
    let repo = open_store(store_dir)?;
    let mode = args.get(1).map(String::as_str);
    if mode == Some("history") {
        let rec = Record::open(repo, &spec.reference).map_err(|e| e.to_string())?;
        for net in [&rec.alerts, &rec.jobs] {
            for f in rec
                .repo
                .net_firings(&rec.db, &net.name)
                .map_err(|e| e.to_string())?
            {
                let out = match rec
                    .repo
                    .net_output(&rec.db, &net.name, &f.key)
                    .map_err(|e| e.to_string())?
                {
                    Some((_, b)) => String::from_utf8_lossy(&b).to_string(),
                    None => "null".into(),
                };
                println!(
                    "{{\"net\":{},\"key\":{},\"transition\":{},\"token\":{},\"output\":{}}}",
                    quote(&net.name),
                    quote(&f.key),
                    quote(&f.transition),
                    quote(f.token.as_deref().unwrap_or("")),
                    if out == "null" { out } else { quote(&out) }
                );
            }
        }
        return Ok(());
    }
    say!(
        "{} watch spec {path} locked as {}",
        crate::live::stamp(),
        spec.lock.to_hex()
    );
    let mut w = Watcher::open(spec, repo).map_err(|e| e.to_string())?;
    match mode {
        Some("status") => println!("{}", w.status_json()),
        Some("--once") => {
            let now = now_secs();
            for n in w.tick_checks(now, true) {
                w.queue(n);
            }
            w.save(now);
            w.flush();
            w.flush_subs(now);
            w.save(now);
            println!("{}", w.status_json());
            if w.alerts.values().any(|a| a.place == "firing") {
                return Err("a check is firing".into());
            }
        }
        None => {
            if let (Some(f), Some(v)) = (&w.spec.feed, &w.view) {
                crate::watchfeed::start(f, &w.spec.name, v.clone())?;
            }
            w.run()
        }
        Some(m) => return Err(format!("{m}: {usage}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn spec_text(body: &str) -> String {
        format!("apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: t\nspec:\n{body}")
    }

    /// A server answering every request with `status` and `body`, counting.
    fn stub(
        status: u16,
        body: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = n.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut b = [0u8; 4096];
                let _ = s.read(&mut b);
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, n)
    }

    #[test]
    fn a_spec_names_its_checks_jobs_and_channels_and_refuses_what_it_does_not_know() {
        let w = parse(
            "w.yaml",
            &spec_text(
                "  watch:\n    every: 30\n    check:\n      reads:\n        kind: http\n        url: http://127.0.0.1:1/db/\n        expect: [200, 204]\n        auth_env: X_AUTH\n      runs:\n        kind: job\n        job: collect\n        stale_after: 600\n        notify: [out]\n    job:\n      collect:\n        run: [/bin/true, a]\n        every: 900\n    notify:\n      out:\n        kind: file\n        path: alerts.jsonl\n        detail: false\n",
            ),
        )
        .unwrap();
        assert_eq!((w.every, w.reference.as_str()), (30, "watch/t"));
        assert_eq!(
            w.checks[0].probe,
            Probe::Http {
                url: "http://127.0.0.1:1/db/".into(),
                expect: vec![200, 204],
                auth: Some("X_AUTH".into())
            }
        );
        assert_eq!(
            (w.checks[0].fail_after, w.checks[1].notify.clone()),
            (2, vec!["out".to_string()])
        );
        assert_eq!(w.jobs[0].run, vec!["/bin/true".to_string(), "a".into()]);
        assert!(!w.notify[0].detail);
        for bad in [
            "  watch:\n    check:\n      a:\n        kind: http\n        url: https://x/\n",
            "  watch:\n    check:\n      a:\n        kind: http\n        nope: 1\n        url: http://x/\n",
            "  watch:\n    check:\n      a:\n        url: http://x/\n",
            "  watch:\n    check:\n      a:\n        kind: job\n        job: none\n",
            "  watch:\n    check:\n      a:\n        kind: db-progress\n        url: http://x\n        db: d\n",
            "  watch:\n    check:\n      a:\n        kind: pid\n        path: p\n        notify: [nobody]\n",
            "  watch:\n    job:\n      a:\n        every: 10\n",
            "  watch:\n    nonsense: 1\n",
        ] {
            assert!(parse("w.yaml", &spec_text(bad)).is_err(), "{bad}");
        }
    }

    fn check(name: &str, fail_after: u32, repeat: u64) -> CheckSpec {
        CheckSpec {
            name: name.into(),
            probe: Probe::Pid("p".into()),
            timeout: 1,
            every: 0,
            fail_after,
            repeat,
            notify: vec![],
        }
    }

    #[test]
    fn an_alert_fires_after_its_failures_in_a_row_recovers_on_ok_and_repeats_if_asked() {
        let c = check("c", 2, 300);
        let (ok, bad) = (Sample::ok("fine"), Sample::fail("broken"));
        let mut a = Alert {
            place: "ok".into(),
            ..Alert::default()
        };
        assert_eq!(step(&mut a, &c, &bad, 10), None);
        assert_eq!((a.place.as_str(), a.strikes), ("failing", 1));
        assert_eq!(step(&mut a, &c, &ok, 20), None);
        assert_eq!(a.place, "ok");
        assert_eq!(step(&mut a, &c, &bad, 30), None);
        let n = step(&mut a, &c, &bad, 40).unwrap();
        assert_eq!(
            (n.state, n.since, n.detail.as_str()),
            ("firing", 30, "broken")
        );
        assert_eq!(step(&mut a, &c, &bad, 100), None);
        assert_eq!(step(&mut a, &c, &bad, 340).unwrap().state, "repeat");
        let r = step(&mut a, &c, &ok, 400).unwrap();
        assert_eq!((r.state, r.since, r.at), ("recovered", 30, 400));
        assert_eq!((a.place.as_str(), a.since), ("ok", 400));
        assert_eq!(took(0, 59), "1 min");
        assert_eq!(took(0, 3600), "1 h");
        assert_eq!(took(0, 7500), "2 h 5 min");
    }

    #[test]
    fn a_channel_says_what_its_spec_says() {
        let w = parse(
            "w.yaml",
            &spec_text(
                "  watch:\n    check:\n      reads:\n        kind: pid\n        path: p\n    notify:\n      plain:\n        kind: file\n        path: a.jsonl\n      short:\n        kind: file\n        path: b.jsonl\n        detail: false\n      own:\n        kind: file\n        path: c.jsonl\n        text:\n          recovered: \"{{ok}} {check} back, down {took}\"\n        title:\n          many: \"{failing} bad, {recovered} good\"\n",
            ),
        )
        .unwrap();
        let ch = |name: &str| w.notify.iter().find(|c| c.name == name).unwrap();
        assert_eq!(
            ch("plain").text,
            Wording::defaults(),
            "unset keys take the defaults"
        );
        let fire = Notice {
            check: "reads".into(),
            state: "firing",
            detail: "http 500".into(),
            since: 0,
            at: 0,
            channels: vec![],
        };
        let back = Notice {
            state: "recovered",
            detail: "http 200".into(),
            at: 370,
            ..fire.clone()
        };
        let t0 = crate::live::iso_date(UNIX_EPOCH);
        assert_eq!(
            notice_line(&w, &fire, ch("plain")),
            format!("reads failing since {t0}: http 500")
        );
        assert_eq!(
            notice_line(&w, &back, ch("plain")),
            format!("reads recovered after 7 min (failing since {t0}): http 200")
        );
        // `detail: false` leaves {detail} empty, and its `: ` goes with it.
        assert_eq!(
            notice_line(&w, &fire, ch("short")),
            format!("reads failing since {t0}")
        );
        assert_eq!(
            summary(&w, std::slice::from_ref(&back), ch("short")).0,
            "t: reads recovered"
        );
        // A spec's own wording, braces escaped; unset keys keep the defaults.
        assert_eq!(
            notice_line(&w, &back, ch("own")),
            "{ok} reads back, down 7 min"
        );
        let (title, message) = summary(&w, &[fire.clone(), back.clone()], ch("own"));
        assert_eq!(title, "1 bad, 1 good");
        assert_eq!(message.lines().count(), 2);
        assert_eq!(
            summary(&w, &[fire, back], ch("plain")).0,
            "t: 1 failing, 1 recovered"
        );
        // A name a template can't fill, or an open brace, is refused on read.
        for bad in ["{chek} failing", "{check failing", "{failing} failing"] {
            let text = spec_text(&format!(
                "  watch:\n    check:\n      reads:\n        kind: pid\n        path: p\n    notify:\n      out:\n        kind: file\n        path: a.jsonl\n        text:\n          firing: \"{bad}\"\n"
            ));
            let e = parse("w.yaml", &text).unwrap_err();
            assert!(e.contains("watch.notify.out.text.firing"), "{e}");
        }
    }

    #[test]
    fn checks_see_a_failing_read_that_a_port_check_calls_up() {
        // The failure seen: the server answers, but every read is a 500.
        let (url, _) = stub(500, "Operation not permitted (os error 1)");
        let c = CheckSpec {
            probe: Probe::Http {
                url: format!("{url}/db/app/scan?prefix=t/&limit=1"),
                expect: vec![200],
                auth: None,
            },
            ..check("reads", 1, 0)
        };
        let s = probe(&c, 0, None, &JobView::default());
        assert!(!s.ok);
        assert_eq!(s.detail, "http 500: Operation not permitted (os error 1)");
        // What the old watcher counted as up: 200 or 401 on the listing.
        let (url, _) = stub(401, "");
        let c = CheckSpec {
            probe: Probe::Http {
                url,
                expect: vec![200, 401],
                auth: None,
            },
            ..check("port", 1, 0)
        };
        assert!(probe(&c, 0, None, &JobView::default()).ok);
        // A server that is gone.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let gone = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let c = CheckSpec {
            probe: Probe::Http {
                url: gone,
                expect: vec![200],
                auth: None,
            },
            ..check("gone", 1, 0)
        };
        assert!(
            probe(&c, 0, None, &JobView::default())
                .detail
                .starts_with("connect:")
        );
        // A missing secret is named, never printed.
        let (url, n) = stub(200, "");
        let c = CheckSpec {
            probe: Probe::Http {
                url,
                expect: vec![200],
                auth: Some("IKAM_WATCH_TEST_UNSET".into()),
            },
            ..check("auth", 1, 0)
        };
        assert_eq!(
            probe(&c, 0, None, &JobView::default()).detail,
            "IKAM_WATCH_TEST_UNSET is not set"
        );
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn progress_fails_once_a_value_stops_changing_for_longer_than_its_limit() {
        let (url, _) = stub(200, r#"{"head":42,"commit":"x"}"#);
        let c = CheckSpec {
            probe: Probe::DbProgress {
                url,
                db: "app".into(),
                prefix: String::new(),
                auth: None,
                stale: 100,
            },
            ..check("p", 1, 0)
        };
        let v = JobView::default();
        let s = probe(&c, 1000, None, &v);
        assert_eq!((s.ok, s.value), (true, Some(42)));
        assert!(probe(&c, 1050, Some((42, 1000)), &v).ok);
        let s = probe(&c, 1200, Some((42, 1000)), &v);
        assert!(
            !s.ok && s.detail.contains("unchanged for 200 s"),
            "{}",
            s.detail
        );
        assert!(probe(&c, 1200, Some((41, 1000)), &v).ok);
    }

    #[test]
    fn alerts_and_jobs_are_kept_as_net_firings_that_replay_to_the_marking() {
        let mut rec = Record::open(Repo::new(MemStore::default()), "watch/t").unwrap();
        rec.bring(false, "reads", "firing", b"{\"detail\":\"x\"}")
            .unwrap();
        assert_eq!(
            rec.place(&rec.alerts.clone(), "reads").unwrap().as_deref(),
            Some("firing")
        );
        rec.bring(false, "reads", "ok", b"{}").unwrap();
        rec.bring(true, "collect", "running", b"").unwrap();
        rec.bring(true, "collect", "failed", b"{\"verdict\":\"exit 1\"}")
            .unwrap();
        rec.bring(true, "collect", "running", b"").unwrap();
        rec.commit("t").unwrap();
        let names: Vec<String> = rec
            .repo
            .net_firings(&rec.db, "alerts")
            .unwrap()
            .into_iter()
            .map(|f| f.transition)
            .collect();
        assert_eq!(names, ["add", "strike", "fire", "recover"]);
        let jobs: Vec<String> = rec
            .repo
            .net_firings(&rec.db, "jobs")
            .unwrap()
            .into_iter()
            .map(|f| f.transition)
            .collect();
        assert_eq!(jobs, ["add", "start", "fail", "retry"]);
        for net in [rec.alerts.clone(), rec.jobs.clone()] {
            assert_eq!(
                rec.repo.net_replay(&rec.db, &net).unwrap(),
                rec.repo.net_marking(&rec.db, &net.name).unwrap()
            );
        }
        assert!(rec.repo.fsck().unwrap().is_empty());
    }

    fn file_spec(dir: &Path, checks: &str, jobs: &str) -> WatchSpec {
        let out = dir.join("alerts.jsonl");
        parse(
            "w.yaml",
            &spec_text(&format!(
                "  watch:\n    every: 1\n    check:\n{checks}    job:\n{jobs}    notify:\n      out:\n        kind: file\n        path: {}\n",
                out.display()
            )),
        )
        .unwrap()
    }

    #[test]
    fn a_watcher_alerts_on_a_failing_job_and_keeps_alerting_when_its_own_store_fails() {
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(
            dir.path(),
            "      collect:\n        kind: job\n        job: collect\n        fail_after: 1\n",
            "      collect:\n        run: [/bin/sh, \"-c\", 'echo no rows saved; exit 3']\n        every: 60\n",
        );
        let mut w = Watcher::open(spec, Repo::new(MemStore::default())).unwrap();
        let (tx, rx) = mpsc::channel();
        w.start_jobs(100, &tx);
        let d = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        w.finish_job(d, 101);
        assert_eq!(w.jobs.place["collect"], "failed");
        for n in w.tick_checks(102, true) {
            w.queue(n);
        }
        assert_eq!(w.flush(), 0);
        let log = std::fs::read_to_string(dir.path().join("alerts.jsonl")).unwrap();
        assert!(
            log.contains("\"check\":\"collect\",\"state\":\"firing\""),
            "{log}"
        );
        assert!(log.contains("its last run failed"), "{log}");
        let out = w.rec.repo.net_firings(&w.rec.db, "jobs").unwrap();
        let fail = out.iter().find(|f| f.transition == "fail").unwrap();
        let bytes = w
            .rec
            .repo
            .net_output(&w.rec.db, "jobs", &fail.key)
            .unwrap()
            .unwrap()
            .1;
        assert!(String::from_utf8_lossy(&bytes).contains("exit 3"));
        // Started again, the job keeps its last verdict: no recovery
        // notice while it runs, so a job that fails each run does not flap.
        w.next_job.clear();
        w.start_jobs(110, &tx);
        assert_eq!(w.jobs.place["collect"], "running");
        assert!(w.tick_checks(111, true).is_empty());
        let d = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        w.finish_job(d, 112);
        assert!(w.tick_checks(113, true).is_empty());
        // The watcher's own store failing raises its own alert once.
        w.store_result(Err("Operation not permitted".into()), 103);
        w.store_result(Err("Operation not permitted".into()), 104);
        w.store_result(Ok(()), 105);
        w.flush();
        let log = std::fs::read_to_string(dir.path().join("alerts.jsonl")).unwrap();
        assert_eq!(
            log.matches("\"check\":\"watch-state\",\"state\":\"firing\"")
                .count(),
            1,
            "{log}"
        );
        assert_eq!(
            log.matches("\"check\":\"watch-state\",\"state\":\"recovered\"")
                .count(),
            1,
            "{log}"
        );
    }

    /// E782: how fast the watcher's own record grows on a pack store, on
    /// a day like the one it is meant for: checks each minute, a job every
    /// 15 minutes and one hourly, a count that changes with each run, and
    /// one hour-long outage a day that fires two checks. Prints one JSON
    /// line per day.
    ///
    /// `cargo test --release --bin ikam watch::tests::e782 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn e782_record_growth() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        std::fs::write(&pid, std::process::id().to_string()).unwrap();
        let checks = format!(
            "      alive:\n        kind: pid\n        path: {0}\n      progress:\n        kind: pid\n        path: {0}\n      collect:\n        kind: job\n        job: collect\n        stale_after: 3600\n      agenda:\n        kind: job\n        job: agenda\n",
            pid.display()
        );
        let jobs = "      collect:\n        run: [/bin/true]\n        every: 900\n      agenda:\n        run: [/bin/true]\n        every: 3600\n";
        let spec = file_spec(dir.path(), &checks, jobs);
        let store = dir.path().join("store");
        let mut w = Watcher::open(spec, open_store(store.to_str().unwrap()).unwrap()).unwrap();
        let (tx, rx) = mpsc::channel();
        let (start, mut count, t0) = (1_800_000_000u64, 0u64, Instant::now());
        for day in 1..=7u64 {
            for minute in 0..1440u64 {
                let now = start + (day - 1) * 86_400 + minute * 60;
                let down = (600..660).contains(&minute);
                for c in w
                    .spec
                    .checks
                    .iter_mut()
                    .filter(|c| c.name != "collect" && c.name != "agenda")
                {
                    c.probe = Probe::Pid(if down {
                        "/nonexistent".into()
                    } else {
                        pid.clone()
                    });
                }
                let before = w.jobs.place.values().filter(|p| *p == "running").count();
                w.start_jobs(now, &tx);
                let started = w.jobs.place.values().filter(|p| *p == "running").count() - before;
                for _ in 0..started {
                    let d = rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    w.finish_job(d, now + 2);
                }
                if minute % 15 == 0 {
                    count += 3;
                    w.progress.insert("progress".into(), (count, now));
                }
                let _ = w.tick_checks(now + 3, false);
                w.persist(&["progress".to_string()], now + 3);
                w.save(now + 3);
            }
            let bytes: u64 = std::fs::read_dir(store.join("packs"))
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            println!(
                "{{\"day\":{day},\"store_bytes\":{bytes},\"seconds\":{:.1}}}",
                t0.elapsed().as_secs_f64()
            );
        }
        let count = |w: &Watcher<PackStore>| {
            w.rec.repo.net_firings(&w.rec.db, "jobs").unwrap().len()
                + w.rec.repo.net_firings(&w.rec.db, "alerts").unwrap().len()
        };
        let firings = count(&w);
        let t = Instant::now();
        let w = w.squash(start + 7 * 86_400);
        let squash_s = t.elapsed().as_secs_f64();
        let bytes: u64 = std::fs::read_dir(store.join("packs"))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        let (after, spec) = (count(&w), w.spec.clone());
        drop(w);
        // Reopened from disk, it reads the same.
        let w = Watcher::open(spec, open_store(store.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!((after, count(&w)), (firings, firings));
        println!(
            "{{\"firings\":{firings},\"squashed_bytes\":{bytes},\"squash_seconds\":{squash_s:.2}}}"
        );
    }

    #[test]
    fn a_squash_drops_earlier_versions_and_keeps_every_firing() {
        let dir = tempfile::tempdir().unwrap();
        let (pid, store) = (dir.path().join("pid"), dir.path().join("store"));
        std::fs::write(&pid, std::process::id().to_string()).unwrap();
        let spec = file_spec(
            dir.path(),
            "      alive:\n        kind: pid\n        path: /nonexistent\n        fail_after: 1\n",
            "      collect:\n        run: [/bin/true]\n        every: 60\n",
        );
        let mut w =
            Watcher::open(spec.clone(), open_store(store.to_str().unwrap()).unwrap()).unwrap();
        for i in 0..20u64 {
            let p = if i % 2 == 0 {
                "/nonexistent".into()
            } else {
                pid.clone()
            };
            w.spec.checks[0].probe = Probe::Pid(p);
            w.tick_checks(100 + i, true);
            w.save(100 + i);
        }
        let firings = |w: &Watcher<PackStore>| w.rec.repo.net_firings(&w.rec.db, "alerts").unwrap();
        let before = firings(&w);
        assert_eq!(before.len(), 1 + 10 * 3);
        let w = w.squash(200);
        assert_eq!(firings(&w), before);
        drop(w);
        let w = Watcher::open(spec, open_store(store.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(firings(&w), before);
        assert_eq!(w.alerts["alive"].place, "ok");
    }

    #[test]
    fn one_tick_of_notices_is_one_message_on_a_command_channel() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("got");
        let script = format!(
            "printf '%s|%s|%s\\n' \"$IKAM_WATCH_TITLE\" \"$IKAM_WATCH_CHECK\" \"$IKAM_WATCH_STATE\" >> {0}; cat >> {0}",
            out.display()
        );
        let spec = WatchSpec {
            name: "w".into(),
            lock: Id::from_bytes([0; 32]),
            every: 1,
            squash_every: 0,
            reference: "watch/w".into(),
            checks: vec![],
            jobs: vec![],
            subscribe: vec![],
            feed: None,
            notify: vec![NotifySpec {
                name: "push".into(),
                channel: Channel::Command(vec!["/bin/sh".into(), "-c".into(), script]),
                detail: true,
                text: Wording::defaults(),
            }],
        };
        let mut w = Watcher::open(spec, Repo::new(MemStore::default())).unwrap();
        for (check, state) in [("reads", "firing"), ("writes", "firing")] {
            let detail = "http 500: Operation not permitted".to_string();
            let channels = vec![];
            w.queue(Notice {
                check: check.into(),
                state,
                detail,
                since: 0,
                at: 0,
                channels,
            });
        }
        assert_eq!(w.flush(), 0);
        let got = std::fs::read_to_string(&out).unwrap();
        let mut lines = got.lines();
        assert_eq!(
            lines.next(),
            Some("w: 2 failing, 0 recovered|reads,writes|firing")
        );
        let t0 = crate::live::iso_date(UNIX_EPOCH);
        assert_eq!(
            lines.next().unwrap(),
            format!("reads failing since {t0}: http 500: Operation not permitted")
        );
        assert_eq!(
            lines.next().unwrap(),
            format!("writes failing since {t0}: http 500: Operation not permitted")
        );
    }

    #[test]
    fn a_restarted_watcher_reads_its_state_back_and_fails_a_job_it_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let at = store.to_str().unwrap();
        let spec = file_spec(
            dir.path(),
            "      gone:\n        kind: pid\n        path: /nonexistent/pid\n        fail_after: 1\n",
            "      collect:\n        run: [/bin/true]\n        every: 60\n",
        );
        {
            let mut w = Watcher::open(spec.clone(), open_store(at).unwrap()).unwrap();
            assert_eq!(w.tick_checks(10, true)[0].state, "firing");
            w.rec.bring(true, "collect", "running", b"").unwrap();
            w.rec.commit("t").unwrap();
            // One process holds the store.
            assert!(
                open_store(at)
                    .err()
                    .unwrap()
                    .contains("a watcher is running")
            );
        }
        let w = Watcher::open(spec, open_store(at).unwrap()).unwrap();
        assert_eq!(
            (w.alerts["gone"].place.as_str(), w.alerts["gone"].since),
            ("firing", 10)
        );
        assert_eq!(w.jobs.place["collect"], "failed");
        assert!(w.jobs.failed.contains("collect"));
        // A folder holding another store is refused.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("HEAD"), "x").unwrap();
        assert!(
            open_store(other.to_str().unwrap())
                .err()
                .unwrap()
                .contains("another store")
        );
    }
}
