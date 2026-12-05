//! E791 message-store: where should a project keep its messages?
//!
//! A week of mixed traffic (alerts and their recoveries, job run reports,
//! conversations between people, agents and another project, and every
//! delivery, read and acknowledgement) is written tick by tick (one tick a
//! simulated minute) in five layouts, each answering the same four lists:
//!
//! - `jsonl`: one line a message and one a state change, appended to a
//!   file and flushed each tick; every list is a scan of the file.
//! - `db`: a kernel database on a PackStore, one append and one commit a
//!   tick; each list is a key prefix (`c/`, `a/`, `u/`, `o/`), messages
//!   under `m/`, state under `s/` and `d/`.
//! - `graph`: one ikam graph, edited and committed each tick; the same
//!   labels as `db`, message nodes linked to their sender, recipients,
//!   conversation and subject.
//! - `log`: each tick's new messages and state changes as one content
//!   record, a commit a tick; the lists are projections in memory, written
//!   whole as a checkpoint every few hours; a start reads the checkpoint
//!   and replays the records after it.
//! - `log+index`: the same records, with the lists kept as a graph index
//!   (the `graph` labels, each pointing to a message's place in a record)
//!   edited once an hour from pending edits; a start opens the index and
//!   replays at most the last hour of records.
//!
//! Gates: every message reads back byte-exact from each layout after it is
//! reopened from disk (and after cleanup), and every list equals the one
//! computed from the workload itself.
//!
//! Run from `packages/kernel`:
//! `TMPDIR=/path/to/scratch cargo run --release --example e791_message_store -- [DAYS] [SCALE] [DOCS]`
//! (defaults 7, 1, `../../docs`: the repository's own notes are the bodies;
//! the log's numbers used the `docs` folder of main ea6cdd8). A fourth
//! argument runs one layout alone: `jsonl`, `db`, `graph`, `log`, `log+index`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hint::black_box;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use ikam_kernel::backends::PackStore;
use ikam_kernel::{
    Arg, Commit, Db, Edge, Event, Id, Kind, Node, Object, Repo, Store, Target, TreeEntry, node_key,
};

const START: u64 = 1_764_547_200; // a Monday, 00:00 UTC
const CKPT_HOURS: u64 = 6;

// ------------------------------------------------------------------ workload

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1_000_000.0 < p
    }
    /// An index in 0..n, rank r with weight 1/(r+1).
    fn zipf(&mut self, n: usize) -> usize {
        let total: f64 = (1..=n).map(|r| 1.0 / r as f64).sum();
        let mut x = (self.next() % 1_000_000) as f64 / 1_000_000.0 * total;
        for r in 1..=n {
            x -= 1.0 / r as f64;
            if x <= 0.0 {
                return r - 1;
            }
        }
        n - 1
    }
    fn exp(&mut self, mean: f64) -> u64 {
        let u = ((self.next() % 1_000_000) as f64 + 1.0) / 1_000_001.0;
        (-u.ln() * mean) as u64
    }
}

#[derive(Clone)]
struct Msg {
    at: u64,
    kind: String,
    from: String,
    to: Vec<String>,
    conv: String,
    reply: Option<String>,
    about: Option<String>,
    title: String,
    body: String,
    id: Id,
    key: String,
    bytes: Vec<u8>,
}

impl Msg {
    #[allow(clippy::too_many_arguments)]
    fn new(
        at: u64,
        kind: &str,
        from: &str,
        to: Vec<String>,
        conv: &str,
        reply: Option<String>,
        about: Option<String>,
        title: &str,
        body: &str,
    ) -> Msg {
        let mut m = Msg {
            at,
            kind: kind.into(),
            from: from.into(),
            to,
            conv: conv.into(),
            reply,
            about,
            title: title.into(),
            body: body.into(),
            id: Id::of_content(b""),
            key: String::new(),
            bytes: Vec::new(),
        };
        m.bytes = encode(&m);
        m.id = Id::of_content(&m.bytes);
        m.key = format!("{:010}-{}", m.at, &m.id.to_hex()[..16]);
        m
    }
}

/// The canonical bytes of a message: what every layout must give back.
fn encode(m: &Msg) -> Vec<u8> {
    format!(
        "msg 1\nkind {}\nfrom {}\nto {}\nin {}\nreply {}\nabout {}\nat {}\ntitle {}\n\n{}",
        m.kind,
        m.from,
        m.to.join(","),
        m.conv,
        m.reply.as_deref().unwrap_or("-"),
        m.about.as_deref().unwrap_or("-"),
        m.at,
        m.title,
        m.body
    )
    .into_bytes()
}

#[derive(Clone)]
enum Ev {
    Msg(usize),
    /// A recipient's state for a message: `unread`, `read`, `acked`, or a
    /// delivery `sent:CHANNEL`.
    State {
        rcpt: String,
        msg: usize,
        place: String,
    },
}

struct Workload {
    msgs: Vec<Msg>,
    ticks: Vec<(u64, Vec<Ev>)>,
}

fn paragraphs(docs: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![docs.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        for p in text.split("\n\n") {
            let p = p.trim();
            if (40..=1200).contains(&p.len()) && !p.starts_with('|') {
                out.push(p.to_string());
            }
        }
    }
    out
}

const PEOPLE: [&str; 2] = ["p/person-1", "p/person-2"];
const AGENTS: [&str; 3] = ["p/agent-1", "p/agent-2", "p/agent-3"];
const OTHER: &str = "p/project-b";

