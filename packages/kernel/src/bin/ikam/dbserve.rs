//! `ikam db serve`: the database mode (src/db.rs) over HTTP, so another
//! program can keep its records in ikam (E229).
//!
//! Each database NAME is the ref `db/NAME`; every append is committed before
//! it is answered (ack after commit), so an answered write survives a crash.
//! Reads take `at=COMMIT` to read an earlier version, and default to the
//! head.
//!
//! Routes, under `/db/NAME/`:
//! - `POST append`: a batch of events, binary (below); header `If-Head: N`
//!   refuses the batch with 409 unless the log's last sequence number is N.
//!   Answers `{"head":N,"commit":"..."}`.
//! - `GET get?key=K`: the value's bytes, or 404.
//! - `POST get`: keys one per line in the body; answers the frames of the
//!   keys that are set.
//! - `GET scan?prefix=P` or `?start=S&end=E`, with `limit=N` and `reverse=1`:
//!   frames in key order (reversed from the last with `reverse`).
//! - `GET count?prefix=P` (or start and end): `{"count":N}`, reading no values.
//! - `POST span`: prefixes one per line; for each, three frames: the prefix
//!   and its key count in decimal, then its first and its last pair (an
//!   empty key and value when it has none). One request in place of a
//!   count and two scans per prefix (E229: a list of 20 groups made 60).
//!   With `--keep-counts N` (E233) `count?prefix=` and `span` read kept
//!   counts for prefixes ending in `/` of up to N segments.
//! - `GET head`: `{"head":N,"commit":"..."|null}`.
//! - `GET views` and `GET view?name=V`: kept groups and indexes read from
//!   `--views FILE` (E361, `dbviews.rs`).
//! - `GET search?q=TEXT&prefix=P`, `POST vsearch?prefix=VP` and their
//!   fusion: ranked and vector search (E358, `dbsearch.rs`); vector
//!   searches take `filter=F` (E534).
//!
//! `GET /db/` lists the databases. Add `format=json` to a scan or a get for
//! `[["key","value"],...]` (values must be UTF-8: another value is refused
//! with 415, unless `binary=base64` (E434, off by default) answers it as
//! `["key",{"base64":"..."}]`).
//!
//! Frames (`application/x-ikam-kv`): for each pair, key length (u32, big
//! endian), key, value length, value. Events (`application/x-ikam-events`):
//! for each, an op byte (0 upsert, 1 remove, 2 remove with its subtree,
//! 3 remove a key range, E240), then key, idempotency key and the value
//! (upsert) or the range's end (3), each as a u32 length and its bytes.
//!
//! A password: `IKAM_AUTH` for every request, as in `ikam live`;
//! `IKAM_READ_AUTH` (another `ikam passwd` line) may also read.
//! `--auth-fails N/m` (E570, off; or a spec's `auth.fails`, `servespec.rs`)
//! lets each user name fail N times, then once each minute/N; past that,
//! every request naming it waits (429 with `Retry-After`), the right
//! password included, as `auth-fails` does in `ikam host` (E592).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use ikam_kernel::{Db, Error, Event, Id, Op, Repo, Store};

use crate::auth::{Auth, Fails, Hosts, named};
use crate::http::{self, Request, Response};
use crate::json::quote;
use crate::tokens::Rate;

pub const EVENTS: &str = "application/x-ikam-events";
pub const FRAMES: &str = "application/x-ikam-kv";

/// Head commit and database of each name opened so far.
type Heads = HashMap<String, (Option<Id>, Db)>;

/// Makes another `Repo` on the writer's store (`Repo::sibling` on a
/// `SharedStore`), for reads that need not wait for the writer (E232,
/// `--concurrent-reads`).
pub type ReaderFactory<S> = Box<dyn Fn(&Repo<S>) -> Repo<S> + Send + Sync>;

/// How to make a reader, and the readers made so far and not in use.
type Readers<S> = (ReaderFactory<S>, Mutex<Vec<Repo<S>>>);

/// What the server holds. Writes go through `writer`, one at a time. Reads
/// use `writer` too unless `readers` makes their own `Repo`s on a shared
/// store (E232), so a page that reads many chunks does not hold up an
/// append and two pages do not wait for each other. Each read works from
/// the roots of the head it saw when it started.
pub struct Server<S: Store> {
    writer: Mutex<Repo<S>>,
    heads: Mutex<Heads>,
    readers: Option<Readers<S>>,
    /// Keep counts of key prefixes up to this many segments (E233); 0: no.
    keep_counts: u32,
    /// E368: fold appends into the kv view once this many events wait
    /// (and before a read of the head); 0: fold every append.
    defer_kv: u64,
    /// Ranked and vector search indexes (E358), built when first searched.
    search: crate::dbsearch::Kept,
    /// Kept views (E361), built on a database's first view request.
    views: Option<crate::dbviews::Served>,
    /// Other processes write this store too (E370): appends commit only
    /// over the head they read, and read again on a conflict.
    shared: bool,
    /// E376: drop upserts that would write a key's current value again.
    skip_unchanged: bool,
    /// E376: per database, the keys written since its kv view's position,
    /// known while this process made every append since (see `Touched`).
    touched: Mutex<HashMap<String, Touched>>,
    /// E413: fold a database's deferred appends once no append has come
    /// for this long (None: only on a read or once `defer_kv` events wait).
    fold_idle: Option<std::time::Duration>,
    /// E413: when each database last took an append whose fold is still
    /// owed, for `fold_idle`.
    last_append: Mutex<HashMap<String, std::time::Instant>>,
}

/// E376: what a database's deferred appends wrote after its kv view's
/// position `kv_at`, up to log position `head`: each key's latest value
/// (by its id; `None` once removed). The kv view does not show these yet.
/// Only appends this process made are known: a database whose view lags
/// for another reason (a restart, a store written elsewhere) has no entry,
/// and nothing is skipped until its view next folds.
struct Touched {
    kv_at: u64,
    head: u64,
    keys: HashMap<String, Option<Id>>,
}

fn refname(name: &str) -> String {
    format!("db/{name}")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The head of `name` and its database, through the cache.
fn open<S: Store>(
    heads: &Mutex<Heads>,
    repo: &mut Repo<S>,
    name: &str,
) -> Result<(Option<Id>, Db), Error> {
    let head = repo.store().get_ref(&refname(name))?;
    if let Some(cached) = heads.lock().unwrap().get(name)
        && cached.0 == head
    {
        return Ok(*cached);
    }
    let db = match head {
        Some(c) => repo.db_at(&c)?,
        None => repo.db_empty()?,
    };
    heads.lock().unwrap().insert(name.to_string(), (head, db));
    Ok((head, db))
}

fn at<S: Store>(
    heads: &Mutex<Heads>,
    repo: &mut Repo<S>,
    name: &str,
    at: Option<&str>,
) -> Result<Db, Response> {
    match at {
        None => open(heads, repo, name).map(|(_, db)| db).map_err(fail),
        Some(hex) => {
            let id: Id = hex
                .parse()
                .map_err(|_| Response::text(400, "at: a full commit id"))?;
            // E368: a commit whose kv view lags is folded for the read.
            repo.db_at(&id)
                .and_then(|db| repo.db_catch_up(&db))
                .map_err(fail)
        }
    }
}

impl<S: Store> Server<S> {
    pub fn new(repo: Repo<S>, readers: Option<ReaderFactory<S>>) -> Server<S> {
        Server {
            writer: Mutex::new(repo),
            heads: Mutex::new(HashMap::new()),
            readers: readers.map(|f| (f, Mutex::new(Vec::new()))),
            keep_counts: 0,
            search: Default::default(),
            defer_kv: 0,
            views: None,
            shared: false,
            skip_unchanged: false,
            touched: Mutex::new(HashMap::new()),
            fold_idle: None,
            last_append: Mutex::new(HashMap::new()),
        }
    }

    /// E413 (off by default): fold a database's deferred appends (E368)
    /// once it has taken no append for `idle`, in the background, so the
    /// next read finds its view caught up instead of folding first. Fits a
    /// database written in bursts with quiet between, such as a collector
    /// whose jobs run every few minutes: the fold that `--defer-kv` saves
    /// from each append is paid between bursts, not by the first reader.
    /// An append that arrives during a fold waits for it, as it would
    /// for a read's.
    pub fn fold_idle(mut self, idle: Option<std::time::Duration>) -> Server<S> {
        self.fold_idle = idle;
        self
    }

    /// E413: fold every database whose last append is older than
    /// `fold_idle` and whose view still lags. Returns how many it folded.
    pub fn fold_idle_pass(&self) -> usize {
        let Some(idle) = self.fold_idle else {
            return 0;
        };
        let due: Vec<String> = {
            let mut last = self.last_append.lock().unwrap();
            let due: Vec<String> = last
                .iter()
                .filter(|(_, t)| t.elapsed() >= idle)
                .map(|(n, _)| n.clone())
                .collect();
            for n in &due {
                last.remove(n);
            }
            due
        };
        let mut folded = 0;
        for name in due {
            match self.settle(&name) {
                Ok(()) => folded += 1,
                Err(e) => say!("{} fold of {name} when idle: {e}", crate::live::stamp()),
            }
        }
        folded
    }

    /// E376 (off by default): an upsert whose key holds those very bytes
    /// already is dropped from its batch instead of logged, so importing
    /// unchanged rows again writes nothing. Its idempotency key is then
    /// not recorded, which a client that reuses idempotency keys for other
    /// values could notice. Off with a shared store (other processes'
    /// pending writes are not known).
    pub fn skip_unchanged(mut self, skip: bool) -> Server<S> {
        self.skip_unchanged = skip;
        self
    }

    /// E376: `events` without the upserts that would write a key's current
    /// value again, and how many were dropped. A key's current value is
    /// the one a pending deferred append wrote, else the kv view's. A key
    /// already written earlier in the batch is kept (that write may be a
    /// retry the log skips), and a subtree or range removal leaves it and
    /// every event after it as they are.
    fn drop_unchanged(
        &self,
        repo: &Repo<S>,
        name: &str,
        db: &Db,
        seq: u64,
        events: &[Event],
    ) -> Result<(Vec<Event>, usize), Error> {
        let touched = self.touched.lock().unwrap();
        let none = HashMap::new();
        let pending = if db.kv_at == seq {
            &none
        } else {
            match touched.get(name) {
                Some(t) if t.kv_at == db.kv_at && t.head == seq => &t.keys,
                _ => return Ok((events.to_vec(), 0)),
            }
        };
        let simple = |e: &Event| matches!(e.op, Op::Upsert(_) | Op::Remove { subtree: false });
        let lookup: BTreeSet<String> = events
            .iter()
            .take_while(|e| simple(e))
            .filter(|e| matches!(e.op, Op::Upsert(_)) && !pending.contains_key(&e.key))
            .map(|e| e.key.clone())
            .collect();
        let view: HashMap<String, Id> = repo
            .db_get_many(db, &lookup)?
            .into_iter()
            .map(|(k, v)| (k, Id::of(&v)))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut kept = Vec::with_capacity(events.len());
        for (i, e) in events.iter().enumerate() {
            if !simple(e) {
                kept.extend_from_slice(&events[i..]);
                break;
            }
            let value = match &e.op {
                Op::Upsert(v) => Some(Id::of(v)),
                _ => None,
            };
            let current = match pending.get(&e.key) {
                Some(v) => *v,
                None => view.get(&e.key).copied(),
            };
            if seen.insert(e.key.as_str()) && value.is_some() && value == current {
                continue;
            }
            kept.push(e.clone());
        }
        let dropped = events.len() - kept.len();
        Ok((kept, dropped))
    }

    /// E376: record what an append from `db` (log at `seq`) to `new` wrote.
    fn note_touched(&self, name: &str, db: &Db, seq: u64, new: &Db, events: &[Event]) {
        let mut touched = self.touched.lock().unwrap();
        if new.kv_at == new.ids_at {
            touched.insert(
                name.to_string(),
                Touched {
                    kv_at: new.kv_at,
                    head: new.ids_at,
                    keys: HashMap::new(),
                },
            );
            return;
        }
        let known = db.kv_at == seq
            || touched
                .get(name)
                .is_some_and(|t| t.kv_at == db.kv_at && t.head == seq);
        let simple = events
            .iter()
            .all(|e| matches!(e.op, Op::Upsert(_) | Op::Remove { subtree: false }));
        // Every event logged (none a retry), so each is the key's latest.
        let all_logged = new.ids_at - seq == events.len() as u64;
        if !known || !simple || !all_logged || new.kv_at != db.kv_at {
            touched.remove(name);
            return;
        }
        // A fold since the last append (a read's `settle`) starts a new
        // interval: what the entry held is folded already.
        if db.kv_at == seq {
            touched.remove(name);
        }
        let t = touched.entry(name.to_string()).or_insert(Touched {
            kv_at: db.kv_at,
            head: seq,
            keys: HashMap::new(),
        });
        for e in events {
            let value = match &e.op {
                Op::Upsert(v) => Some(Id::of(v)),
                _ => None,
            };
            t.keys.insert(e.key.clone(), value);
        }
        t.head = new.ids_at;
    }

    /// E368: leave appends' kv folding until `events` wait (0: off).
    pub fn defer_kv(mut self, events: u64) -> Server<S> {
        self.defer_kv = events;
        self
    }

    /// E368: before a read of `name`'s head, fold whatever the kv view lags
    /// behind the log and commit it, so a read sees every answered write.
    /// Only the cached head is looked at when nothing lags, unless other
    /// processes write the store (E370), whose head may have moved.
    fn settle(&self, name: &str) -> Result<(), Error> {
        if !self.shared
            && let Some((_, db)) = self.heads.lock().unwrap().get(name)
            && db.kv_at == db.ids_at
        {
            return Ok(());
        }
        let mut repo = self.writer.lock().unwrap();
        let mut tries = 0;
        loop {
            let (head, db) = open(&self.heads, &mut repo, name)?;
            if db.kv_at == repo.db_head(&db.log)? {
                return Ok(());
            }
            let caught = repo.db_catch_up(&db)?;
            let msg = format!("db: fold {} event(s)", caught.kv_at - db.kv_at);
            let c = match head {
                Some(base) if self.shared => repo.db_commit_at(&refname(name), base, &caught, &msg),
                _ => repo.db_commit(&refname(name), &caught, &msg),
            };
            match c {
                // Another process moved the head: fold over its head.
                Err(Error::RefConflict(_)) if self.shared && tries < 16 => tries += 1,
                c => {
                    self.heads
                        .lock()
                        .unwrap()
                        .insert(name.to_string(), (Some(c?), caught));
                    return Ok(());
                }
            }
        }
    }

    /// Keep `views` for every database (E361).
    pub fn views(mut self, views: Option<crate::dbviews::Served>) -> Server<S> {
        self.views = views;
        self
    }

    /// Other processes write this store too (E370; off by default). Each
    /// handle sees what they store (`Repo::refresh_ledger`, E298, which
    /// the caller sets on the repo), and an append commits only over the
    /// head it read (`db_commit_at`), reading the new head and applying its
    /// events again on a conflict, so no process's events are lost.
    pub fn shared_store(mut self, shared: bool) -> Server<S> {
        self.shared = shared;
        self
    }

    /// Search vector rows with `index` (E358; exact by default).
    pub fn vector_index(mut self, index: crate::dbsearch::VectorIndex) -> Server<S> {
        self.search.index = index;
        self
    }

    /// Link a graph's first build on `n` threads (E389; off by default: 1).
    /// The graph differs a little from one linked a row at a time (E332).
    pub fn vector_threads(mut self, n: usize) -> Server<S> {
        self.search.threads = n;
        self
    }

    /// Keep BM25 views on refs across restarts (E369; off by default).
    pub fn keep_search(mut self, keep: bool) -> Server<S> {
        self.search.keep = keep;
        self
    }

    /// Keep counts of key prefixes of up to `depth` segments in every
    /// database this server appends to (E233): built on a database's next
    /// append when it has none, and edited by each append after.
    pub fn keep_counts(mut self, depth: u32) -> Server<S> {
        self.keep_counts = depth;
        self
    }

    /// Run a read with a `Repo`: a reader of its own when there are
    /// readers, else the writer.
    fn read<T>(&self, f: impl FnOnce(&mut Repo<S>) -> T) -> T {
        match &self.readers {
            None => f(&mut self.writer.lock().unwrap()),
            Some((make, pool)) => {
                let pooled = pool.lock().unwrap().pop();
                let mut repo = pooled.unwrap_or_else(|| make(&self.writer.lock().unwrap()));
                let out = f(&mut repo);
                pool.lock().unwrap().push(repo);
                out
            }
        }
    }
}

fn fail(e: Error) -> Response {
    match e {
        Error::IdempotencyConflict(k) => Response::text(
            409,
            format!("idempotency key {k} was used for another event"),
        ),
        Error::InvalidName(k) => Response::text(400, format!("invalid key {k:?}")),
        e => Response::text(500, e.to_string()),
    }
}

/// Decode a body of events.
pub fn decode_events(mut b: &[u8]) -> Result<Vec<Event>, String> {
    fn take<'a>(b: &mut &'a [u8]) -> Result<&'a [u8], String> {
        if b.len() < 4 {
            return Err("truncated length".into());
        }
        let n = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
        if b.len() < 4 + n {
            return Err("truncated field".into());
        }
        let out = &b[4..4 + n];
        *b = &b[4 + n..];
        Ok(out)
    }
    let text = |v: &[u8]| String::from_utf8(v.to_vec()).map_err(|_| "keys are UTF-8".to_string());
    let mut out = Vec::new();
    while let Some((&op, rest)) = b.split_first() {
        b = rest;
        let key = text(take(&mut b)?)?;
        let idem = text(take(&mut b)?)?;
        out.push(match op {
            0 => Event::upsert(&key, take(&mut b)?, &idem),
            1 | 2 => Event::remove(&key, op == 2, &idem),
            3 => Event::remove_range(&key, &text(take(&mut b)?)?, &idem),
            _ => return Err(format!("unknown op {op}")),
        });
    }
    Ok(out)
}