/// A week of traffic, deterministic for (days, scale).
fn workload(days: u64, scale: f64, pool: &[String]) -> Workload {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let minutes = days * 1440;
    let mut by_min: BTreeMap<u64, Vec<Ev>> = BTreeMap::new();
    let mut msgs: Vec<Msg> = Vec::new();
    let push = |by_min: &mut BTreeMap<u64, Vec<Ev>>, min: u64, ev: Ev| {
        if min < minutes {
            by_min.entry(min).or_default().push(ev);
        }
    };
    let files: Vec<String> = (0..200).map(|i| format!("f/notes/n{i:03}.md")).collect();
    // conversations: 30 threads with 2 to 4 members each
    let everyone: Vec<&str> = PEOPLE
        .iter()
        .chain(AGENTS.iter())
        .copied()
        .chain([OTHER])
        .collect();
    let convs: Vec<(String, Vec<String>)> = (0..30)
        .map(|i| {
            let n = 2 + r.below(3) as usize;
            let mut m: Vec<String> = vec![PEOPLE[i % 2].to_string()];
            while m.len() < n {
                let p = everyone[r.below(everyone.len() as u64) as usize].to_string();
                if !m.contains(&p) {
                    m.push(p);
                }
            }
            (format!("c/thread-{i:02}"), m)
        })
        .collect();
    let mut last_in: HashMap<String, String> = HashMap::new();
    let templates: Vec<String> = (0..5)
        .map(|i| format!("Status from the agent: step {i} finished with no changes."))
        .collect();
    // reads: a person reads after a while, not at night; agents at once
    let read_after = |r: &mut Rng, rcpt: &str, min: u64| -> Option<u64> {
        if rcpt.starts_with("p/agent") {
            return Some(min + 1);
        }
        if rcpt == OTHER {
            return Some(min + 10);
        }
        if !r.chance(0.9) {
            return None;
        }
        let mut t = min + 1 + r.exp(120.0);
        let hour = (t % 1440) / 60;
        if hour < 7 {
            t += (7 - hour) * 60;
        }
        Some(t)
    };
    for day in 0..days {
        let d0 = day * 1440;
        // jobs: one every 15 minutes, one hourly; 5% fail
        for (job, every) in [("collect", 15u64), ("agenda", 60)] {
            for (n, min) in (d0..d0 + 1440).step_by(every as usize).enumerate() {
                let fail = r.chance(0.05);
                let exit = if fail { 2 } else { 0 };
                let secs = 3 + r.below(40);
                let title = format!("{job} run {} exit {exit}", d0 / every + n as u64);
                let body = format!(
                    "exit {exit} after {secs} s\nlast output: {}",
                    if fail {
                        "append refused: http 500"
                    } else {
                        "appended rows"
                    }
                );
                let m = Msg::new(
                    START + min * 60,
                    "run",
                    &format!("p/job-{job}"),
                    vec!["p/ops".into()],
                    &format!("c/job-{job}"),
                    None,
                    Some(format!("run/{job}/{}", d0 / every + n as u64)),
                    &title,
                    &body,
                );
                msgs.push(m);
                let i = msgs.len() - 1;
                push(&mut by_min, min, Ev::Msg(i));
                push(
                    &mut by_min,
                    min,
                    Ev::State {
                        rcpt: "p/ops".into(),
                        msg: i,
                        place: "unread".into(),
                    },
                );
                push(
                    &mut by_min,
                    min + 1,
                    Ev::State {
                        rcpt: "p/ops".into(),
                        msg: i,
                        place: "read".into(),
                    },
                );
            }
        }
        // alerts: two outages a day (the last one still open at the end)
        let outages = [
            ("check/reads", d0 + 180 + r.below(120), 30 + r.below(60)),
            ("check/progress", d0 + 840 + r.below(240), 30 + r.below(60)),
        ];
        let last_day = day + 1 == days;
        let extra = last_day.then(|| ("check/writes", minutes - 40, 1000));
        for (check, at, lasts) in outages.into_iter().chain(extra) {
            let conv = format!("c/{check}");
            let to = vec![PEOPLE[0].to_string(), PEOPLE[1].to_string()];
            let fire = Msg::new(
                START + at * 60,
                "alert",
                &format!("p/{check}"),
                to.clone(),
                &conv,
                None,
                Some(check.to_string()),
                &format!("{check} firing"),
                "http 500: Operation not permitted (os error 1)",
            );
            msgs.push(fire);
            let fi = msgs.len() - 1;
            push(&mut by_min, at, Ev::Msg(fi));
            for p in &to {
                push(
                    &mut by_min,
                    at,
                    Ev::State {
                        rcpt: p.clone(),
                        msg: fi,
                        place: "unread".into(),
                    },
                );
            }
            push(
                &mut by_min,
                at,
                Ev::State {
                    rcpt: PEOPLE[0].into(),
                    msg: fi,
                    place: "sent:phone".into(),
                },
            );
            for k in (at + 15..at + lasts).step_by(15) {
                push(
                    &mut by_min,
                    k,
                    Ev::State {
                        rcpt: PEOPLE[0].into(),
                        msg: fi,
                        place: "sent:phone".into(),
                    },
                );
            }
            if r.chance(0.8) {
                let t = at + 1 + r.exp(15.0);
                push(
                    &mut by_min,
                    t,
                    Ev::State {
                        rcpt: PEOPLE[0].into(),
                        msg: fi,
                        place: "acked".into(),
                    },
                );
            }
            let rec_at = at + lasts;
            let reply = msgs[fi].key.clone();
            let rec = Msg::new(
                START + rec_at * 60,
                "recovery",
                &format!("p/{check}"),
                to.clone(),
                &conv,
                Some(reply),
                Some(check.to_string()),
                &format!("{check} ok"),
                "ok after the last check",
            );
            if rec_at < minutes {
                msgs.push(rec);
                let ri = msgs.len() - 1;
                push(&mut by_min, rec_at, Ev::Msg(ri));
                for p in &to {
                    push(
                        &mut by_min,
                        rec_at,
                        Ev::State {
                            rcpt: p.clone(),
                            msg: ri,
                            place: "unread".into(),
                        },
                    );
                    if let Some(t) = read_after(&mut r, p, rec_at) {
                        push(
                            &mut by_min,
                            t,
                            Ev::State {
                                rcpt: p.clone(),
                                msg: ri,
                                place: "read".into(),
                            },
                        );
                    }
                }
            }
        }
        // conversations: between 08:00 and 23:00
        let n = (300.0 * scale) as u64;
        for _ in 0..n {
            let min = d0 + 480 + r.below(900);
            let (conv, members) = &convs[r.zipf(convs.len())];
            let from = members[r.below(members.len() as u64) as usize].clone();
            let to: Vec<String> = members.iter().filter(|m| **m != from).cloned().collect();
            let about = r.chance(0.3).then(|| files[r.zipf(files.len())].clone());
            let body = if from.starts_with("p/agent") && r.chance(0.1) {
                templates[r.below(5) as usize].clone()
            } else {
                pool[r.below(pool.len() as u64) as usize].clone()
            };
            let reply = if r.chance(0.7) {
                last_in.get(conv).cloned()
            } else {
                None
            };
            let title: String = body.chars().take(60).collect::<String>().replace('\n', " ");
            let m = Msg::new(
                START + min * 60,
                "chat",
                &from,
                to.clone(),
                conv,
                reply,
                about,
                &title,
                &body,
            );
            last_in.insert(conv.clone(), m.key.clone());
            msgs.push(m);
            let i = msgs.len() - 1;
            push(&mut by_min, min, Ev::Msg(i));
            for p in &to {
                push(
                    &mut by_min,
                    min,
                    Ev::State {
                        rcpt: p.clone(),
                        msg: i,
                        place: "unread".into(),
                    },
                );
                if let Some(t) = read_after(&mut r, p, min) {
                    push(
                        &mut by_min,
                        t,
                        Ev::State {
                            rcpt: p.clone(),
                            msg: i,
                            place: "read".into(),
                        },
                    );
                }
            }
        }
    }
    // a message is written in the tick it is sent, before any state about it
    let ticks = by_min
        .into_iter()
        .map(|(min, mut evs)| {
            evs.sort_by_key(|e| match e {
                Ev::Msg(i) => (0, *i),
                Ev::State { msg, .. } => (1, *msg),
            });
            (START + min * 60, evs)
        })
        .collect();
    Workload { msgs, ticks }
}

// ------------------------------------------------------------------ lists

/// The four lists, as message keys; the reference every layout must equal.
#[derive(Default, Clone)]
struct Lists {
    conv: HashMap<String, Vec<String>>,
    about: HashMap<String, Vec<String>>,
    unread: HashMap<String, BTreeSet<String>>,
    open: BTreeMap<String, String>,
}

impl Lists {
    fn apply(&mut self, wl: &Workload, ev: &Ev) {
        match ev {
            Ev::Msg(i) => {
                let m = &wl.msgs[*i];
                self.conv
                    .entry(m.conv.clone())
                    .or_default()
                    .push(m.key.clone());
                if let Some(a) = &m.about {
                    self.about.entry(a.clone()).or_default().push(m.key.clone());
                }
                match m.kind.as_str() {
                    "alert" => {
                        self.open.insert(m.conv.clone(), m.key.clone());
                    }
                    "recovery" => {
                        self.open.remove(&m.conv);
                    }
                    _ => {}
                }
            }
            Ev::State { rcpt, msg, place } => {
                let k = wl.msgs[*msg].key.clone();
                match place.as_str() {
                    "unread" => {
                        self.unread.entry(rcpt.clone()).or_default().insert(k);
                    }
                    "read" | "acked" => {
                        if let Some(s) = self.unread.get_mut(rcpt) {
                            s.remove(&k);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// The questions asked of every layout.
#[derive(Clone)]
struct Questions {
    rcpt: String,
    conv: String,
    about: String,
}

const INBOX: usize = 50;

/// List `i` of the four: 0 the newest unread for a recipient, 1 a
/// conversation, 2 the messages about one file, 3 the open alerts.
fn reference_one(l: &Lists, q: &Questions, i: usize) -> Vec<String> {
    // keys start with the time, so key order is time order
    let sorted = |v: &Vec<String>| {
        let mut v = v.clone();
        v.sort();
        v
    };
    match i {
        0 => l.unread[&q.rcpt]
            .iter()
            .rev()
            .take(INBOX)
            .cloned()
            .collect(),
        1 => sorted(&l.conv[&q.conv]),
        2 => sorted(&l.about[&q.about]),
        _ => l.open.values().cloned().collect(),
    }
}

fn reference(l: &Lists, q: &Questions) -> [Vec<String>; 4] {
    std::array::from_fn(|i| reference_one(l, q, i))
}

// ------------------------------------------------------------------ labels

fn index_edits(wl: &Workload, ev: &Ev) -> Vec<(String, Option<String>)> {
    match ev {
        Ev::Msg(i) => {
            let m = &wl.msgs[*i];
            let mut e = vec![(format!("c/{}/{}", m.conv, m.key), Some(m.key.clone()))];
            if let Some(a) = &m.about {
                e.push((format!("a/{a}!{}", m.key), Some(m.key.clone())));
            }
            match m.kind.as_str() {
                "alert" => e.push((format!("o/{}", m.conv), Some(m.key.clone()))),
                "recovery" => e.push((format!("o/{}", m.conv), None)),
                _ => {}
            }
            e
        }
        Ev::State { rcpt, msg, place } => {
            let k = &wl.msgs[*msg].key;
            match place.as_str() {
                "unread" => vec![(format!("u/{rcpt}/{k}"), Some(k.clone()))],
                "read" | "acked" => vec![(format!("u/{rcpt}/{k}"), None)],
                _ => vec![],
            }
        }
    }
}

/// The state record kept by `db` and `graph` (the logs keep it as events).
fn state_edit(wl: &Workload, ev: &Ev, at: u64) -> Option<(String, String)> {
    let Ev::State { rcpt, msg, place } = ev else {
        return None;
    };
    let k = &wl.msgs[*msg].key;
    Some(match place.strip_prefix("sent:") {
        Some(ch) => (format!("d/{rcpt}/{ch}/{k}"), format!("sent {at}")),
        None => (format!("s/{rcpt}/{k}"), format!("{place} {at}")),
    })
}

fn prefixes(q: &Questions) -> [String; 4] {
    [
        format!("u/{}/", q.rcpt),
        format!("c/{}/", q.conv),
        format!("a/{}!", q.about),
        "o/".to_string(),
    ]
}

// ------------------------------------------------------------------ layouts

trait Layout {
    fn name(&self) -> &str;
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]);
    fn end(&mut self);
    /// Reopen from disk, as a new process would.
    fn reopen(&mut self);
    /// One of the four lists, as message bytes.
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>>;
    fn ask(&mut self, q: &Questions) -> [Vec<Vec<u8>>; 4] {
        std::array::from_fn(|i| self.ask_one(q, i))
    }
    /// Every message stored, by key.
    fn all(&mut self) -> BTreeMap<String, Vec<u8>>;
    /// Clean up the store; says how.
    fn repack(&mut self) -> String {
        String::new()
    }
    fn dir(&self) -> &Path;
}

fn du(p: &Path) -> u64 {
    if p.is_file() {
        return p.metadata().unwrap().len();
    }
    let mut n = 0;
    for e in std::fs::read_dir(p).unwrap() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        n += if m.is_dir() { du(&e.path()) } else { m.len() };
    }
    n
}

fn fresh(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(dir);
}

fn tree(repo: &mut Repo<PackStore>, entries: Vec<(&str, Kind, Id)>) -> Id {
    let entries = entries
        .into_iter()
        .map(|(n, kind, id)| TreeEntry {
            name: n.into(),
            kind,
            id,
        })
        .collect();
    repo.put(&Object::tree(entries).unwrap()).unwrap()
}

fn commit_of(repo: &Repo<PackStore>, id: &Id) -> Commit {
    match repo.get(id).unwrap() {
        Object::Commit(c) => c,
        _ => panic!("not a commit"),
    }
}

fn entry_of(repo: &Repo<PackStore>, tree: &Id, name: &str) -> Id {
    match repo.get(tree).unwrap() {
        Object::Tree(es) => es.into_iter().find(|e| e.name == name).unwrap().id,
        _ => panic!("not a tree"),
    }
}

/// Repack and compact. Where repack fails, a layout whose history is its
/// data (`log`, `log+index`: records are found by walking commits) is only
/// compacted; the others squash their history and collect first, as
/// `ikam watch` does to its record. Says which ran.
fn repack_store(repo: Repo<PackStore>, dir: &Path, squash: bool) -> (Repo<PackStore>, String) {
    let mut repo = repo;
    let how = match repo.repack() {
        Ok(_) => "repack".to_string(),
        Err(e) => {
            let e = e.to_string();
            let why = e.split(": ").last().unwrap_or(&e).to_string();
            if squash {
                repo.squash_refs("").unwrap();
                repo.gc().unwrap();
                format!("squash, gc (repack failed: {why})")
            } else {
                format!("compact only (repack failed: {why})")
            }
        }
    };
    let mut packs = repo.into_store();
    packs.sync().unwrap();
    packs.compact().unwrap();
    drop(packs);
    (Repo::new(PackStore::open(dir).unwrap()), how)
}

// jsonl --------------------------------------------------------------------

struct Jsonl {
    dir: PathBuf,
    out: Option<std::io::BufWriter<std::fs::File>>,
}

fn esc(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

impl Layout for Jsonl {
    fn name(&self) -> &str {
        "jsonl"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]) {
        let out = self.out.as_mut().unwrap();
        for ev in evs {
            match ev {
                Ev::Msg(i) => {
                    let m = &wl.msgs[*i];
                    let to: Vec<String> = m.to.iter().map(|t| esc(t)).collect();
                    writeln!(
                        out,
                        "{{\"t\":\"m\",\"key\":{},\"kind\":{},\"from\":{},\"to\":[{}],\"in\":{},\"reply\":{},\"about\":{},\"at\":{},\"title\":{},\"body\":{}}}",
                        esc(&m.key),
                        esc(&m.kind),
                        esc(&m.from),
                        to.join(","),
                        esc(&m.conv),
                        m.reply.as_deref().map(esc).unwrap_or("null".into()),
                        m.about.as_deref().map(esc).unwrap_or("null".into()),
                        m.at,
                        esc(&m.title),
                        esc(&m.body)
                    )
                    .unwrap();
                }
                Ev::State { rcpt, msg, place } => {
                    writeln!(
                        out,
                        "{{\"t\":\"s\",\"r\":{},\"m\":{},\"p\":{},\"at\":{at}}}",
                        esc(rcpt),
                        esc(&wl.msgs[*msg].key),
                        esc(place)
                    )
                    .unwrap();
                }
            }
        }
        out.flush().unwrap();
    }
    fn end(&mut self) {
        self.out.take();
    }
    fn reopen(&mut self) {}
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>> {
        // what a reader of the outbox does: scan the file, fold the lists
        let (msgs, lists) = self.scan();
        reference_one(&lists, q, i)
            .iter()
            .map(|k| msgs[k].clone())
            .collect()
    }
    fn all(&mut self) -> BTreeMap<String, Vec<u8>> {
        self.scan().0.into_iter().collect()
    }
}

impl Jsonl {
    fn scan(&self) -> (HashMap<String, Vec<u8>>, Lists) {
        let f = std::fs::File::open(&self.dir).unwrap();
        let mut msgs = HashMap::new();
        let mut lists = Lists::default();
        let s = |v: &serde_json::Value, k: &str| v[k].as_str().map(str::to_string);
        for line in BufReader::new(f).lines() {
            let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            if v["t"] == "m" {
                let m = Msg {
                    at: v["at"].as_u64().unwrap(),
                    kind: s(&v, "kind").unwrap(),
                    from: s(&v, "from").unwrap(),
                    to: v["to"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|t| t.as_str().unwrap().into())
                        .collect(),
                    conv: s(&v, "in").unwrap(),
                    reply: s(&v, "reply"),
                    about: s(&v, "about"),
                    title: s(&v, "title").unwrap(),
                    body: s(&v, "body").unwrap(),
                    id: Id::of_content(b""),
                    key: s(&v, "key").unwrap(),
                    bytes: Vec::new(),
                };
                let key = m.key.clone();
                let wl = Workload {
                    msgs: vec![m],
                    ticks: vec![],
                };
                lists.apply(&wl, &Ev::Msg(0));
                msgs.insert(key, encode(&wl.msgs[0]));
            } else {
                let (r, k, p) = (
                    s(&v, "r").unwrap(),
                    s(&v, "m").unwrap(),
                    s(&v, "p").unwrap(),
                );
                match p.as_str() {
                    "unread" => {
                        lists.unread.entry(r).or_default().insert(k);
                    }
                    "read" | "acked" => {
                        if let Some(u) = lists.unread.get_mut(&r) {
                            u.remove(&k);
                        }
                    }
                    _ => {}
                }
            }
        }
        (msgs, lists)
    }
}

// db -----------------------------------------------------------------------

struct DbLayout {
    dir: PathBuf,
    repo: Option<Repo<PackStore>>,
    db: Option<Db>,
    seq: u64,
}

impl Layout for DbLayout {
    fn name(&self) -> &str {
        "db"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]) {
        let repo = self.repo.as_mut().unwrap();
        let mut events = Vec::new();
        for ev in evs {
            self.seq += 1;
            let idem = format!("e{}", self.seq);
            if let Ev::Msg(i) = ev {
                let m = &wl.msgs[*i];
                events.push(Event::upsert(
                    &format!("m/{}", m.key),
                    &m.bytes,
                    &format!("{idem}m"),
                ));
            }
            for (j, (k, v)) in index_edits(wl, ev).into_iter().enumerate() {
                let idem = format!("{idem}i{j}");
                events.push(match v {
                    Some(v) => Event::upsert(&k, v.as_bytes(), &idem),
                    None => Event::remove(&k, false, &idem),
                });
            }
            if let Some((k, v)) = state_edit(wl, ev, at) {
                events.push(Event::upsert(&k, v.as_bytes(), &format!("{idem}s")));
            }
        }
        let db = repo.db_append(self.db.as_ref().unwrap(), &events).unwrap();
        repo.db_commit("msg", &db, "").unwrap();
        self.db = Some(db);
    }
    fn end(&mut self) {
        self.repo.as_mut().unwrap().sync().unwrap();
    }
    fn reopen(&mut self) {
        self.repo = None;
        let mut repo = Repo::new(PackStore::open(&self.dir).unwrap());
        let head = repo.store().get_ref("msg").unwrap().unwrap();
        self.db = Some(repo.db_at(&head).unwrap());
        self.repo = Some(repo);
    }
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let db = self.db.as_ref().unwrap();
        let p = &prefixes(q)[i];
        let (limit, rev) = if i == 0 {
            (INBOX, true)
        } else {
            (usize::MAX, false)
        };
        let keys: Vec<String> = repo
            .db_prefix(db, p, limit, rev)
            .unwrap()
            .into_iter()
            .map(|(_, v)| format!("m/{}", String::from_utf8(v).unwrap()))
            .collect();
        keys.iter()
            .map(|k| repo.db_get(db, k).unwrap().unwrap())
            .collect()
    }
    fn all(&mut self) -> BTreeMap<String, Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        repo.db_prefix(self.db.as_ref().unwrap(), "m/", usize::MAX, false)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k[2..].to_string(), v))
            .collect()
    }
    fn repack(&mut self) -> String {
        let repo = self.repo.take().unwrap();
        let (repo, how) = repack_store(repo, &self.dir, true);
        self.repo = Some(repo);
        self.reopen();
        how
    }
}