/// Encode events as `decode_events` reads them (the tests and clients).
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_events(events: &[Event]) -> Vec<u8> {
    let mut out = Vec::new();
    let put = |out: &mut Vec<u8>, b: &[u8]| {
        out.extend_from_slice(&(b.len() as u32).to_be_bytes());
        out.extend_from_slice(b);
    };
    for e in events {
        match &e.op {
            ikam_kernel::Op::Upsert(v) => {
                out.push(0);
                put(&mut out, e.key.as_bytes());
                put(&mut out, e.idempotency_key.as_bytes());
                put(&mut out, v);
            }
            ikam_kernel::Op::Remove { subtree } => {
                out.push(if *subtree { 2 } else { 1 });
                put(&mut out, e.key.as_bytes());
                put(&mut out, e.idempotency_key.as_bytes());
            }
            ikam_kernel::Op::RemoveRange { end } => {
                out.push(3);
                put(&mut out, e.key.as_bytes());
                put(&mut out, e.idempotency_key.as_bytes());
                put(&mut out, end.as_bytes());
            }
        }
    }
    out
}

fn frames(pairs: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in pairs {
        out.extend_from_slice(&(k.len() as u32).to_be_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&(v.len() as u32).to_be_bytes());
        out.extend_from_slice(v);
    }
    out
}

fn pairs_response(req: &Request, pairs: Vec<(String, Vec<u8>)>) -> Response {
    if req.param("format").as_deref() == Some("json") {
        let base64 = req.param("binary").as_deref() == Some("base64");
        let mut items = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            let v = match String::from_utf8(v) {
                Ok(v) => quote(&v),
                Err(e) if base64 => crate::json::value(e.as_bytes()).encode(),
                Err(_) => return Response::text(415, format!("value of {k:?} is not UTF-8")),
            };
            items.push(format!("[{},{}]", quote(&k), v));
        }
        Response::new(200).body("application/json", format!("[{}]", items.join(",")))
    } else {
        Response::new(200).body(FRAMES, frames(&pairs))
    }
}

fn head_json(head: Option<Id>, seq: u64) -> String {
    format!(
        "{{\"head\":{seq},\"commit\":{}}}",
        head.map_or("null".to_string(), |c| quote(&c.to_string()))
    )
}

fn handle<S: Store>(srv: &Server<S>, req: &Request) -> Response {
    let path = http::decode(&req.path, false);
    let Some(rest) = path.strip_prefix("/db/") else {
        return Response::text(404, "not found");
    };
    if rest.is_empty() {
        let names: Vec<String> = match srv.read(|r| r.store().refs()) {
            Ok(refs) => refs
                .into_iter()
                .filter_map(|(r, _)| r.strip_prefix("db/").map(quote))
                .collect(),
            Err(e) => return fail(e),
        };
        return Response::new(200).body("application/json", format!("[{}]", names.join(",")));
    }
    let Some((name, route)) = rest.split_once('/') else {
        return Response::text(404, "not found");
    };
    if !valid_name(name) {
        return Response::text(400, "database names are [A-Za-z0-9._-]");
    }
    match (req.method.as_str(), route) {
        ("POST", "append") => return append(srv, name, req),
        // E368: a search answers at the head, so it folds what waits first.
        ("GET" | "POST", "search") | ("POST", "vsearch") => {
            return match srv.settle(name) {
                Ok(()) => search(srv, name, req),
                Err(e) => fail(e),
            };
        }
        // E368: a view answers at the head, so it folds what waits first.
        ("GET", "views" | "view") => {
            return match srv.settle(name) {
                Ok(()) => views(srv, name, route, req),
                Err(e) => fail(e),
            };
        }
        _ => {}
    }
    let heads = &srv.heads;
    let at_param = req.param("at");
    if at_param.is_none()
        && route != "head"
        && let Err(e) = srv.settle(name)
    {
        return fail(e);
    }
    srv.read(|repo| {
        let at = at_param.as_deref();
        match (req.method.as_str(), route) {
            ("GET", "head") => match open(heads, repo, name) {
                Ok((head, db)) => match repo.db_head(&db.log) {
                    Ok(seq) => Response::new(200).body("application/json", head_json(head, seq)),
                    Err(e) => fail(e),
                },
                Err(e) => fail(e),
            },
            ("GET", "get") => {
                let Some(key) = req.param("key") else {
                    return Response::text(400, "get?key=K");
                };
                let db = match self::at(heads, repo, name, at) {
                    Ok(db) => db,
                    Err(r) => return r,
                };
                match repo.db_get(&db, &key) {
                    Ok(Some(v)) if req.param("format").as_deref() == Some("json") => {
                        pairs_response(req, vec![(key, v)])
                    }
                    Ok(Some(v)) => Response::new(200).body("application/octet-stream", v),
                    Ok(None) => Response::text(404, "no such key"),
                    Err(e) => fail(e),
                }
            }
            ("POST", "get") => {
                let Ok(body) = std::str::from_utf8(&req.body) else {
                    return Response::text(400, "keys are UTF-8");
                };
                let db = match self::at(heads, repo, name, at) {
                    Ok(db) => db,
                    Err(r) => return r,
                };
                let mut out = Vec::new();
                for key in body.lines().filter(|l| !l.is_empty()) {
                    match repo.db_get(&db, key) {
                        Ok(Some(v)) => out.push((key.to_string(), v)),
                        Ok(None) => {}
                        Err(e) => return fail(e),
                    }
                }
                pairs_response(req, out)
            }
            ("GET", "scan") => {
                let limit = match req.param("limit") {
                    None => usize::MAX,
                    Some(n) => match n.parse() {
                        Ok(n) => n,
                        Err(_) => return Response::text(400, "limit=N"),
                    },
                };
                let reverse = matches!(req.param("reverse").as_deref(), Some("1" | "true"));
                let db = match self::at(heads, repo, name, at) {
                    Ok(db) => db,
                    Err(r) => return r,
                };
                let got = match (req.param("prefix"), req.param("start")) {
                    (Some(p), None) => repo.db_prefix(&db, &p, limit, reverse),
                    (None, start) => {
                        let start = start.unwrap_or_default();
                        let end = req.param("end");
                        repo.db_range(&db, &start, end.as_deref(), limit, reverse)
                    }
                    (Some(_), Some(_)) => return Response::text(400, "prefix or start, not both"),
                };
                match got {
                    Ok(pairs) => pairs_response(req, pairs),
                    Err(e) => fail(e),
                }
            }
            ("GET", "count") => {
                let db = match self::at(heads, repo, name, at) {
                    Ok(db) => db,
                    Err(r) => return r,
                };
                let (start, end) = match (req.param("prefix"), req.param("start")) {
                    (Some(p), None) => (p.clone(), ikam_kernel::prefix_end(&p)),
                    (None, start) => (start.unwrap_or_default(), req.param("end")),
                    (Some(_), Some(_)) => return Response::text(400, "prefix or start, not both"),
                };
                let n = match req.param("prefix") {
                    Some(p) => repo.db_count_prefix(&db, &p),
                    None => repo.db_count(&db, &start, end.as_deref()),
                };
                match n {
                    Ok(n) => {
                        Response::new(200).body("application/json", format!("{{\"count\":{n}}}"))
                    }
                    Err(e) => fail(e),
                }
            }
            ("POST", "span") => {
                let Ok(body) = std::str::from_utf8(&req.body) else {
                    return Response::text(400, "prefixes are UTF-8");
                };
                let db = match self::at(heads, repo, name, at) {
                    Ok(db) => db,
                    Err(r) => return r,
                };
                let prefixes: Vec<&str> = body.lines().filter(|l| !l.is_empty()).collect();
                let counts = match repo.db_count_prefixes(&db, &prefixes) {
                    Ok(n) => n,
                    Err(e) => return fail(e),
                };
                let mut out = Vec::new();
                for (p, n) in prefixes.into_iter().zip(counts) {
                    out.push((p.to_string(), n.to_string().into_bytes()));
                    for reverse in [false, true] {
                        match repo.db_prefix(&db, p, 1, reverse) {
                            Ok(mut got) => out.push(got.pop().unwrap_or_default()),
                            Err(e) => return fail(e),
                        }
                    }
                }
                Response::new(200).body(FRAMES, frames(&out))
            }
            _ => Response::text(404, "not found"),
        }
    })
}

/// `search` and `vsearch` (E358, `dbsearch.rs`): the keyword view, and a
/// spec's cluster index (E532), are brought to the head under the writer's
/// lock (they write postings and lists), then the query runs on a reader.
fn search<S: Store>(srv: &Server<S>, name: &str, req: &Request) -> Response {
    let q = match crate::dbsearch::Query::parse(req, req.path.ends_with("/vsearch")) {
        Ok(q) => q,
        Err(r) => return r,
    };
    let (db, bm25, clusters, spec) = {
        let mut w = srv.writer.lock().unwrap();
        let db = match open(&srv.heads, &mut w, name) {
            Ok((_, db)) => db,
            Err(e) => return fail(e),
        };
        let spec = match srv.search.spec(&w, q.spec_name()) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let bm25 = match q.keyword_prefix() {
            None => None,
            Some(p) => match srv.search.bm25_at(&mut w, name, p, &db, spec.as_deref()) {
                Ok(v) => Some(v),
                Err(e) => return fail(e),
            },
        };
        // E532: a spec's cluster index, when it asks for one.
        let clusters = match q.vector_prefix() {
            None => None,
            Some(vp) => match srv
                .search
                .clusters_at(&mut w, name, vp, &db, spec.as_deref())
            {
                Ok(c) => c,
                Err(r) => return r,
            },
        };
        (db, bm25, clusters, spec)
    };
    srv.read(|r| {
        srv.search.answer(
            r,
            name,
            &db,
            bm25,
            clusters.as_deref(),
            spec.as_deref(),
            &q,
            req,
        )
    })
}