// graph --------------------------------------------------------------------

struct GraphLayout {
    dir: PathBuf,
    repo: Option<Repo<PackStore>>,
    root: Option<Id>,
}

fn edge(to: &str, label: &str) -> Edge {
    Edge {
        to: node_key(to),
        label: label.into(),
    }
}

fn message_node(repo: &mut Repo<PackStore>, m: &Msg) -> Node {
    let mut edges = vec![edge(&m.from, "from"), edge(&m.conv, "in")];
    edges.extend(m.to.iter().map(|t| edge(t, "to")));
    if let Some(a) = &m.about {
        edges.push(edge(a, "about"));
    }
    if let Some(r) = &m.reply {
        edges.push(edge(&format!("m/{r}"), "reply"));
    }
    edges.sort();
    Node {
        label: format!("m/{}", m.key),
        target: repo.put_payload(&m.bytes, 4096).unwrap(),
        edges,
    }
}

fn inline(label: String, v: &[u8]) -> Node {
    Node {
        label,
        target: Target::Inline(v.to_vec()),
        edges: vec![],
    }
}

fn payload(repo: &Repo<PackStore>, t: &Target) -> Vec<u8> {
    match t {
        Target::Inline(v) => v.clone(),
        Target::Content(Arg::Whole(id)) => repo.read_content(id).unwrap(),
        _ => panic!("no payload"),
    }
}

impl Layout for GraphLayout {
    fn name(&self) -> &str {
        "graph"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]) {
        let repo = self.repo.as_mut().unwrap();
        let mut edits: BTreeMap<String, Option<Node>> = BTreeMap::new();
        for ev in evs {
            if let Ev::Msg(i) = ev {
                let n = message_node(repo, &wl.msgs[*i]);
                edits.insert(n.label.clone(), Some(n));
            }
            for (k, v) in index_edits(wl, ev) {
                let n = v.map(|v| inline(k.clone(), v.as_bytes()));
                edits.insert(k, n);
            }
            if let Some((k, v)) = state_edit(wl, ev, at) {
                edits.insert(k.clone(), Some(inline(k, v.as_bytes())));
            }
        }
        let root = repo.graph_edit(self.root.as_ref().unwrap(), edits).unwrap();
        let t = tree(repo, vec![("graph", Kind::Graph, root)]);
        repo.commit("msg", t, "").unwrap();
        self.root = Some(root);
    }
    fn end(&mut self) {
        self.repo.as_mut().unwrap().sync().unwrap();
    }
    fn reopen(&mut self) {
        self.repo = None;
        let repo = Repo::new(PackStore::open(&self.dir).unwrap());
        let head = repo.store().get_ref("msg").unwrap().unwrap();
        let c = commit_of(&repo, &head);
        self.root = Some(entry_of(&repo, &c.tree, "graph"));
        self.repo = Some(repo);
    }
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let root = self.root.unwrap();
        let mut nodes = repo.graph_prefix(&root, &prefixes(q)[i]).unwrap();
        if i == 0 {
            nodes.reverse();
            nodes.truncate(INBOX);
        }
        let keys: Vec<String> = nodes
            .iter()
            .map(|n| format!("m/{}", String::from_utf8(payload(repo, &n.target)).unwrap()))
            .collect();
        let want: BTreeSet<String> = keys.iter().cloned().collect();
        let got: HashMap<String, Node> = repo
            .graph_nodes_in(&root, &want)
            .unwrap()
            .into_iter()
            .map(|n| (n.label.clone(), n))
            .collect();
        keys.iter().map(|k| payload(repo, &got[k].target)).collect()
    }
    fn all(&mut self) -> BTreeMap<String, Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        repo.graph_prefix(self.root.as_ref().unwrap(), "m/")
            .unwrap()
            .into_iter()
            .map(|n| (n.label[2..].to_string(), payload(repo, &n.target)))
            .collect()
    }
    fn repack(&mut self) -> String {
        let repo = self.repo.take().unwrap();
        let (repo, how) = repack_store(repo, &self.dir, true);
        self.repo = Some(repo);
        self.reopen();
        how
    }
}

// log and log+index ---------------------------------------------------------

/// Where a message is: the record (by its commit's content id) and the
/// range in it.
#[derive(Clone, Copy)]
struct Loc {
    seg: Id,
    off: u32,
    len: u32,
}

fn loc_bytes(l: &Loc) -> Vec<u8> {
    let mut v = l.seg.as_bytes().to_vec();
    v.extend_from_slice(&l.off.to_le_bytes());
    v.extend_from_slice(&l.len.to_le_bytes());
    v
}

fn loc_from(b: &[u8]) -> Loc {
    Loc {
        seg: Id::from_bytes(b[..32].try_into().unwrap()),
        off: u32::from_le_bytes(b[32..36].try_into().unwrap()),
        len: u32::from_le_bytes(b[36..40].try_into().unwrap()),
    }
}

/// One tick's record: `M <len>\n<bytes>` for a message, `S <rcpt> <key>
/// <place> <at>\n` for a state change. Returns the record and where each
/// message landed in it.
fn record(wl: &Workload, at: u64, evs: &[Ev]) -> (Vec<u8>, Vec<(String, u32, u32)>) {
    let mut rec = Vec::new();
    let mut put = Vec::new();
    for ev in evs {
        match ev {
            Ev::Msg(i) => {
                let m = &wl.msgs[*i];
                rec.extend_from_slice(format!("M {}\n", m.bytes.len()).as_bytes());
                put.push((m.key.clone(), rec.len() as u32, m.bytes.len() as u32));
                rec.extend_from_slice(&m.bytes);
            }
            Ev::State { rcpt, msg, place } => {
                rec.extend_from_slice(
                    format!("S {rcpt} {} {place} {at}\n", wl.msgs[*msg].key).as_bytes(),
                );
            }
        }
    }
    (rec, put)
}

/// Parse a record back into events on keys, for a replay.
enum Rec {
    Msg {
        key: String,
        off: u32,
        len: u32,
        bytes: Vec<u8>,
    },
    State {
        rcpt: String,
        key: String,
        place: String,
    },
}

fn parse_record(rec: &[u8]) -> Vec<Rec> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rec.len() {
        let nl = i + rec[i..].iter().position(|&b| b == b'\n').unwrap();
        let line = std::str::from_utf8(&rec[i..nl]).unwrap();
        if let Some(n) = line.strip_prefix("M ") {
            let len: usize = n.parse().unwrap();
            let bytes = rec[nl + 1..nl + 1 + len].to_vec();
            let key = key_of(&bytes);
            out.push(Rec::Msg {
                key,
                off: (nl + 1) as u32,
                len: len as u32,
                bytes,
            });
            i = nl + 1 + len;
        } else {
            let mut w = line[2..].split(' ');
            let (rcpt, key, place) = (w.next().unwrap(), w.next().unwrap(), w.next().unwrap());
            out.push(Rec::State {
                rcpt: rcpt.into(),
                key: key.into(),
                place: place.into(),
            });
            i = nl + 1;
        }
    }
    out
}

/// A message's key from its bytes, as `Msg::new` makes it.
fn key_of(bytes: &[u8]) -> String {
    let id = Id::of_content(bytes);
    let text = std::str::from_utf8(bytes).unwrap();
    let at = text.lines().find_map(|l| l.strip_prefix("at ")).unwrap();
    format!("{:0>10}-{}", at, &id.to_hex()[..16])
}

fn header(bytes: &[u8], field: &str) -> Option<String> {
    let text = std::str::from_utf8(bytes).unwrap();
    text.lines()
        .take_while(|l| !l.is_empty())
        .find_map(|l| l.strip_prefix(&format!("{field} ")))
        .filter(|v| *v != "-")
        .map(str::to_string)
}

/// The lists folded from records: what `log` keeps in memory.
#[derive(Default, Clone)]
struct Fold {
    lists: Lists,
    locs: HashMap<String, Loc>,
}