/// `GET views` and `GET view` (E361): the views are brought to the head
/// under the writer's lock, then read like any other read.
fn views<S: Store>(srv: &Server<S>, name: &str, route: &str, req: &Request) -> Response {
    let Some(served) = &srv.views else {
        return Response::text(404, "no views: start with --views FILE");
    };
    if route == "views" {
        return Response::new(200).body("application/json", served.list_json());
    }
    let Some(rule) = req.param("name").and_then(|v| served.rule(&v).cloned()) else {
        return Response::text(404, "no such view");
    };
    let limit = match req.param("limit").map(|n| n.parse()) {
        None => usize::MAX,
        Some(Ok(n)) => n,
        Some(Err(_)) => return Response::text(400, "limit=N"),
    };
    let index = rule.kind == crate::dbviews::Kind::Index;
    let prefix = match (index, req.param("eq"), req.param("prefix")) {
        (true, Some(x), None) => {
            format!("{}{}", crate::dbviews::index_value(&x), crate::dbviews::US)
        }
        (false, None, p) => p.unwrap_or_default(),
        _ => return Response::text(400, "an index takes eq=X; a group, prefix=P"),
    };
    // Kept views (E380) that fail a read are built afresh, once.
    let (db, rows) = loop {
        let (db, state) = {
            let mut w = srv.writer.lock().unwrap();
            let db = match open(&srv.heads, &mut w, name) {
                Ok((_, db)) => db,
                Err(e) => return fail(e),
            };
            match served.at(&mut w, name, &db) {
                Ok(st) => (db, st),
                Err(e) => return fail(e),
            }
        };
        match srv.read(|repo| served.rows(repo, &state, &rule.name, &prefix, limit)) {
            Ok(rows) => break (db, rows),
            Err(_) if served.forget(name) => continue,
            Err(e) => return fail(e),
        }
    };
    let keys_only = matches!(req.param("keys").as_deref(), Some("1" | "true"));
    srv.read(|repo| {
        if !index {
            return pairs_response(req, rows);
        }
        let keys = rows
            .into_iter()
            .map(|(_, k)| String::from_utf8(k).unwrap_or_default());
        if keys_only {
            return pairs_response(req, keys.map(|k| (k, Vec::new())).collect());
        }
        let keys: std::collections::BTreeSet<String> = keys.collect();
        match repo.db_get_many(&db, &keys) {
            Ok(pairs) if pairs.len() == keys.len() => pairs_response(req, pairs),
            Ok(_) => fail(Error::Decode("view row not in kv")),
            Err(e) => fail(e),
        }
    })
}

/// `POST append`, under the writer's lock.
fn append<S: Store>(srv: &Server<S>, name: &str, req: &Request) -> Response {
    if req
        .header("content-type")
        .is_some_and(|t| !t.starts_with(EVENTS))
    {
        return Response::text(415, format!("events are {EVENTS}"));
    }
    let events = match decode_events(&req.body) {
        Ok(e) => e,
        Err(e) => return Response::text(400, e),
    };
    let mut repo = srv.writer.lock().unwrap();
    // A conflict means another process committed since the head was read;
    // the events are applied again over its head (their idempotency keys
    // keep a retry from applying one twice).
    let mut tries = 0;
    loop {
        match append_once(srv, &mut repo, name, req, &events) {
            Err(Error::RefConflict(_)) if srv.shared && tries < 16 => tries += 1,
            Ok(r) => return r,
            Err(e) => return fail(e),
        }
    }
}

/// One try of `append`: read the head, apply `events`, commit.
fn append_once<S: Store>(
    srv: &Server<S>,
    repo: &mut Repo<S>,
    name: &str,
    req: &Request,
    events: &[Event],
) -> Result<Response, Error> {
    let (head, opened) = open(&srv.heads, repo, name)?;
    let db = match srv.keep_counts {
        0 => opened,
        // E368: counts are built from a current view, so a view left
        // behind by deferred appends folds first.
        d if !opened.counts.is_some_and(|c| c.depth == d) => {
            let o = repo.db_catch_up(&opened)?;
            repo.db_keep_counts(&o, d)?
        }
        d => repo.db_keep_counts(&opened, d)?,
    };
    let seq = repo.db_head(&db.log)?;
    if let Some(want) = req.header("if-head")
        && want.trim().parse::<u64>().ok() != Some(seq)
    {
        return Ok(Response::new(409).body("application/json", head_json(head, seq)));
    }
    // E376: unchanged upserts dropped, with `--skip-unchanged`.
    let (kept, skipped);
    let events = if srv.skip_unchanged && !srv.shared {
        (kept, skipped) = srv.drop_unchanged(repo, name, &db, seq, events)?;
        &kept[..]
    } else {
        skipped = 0;
        events
    };
    // E368: with `--defer-kv` the kv view folds once enough events wait;
    // without it, a view left behind (a store written with it) folds first.
    let new = if srv.defer_kv > 0 {
        let d = repo.db_append_deferred(&db, events)?;
        if d.ids_at - d.kv_at >= srv.defer_kv {
            repo.db_catch_up(&d)?
        } else {
            d
        }
    } else {
        let d = repo.db_catch_up(&db)?;
        repo.db_append(&d, events)?
    };
    if srv.skip_unchanged && !srv.shared {
        srv.note_touched(name, &db, seq, &new, events);
    }
    if new == db {
        // Every event was a retry (or unchanged) and no view was folded: nothing to
        // commit. (A batch of retries over a commit left behind by
        // `--defer-kv` still commits the folded view.)
        return Ok(Response::new(200).body("application/json", head_json(head, seq)));
    }
    let msg = match skipped {
        0 => format!("db: {} event(s)", new.ids_at - seq),
        n => format!("db: {} event(s), {n} unchanged skipped", new.ids_at - seq),
    };
    let c = match head {
        Some(base) if srv.shared => repo.db_commit_at(&refname(name), base, &new, &msg)?,
        None if srv.shared => repo.db_commit_new(&refname(name), &new, &msg)?,
        _ => repo.db_commit(&refname(name), &new, &msg)?,
    };
    srv.heads
        .lock()
        .unwrap()
        .insert(name.to_string(), (Some(c), new));
    if srv.fold_idle.is_some() {
        let mut last = srv.last_append.lock().unwrap();
        if new.kv_at < new.ids_at {
            last.insert(name.to_string(), std::time::Instant::now());
        } else {
            last.remove(name);
        }
    }
    Ok(Response::new(200).body("application/json", head_json(Some(c), new.ids_at)))
}

/// The answer that refuses `req`, if any: `auth` (IKAM_AUTH) lets in
/// everything, `reader` (IKAM_READ_AUTH) GETs. With `fails` (E570,
/// `--auth-fails`) a name past its failed sign-ins gets 429 whatever it
/// sends, and a refused request whose password neither line takes counts
/// one; the reader's right password sent with a write is refused without
/// counting.
pub(crate) fn gate(
    auth: Option<&Auth>,
    reader: Option<&Auth>,
    fails: Option<&Fails>,
    req: &Request,
) -> Option<Response> {
    let a = auth?;
    let name = fails.and_then(|_| named(req));
    if let (Some(f), Some(n)) = (fails, &name)
        && let Some(r) = f.paused(n)
    {
        return Some(r);
    }
    let refused = a.check(req)?;
    let reads = reader.is_some_and(|r| r.check(req).is_none());
    if reads && req.method == "GET" {
        return None;
    }
    if !reads && let (Some(f), Some(n)) = (fails, &name) {
        f.failed(n);
    }
    Some(refused)
}