impl Fold {
    fn apply(&mut self, seg: Id, recs: &[Rec]) {
        for r in recs {
            match r {
                Rec::Msg {
                    key,
                    off,
                    len,
                    bytes,
                } => {
                    self.locs.insert(
                        key.clone(),
                        Loc {
                            seg,
                            off: *off,
                            len: *len,
                        },
                    );
                    let conv = header(bytes, "in").unwrap();
                    self.lists
                        .conv
                        .entry(conv.clone())
                        .or_default()
                        .push(key.clone());
                    if let Some(a) = header(bytes, "about") {
                        self.lists.about.entry(a).or_default().push(key.clone());
                    }
                    match header(bytes, "kind").as_deref() {
                        Some("alert") => {
                            self.lists.open.insert(conv, key.clone());
                        }
                        Some("recovery") => {
                            self.lists.open.remove(&conv);
                        }
                        _ => {}
                    }
                }
                Rec::State { rcpt, key, place } => match place.as_str() {
                    "unread" => {
                        self.lists
                            .unread
                            .entry(rcpt.clone())
                            .or_default()
                            .insert(key.clone());
                    }
                    "read" | "acked" => {
                        if let Some(u) = self.lists.unread.get_mut(rcpt) {
                            u.remove(key);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    /// The whole fold as bytes: a checkpoint.
    fn encode(&self, upto: &Id) -> Vec<u8> {
        let mut o = format!("fold 1 {}\n", upto.to_hex());
        let mut locs: Vec<_> = self.locs.iter().collect();
        locs.sort_by(|a, b| a.0.cmp(b.0));
        // records: each named once, messages by their record's number
        let mut segs: Vec<Id> = Vec::new();
        let mut seg_no: HashMap<Id, usize> = HashMap::new();
        for (_, l) in &locs {
            seg_no.entry(l.seg).or_insert_with(|| {
                segs.push(l.seg);
                segs.len() - 1
            });
        }
        o += &format!("segs {}\n", segs.len());
        for s in &segs {
            o += &format!("{}\n", s.to_hex());
        }
        o += &format!("locs {}\n", locs.len());
        for (k, l) in &locs {
            o += &format!("{k} {} {} {}\n", seg_no[&l.seg], l.off, l.len);
        }
        let mut list = |tag: &str, m: Vec<(&String, Vec<&String>)>| {
            for (name, keys) in m {
                o += &format!("{tag} {name} {}\n", keys.len());
                for k in keys {
                    o += &format!("{k}\n");
                }
            }
        };
        fn sorted(m: &HashMap<String, Vec<String>>) -> Vec<(&String, Vec<&String>)> {
            let mut v: Vec<_> = m.iter().map(|(n, ks)| (n, ks.iter().collect())).collect();
            v.sort_by(|a: &(&String, Vec<&String>), b| a.0.cmp(b.0));
            v
        }
        list("c", sorted(&self.lists.conv));
        list("a", sorted(&self.lists.about));
        let mut un: Vec<_> = self
            .lists
            .unread
            .iter()
            .map(|(n, ks)| (n, ks.iter().collect()))
            .collect();
        un.sort_by(|a: &(&String, Vec<&String>), b| a.0.cmp(b.0));
        list("u", un);
        for (c, k) in &self.lists.open {
            o += &format!("o {c} {k}\n");
        }
        o.into_bytes()
    }

    fn decode(b: &[u8]) -> (Fold, Id) {
        let text = std::str::from_utf8(b).unwrap();
        let mut lines = text.lines();
        let upto: Id = lines.next().unwrap()[7..].parse().unwrap();
        let n: usize = lines.next().unwrap()[5..].parse().unwrap();
        let segs: Vec<Id> = (0..n)
            .map(|_| lines.next().unwrap().parse().unwrap())
            .collect();
        let n: usize = lines.next().unwrap()[5..].parse().unwrap();
        let mut f = Fold::default();
        for _ in 0..n {
            let mut w = lines.next().unwrap().split(' ');
            let k = w.next().unwrap().to_string();
            let s: usize = w.next().unwrap().parse().unwrap();
            let off = w.next().unwrap().parse().unwrap();
            let len = w.next().unwrap().parse().unwrap();
            f.locs.insert(
                k,
                Loc {
                    seg: segs[s],
                    off,
                    len,
                },
            );
        }
        while let Some(l) = lines.next() {
            let mut w = l.split(' ');
            let tag = w.next().unwrap();
            let name = w.next().unwrap().to_string();
            if tag == "o" {
                f.lists.open.insert(name, w.next().unwrap().into());
                continue;
            }
            let n: usize = w.next().unwrap().parse().unwrap();
            let keys: Vec<String> = (0..n).map(|_| lines.next().unwrap().to_string()).collect();
            match tag {
                "c" => {
                    f.lists.conv.insert(name, keys);
                }
                "a" => {
                    f.lists.about.insert(name, keys);
                }
                _ => {
                    f.lists.unread.insert(name, keys.into_iter().collect());
                }
            }
        }
        (f, upto)
    }
}

/// The record ids of the commits after `upto` on `msg`, oldest first.
fn records_after(repo: &Repo<PackStore>, upto: Option<Id>) -> Vec<(Id, Id)> {
    let mut out = Vec::new();
    let mut at = repo.store().get_ref("msg").unwrap();
    while let Some(c) = at {
        if Some(c) == upto {
            break;
        }
        let commit = commit_of(repo, &c);
        out.push((c, entry_of(repo, &commit.tree, "rec")));
        at = commit.parents.first().copied();
    }
    out.reverse();
    out
}

fn read_at(repo: &Repo<PackStore>, cache: &mut HashMap<Id, Vec<u8>>, l: &Loc) -> Vec<u8> {
    let rec = cache
        .entry(l.seg)
        .or_insert_with(|| match repo.read_content(&l.seg) {
            Ok(b) => b,
            Err(e) => panic!(
                "record {} unreadable ({e:?}); stored as itself: {}",
                l.seg.to_hex(),
                repo.store().read(&l.seg).is_ok()
            ),
        });
    rec[l.off as usize..(l.off + l.len) as usize].to_vec()
}

struct LogLayout {
    dir: PathBuf,
    repo: Option<Repo<PackStore>>,
    fold: Fold,
    last_ckpt: u64,
    head: Option<Id>,
}

impl LogLayout {
    fn write_record(repo: &mut Repo<PackStore>, wl: &Workload, at: u64, evs: &[Ev]) -> (Id, Id) {
        let (rec, _) = record(wl, at, evs);
        let id = repo.put_content(&rec).unwrap().id;
        let t = tree(repo, vec![("rec", Kind::File, id)]);
        (repo.commit("msg", t, "").unwrap(), id)
    }
}

impl Layout for LogLayout {
    fn name(&self) -> &str {
        "log"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]) {
        let repo = self.repo.as_mut().unwrap();
        let (c, id) = Self::write_record(repo, wl, at, evs);
        let rec = record(wl, at, evs).0;
        self.fold.apply(id, &parse_record(&rec));
        self.head = Some(c);
        if at >= self.last_ckpt + CKPT_HOURS * 3600 {
            let b = self.fold.encode(&c);
            let fid = repo.put_content(&b).unwrap().id;
            let t = tree(repo, vec![("fold", Kind::File, fid)]);
            repo.commit("msg-fold", t, "").unwrap();
            self.last_ckpt = at;
        }
    }
    fn end(&mut self) {
        self.repo.as_mut().unwrap().sync().unwrap();
    }
    fn reopen(&mut self) {
        self.repo = None;
        let repo = Repo::new(PackStore::open(&self.dir).unwrap());
        let (mut fold, upto) = match repo.store().get_ref("msg-fold").unwrap() {
            Some(c) => {
                let t = commit_of(&repo, &c).tree;
                let b = repo.read_content(&entry_of(&repo, &t, "fold")).unwrap();
                let (f, u) = Fold::decode(&b);
                (f, Some(u))
            }
            None => (Fold::default(), None),
        };
        for (_, rec) in records_after(&repo, upto) {
            fold.apply(rec, &parse_record(&repo.read_content(&rec).unwrap()));
        }
        self.fold = fold;
        self.repo = Some(repo);
    }
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let mut cache = HashMap::new();
        let keys = reference_one(&self.fold.lists, q, i);
        keys.iter()
            .map(|k| read_at(repo, &mut cache, &self.fold.locs[k]))
            .collect()
    }
    fn all(&mut self) -> BTreeMap<String, Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let mut cache = HashMap::new();
        self.fold
            .locs
            .iter()
            .map(|(k, l)| (k.clone(), read_at(repo, &mut cache, l)))
            .collect()
    }
    fn repack(&mut self) -> String {
        let repo = self.repo.take().unwrap();
        let (repo, how) = repack_store(repo, &self.dir, false);
        self.repo = Some(repo);
        self.reopen();
        how
    }
}

struct LogIndex {
    dir: PathBuf,
    repo: Option<Repo<PackStore>>,
    root: Option<Id>,
    pending: BTreeMap<String, Option<Node>>,
    locs: HashMap<String, Loc>,
    last_flush: u64,
}

impl LogIndex {
    fn edits(&mut self, seg: Id, recs: &[Rec]) {
        for r in recs {
            match r {
                Rec::Msg {
                    key,
                    off,
                    len,
                    bytes,
                } => {
                    let l = Loc {
                        seg,
                        off: *off,
                        len: *len,
                    };
                    self.locs.insert(key.clone(), l);
                    let lb = loc_bytes(&l);
                    let conv = header(bytes, "in").unwrap();
                    let mut put = |k: String| {
                        self.pending.insert(k.clone(), Some(inline(k, &lb)));
                    };
                    put(format!("c/{conv}/{key}"));
                    if let Some(a) = header(bytes, "about") {
                        put(format!("a/{a}!{key}"));
                    }
                    match header(bytes, "kind").as_deref() {
                        Some("alert") => put(format!("o/{conv}")),
                        Some("recovery") => {
                            self.pending.insert(format!("o/{conv}"), None);
                        }
                        _ => {}
                    }
                }
                Rec::State { rcpt, key, place } => {
                    let k = format!("u/{rcpt}/{key}");
                    match place.as_str() {
                        "unread" => {
                            let lb = loc_bytes(&self.locs[key]);
                            self.pending.insert(k.clone(), Some(inline(k, &lb)));
                        }
                        "read" | "acked" => {
                            self.pending.insert(k, None);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn flush(&mut self, head: Id) {
        let repo = self.repo.as_mut().unwrap();
        let mut edits = std::mem::take(&mut self.pending);
        edits.insert(
            "_upto".into(),
            Some(inline("_upto".into(), head.as_bytes())),
        );
        let root = repo.graph_edit(self.root.as_ref().unwrap(), edits).unwrap();
        let t = tree(repo, vec![("index", Kind::Graph, root)]);
        repo.commit("msg-index", t, "").unwrap();
        self.root = Some(root);
    }
}

impl Layout for LogIndex {
    fn name(&self) -> &str {
        "log+index"
    }
    fn dir(&self) -> &Path {
        &self.dir
    }
    fn tick(&mut self, wl: &Workload, at: u64, evs: &[Ev]) {
        let repo = self.repo.as_mut().unwrap();
        let (c, id) = LogLayout::write_record(repo, wl, at, evs);
        let rec = record(wl, at, evs).0;
        self.edits(id, &parse_record(&rec));
        if at >= self.last_flush + 3600 {
            self.flush(c);
            self.last_flush = at;
        }
    }
    fn end(&mut self) {
        self.repo.as_mut().unwrap().sync().unwrap();
    }
    fn reopen(&mut self) {
        self.repo = None;
        self.pending.clear();
        self.locs.clear();
        let repo = Repo::new(PackStore::open(&self.dir).unwrap());
        let c = repo.store().get_ref("msg-index").unwrap().unwrap();
        let root = entry_of(&repo, &commit_of(&repo, &c).tree, "index");
        let upto_node = repo.graph_node(&root, "_upto").unwrap().unwrap();
        let upto = Id::from_bytes(payload(&repo, &upto_node.target)[..32].try_into().unwrap());
        let tail = records_after(&repo, Some(upto));
        self.root = Some(root);
        self.repo = Some(repo);
        for (_, rec) in tail {
            let b = self.repo.as_ref().unwrap().read_content(&rec).unwrap();
            let recs = parse_record(&b);
            // an unread mark in the tail may name a message from before it
            let here: BTreeSet<&String> = recs
                .iter()
                .filter_map(|r| {
                    if let Rec::Msg { key, .. } = r {
                        Some(key)
                    } else {
                        None
                    }
                })
                .collect();
            for r in &recs {
                if let Rec::State { key, place, .. } = r
                    && place == "unread"
                    && !here.contains(key)
                    && !self.locs.contains_key(key)
                {
                    let l = self.lookup(key);
                    self.locs.insert(key.clone(), l);
                }
            }
            self.edits(rec, &recs);
        }
    }
    fn ask_one(&mut self, q: &Questions, i: usize) -> Vec<Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let root = self.root.unwrap();
        let mut cache = HashMap::new();
        let mut nodes = repo
            .graph_prefix_pending(&root, &self.pending, &prefixes(q)[i])
            .unwrap();
        if i == 0 {
            nodes.reverse();
            nodes.truncate(INBOX);
        }
        nodes
            .iter()
            .map(|n| read_at(repo, &mut cache, &loc_from(&payload(repo, &n.target))))
            .collect()
    }
    fn all(&mut self) -> BTreeMap<String, Vec<u8>> {
        let repo = self.repo.as_ref().unwrap();
        let mut out = BTreeMap::new();
        for (_, rec) in records_after(repo, None) {
            for r in parse_record(&repo.read_content(&rec).unwrap()) {
                if let Rec::Msg { key, bytes, .. } = r {
                    out.insert(key, bytes);
                }
            }
        }
        out
    }
    fn repack(&mut self) -> String {
        let repo = self.repo.take().unwrap();
        let (repo, how) = repack_store(repo, &self.dir, false);
        self.repo = Some(repo);
        self.reopen();
        how
    }
}

impl LogIndex {
    /// Where a message is, from the index (its conversation entry).
    fn lookup(&self, key: &str) -> Loc {
        let repo = self.repo.as_ref().unwrap();
        let root = self.root.unwrap();
        let hit = repo
            .graph_prefix_pending(&root, &self.pending, "c/")
            .unwrap()
            .into_iter()
            .find(|n| n.label.ends_with(key))
            .unwrap();
        loc_from(&payload(repo, &hit.target))
    }
}

// ------------------------------------------------------------------ runner

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn median_us(runs: usize, mut f: impl FnMut()) -> f64 {
    let mut v: Vec<f64> = (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64() * 1e6
        })
        .collect();
    pct(&mut v, 0.5)
}

fn check(l: &mut dyn Layout, wl: &Workload, want: &[Vec<String>; 4], q: &Questions, when: &str) {
    let by_key: HashMap<&str, &Vec<u8>> =
        wl.msgs.iter().map(|m| (m.key.as_str(), &m.bytes)).collect();
    let got = l.ask(q);
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        let w: Vec<&Vec<u8>> = w.iter().map(|k| by_key[k.as_str()]).collect();
        let g: Vec<&Vec<u8>> = g.iter().collect();
        assert!(g == w, "{} list {i} differs {when}", l.name());
    }
    let all = l.all();
    assert_eq!(
        all.len(),
        wl.msgs.len(),
        "{} message count {when}",
        l.name()
    );
    for m in &wl.msgs {
        assert!(
            all.get(&m.key) == Some(&m.bytes),
            "{} message {} {when}",
            l.name(),
            m.key
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let days: u64 = args.first().map_or(7, |a| a.parse().unwrap());
    let scale: f64 = args.get(1).map_or(1.0, |a| a.parse().unwrap());
    let docs = PathBuf::from(args.get(2).cloned().unwrap_or("../../docs".into()));
    let pool = paragraphs(&docs);
    let wl = workload(days, scale, &pool);
    let n_state = wl
        .ticks
        .iter()
        .flat_map(|t| &t.1)
        .filter(|e| matches!(e, Ev::State { .. }))
        .count();
    let msg_bytes: usize = wl.msgs.iter().map(|m| m.bytes.len()).sum();
    let distinct: BTreeSet<&str> = wl.msgs.iter().map(|m| m.body.as_str()).collect();
    println!(
        "{{\"workload\":{{\"days\":{days},\"scale\":{scale},\"messages\":{},\"state_changes\":{n_state},\"ticks\":{},\"message_bytes\":{msg_bytes},\"distinct_bodies\":{},\"paragraph_pool\":{}}}}}",
        wl.msgs.len(),
        wl.ticks.len(),
        distinct.len(),
        pool.len()
    );
    let mut reference_lists = Lists::default();
    for (_, evs) in &wl.ticks {
        for e in evs {
            reference_lists.apply(&wl, e);
        }
    }
    let busiest = |m: &HashMap<String, Vec<String>>, skip: &str| {
        let mut v: Vec<_> = m.iter().filter(|(k, _)| !k.starts_with(skip)).collect();
        v.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
        v[0].0.clone()
    };
    let q = Questions {
        rcpt: PEOPLE[0].into(),
        conv: busiest(&reference_lists.conv, "c/job-"),
        about: busiest(&reference_lists.about, "run/"),
    };
    let want = reference(&reference_lists, &q);
    println!(
        "{{\"questions\":{{\"inbox\":{},\"conversation\":{},\"about\":{},\"open\":{}}}}}",
        want[0].len(),
        want[1].len(),
        want[2].len(),
        want[3].len()
    );
    let base = std::env::temp_dir().join("e791");
    std::fs::create_dir_all(&base).unwrap();
    let only: Option<String> = args.get(3).cloned();
    let mut layouts: Vec<Box<dyn Layout>> = Vec::new();
    for name in ["jsonl", "db", "graph", "log", "log+index"] {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        let dir = base.join(name.replace('+', "_"));
        fresh(&dir);
        layouts.push(match name {
            "jsonl" => Box::new(Jsonl {
                out: Some(std::io::BufWriter::new(
                    std::fs::File::create(&dir).unwrap(),
                )),
                dir,
            }),
            "db" => {
                let mut repo = Repo::new(PackStore::open(&dir).unwrap());
                let db = repo.db_empty().unwrap();
                Box::new(DbLayout {
                    dir,
                    repo: Some(repo),
                    db: Some(db),
                    seq: 0,
                })
            }
            "graph" => {
                let mut repo = Repo::new(PackStore::open(&dir).unwrap());
                let root = repo.put_graph(vec![]).unwrap();
                Box::new(GraphLayout {
                    dir,
                    repo: Some(repo),
                    root: Some(root),
                })
            }
            "log" => Box::new(LogLayout {
                repo: Some(Repo::new(PackStore::open(&dir).unwrap())),
                dir,
                fold: Fold::default(),
                last_ckpt: START,
                head: None,
            }),
            _ => {
                let mut repo = Repo::new(PackStore::open(&dir).unwrap());
                let root = repo.put_graph(vec![]).unwrap();
                Box::new(LogIndex {
                    dir,
                    repo: Some(repo),
                    root: Some(root),
                    pending: BTreeMap::new(),
                    locs: HashMap::new(),
                    last_flush: START,
                })
            }
        });
    }
    for l in layouts.iter_mut() {
        let mut ticks = Vec::with_capacity(wl.ticks.len());
        let t0 = Instant::now();
        for (at, evs) in &wl.ticks {
            let t = Instant::now();
            l.tick(&wl, *at, evs);
            ticks.push(t.elapsed().as_secs_f64() * 1e3);
        }
        l.end();
        let write_s = t0.elapsed().as_secs_f64();
        let bytes = du(l.dir());
        l.reopen();
        check(l.as_mut(), &wl, &want, &q, "after the run");
        let start_us = median_us(5, || {
            l.reopen();
            black_box(l.ask_one(&q, 0));
        });
        let mut qs = [0.0f64; 4];
        for (i, slot) in qs.iter_mut().enumerate() {
            *slot = median_us(21, || {
                black_box(l.ask_one(&q, i));
            });
        }
        // tick times on the first and the last day, to see growth
        let day = |d: u64| -> f64 {
            let mut v: Vec<f64> = wl
                .ticks
                .iter()
                .zip(&ticks)
                .filter(|((at, _), _)| (at - START) / 86_400 == d)
                .map(|(_, ms)| *ms)
                .collect();
            pct(&mut v, 0.5)
        };
        let (first, last) = (day(0), day(days - 1));
        let p50 = pct(&mut ticks.clone(), 0.5);
        let p99 = pct(&mut ticks.clone(), 0.99);
        let max = pct(&mut ticks, 1.0);
        println!(
            "{{\"layout\":\"{}\",\"phase\":\"run\",\"bytes\":{bytes},\"bytes_per_day\":{:.0},\"write_s\":{write_s:.2},\"tick_ms_p50\":{p50:.3},\"tick_ms_p50_first_day\":{first:.3},\"tick_ms_p50_last_day\":{last:.3},\"tick_ms_p99\":{p99:.3},\"tick_ms_max\":{max:.3},\"start_us\":{start_us:.0},\"inbox_us\":{:.0},\"conversation_us\":{:.0},\"about_us\":{:.0},\"open_us\":{:.0}}}",
            l.name(),
            bytes as f64 / days as f64,
            qs[0],
            qs[1],
            qs[2],
            qs[3]
        );
        if l.name() == "jsonl" {
            continue;
        }
        let t = Instant::now();
        let how = l.repack();
        let repack_s = t.elapsed().as_secs_f64();
        let repacked = du(l.dir());
        check(l.as_mut(), &wl, &want, &q, "after cleanup");
        let start_repacked_us = median_us(5, || {
            l.reopen();
            black_box(l.ask_one(&q, 0));
        });
        let mut qr = [0.0f64; 4];
        for (i, slot) in qr.iter_mut().enumerate() {
            *slot = median_us(21, || {
                black_box(l.ask_one(&q, i));
            });
        }
        println!(
            "{{\"layout\":\"{}\",\"phase\":\"cleanup\",\"how\":{},\"bytes\":{repacked},\"cleanup_s\":{repack_s:.2},\"start_us\":{start_repacked_us:.0},\"inbox_us\":{:.0},\"conversation_us\":{:.0},\"about_us\":{:.0},\"open_us\":{:.0}}}",
            l.name(),
            esc(&how),
            qr[0],
            qr[1],
            qr[2],
            qr[3]
        );
    }
}