/// Serve `repo`'s databases on 127.0.0.1:PORT until stopped; with
/// `readers`, reads use their own `Repo`s (E232).
pub fn serve<S: Store + Send + 'static>(
    repo: Repo<S>,
    readers: Option<ReaderFactory<S>>,
    (keep_counts, defer_kv, skip_unchanged, fold_idle): (u32, u64, bool, u64),
    (search, views, specs): (
        crate::dbsearch::SearchOpts,
        Option<crate::dbviews::Served>,
        Vec<crate::searchspec::Loaded>,
    ),
    port: u16,
    (allowed, auth_fails): (Vec<String>, Option<Rate>),
    log_requests: bool,
) -> Result<(), String> {
    let auth = Auth::from_env()?;
    let reader = match std::env::var("IKAM_READ_AUTH") {
        Ok(line) => Some(Auth::parse(&line)?),
        Err(_) => None,
    };
    if reader.is_some() && auth.is_none() {
        return Err("IKAM_READ_AUTH needs IKAM_AUTH too".into());
    }
    if auth_fails.is_some() && auth.is_none() {
        return Err(crate::servespec::NEEDS_AUTH.into());
    }
    let fails = auth_fails.map(Fails::new);
    // A handle set to see other writers' objects (`--shared-store`) is one
    // whose appends must not overwrite theirs either.
    let shared = repo.refresh_ledger;
    let state = Arc::new(
        Server::new(repo, readers)
            .keep_counts(keep_counts)
            .defer_kv(defer_kv)
            .skip_unchanged(skip_unchanged)
            .fold_idle((fold_idle > 0).then(|| std::time::Duration::from_millis(fold_idle)))
            .vector_index(search.index)
            .vector_threads(search.threads)
            .keep_search(search.keep)
            .views(views)
            .shared_store(shared),
    );
    for l in specs {
        state.search.add_spec(l);
    }
    if fold_idle > 0 {
        // E413: look a few times per idle period, at most every 250 ms.
        let (st, every) = (state.clone(), fold_idle.clamp(10, 1000) / 4);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(every.max(5)));
                st.fold_idle_pass();
            }
        });
    }
    let hosts = Hosts::new(port, allowed);
    let password = auth.is_some();
    let handler = Arc::new(move |req: Request| {
        let started = std::time::Instant::now();
        let resp = if !req.header("host").is_some_and(|h| hosts.ok(h)) {
            Response::text(403, "unknown Host")
        } else {
            match gate(auth.as_ref(), reader.as_ref(), fails.as_ref(), &req) {
                Some(r) => r,
                None => handle(&state, &req),
            }
        };
        if log_requests {
            say!(
                "{} {} {} -> {} {:.0}ms",
                crate::live::stamp(),
                req.method,
                req.path,
                resp.status,
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        resp
    });
    let t = crate::live::stamp();
    say!("{t} databases on http://127.0.0.1:{port}/db/");
    if password {
        say!("{t} password required (IKAM_AUTH)");
    }
    if let Some(r) = auth_fails {
        say!("{t} {}", crate::servespec::fails_line(r));
    }
    http::serve(port, handler, http::Limits::default())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ikam_kernel::MemStore;

    fn req(method: &str, target: &str, body: &[u8], headers: &[(&str, &str)]) -> Request {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_vec(),
        }
    }

    fn unframe(mut b: &[u8]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let take = |b: &mut &[u8]| {
            let n = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
            let s = String::from_utf8(b[4..4 + n].to_vec()).unwrap();
            *b = &b[4 + n..];
            s
        };
        while !b.is_empty() {
            let k = take(&mut b);
            let v = take(&mut b);
            out.push((k, v));
        }
        out
    }

    /// Values that are not UTF-8, and UTF-8 ones that look like markers.
    pub(crate) fn binary_values() -> Vec<(String, Vec<u8>)> {
        let mut s = 0x2545f4914f6cdd1du64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect();
        let floats: Vec<u8> = (0..256)
            .flat_map(|i| (i as f32 * 0.37 - 20.0).sin().to_le_bytes())
            .collect();
        vec![
            ("b/floats".into(), floats),
            (
                "b/invalid".into(),
                b"ok \xff\xfe then \xc0\xaf and \xed\xa0\x80".to_vec(),
            ),
            ("b/lone".into(), vec![0x80]),
            ("b/random".into(), random),
            ("b/truncated".into(), "caf\u{e9}".as_bytes()[..4].to_vec()),
            ("u/empty".into(), Vec::new()),
            ("u/marker".into(), br#"{"base64":"AAEC"}"#.to_vec()),
            (
                "u/text".into(),
                "plain \u{e9}t\u{e9} \u{1f600} \"q\"\n".as_bytes().to_vec(),
            ),
        ]
    }

    #[test]
    fn db_serve_counts_failed_sign_ins_when_asked() {
        use crate::auth::tests::basic;
        let line = |u: &str| Auth::parse(&Auth::line(u, "right").unwrap()).unwrap();
        let (writer, reader) = (line("app"), line("viewer"));
        let ask = |fails: Option<&Fails>, method: &str, who: Option<(&str, &str)>| {
            let h: Vec<(String, String)> = who
                .map(|(u, p)| vec![("Authorization".into(), basic(u, p))])
                .unwrap_or_default();
            let hs: Vec<(&str, &str)> = h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            gate(
                Some(&writer),
                Some(&reader),
                fails,
                &req(method, "/db/t/head", b"", &hs),
            )
            .map(|r| r.status)
        };
        // Without --auth-fails, as before: wrong passwords cost a 401 each.
        for _ in 0..50 {
            assert_eq!(ask(None, "GET", Some(("app", "wrong"))), Some(401));
        }
        assert_eq!(ask(None, "POST", Some(("app", "right"))), None);
        assert_eq!(ask(None, "GET", Some(("viewer", "right"))), None);
        assert_eq!(ask(None, "POST", Some(("viewer", "right"))), Some(401));

        let fails = Fails::new(Rate::parse("3/m").unwrap());
        let f = Some(&fails);
        // The reader's right password sent with a write is refused, and is
        // no guess: it never pauses the reader.
        for _ in 0..10 {
            assert_eq!(ask(f, "POST", Some(("viewer", "right"))), Some(401));
        }
        assert_eq!(ask(f, "GET", Some(("viewer", "right"))), None);
        // No password sent: refused, not counted.
        for _ in 0..10 {
            assert_eq!(ask(f, "GET", None), Some(401));
        }
        // Three wrong passwords for the writer, then even the right one waits.
        for _ in 0..3 {
            assert_eq!(ask(f, "POST", Some(("app", "wrong"))), Some(401));
        }
        let paused = gate(
            Some(&writer),
            Some(&reader),
            f,
            &req(
                "POST",
                "/db/t/append",
                b"",
                &[("Authorization", &basic("app", "right"))],
            ),
        )
        .unwrap();
        assert_eq!(paused.status, 429);
        assert!(paused.headers.iter().any(|(k, _)| k == "Retry-After"));
        assert_eq!(ask(f, "GET", Some(("app", "right"))), Some(429));
        // The reader, and a name that does not exist, are counted apart.
        assert_eq!(ask(f, "GET", Some(("viewer", "right"))), None);
        for _ in 0..3 {
            assert_eq!(ask(f, "GET", Some(("ghost", "x"))), Some(401));
        }
        assert_eq!(ask(f, "GET", Some(("ghost", "x"))), Some(429));
        // No IKAM_AUTH: nothing to check.
        assert!(gate(None, None, f, &req("POST", "/db/t/append", b"", &[])).is_none());
    }

    #[test]
    fn json_answers_binary_values_as_base64_when_asked() {
        let st = Server::new(Repo::new(MemStore::default()), None);
        let rows = binary_values();
        let events: Vec<Event> = rows.iter().map(|(k, v)| Event::upsert(k, v, k)).collect();
        let ct = [("content-type", EVENTS)];
        let a = handle(
            &st,
            &req("POST", "/db/m/append", &encode_events(&events), &ct),
        );
        assert_eq!(a.status, 200);
        let h = |q: &str| handle(&st, &req("GET", q, b"", &[]));
        // Frames are exact already.
        let frames = h("/db/m/scan?prefix=").body;
        assert_eq!(frames, super::frames(&rows));
        // Default JSON: UTF-8 values answer as before, others are refused.
        assert_eq!(h("/db/m/scan?prefix=b/&format=json").status, 415);
        let utf8 = h("/db/m/scan?prefix=u/&format=json");
        assert_eq!(
            String::from_utf8(utf8.body.clone()).unwrap(),
            r#"[["u/empty",""],["u/marker","{\"base64\":\"AAEC\"}"],["u/text","plain été 😀 \"q\"\n"]]"#
        );
        // With binary=base64 the UTF-8 answer is the same bytes and every
        // value reads back exact, on scan, get and POST get.
        assert_eq!(
            h("/db/m/scan?prefix=u/&format=json&binary=base64").body,
            utf8.body
        );
        let back = |r: Response| -> Vec<(String, Vec<u8>)> {
            assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
            let j = crate::json::parse(std::str::from_utf8(&r.body).unwrap()).unwrap();
            j.as_arr()
                .iter()
                .map(|p| {
                    let p = p.as_arr();
                    (
                        p[0].as_str().unwrap().to_string(),
                        crate::json::value_bytes(&p[1]).unwrap(),
                    )
                })
                .collect()
        };
        assert_eq!(
            back(h("/db/m/scan?prefix=&format=json&binary=base64")),
            rows
        );
        for (k, v) in &rows {
            let one = back(h(&format!("/db/m/get?key={k}&format=json&binary=base64")));
            assert_eq!(one, vec![(k.clone(), v.clone())]);
            assert_eq!(h(&format!("/db/m/get?key={k}")).body, *v);
        }
        let keys: String = rows.iter().map(|(k, _)| format!("{k}\n")).collect();
        let post = handle(
            &st,
            &req(
                "POST",
                "/db/m/get?format=json&binary=base64",
                keys.as_bytes(),
                &[],
            ),
        );
        assert_eq!(back(post), rows);
        // A marker is an object, a UTF-8 value a string: never confused.
        let raw =
            String::from_utf8(h("/db/m/get?key=b/lone&format=json&binary=base64").body).unwrap();
        assert_eq!(raw, r#"[["b/lone",{"base64":"gA=="}]]"#);
    }

    #[test]
    fn events_round_trip() {
        let events = vec![
            Event::upsert("t/a/1", b"{\"x\":1}", "i1"),
            Event::upsert("t/a/2", b"", "i2"),
            Event::remove("t/a", true, "i3"),
            Event::remove("t/b", false, "i4"),
            Event::remove_range("t/c/1", "t/c/5", "i5"),
        ];
        assert_eq!(decode_events(&encode_events(&events)).unwrap(), events);
        assert!(decode_events(&[0, 0, 0, 0, 9]).is_err());
        assert!(decode_events(&[7, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    }

    fn vec_body(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn keys_of(r: &Response) -> Vec<String> {
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let j = crate::json::parse(std::str::from_utf8(&r.body).unwrap()).unwrap();
        j.as_arr()
            .iter()
            .map(|h| h.get("key").unwrap().as_str().unwrap().to_string())
            .collect()
    }

    /// `format=json` pairs as (key, value) strings.
    fn pairs_of(r: &Response) -> Vec<(String, String)> {
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let j = crate::json::parse(std::str::from_utf8(&r.body).unwrap()).unwrap();
        j.as_arr()
            .iter()
            .map(|p| {
                let s = |i: usize| p.as_arr()[i].as_str().unwrap().to_string();
                (s(0), s(1))
            })
            .collect()
    }

    #[test]
    fn views_follow_appends_and_match_a_build_at_the_head() {
        for shared in [false, true] {
            // E381: plain view writes change how chunks are stored, not
            // the views' rows.
            for (plain, chunk) in [
                (false, None),
                (true, None),
                (false, Some(1024)),
                (true, Some(2048)),
            ] {
                viewed(shared, plain, chunk);
            }
        }
    }

    fn viewed(shared: bool, plain: bool, chunk: Option<usize>) {
        let spec = "by_status group t/o/ by=field:status sum=field:amount\n\
                    by_cust index t/o/ by=field:customer\n\
                    per_day group t/e/ by=seg:0\n";
        let served = || {
            let v = crate::dbviews::Served::new(crate::dbviews::parse(spec).unwrap()).unwrap();
            Some(v.plain_writes(plain).chunk(chunk))
        };
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let make = || -> Option<ReaderFactory<_>> {
            shared.then(|| Box::new(|w: &Repo<_>| w.sibling()) as ReaderFactory<_>)
        };
        let st = Server::new(Repo::new(store.clone()), make()).views(served());
        let h = |st: &Server<_>, q: &str| handle(st, &req("GET", q, b"", &[]));
        let ct = [("content-type", EVENTS)];
        let o = |c: &str, s: &str, a: i64| {
            format!(r#"{{"customer":"{c}","status":"{s}","amount":{a}}}"#)
        };
        let body = encode_events(&[
            Event::upsert("t/o/1", o("c1", "open", 5).as_bytes(), "1"),
            Event::upsert("t/o/2", o("c2", "open", 7).as_bytes(), "2"),
            Event::upsert("t/o/3", o("c1", "paid", 11).as_bytes(), "3"),
            Event::upsert("t/o/4", b"not json", "4"),
            Event::upsert("t/e/2026-11-21/a", b"x", "5"),
            Event::upsert("t/e/2026-11-21/b", b"x", "6"),
            Event::upsert("t/e/2026-11-22/a", b"x", "7"),
            Event::upsert("u/o/9", o("c1", "open", 100).as_bytes(), "8"),
        ]);
        let a = handle(&st, &req("POST", "/db/m/append", &body, &ct));
        assert_eq!(a.status, 200);
        let pairs = |st: &Server<_>, q: &str| pairs_of(&h(st, &format!("{q}&format=json")));
        let p = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        assert_eq!(
            pairs(&st, "/db/m/view?name=by_status"),
            p(&[("open", "2,12"), ("paid", "1,11")])
        );
        assert_eq!(
            pairs(&st, "/db/m/view?name=per_day"),
            p(&[("2026-11-21", "2,0"), ("2026-11-22", "1,0")])
        );
        assert_eq!(
            pairs(&st, "/db/m/view?name=per_day&prefix=2026-11-22"),
            p(&[("2026-11-22", "1,0")])
        );
        let c1 = pairs(&st, "/db/m/view?name=by_cust&eq=c1");
        assert_eq!(
            c1.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            ["t/o/1", "t/o/3"]
        );
        assert_eq!(c1[0].1, o("c1", "open", 5));
        assert_eq!(
            pairs(&st, "/db/m/view?name=by_cust&eq=c1&keys=1&limit=1"),
            p(&[("t/o/1", "")])
        );
        // Changes: a moved order, a removed one, a new customer.
        let more = encode_events(&[
            Event::upsert("t/o/1", o("c3", "paid", 6).as_bytes(), "9"),
            Event::remove("t/o/2", false, "10"),
            Event::remove("t/e/2026-11-22", true, "11"),
        ]);
        assert_eq!(
            handle(&st, &req("POST", "/db/m/append", &more, &ct)).status,
            200
        );
        let after: Vec<_> = ["by_status", "per_day"]
            .iter()
            .map(|v| pairs(&st, &format!("/db/m/view?name={v}")))
            .collect();
        assert_eq!(after[0], p(&[("paid", "2,17")]));
        assert_eq!(after[1], p(&[("2026-11-21", "2,0")]));
        assert_eq!(
            pairs(&st, "/db/m/view?name=by_cust&eq=c1"),
            p(&[("t/o/3", &o("c1", "paid", 11))])
        );
        // The same rows as a server that builds the views at the head.
        let fresh = Server::new(Repo::new(store.clone()), make()).views(served());
        for (i, v) in ["by_status", "per_day"].iter().enumerate() {
            assert_eq!(pairs(&fresh, &format!("/db/m/view?name={v}")), after[i]);
        }
        let list = String::from_utf8(h(&st, "/db/m/views").body).unwrap();
        assert!(
            list.contains(r#"{"name":"by_cust","kind":"index","prefix":"t/o/"}"#),
            "{list}"
        );
        // Refusals.
        assert_eq!(h(&st, "/db/m/view?name=nope").status, 404);
        assert_eq!(h(&st, "/db/m/view?name=by_cust").status, 400);
        assert_eq!(h(&st, "/db/m/view?name=by_status&eq=x").status, 400);
        let plain = Server::new(Repo::new(store.clone()), make());
        assert_eq!(h(&plain, "/db/m/view?name=by_status").status, 404);
    }

    #[test]
    fn search_specs_build_views_of_their_own() {
        // E501: `spec=NAME` builds, keeps and searches a view as the spec
        // says; the plain query is served as before; a restarted server
        // reads the spec and its view back by name.
        let dir = std::env::temp_dir().join(format!("ikam-e501-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ctx.tsv"), "t/c\tbulletin\n").unwrap();
        std::fs::write(
            dir.join("split.yaml"),
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  search:\n    terms:\n\
             \x20     split: [letter-digit]\n    bm25: {k1: 1.2, b: 0.75}\n\
             \x20   rows:\n      context: file:local:ctx.tsv\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("lucene.yaml"),
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  search.bm25.k1: 1.2\n  search.bm25.b: 0.75\n",
        )
        .unwrap();
        let src = crate::searchspec::read(&format!("split={}", dir.join("split.yaml").display()))
            .unwrap();
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let loaded = crate::searchspec::put(&mut Repo::new(store.clone()), &src).unwrap();
        let id = loaded.id;
        let lucene =
            crate::searchspec::read(&format!("lucene={}", dir.join("lucene.yaml").display()))
                .unwrap();
        let lucene = crate::searchspec::put(&mut Repo::new(store.clone()), &lucene).unwrap();
        assert!(lucene.view.is_none());
        let st = Server::new(Repo::new(store.clone()), None).keep_search(true);
        st.search.add_spec(loaded);
        st.search.add_spec(lucene);
        let ct = [("content-type", EVENTS)];
        let body = encode_events(&[
            Event::upsert("t/a", b"FY2020 revenue", "1"),
            Event::upsert("t/b", b"revenue 2020 2020", "2"),
            Event::upsert("t/c", b"fy 2020", "3"),
        ]);
        assert_eq!(
            handle(&st, &req("POST", "/db/s/append", &body, &ct)).status,
            200
        );
        let get = |st: &Server<_>, q: &str| keys_of(&handle(st, &req("GET", q, b"", &[])));
        assert_eq!(get(&st, "/db/s/search?q=2020&prefix=t/"), ["t/b", "t/c"]);
        let with = get(&st, "/db/s/search?q=2020&prefix=t/&spec=split");
        assert_eq!(with.len(), 3, "{with:?}");
        assert_eq!(
            get(&st, "/db/s/search?q=bulletin&prefix=t/&spec=split"),
            ["t/c"]
        );
        assert!(get(&st, "/db/s/search?q=bulletin&prefix=t/").is_empty());
        // Weights alone: the plain view, other scores.
        assert_eq!(
            get(&st, "/db/s/search?q=2020&prefix=t/&spec=lucene"),
            ["t/b", "t/c"]
        );
        let status = |st: &Server<_>, m: &str, q: &str| handle(st, &req(m, q, b"[0]", &[])).status;
        assert_eq!(
            status(&st, "GET", "/db/s/search?q=x&prefix=t/&spec=nope"),
            404
        );
        assert_eq!(
            status(&st, "GET", "/db/s/search?q=x&prefix=t/&spec=bad%20name"),
            400
        );
        // E532: vsearch takes a spec too; this one leaves vectors to the
        // server's index (no rows under v/: no answers).
        let r = handle(
            &st,
            &req(
                "POST",
                "/db/s/vsearch?prefix=v/&spec=split",
                &vec_body(&[1.0]),
                &[],
            ),
        );
        assert!(keys_of(&r).is_empty());
        // Each view on a ref of its own.
        let plain = crate::dbsearch::bm25_ref("s", "t/");
        let l = crate::searchspec::load(&Repo::new(store.clone()), "split")
            .unwrap()
            .unwrap();
        assert_eq!(l.id, id);
        let spec_ref = crate::dbsearch::bm25_spec_ref("s", "t/", Some(&l));
        assert_ne!(plain, spec_ref);
        assert!(store.get_ref(&plain).unwrap().is_some());
        assert!(store.get_ref(&spec_ref).unwrap().is_some());
        let views: Vec<String> = store
            .refs()
            .unwrap()
            .into_iter()
            .map(|(r, _)| r)
            .filter(|r| r.starts_with("search/s/"))
            .collect();
        assert_eq!(views.len(), 2, "{views:?}");
        // A restart serves the kept spec by name, with the same answer.
        drop(st);
        let again = Server::new(Repo::new(store.clone()), None).keep_search(true);
        assert_eq!(
            get(&again, "/db/s/search?q=2020&prefix=t/&spec=split"),
            with
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clusters_spec_searches_vectors_as_the_exact_index_does() {
        // E532: `spec=NAME` on vsearch and fused search. A spec whose
        // cluster index is read whole answers as the exact index does,
        // keys and scores, through appends, changes and removals; one that
        // reads two lists finds most of it; a spec that leaves vectors to
        // the server answers as no spec; a query of the wrong length and
        // rows that are not vectors are refused.
        let dir = std::env::temp_dir().join(format!("ikam-e532-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let head = "apiVersion: ikam/v1\nkind: Build\nspec:\n";
        for (name, body) in [
            (
                "all",
                "  search.vectors: {index: clusters, list_rows: 16, probes: 1000000, rescore: 100000}\n",
            ),
            (
                "few",
                "  search.vectors: {index: clusters, list_rows: 16, probes: 2, rescore: 20}\n",
            ),
            ("weights", "  search.bm25.k1: 1.2\n"),
        ] {
            std::fs::write(dir.join(format!("{name}.yaml")), format!("{head}{body}")).unwrap();
        }
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let st = Server::new(Repo::new(store.clone()), None);
        for name in ["all", "few", "weights"] {
            let src = crate::searchspec::read(&format!(
                "{name}={}",
                dir.join(format!("{name}.yaml")).display()
            ))
            .unwrap();
            st.search
                .add_spec(crate::searchspec::put(&mut Repo::new(store.clone()), &src).unwrap());
        }
        let mut seed = 532u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) % 2001) as f32 / 1000.0 - 1.0
        };
        let mut vec8 = || {
            let v: Vec<f32> = (0..8).map(|_| rnd()).collect();
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            vec_body(&v.iter().map(|x| x / n).collect::<Vec<_>>())
        };
        let ct = [("content-type", EVENTS)];
        let mut ev = Vec::new();
        for i in 0..300 {
            ev.push(Event::upsert(
                &format!("v/{i:03}"),
                &vec8(),
                &format!("v{i}"),
            ));
            let text = if i % 3 == 0 {
                "red apple"
            } else {
                "green pear"
            };
            ev.push(Event::upsert(
                &format!("t/{i:03}"),
                text.as_bytes(),
                &format!("t{i}"),
            ));
        }
        let append = |ev: &[Event]| {
            assert_eq!(
                handle(&st, &req("POST", "/db/s/append", &encode_events(ev), &ct)).status,
                200
            )
        };
        append(&ev);
        let queries: Vec<Vec<u8>> = (0..8).map(|_| vec8()).collect();
        let body = |q: &str, v: &[u8]| {
            let r = handle(&st, &req("POST", q, v, &[]));
            assert_eq!(r.status, 200, "{q}: {}", String::from_utf8_lossy(&r.body));
            r.body
        };
        let same = |round: &str| {
            for v in &queries {
                for q in [
                    "/db/s/vsearch?prefix=v/&k=10",
                    "/db/s/search?q=apple&prefix=t/&vectors=v/&k=10",
                ] {
                    let want = body(q, v);
                    assert_eq!(body(&format!("{q}&spec=all"), v), want, "{round} {q}");
                    assert_eq!(body(&format!("{q}&spec=weights"), v), want, "{round} {q}");
                }
            }
        };
        same("built");
        // Appends, changes and removals: the index follows them.
        for round in 0..3 {
            let ev: Vec<Event> = (0..60)
                .map(|j| {
                    let id = format!("u{round}.{j}");
                    match j % 3 {
                        0 => Event::remove(&format!("v/{:03}", (j * 7 + round) % 300), false, &id),
                        1 => {
                            Event::upsert(&format!("v/{:03}", (j * 11 + round) % 300), &vec8(), &id)
                        }
                        _ => Event::upsert(&format!("v/n{round}.{j}"), &vec8(), &id),
                    }
                })
                .collect();
            append(&ev);
            same(&format!("round {round}"));
        }
        // Two lists of up to 32 rows, 20 rescored: most of the exact top 10
        // (59 of 80 here).
        let mut hit = 0;
        for v in &queries {
            let want = keys_of(&handle(
                &st,
                &req("POST", "/db/s/vsearch?prefix=v/&k=10", v, &[]),
            ));
            let got = keys_of(&handle(
                &st,
                &req("POST", "/db/s/vsearch?prefix=v/&k=10&spec=few", v, &[]),
            ));
            assert_eq!(got.len(), 10);
            hit += got.iter().filter(|k| want.contains(k)).count();
        }
        assert!(hit >= 48, "{hit} of 80");
        // Refusals.
        let status = |q: &str, b: &[u8]| handle(&st, &req("POST", q, b, &[])).status;
        let short = vec_body(&[1.0, 0.0]);
        assert_eq!(status("/db/s/vsearch?prefix=v/&spec=all", &short), 400);
        assert_eq!(
            status("/db/s/vsearch?prefix=v/&spec=nope", &queries[0]),
            404
        );
        assert_eq!(status("/db/s/vsearch?prefix=t/&spec=all", &queries[0]), 422);
        append(&[Event::upsert("v/zz", b"abc", "bad")]);
        assert_eq!(status("/db/s/vsearch?prefix=v/&spec=all", &queries[0]), 422);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_filter_keeps_vector_searches_to_passing_items() {
        // E534: `filter=F` on vsearch and fused search. A cluster index read
        // whole inside the filter answers as scoring every passing item
        // does, keys and scores, through appends that change rows and the
        // filter's keys, for one prefix and two; filtering after search
        // (no spec) returns only passing items; fused search keeps both
        // lists to passing items; a filter without vectors is refused.
        let dir = std::env::temp_dir().join(format!("ikam-e534-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let head = "apiVersion: ikam/v1\nkind: Build\nspec:\n";
        for (name, body) in [
            (
                "inside",
                "  search.vectors: {index: clusters, list_rows: 16, probes: 1000000, rescore: 100000}\n  search.filter: {plan: auto, exact_below: 0, choose: count}\n",
            ),
            (
                "passing",
                "  search.vectors: {index: clusters, list_rows: 16, probes: 1000000, rescore: 100000}\n  search.filter: {plan: auto, exact_below: 0, choose: count, lists: passing}\n",
            ),
            ("exact", "  search.filter.plan: exact\n"),
        ] {
            std::fs::write(dir.join(format!("{name}.yaml")), format!("{head}{body}")).unwrap();
        }
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let st = Server::new(Repo::new(store.clone()), None);
        for name in ["inside", "passing", "exact"] {
            let src = crate::searchspec::read(&format!(
                "{name}={}",
                dir.join(format!("{name}.yaml")).display()
            ))
            .unwrap();
            st.search
                .add_spec(crate::searchspec::put(&mut Repo::new(store.clone()), &src).unwrap());
        }
        let mut seed = 534u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) % 2001) as f32 / 1000.0 - 1.0
        };
        let mut vec8 = || {
            let v: Vec<f32> = (0..8).map(|_| rnd()).collect();
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            vec_body(&v.iter().map(|x| x / n).collect::<Vec<_>>())
        };
        let ct = [("content-type", EVENTS)];
        let row = |i: usize, v: Vec<u8>, id: &str| {
            let mark = |p: &str, on: bool| {
                let k = format!("m/{p}/{i:03}");
                let id = format!("{id}.{p}");
                if on {
                    Event::upsert(&k, b"", &id)
                } else {
                    Event::remove(&k, false, &id)
                }
            };
            vec![
                Event::upsert(&format!("v/{i:03}"), &v, id),
                mark("odd", i % 2 == 1),
                mark("x", i % 10 == 3 || i.is_multiple_of(7)),
            ]
        };
        let mut ev = Vec::new();
        for i in 0..300 {
            ev.extend(row(i, vec8(), &format!("v{i}")));
            let text = if i % 3 == 0 {
                "red apple"
            } else {
                "green pear"
            };
            ev.push(Event::upsert(
                &format!("t/{i:03}"),
                text.as_bytes(),
                &format!("t{i}"),
            ));
        }
        let append = |ev: &[Event]| {
            assert_eq!(
                handle(&st, &req("POST", "/db/s/append", &encode_events(ev), &ct)).status,
                200
            )
        };
        append(&ev);
        let queries: Vec<Vec<u8>> = (0..6).map(|_| vec8()).collect();
        let body = |q: &str, v: &[u8]| {
            let r = handle(&st, &req("POST", q, v, &[]));
            assert_eq!(r.status, 200, "{q}: {}", String::from_utf8_lossy(&r.body));
            r.body
        };
        let passes = |key: &str, filters: &[&str]| {
            let n: usize = key.rsplit('/').next().unwrap().parse().unwrap();
            filters.iter().all(|f| match *f {
                "m/odd/" => n % 2 == 1,
                _ => n % 10 == 3 || n.is_multiple_of(7),
            })
        };
        let same = |round: &str| {
            for v in &queries {
                for fs in [&["m/odd/"][..], &["m/x/"], &["m/odd/", "m/x/"]] {
                    let f: String = fs.iter().map(|f| format!("&filter={f}")).collect();
                    let q = format!("/db/s/vsearch?prefix=v/&k=10{f}");
                    let want = body(&format!("{q}&spec=exact"), v);
                    let keys = keys_of(&Response {
                        status: 200,
                        headers: Vec::new(),
                        body: want.clone(),
                    });
                    assert_eq!(keys.len(), 10, "{round} {fs:?}");
                    assert!(keys.iter().all(|k| passes(k, fs)), "{round} {fs:?}");
                    assert_eq!(body(&format!("{q}&spec=inside"), v), want, "{round} {fs:?}");
                    assert_eq!(
                        body(&format!("{q}&spec=passing"), v),
                        want,
                        "{round} {fs:?}"
                    );
                    // No spec: after search, only passing items.
                    let post = keys_of(&handle(&st, &req("POST", &q, v, &[])));
                    assert!(post.iter().all(|k| passes(k, fs)), "{round} {fs:?}");
                    // Fused: both lists kept to passing items.
                    let fq = format!("/db/s/search?q=apple&prefix=t/&vectors=v/&k=10{f}");
                    for sp in ["", "&spec=exact", "&spec=inside"] {
                        let got = keys_of(&handle(&st, &req("POST", &format!("{fq}{sp}"), v, &[])));
                        assert!(!got.is_empty(), "{round} {fs:?}");
                        assert!(got.iter().all(|k| passes(k, fs)), "{round} {fs:?} {sp}");
                    }
                }
            }
        };
        same("built");
        for round in 0..3 {
            let mut ev = Vec::new();
            for j in 0..45 {
                let id = format!("u{round}.{j}");
                match j % 3 {
                    0 => ev.push(Event::remove(
                        &format!("v/{:03}", (j * 7 + round) % 300),
                        false,
                        &id,
                    )),
                    1 => ev.extend(row((j * 11 + round) % 300, vec8(), &id)),
                    _ => ev.extend(row(300 + round * 45 + j, vec8(), &id)),
                }
            }
            append(&ev);
            same(&format!("round {round}"));
        }
        let status = |q: &str| handle(&st, &req("POST", q, &queries[0], &[])).status;
        assert_eq!(status("/db/s/vsearch?prefix=v/&filter="), 400);
        assert_eq!(status("/db/s/search?q=apple&prefix=t/&filter=m/odd/"), 400);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fusion_specs_merge_as_they_say() {
        // E535: with no spec and with the default one, fused search answers
        // byte for byte as the fusion it always did (convex, alpha=, fuse=rrf
        // with any alpha= unread) over the two lists read to 100; a spec's
        // method, weights and depth fuse as `FusionSpec` does, `fuse=` and
        // `alpha=` winning over them; a window fills the vector scores the
        // vector list missed from the rows themselves.
        use ikam_kernel::fusion::{self, FusionSpec, Method};
        let dir = std::env::temp_dir().join(format!("ikam-e535-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let head = "apiVersion: ikam/v1\nkind: Build\nspec:\n";
        let specs = [
            ("plain", "  search.bm25.k1: 0.9\n"),
            ("dbsf", "  search.fusion: {method: dbsf, alpha: 0.3}\n"),
            (
                "rrf3",
                "  search.fusion: {method: rrf, alpha: 0.3, rrf_k: 10}\n",
            ),
            ("deep", "  search.fusion.depth: 5\n"),
            ("window", "  search.fusion.window: 20\n"),
        ];
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let st = Server::new(Repo::new(store.clone()), None);
        for (name, body) in specs {
            let path = dir.join(format!("{name}.yaml"));
            std::fs::write(&path, format!("{head}{body}")).unwrap();
            let src = crate::searchspec::read(&format!("{name}={}", path.display())).unwrap();
            st.search
                .add_spec(crate::searchspec::put(&mut Repo::new(store.clone()), &src).unwrap());
        }
        let mut seed = 535u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        let words = [
            "red", "apple", "green", "pear", "ripe", "sweet", "tart", "fig",
        ];
        let unit = |rnd: &mut dyn FnMut() -> u32| {
            let v: Vec<f32> = (0..8)
                .map(|_| (rnd() % 2001) as f32 / 1000.0 - 1.0)
                .collect();
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| x / n).collect::<Vec<f32>>()
        };
        let mut ev = Vec::new();
        let mut rows: HashMap<String, Vec<f32>> = HashMap::new();
        for i in 0..300 {
            let v = unit(&mut rnd);
            ev.push(Event::upsert(
                &format!("v/{i:03}"),
                &vec_body(&v),
                &format!("v{i}"),
            ));
            rows.insert(format!("t/{i:03}"), v);
            let n = 1 + rnd() as usize % 6;
            let text: Vec<&str> = (0..n)
                .map(|_| words[rnd() as usize % words.len()])
                .collect();
            ev.push(Event::upsert(
                &format!("t/{i:03}"),
                text.join(" ").as_bytes(),
                &format!("t{i}"),
            ));
        }
        let ct = [("content-type", EVENTS)];
        let r = handle(&st, &req("POST", "/db/s/append", &encode_events(&ev), &ct));
        assert_eq!(r.status, 200);
        let call = |m: &str, q: &str, v: &[u8]| {
            let r = handle(&st, &req(m, q, v, &[]));
            assert_eq!(r.status, 200, "{q}: {}", String::from_utf8_lossy(&r.body));
            String::from_utf8(r.body).unwrap()
        };
        // Keys from the JSON; scores parsed from their own text as f32.
        let list = |body: &str| -> Vec<(String, f32)> {
            let j = crate::json::parse(body).unwrap();
            let scores = body.split("\"score\":").skip(1).map(|s| {
                let end = s.find('}').unwrap();
                s[..end].parse::<f32>().unwrap()
            });
            (j.as_arr().iter())
                .map(|h| h.get("key").unwrap().as_str().unwrap().to_string())
                .zip(scores)
                .collect()
        };
        // As `dbsearch::hits` writes an answer.
        let body_of = |l: &[(String, f32)], k: usize| {
            let items: Vec<String> = (l.iter().take(k))
                .map(|(key, s)| format!("{{\"key\":{},\"score\":{s}}}", quote(key)))
                .collect();
            format!("[{}]", items.join(","))
        };
        let keys = |l: &[(String, f32)]| l.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
        let mut windowed = 0;
        for (qi, text) in [
            "apple",
            "red pear",
            "sweet fig tart",
            "green",
            "ripe apple fig",
            "pear",
        ]
        .iter()
        .enumerate()
        {
            let qv = unit(&mut rnd);
            let qb = vec_body(&qv);
            // The two lists, as fused search reads them, to `n` rows.
            let lists = |n: usize| {
                let kw = list(&call(
                    "GET",
                    &format!("/db/s/search?q={text}&prefix=t/&k={n}"),
                    b"",
                ));
                let near: Vec<(String, f32)> = list(&call(
                    "POST",
                    &format!("/db/s/vsearch?prefix=v/&k={n}"),
                    &qb,
                ))
                .into_iter()
                .map(|(k, s)| (k.replacen("v/", "t/", 1), s))
                .collect();
                (kw, near)
            };
            let (kw, near) = lists(100);
            let fused = |extra: &str, k: usize| {
                call(
                    "POST",
                    &format!("/db/s/search?q={text}&prefix=t/&vectors=v/&k={k}{extra}"),
                    &qb,
                )
            };
            // Today's fusion, with and without the default spec.
            let convex = body_of(&fusion::convex(&kw, &near, fusion::DEFAULT_ALPHA), 10);
            let rrf = body_of(&fusion::rrf(&[keys(&kw), keys(&near)], 60.0), 10);
            let at3 = body_of(&fusion::convex(&kw, &near, 0.3), 10);
            for spec in ["", "&spec=plain"] {
                assert_eq!(fused(spec, 10), convex, "{qi} {spec}");
                assert_eq!(fused(&format!("{spec}&fuse=convex"), 10), convex);
                assert_eq!(fused(&format!("{spec}&alpha=0.3"), 10), at3);
                assert_eq!(fused(&format!("{spec}&fuse=rrf"), 10), rrf);
                assert_eq!(fused(&format!("{spec}&fuse=rrf&alpha=abc"), 10), rrf);
            }
            // DBSF, by parameter and by spec.
            let dbsf3 = body_of(&fusion::dbsf(&kw, &near, 0.3), 10);
            assert_eq!(
                fused("&fuse=dbsf", 10),
                body_of(&fusion::dbsf(&kw, &near, 0.5), 10)
            );
            assert_eq!(fused("&fuse=dbsf&alpha=0.3", 10), dbsf3);
            assert_eq!(fused("&spec=dbsf", 10), dbsf3);
            assert_eq!(
                fused("&spec=dbsf&alpha=0.8", 10),
                body_of(&fusion::dbsf(&kw, &near, 0.8), 10)
            );
            assert_eq!(fused("&spec=dbsf&fuse=convex", 10), at3);
            // Weighted RRF: the spec's alpha and k, also under fuse=rrf.
            let weighted = FusionSpec {
                method: Method::Rrf,
                alpha: 0.3,
                rrf_k: 10.0,
                ..FusionSpec::default()
            };
            let w = body_of(&weighted.fuse(&kw, &near), 10);
            assert_eq!(fused("&spec=rrf3", 10), w);
            assert_eq!(fused("&spec=rrf3&fuse=rrf&alpha=0.9", 10), w);
            assert_ne!(w, rrf, "{qi}: the weights move rows");
            // Depth: each list read to 5 rows, or to k when k is more.
            for k in [3, 10] {
                let (kw, near) = lists(k.max(5));
                assert_eq!(
                    fused("&spec=deep", k),
                    body_of(&fusion::convex(&kw, &near, 0.5), k),
                    "{qi} k {k}"
                );
            }
            // A window: the vector scores of its rows, from their vectors.
            let fill = |ks: &[String]| -> Result<Vec<Option<f32>>, Error> {
                Ok(ks
                    .iter()
                    .map(|k| rows.get(k).map(|v| ikam_kernel::vectors::dot_lanes(&qv, v)))
                    .collect())
            };
            let spec = FusionSpec {
                window: 20,
                ..FusionSpec::default()
            };
            let want = body_of(
                &spec.fuse_filled(&kw, &near, None, Some(&fill)).unwrap(),
                10,
            );
            assert_eq!(fused("&spec=window", 10), want, "{qi}");
            assert_eq!(
                fused("&spec=window&fuse=rrf", 10),
                rrf,
                "no window with rrf"
            );
            windowed += usize::from(want != convex);
        }
        assert!(windowed > 0, "a window changed no answer");
        // Refusals.
        let status = |q: &str| handle(&st, &req("POST", q, &vec_body(&[1.0; 8]), &[])).status;
        assert_eq!(
            status("/db/s/search?q=fig&prefix=t/&vectors=v/&fuse=max"),
            400
        );
        assert_eq!(
            status("/db/s/search?q=fig&prefix=t/&vectors=v/&fuse=dbsf&alpha=2"),
            400
        );
        assert_eq!(
            status("/db/s/search?q=fig&prefix=t/&vectors=v/&spec=dbsf&alpha=-1"),
            400
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_blocks_spec_serves_the_records_answer() {
        // E531: a spec whose postings are blocks answers as the same spec
        // kept as records, scores and all, through updates, a restart and
        // gc; its view is kept on a ref of its own.
        let dir = std::env::temp_dir().join(format!("ikam-e531-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let weights = "apiVersion: ikam/v1\nkind: Build\nspec:\n  search.bm25.k1: 1.2\n  search.bm25.b: 0.75\n";
        std::fs::write(dir.join("records.yaml"), weights).unwrap();
        std::fs::write(
            dir.join("blocks.yaml"),
            format!(
                "{weights}  search.postings:\n    layout: blocks\n    block: 4\n\
                 \x20   group_bytes: 64\n    row_keys: 3\n"
            ),
        )
        .unwrap();
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let mut specs = Vec::new();
        for name in ["records", "blocks"] {
            let src = crate::searchspec::read(&format!(
                "{name}={}",
                dir.join(format!("{name}.yaml")).display()
            ))
            .unwrap();
            specs.push(crate::searchspec::put(&mut Repo::new(store.clone()), &src).unwrap());
        }
        assert!(specs[0].view.is_none() && specs[1].view.is_some());
        let server = |keep: bool| {
            let st = Server::new(Repo::new(store.clone()), None).keep_search(keep);
            for l in &specs {
                st.search.add_spec(l.clone());
            }
            st
        };
        let ct = [("content-type", EVENTS)];
        let append = |st: &Server<_>, ev: &[Event]| {
            let r = handle(st, &req("POST", "/db/s/append", &encode_events(ev), &ct));
            assert_eq!(r.status, 200);
        };
        let words = ["json", "sound", "maps", "files", "rust", "blocks"];
        let rows: Vec<Event> = (0..150)
            .map(|i| {
                let text: Vec<&str> = (0..1 + i % 7).map(|j| words[(i * 7 + j * j) % 6]).collect();
                Event::upsert(
                    &format!("t/{i:03}"),
                    text.join(" ").as_bytes(),
                    &format!("{i}"),
                )
            })
            .collect();
        let queries = [
            "json",
            "json sound",
            "maps rust blocks",
            "files&k=100",
            "nothing",
        ];
        let bodies = |st: &Server<_>, spec: &str| -> Vec<Vec<u8>> {
            queries
                .iter()
                .map(|q| {
                    let path = format!("/db/s/search?q={q}&prefix=t/&spec={spec}");
                    let r = handle(st, &req("GET", &path, b"", &[]));
                    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
                    r.body
                })
                .collect()
        };
        let st = server(true);
        append(&st, &rows);
        let first = bodies(&st, "records");
        assert!(first.iter().filter(|b| b.len() > 20).count() >= 4);
        assert_eq!(bodies(&st, "blocks"), first);
        // Edits, removals and new keys, served by the same server.
        append(
            &st,
            &[
                Event::upsert("t/001", b"json sound sound sound", "a"),
                Event::remove("t/004", false, "b"),
                Event::upsert("t/2000", b"maps json", "c"),
            ],
        );
        let after = bodies(&st, "records");
        assert_ne!(after, first);
        assert_eq!(bodies(&st, "blocks"), after);
        drop(st);
        let blocks_ref = crate::dbsearch::bm25_spec_ref("s", "t/", Some(&specs[1]));
        assert_ne!(blocks_ref, crate::dbsearch::bm25_ref("s", "t/"));
        assert!(store.get_ref(&blocks_ref).unwrap().is_some());
        // Changes while no server kept the views, then gc and a restart.
        append(&server(false), &[Event::remove("t/010", false, "d")]);
        assert!(Repo::new(store.clone()).gc().unwrap() > 0);
        let st = server(true);
        let kept = bodies(&st, "blocks");
        assert_eq!(kept, bodies(&server(false), "records"));
        assert_ne!(kept, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kept_search_views_outlive_a_restart() {
        // E369: with `keep_search` a restarted server reads the BM25 view
        // back (writing nothing when the rows have not changed) and
        // updates it from the rows changed since; scores match a fresh
        // build, and the ref keeps the view through gc. One server runs
        // at a time, as a restart does (two writing one store at once do
        // not see each other's writes, kept views or not).
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let server = |keep: bool| Server::new(Repo::new(store.clone()), None).keep_search(keep);
        let ct = [("content-type", EVENTS)];
        let append = |st: &Server<_>, ev: &[Event]| {
            let r = handle(st, &req("POST", "/db/s/append", &encode_events(ev), &ct));
            assert_eq!(r.status, 200);
        };
        let q = "/db/s/search?q=json+sound&prefix=t/&k=5";
        let body = |st: &Server<_>| {
            let r = handle(st, &req("GET", q, b"", &[]));
            assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
            r.body
        };
        let rows: Vec<Event> = (0..60)
            .map(|i| {
                let text = format!(
                    "row {i} about {} and json",
                    ["maps", "sound", "files"][i % 3]
                );
                Event::upsert(&format!("t/{i:03}"), text.as_bytes(), &format!("{i}"))
            })
            .collect();
        let st = server(true);
        append(&st, &rows);
        let first = body(&st);
        drop(st);
        let refname = crate::dbsearch::bm25_ref("s", "t/");
        assert!(store.get_ref(&refname).unwrap().is_some());
        // A restart with no change: read back, nothing written.
        let before = store.ids().unwrap().len();
        assert_eq!(body(&server(true)), first);
        assert_eq!(store.ids().unwrap().len(), before, "no rebuild");
        // Changes while no server kept the view, then gc: read back and
        // brought to the head, the same as a fresh build.
        append(
            &server(false),
            &[
                Event::upsert("t/001", b"json sound sound sound", "a"),
                Event::remove("t/004", false, "b"),
            ],
        );
        assert!(Repo::new(store.clone()).gc().unwrap() > 0);
        let kept = body(&server(true));
        let fresh = body(&server(false));
        assert_eq!(kept, fresh);
        assert_ne!(kept, first);
        assert_eq!(body(&server(true)), fresh, "read back after the update");
        // A ref naming what is gone is built again.
        let mut w = Repo::new(store.clone());
        let (at, mut v) = w.bm25_live_load(&refname).unwrap().unwrap();
        v.base.root = ikam_kernel::Id::of_content(b"never stored");
        w.bm25_live_save(&refname, &at, &v).unwrap();
        assert!(w.bm25_live_load(&refname).is_err());
        drop(w);
        assert_eq!(body(&server(true)), fresh);
        assert!(Repo::new(store.clone()).bm25_live_load(&refname).is_ok());
        // A long prefix gets a bounded ref name (hashed), and works.
        let long = format!("t/{}", "x".repeat(200));
        let lq = format!("/db/s/search?q=json&prefix={long}");
        assert_eq!(
            handle(&server(true), &req("GET", &lq, b"", &[])).status,
            200
        );
        let lref = crate::dbsearch::bm25_ref("s", &long);
        assert!(lref.len() < 80, "{lref}");
        assert!(store.get_ref(&lref).unwrap().is_some());
        // Without the option nothing is kept.
        let off = server(false);
        handle(&off, &req("GET", "/db/s/search?q=json&prefix=u/", b"", &[]));
        let other = crate::dbsearch::bm25_ref("s", "u/");
        assert!(store.get_ref(&other).unwrap().is_none());
    }

    #[test]
    fn kept_views_outlive_a_restart() {
        // E380: with `keep` a restarted server reads its views back
        // (writing nothing when the rows have not changed) and brings them
        // to the head from the rows changed since; rows match a fresh
        // build, the ref keeps them through gc, and views kept for other
        // rules or naming what is gone are built again.
        let spec = "by_cust index t/o/ by=field:customer\nby_status group t/o/ by=field:status\n";
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let server = |spec: &str, keep: bool| {
            let v = crate::dbviews::Served::new(crate::dbviews::parse(spec).unwrap()).unwrap();
            Server::new(Repo::new(store.clone()), None).views(Some(v.keep(keep)))
        };
        let ct = [("content-type", EVENTS)];
        let append = |st: &Server<_>, ev: &[Event]| {
            let r = handle(st, &req("POST", "/db/v/append", &encode_events(ev), &ct));
            assert_eq!(r.status, 200);
        };
        let o = |c: usize, s: &str| format!(r#"{{"customer":"c{c}","status":"{s}"}}"#);
        let rows: Vec<Event> = (0..80)
            .map(|i| {
                Event::upsert(
                    &format!("t/o/{i:03}"),
                    o(i % 7, "open").as_bytes(),
                    &format!("{i}"),
                )
            })
            .collect();
        let read = |st: &Server<_>| -> Vec<Vec<u8>> {
            ["/db/v/view?name=by_cust&eq=c3", "/db/v/view?name=by_status"]
                .iter()
                .map(|q| {
                    let r = handle(st, &req("GET", q, b"", &[]));
                    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
                    r.body
                })
                .collect()
        };
        let st = server(spec, true);
        append(&st, &rows);
        let first = read(&st);
        drop(st);
        let refname = crate::dbviews::views_ref("v");
        assert!(store.get_ref(&refname).unwrap().is_some());
        // A restart with no change: read back, nothing written.
        let before = store.ids().unwrap().len();
        assert_eq!(read(&server(spec, true)), first);
        assert_eq!(store.ids().unwrap().len(), before, "no rebuild");
        // Changes while no server kept the views, then gc: read back and
        // brought to the head, the same as a fresh build.
        append(
            &server(spec, false),
            &[
                Event::upsert("t/o/003", o(1, "paid").as_bytes(), "a"),
                Event::remove("t/o/010", false, "b"),
                Event::upsert("t/o/900", o(3, "paid").as_bytes(), "c"),
            ],
        );
        assert!(Repo::new(store.clone()).gc().unwrap() > 0);
        let kept = read(&server(spec, true));
        let fresh = read(&server(spec, false));
        assert_eq!(kept, fresh);
        assert_ne!(kept, first);
        let before = store.ids().unwrap().len();
        assert_eq!(
            read(&server(spec, true)),
            fresh,
            "read back after the update"
        );
        assert_eq!(
            store.ids().unwrap().len(),
            before,
            "no rebuild after the update"
        );
        // Other rules: built again for them, with their own rows.
        let other = "by_cust index t/o/ by=field:status\nby_status group t/o/ by=field:status\n";
        let mut w = Repo::new(store.clone());
        let kept_for = format!("{:?}", crate::dbviews::parse(other).unwrap());
        assert!(w.views_load(&refname, &kept_for).unwrap().is_none());
        drop(w);
        let r = handle(
            &server(other, true),
            &req(
                "GET",
                "/db/v/view?name=by_cust&eq=paid&keys=1&format=json",
                b"",
                &[],
            ),
        );
        assert_eq!(r.status, 200);
        assert_eq!(pairs_of(&r).len(), 2);
        // A ref naming what is gone is built again.
        let rules = format!("{:?}", crate::dbviews::parse(spec).unwrap());
        let mut w = Repo::new(store.clone());
        let mut state = match w.views_load(&refname, &rules).unwrap() {
            Some(st) => st,
            None => w
                .views_load(&refname, &kept_for)
                .unwrap()
                .expect("kept for the other rules"),
        };
        state.roots.insert(
            "by_cust".into(),
            ikam_kernel::Id::of_content(b"never stored"),
        );
        w.views_save(&refname, &rules, &state).unwrap();
        assert!(w.views_load(&refname, &rules).is_err());
        drop(w);
        assert_eq!(read(&server(spec, true)), fresh);
        assert!(
            Repo::new(store.clone())
                .views_load(&refname, &rules)
                .unwrap()
                .is_some()
        );
        // Without the option nothing is kept.
        let off = server(spec, false);
        handle(&off, &req("GET", "/db/w/view?name=by_status", b"", &[]));
        assert!(
            store
                .get_ref(&crate::dbviews::views_ref("w"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn kept_views_with_missing_chunks_are_built_again() {
        // E380 review: a kept root can be read while chunks under it are
        // gone; the first read that fails builds the views afresh.
        let spec = "by_cust index t/o/ by=field:customer\n";
        let ct = [("content-type", EVENTS)];
        let rules = format!("{:?}", crate::dbviews::parse(spec).unwrap());
        let server = |s: &ikam_kernel::SharedStore<MemStore>, keep: bool| {
            let v = crate::dbviews::Served::new(crate::dbviews::parse(spec).unwrap()).unwrap();
            Server::new(Repo::new(s.clone()), None).views(Some(v.keep(keep)))
        };
        let rows = |n: usize| -> Vec<u8> {
            let ev: Vec<Event> = (0..3000)
                .map(|i| {
                    let v = format!(r#"{{"customer":"c{}"}}"#, i % n);
                    Event::upsert(&format!("t/o/{i:05}"), v.as_bytes(), &format!("{i}"))
                })
                .collect();
            encode_events(&ev)
        };
        let q = "/db/v/view?name=by_cust&eq=c7&keys=1";
        let (a, b) = (
            ikam_kernel::SharedStore::new(MemStore::default()),
            ikam_kernel::SharedStore::new(MemStore::default()),
        );
        for (s, n) in [(&a, 50), (&b, 51)] {
            let st = server(s, true);
            let r = handle(&st, &req("POST", "/db/v/append", &rows(n), &ct));
            assert_eq!(r.status, 200);
            assert_eq!(handle(&st, &req("GET", q, b"", &[])).status, 200);
        }
        let want = handle(&server(&a, false), &req("GET", q, b"", &[])).body;
        // `a` keeps `b`'s root, copied alone: the chunks it lists are not in `a`.
        let refname = crate::dbviews::views_ref("v");
        let theirs = Repo::new(b.clone())
            .views_load(&refname, &rules)
            .unwrap()
            .unwrap();
        let root = theirs.roots["by_cust"];
        let chunk = Repo::new(b.clone()).get(&root).unwrap();
        let mut w = Repo::new(a.clone());
        let mut ours = w.views_load(&refname, &rules).unwrap().unwrap();
        ours.roots.insert("by_cust".into(), root);
        w.plain_hot_writes = true;
        assert_eq!(w.put(&chunk).unwrap(), root);
        w.views_save(&refname, &rules, &ours).unwrap();
        let loaded = w
            .views_load(&refname, &rules)
            .unwrap()
            .expect("the root reads");
        assert!(
            w.view_prefix(
                &crate::dbviews::Served::graph_for_tests(spec),
                &loaded,
                "by_cust",
                "",
                10_000
            )
            .is_err(),
            "a chunk under the root is missing"
        );
        drop(w);
        let st = server(&a, true);
        let r = handle(&st, &req("GET", q, b"", &[]));
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        assert_eq!(r.body, want);
        // Built afresh and kept again.
        let again = Repo::new(a.clone())
            .views_load(&refname, &rules)
            .unwrap()
            .unwrap();
        assert_ne!(again.roots["by_cust"], root);
    }

    #[test]
    fn shared_store_servers_see_each_others_writes() {
        // E370: two servers with their own handles on one store, as two
        // processes would be. By default the first cannot read what the
        // second stores as derivations, and an append can drop the
        // other's; with `shared_store` (and `refresh_ledger`) both read
        // everything and no event is lost.
        for shared in [false, true] {
            let store = ikam_kernel::SharedStore::new(MemStore::default());
            let server = || {
                let mut r = Repo::new(store.clone());
                r.refresh_ledger = shared;
                Server::new(r, None).shared_store(shared)
            };
            let (a, b) = (server(), server());
            let ct = [("content-type", EVENTS)];
            let append = |st: &Server<_>, ev: &[Event]| {
                handle(st, &req("POST", "/db/s/append", &encode_events(ev), &ct)).status
            };
            let row = |i: usize, w: &str| {
                let text = format!("row {i} about {w} and json");
                Event::upsert(&format!("t/{i:03}"), text.as_bytes(), &format!("{w}{i}"))
            };
            let words = ["maps", "sound", "files"];
            let rows: Vec<Event> = (0..60).map(|i| row(i, words[i % 3])).collect();
            assert_eq!(append(&a, &rows), 200);
            let q = "/db/s/search?q=json+sound&prefix=t/&k=5";
            let search = |st: &Server<_>| handle(st, &req("GET", q, b"", &[]));
            assert_eq!(search(&a).status, 200);
            // b rewrites rows a has searched; then a searches, reads a row
            // and appends.
            assert_eq!(append(&b, &[row(1, "sound sound"), row(4, "sound")]), 200);
            let after = search(&a);
            let got = handle(&a, &req("GET", "/db/s/get?key=t/001", b"", &[]));
            let fresh = search(&server()).body;
            let more = append(&a, &[row(70, "late")]);
            if !shared {
                // What this option is for.
                assert!(after.status == 500 || got.status == 500 || more == 500);
                continue;
            }
            assert_eq!(after.status, 200);
            assert_eq!(got.status, 200);
            assert_eq!(got.body, b"row 1 about sound sound and json");
            assert_eq!(more, 200);
            // The same answer as a server that builds at that head.
            assert_eq!(after.body, fresh);
            // Appends that race, from two threads: each server appends
            // over heads the other moves; every event lands.
            std::thread::scope(|sc| {
                for (st, base) in [(&a, 100), (&b, 200)] {
                    sc.spawn(move || {
                        for i in 0..10 {
                            let w = if base == 100 { "a" } else { "b" };
                            assert_eq!(append(st, &[row(base + i, w)]), 200);
                        }
                    });
                }
            });
            // Two servers creating one database at once: both batches land.
            std::thread::scope(|sc| {
                for (st, base) in [(&a, 300), (&b, 400)] {
                    sc.spawn(move || {
                        let ev: Vec<Event> = (0..20)
                            .map(|i| {
                                let k = format!("n/{:03}", base + i);
                                Event::upsert(&k, b"x", &k)
                            })
                            .collect();
                        let body = encode_events(&ev);
                        let r = handle(st, &req("POST", "/db/new/append", &body, &ct));
                        assert_eq!(r.status, 200);
                    });
                }
            });
            let c = server();
            let r = handle(&c, &req("GET", "/db/new/count?prefix=n/", b"", &[]));
            assert!(String::from_utf8(r.body).unwrap().contains("40"));
            let n = |p: &str| {
                let r = handle(
                    &c,
                    &req("GET", &format!("/db/s/count?prefix={p}"), b"", &[]),
                );
                String::from_utf8(r.body).unwrap()
            };
            assert!(n("t/").contains("81"), "{}", n("t/"));
            assert!(Repo::new(store.clone()).fsck().unwrap().is_empty());
        }
    }

    #[test]
    fn search_ranks_follows_appends_and_fuses() {
        use crate::dbsearch::VectorIndex;
        for shared in [false, true] {
            for index in [
                VectorIndex::Exact,
                VectorIndex::Hnsw,
                VectorIndex::Codes {
                    bits: 2,
                    rescore: 100,
                },
            ] {
                // E368: with folds left for reads, a search folds first.
                for defer in [0, 100] {
                    searched(shared, index, defer);
                }
            }
        }
    }

    #[test]
    fn first_vector_build_reads_pages_and_answers_as_a_scan() {
        // E389: more rows than one build page (4,096), and keys a page
        // boundary splits by one byte; the index answers as a scan does,
        // exactly or (graph, any thread count) for the nearest row itself.
        use crate::dbsearch::VectorIndex;
        let n = 4096 * 2 + 7;
        let v = |i: usize| {
            // Angles up to 5.7 radians: no two rows point the same way.
            let a = (i as f32) * 0.0007;
            vec_body(&[a.cos(), a.sin(), 0.0])
        };
        let mut ev: Vec<Event> = (0..n)
            .map(|i| Event::upsert(&format!("v/{i:05}"), &v(i), &format!("e{i}")))
            .collect();
        ev.push(Event::upsert("v/04095", &v(4095), "dup"));
        let up = vec_body(&[0.0, 0.0, 1.0]);
        ev.push(Event::upsert("v/04095\u{1}", &up, "edge"));
        ev.push(Event::upsert("w/x", &v(1), "other"));
        let body = encode_events(&ev);
        let ct = [("content-type", EVENTS)];
        for (index, threads) in [
            (VectorIndex::Exact, 1),
            (VectorIndex::Hnsw, 1),
            (VectorIndex::Hnsw, 4),
            // E462: 8-bit codes, the best 400 rescored from the database.
            (
                VectorIndex::Codes {
                    bits: 8,
                    rescore: 400,
                },
                1,
            ),
            (
                VectorIndex::Codes {
                    bits: 8,
                    rescore: 400,
                },
                4,
            ),
        ] {
            let st = Server::new(Repo::new(MemStore::default()), None)
                .vector_index(index)
                .vector_threads(threads);
            assert_eq!(
                handle(&st, &req("POST", "/db/s/append", &body, &ct)).status,
                200
            );
            for q in [10usize, 4095, 4096, 8198] {
                let r = handle(&st, &req("POST", "/db/s/vsearch?prefix=v/&k=3", &v(q), &[]));
                assert_eq!(r.status, 200);
                let keys = keys_of(&r);
                // Neighbours 0.0007 radians apart tie in f32: the row is
                // among the best three.
                assert!(
                    keys.contains(&format!("v/{q:05}")),
                    "{index:?} {threads} {q} {keys:?}"
                );
                if index != VectorIndex::Hnsw {
                    assert_eq!(keys.len(), 3);
                }
            }
            // The key one byte past a page's last is read (a scan finds it;
            // a graph need not reach a row orthogonal to all the others).
            if index != VectorIndex::Hnsw {
                let r = handle(&st, &req("POST", "/db/s/vsearch?prefix=v/&k=1", &up, &[]));
                assert_eq!(keys_of(&r), ["v/04095\u{1}"]);
            }
            let r = handle(&st, &req("GET", "/db/s/count?prefix=v/", b"", &[]));
            assert!(
                String::from_utf8(r.body)
                    .unwrap()
                    .contains(&format!("{}", n + 1))
            );
        }
    }

    fn searched(shared: bool, index: crate::dbsearch::VectorIndex, defer: u64) {
        let store = ikam_kernel::SharedStore::new(MemStore::default());
        let make = || -> Option<ReaderFactory<_>> {
            shared.then(|| Box::new(|w: &Repo<_>| w.sibling()) as ReaderFactory<_>)
        };
        let st = Server::new(Repo::new(store.clone()), make())
            .vector_index(index)
            .defer_kv(defer);
        let h = |st: &Server<_>, r: Request| handle(st, &r);
        let ct = [("content-type", EVENTS)];
        let x = |a: f32, b: f32| vec_body(&[a, b, 0.0]);
        let body = encode_events(&[
            Event::upsert("t/a", b"a parser for json files", "1"),
            Event::upsert("t/b", b"resize images quickly", "2"),
            Event::upsert("t/c", b"json json schema checks", "3"),
            Event::upsert("u/z", b"json outside the prefix", "4"),
            Event::upsert("v/a", &x(1.0, 0.0), "5"),
            Event::upsert("v/b", &x(0.0, 1.0), "6"),
            Event::upsert("v/c", &x(0.6, 0.8), "7"),
        ]);
        assert_eq!(h(&st, req("POST", "/db/s/append", &body, &ct)).status, 200);
        let get = |st: &Server<_>, q: &str| keys_of(&h(st, req("GET", q, b"", &[])));
        assert_eq!(get(&st, "/db/s/search?q=json&prefix=t/"), ["t/c", "t/a"]);
        assert_eq!(get(&st, "/db/s/search?q=json&prefix=t/&k=1"), ["t/c"]);
        assert!(get(&st, "/db/nobody/search?q=json&prefix=t/").is_empty());
        // The index follows appends: a changed row and a removed one.
        let more = encode_events(&[
            Event::upsert("t/b", b"json images", "8"),
            Event::remove("t/c", false, "9"),
            Event::upsert("v/b", &x(0.8, 0.6), "10"),
        ]);
        assert_eq!(h(&st, req("POST", "/db/s/append", &more, &ct)).status, 200);
        let after = get(&st, "/db/s/search?q=json&prefix=t/");
        assert_eq!(after, ["t/b", "t/a"]);
        // The same answer as a server that builds the index at the head.
        let fresh = Server::new(Repo::new(store.clone()), make()).vector_index(index);
        assert_eq!(get(&fresh, "/db/s/search?q=json&prefix=t/"), after);
        // Vectors: nearest by dot product, as f32 or JSON.
        let v = |st: &Server<_>, q: &str, body: Vec<u8>, json: bool| {
            let hdr = [("content-type", "application/json")];
            keys_of(&h(st, req("POST", q, &body, if json { &hdr } else { &[] })))
        };
        assert_eq!(
            v(&st, "/db/s/vsearch?prefix=v/&k=2", x(1.0, 0.0), false),
            ["v/a", "v/b"]
        );
        assert_eq!(
            v(&st, "/db/s/vsearch?prefix=v/", b"[0,1,0]".to_vec(), true),
            ["v/c", "v/b", "v/a"]
        );
        assert_eq!(
            v(&st, "/db/s/vsearch?prefix=v/", b"[0,1,0]".to_vec(), true)[0],
            "v/c"
        );
        // Fused: keyword rows t/a and t/b; the vector picks between them.
        let fuse = "/db/s/search?q=json&prefix=t/&vectors=v/&alpha=0.3";
        assert_eq!(v(&st, fuse, x(1.0, 0.0), false)[0], "t/a");
        assert_eq!(v(&st, fuse, x(0.0, 1.0), false)[0], "t/b");
        let rrf = "/db/s/search?q=json&prefix=t/&vectors=v/&fuse=rrf";
        assert_eq!(
            v(&st, rrf, x(0.0, 1.0), false).len(),
            3,
            "t/c's vector is kept"
        );
        // Refusals.
        let status = |q: &str, body: &[u8]| h(&st, req("POST", q, body, &[])).status;
        assert_eq!(
            status("/db/s/vsearch?prefix=v/", &vec_body(&[1.0, 0.0])),
            400
        );
        assert_eq!(status("/db/s/vsearch?prefix=v/", b"abc"), 400);
        assert_eq!(status("/db/s/vsearch", &x(1.0, 0.0)), 400);
        assert_eq!(status("/db/s/search?prefix=t/", b""), 400);
        assert_eq!(status(&format!("{fuse}&fuse=max"), &x(1.0, 0.0)), 400);
        assert_eq!(status("/db/s/vsearch?prefix=t/", &x(1.0, 0.0)), 422);
        // A prefix searched while empty takes its dimension from the first
        // vectors appended later.
        assert!(v(&st, "/db/s/vsearch?prefix=w/", x(1.0, 0.0), false).is_empty());
        let late = encode_events(&[
            Event::upsert("w/a", &x(1.0, 0.0), "11"),
            Event::upsert("w/b", &x(0.0, 1.0), "12"),
        ]);
        assert_eq!(h(&st, req("POST", "/db/s/append", &late, &ct)).status, 200);
        assert_eq!(
            v(&st, "/db/s/vsearch?prefix=w/", x(0.0, 1.0), false),
            ["w/b", "w/a"]
        );
    }

    /// E376: with `skip_unchanged`, upserts of a key's current value are
    /// not logged, and the rows read the same as a server that logs all.
    #[test]
    fn unchanged_upserts_are_skipped_with_the_same_rows() {
        for defer in [0, 3, 1000] {
            let make = |skip: bool| {
                Server::new(Repo::new(MemStore::default()), None)
                    .defer_kv(defer)
                    .skip_unchanged(skip)
            };
            let (plain, skip) = (make(false), make(true));
            let ct = [("content-type", EVENTS)];
            let head = |st: &Server<MemStore>| {
                let r = handle(st, &req("GET", "/db/m/head", b"", &[]));
                String::from_utf8(r.body).unwrap()
            };
            let rows = |run: &str, change: &[usize]| -> Vec<Event> {
                (0..6)
                    .map(|i| {
                        let v = if change.contains(&i) {
                            format!("{i}-new")
                        } else {
                            format!("{i}")
                        };
                        Event::upsert(&format!("t/r/{i}"), v.as_bytes(), &format!("{run}-{i}"))
                    })
                    .collect()
            };
            let batches: Vec<Vec<Event>> = vec![
                rows("load", &[]),
                rows("again", &[]),
                rows("edit", &[2]),
                // Back to the old value while the edit may still be
                // pending: must be logged, not taken as unchanged.
                rows("back", &[]),
                vec![
                    Event::upsert("t/r/1", b"x", "twice-a"),
                    Event::upsert("t/r/1", b"1", "twice-b"),
                ],
                vec![Event::remove("t/r/0", false, "rm")],
                // A retry of an old write, then that old value again: the
                // retry is not applied, so the second write must be.
                vec![Event::upsert("t/r/2", b"2-new", "edit-again")],
                vec![
                    Event::upsert("t/r/2", b"2", "back-2"),
                    Event::upsert("t/r/2", b"2", "after-retry"),
                ],
                rows("last", &[5]),
            ];
            let mut skipped_any = false;
            for b in &batches {
                for st in [&plain, &skip] {
                    let r = handle(st, &req("POST", "/db/m/append", &encode_events(b), &ct));
                    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
                }
                let scan = |st: &Server<MemStore>| {
                    unframe(&handle(st, &req("GET", "/db/m/scan?prefix=t/", b"", &[])).body)
                };
                assert_eq!(scan(&plain), scan(&skip), "defer {defer}");
                skipped_any |= head(&plain) != head(&skip);
            }
            assert!(skipped_any, "defer {defer}: nothing was skipped");
            // The second load wrote nothing.
            let st = make(true);
            for b in &batches[..2] {
                handle(&st, &req("POST", "/db/m/append", &encode_events(b), &ct));
            }
            assert!(head(&st).starts_with("{\"head\":6,"), "{}", head(&st));
            // A read folds between appends: the next interval still skips.
            let st = make(true);
            handle(
                &st,
                &req("POST", "/db/m/append", &encode_events(&batches[0]), &ct),
            );
            handle(&st, &req("GET", "/db/m/scan?prefix=t/", b"", &[]));
            for run in ["edit", "edit-same"] {
                let b = rows(run, &[2]);
                handle(&st, &req("POST", "/db/m/append", &encode_events(&b), &ct));
            }
            assert!(
                head(&st).starts_with("{\"head\":7,"),
                "defer {defer}: {}",
                head(&st)
            );
        }
    }

    /// A server without `--defer-kv` over a commit whose kv view lags folds
    /// it and commits the fold, even for an empty batch or one of retries.
    #[test]
    fn a_retry_over_a_lagging_commit_commits_the_fold() {
        for batch in [vec![], vec![Event::upsert("t/a", b"1", "a")]] {
            let mut repo = Repo::new(MemStore::default());
            let empty = repo.db_empty().unwrap();
            let late = repo
                .db_append_deferred(&empty, &[Event::upsert("t/a", b"1", "a")])
                .unwrap();
            repo.db_commit(&refname("m"), &late, "deferred").unwrap();
            let st = Server::new(repo, None);
            let ct = [("content-type", EVENTS)];
            let r = handle(
                &st,
                &req("POST", "/db/m/append", &encode_events(&batch), &ct),
            );
            assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
            let mut w = st.writer.lock().unwrap();
            let c = w.store().get_ref(&refname("m")).unwrap().unwrap();
            let db = w.db_at(&c).unwrap();
            assert_eq!((db.kv_at, db.ids_at), (1, 1), "{} events", batch.len());
            assert!(w.db_append(&db, &[Event::upsert("t/b", b"2", "b")]).is_ok());
        }
    }

    #[test]
    fn append_scan_get_and_read_at_an_older_commit() {
        for shared in [false, true] {
            for keep_counts in [0, 3] {
                // E368: with the kv view folded every 2 events, or only
                // when read, every answer is the same.
                for defer in [0, 2, 1000] {
                    served_routes(shared, keep_counts, defer);
                }
            }
        }
    }

    fn served_routes(shared: bool, keep_counts: u32, defer: u64) {
        let st = if shared {
            let store = ikam_kernel::SharedStore::new(MemStore::default());
            let make: ReaderFactory<_> = Box::new(|w: &Repo<_>| w.sibling());
            Server::new(Repo::new(store), Some(make))
        } else {
            Server::new(
                Repo::new(ikam_kernel::SharedStore::new(MemStore::default())),
                None,
            )
        }
        .keep_counts(keep_counts)
        .defer_kv(defer);
        let h = |r: Request| handle(&st, &r);
        let ev = [(EVENTS.to_string())];
        let ct = [("content-type", ev[0].as_str())];
        let body = encode_events(&[
            Event::upsert("t/items/k1/2024-01", b"1.5", "a"),
            Event::upsert("t/items/k1/2024-02", b"2.5", "b"),
            Event::upsert("t/items/k2/2024-01", b"9", "c"),
        ]);
        let r = h(req("POST", "/db/m/append", &body, &ct));
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let first = String::from_utf8(r.body).unwrap();
        assert!(first.starts_with("{\"head\":3,\"commit\":\""), "{first}");
        let commit = first.split('"').nth(5).unwrap().to_string();
        // A retry changes nothing; a stale If-Head is refused.
        let r = h(req("POST", "/db/m/append", &body, &ct));
        assert_eq!(String::from_utf8(r.body).unwrap(), first);
        let more = encode_events(&[Event::upsert("t/items/k1/2024-01", b"1.75", "d")]);
        let mut stale = ct.to_vec();
        stale.push(("if-head", "2"));
        assert_eq!(h(req("POST", "/db/m/append", &more, &stale)).status, 409);
        let mut fresh = ct.to_vec();
        fresh.push(("if-head", "3"));
        assert_eq!(h(req("POST", "/db/m/append", &more, &fresh)).status, 200);

        let r = h(req("GET", "/db/m/scan?prefix=t/items/k1/", b"", &[]));
        assert_eq!(
            unframe(&r.body),
            vec![
                ("t/items/k1/2024-01".into(), "1.75".into()),
                ("t/items/k1/2024-02".into(), "2.5".into())
            ]
        );
        let r = h(req(
            "GET",
            &format!("/db/m/scan?prefix=t/items/k1/&at={commit}"),
            b"",
            &[],
        ));
        assert_eq!(unframe(&r.body)[0].1, "1.5", "the older commit's value");
        let r = h(req(
            "GET",
            "/db/m/scan?start=t/items/k1/2024-02&limit=1&format=json",
            b"",
            &[],
        ));
        assert_eq!(
            String::from_utf8(r.body).unwrap(),
            r#"[["t/items/k1/2024-02","2.5"]]"#
        );
        let r = h(req(
            "GET",
            "/db/m/scan?prefix=t/items/&reverse=1&limit=1",
            b"",
            &[],
        ));
        assert_eq!(unframe(&r.body)[0].0, "t/items/k2/2024-01");
        let r = h(req("GET", "/db/m/get?key=t/items/k2/2024-01", b"", &[]));
        assert_eq!(r.body, b"9");
        assert_eq!(h(req("GET", "/db/m/get?key=nope", b"", &[])).status, 404);
        let r = h(req(
            "POST",
            "/db/m/get",
            b"t/items/k2/2024-01\nnope\nt/items/k1/2024-02\n",
            &[],
        ));
        assert_eq!(unframe(&r.body).len(), 2);
        let r = h(req("GET", "/db/m/count?prefix=t/items/k1/", b"", &[]));
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"count":2}"#);
        let r = h(req("POST", "/db/m/span", b"t/items/k1/\nt/none/\n", &[]));
        let got = unframe(&r.body);
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "t/items/k1/",
                "t/items/k1/2024-01",
                "t/items/k1/2024-02",
                "t/none/",
                "",
                ""
            ]
        );
        assert_eq!(got[0].1, "2");
        assert_eq!(got[3].1, "0");
        let r = h(req("GET", "/db/m/head", b"", &[]));
        assert!(
            String::from_utf8(r.body)
                .unwrap()
                .starts_with("{\"head\":4,")
        );
        let r = h(req("GET", "/db/", b"", &[]));
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"["m"]"#);
        assert_eq!(h(req("GET", "/db/../x/head", b"", &[])).status, 400);
        let r = h(req(
            "POST",
            "/db/m/append",
            &body,
            &[("content-type", "text/plain")],
        ));
        assert_eq!(r.status, 415);
    }

    /// E413: with `fold_idle`, deferred appends fold once a database has
    /// been quiet that long, and not before; reads see the same rows.
    #[test]
    fn idle_databases_fold_their_deferred_appends() {
        let st = Server::new(Repo::new(MemStore::default()), None)
            .defer_kv(1000)
            .fold_idle(Some(std::time::Duration::from_millis(40)));
        let ct = [("content-type", EVENTS)];
        let lag = |st: &Server<MemStore>, name: &str| {
            let (_, db) = st.heads.lock().unwrap()[name];
            db.ids_at - db.kv_at
        };
        for (name, n) in [("a", 3), ("b", 2)] {
            let ev: Vec<Event> = (0..n)
                .map(|i| Event::upsert(&format!("t/{i}"), name.as_bytes(), &format!("{name}{i}")))
                .collect();
            let r = handle(
                &st,
                &req(
                    "POST",
                    &format!("/db/{name}/append"),
                    &encode_events(&ev),
                    &ct,
                ),
            );
            assert_eq!(r.status, 200);
        }
        assert_eq!((lag(&st, "a"), lag(&st, "b")), (3, 2));
        // Not quiet long enough yet.
        assert_eq!(st.fold_idle_pass(), 0);
        assert_eq!(lag(&st, "a"), 3);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(st.fold_idle_pass(), 2);
        assert_eq!((lag(&st, "a"), lag(&st, "b")), (0, 0));
        // Nothing owed: a second pass does nothing.
        assert_eq!(st.fold_idle_pass(), 0);
        let r = handle(&st, &req("GET", "/db/a/get?key=t/2", b"", &[]));
        assert_eq!(r.body, b"a");
        // An append that folds by itself leaves nothing owed.
        let off = Server::new(Repo::new(MemStore::default()), None)
            .defer_kv(1)
            .fold_idle(Some(std::time::Duration::from_millis(1)));
        let ev = encode_events(&[Event::upsert("t/x", b"1", "x1")]);
        assert_eq!(
            handle(&off, &req("POST", "/db/c/append", &ev, &ct)).status,
            200
        );
        assert_eq!(lag(&off, "c"), 0);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(off.fold_idle_pass(), 0);
    }
}
