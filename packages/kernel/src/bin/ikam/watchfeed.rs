//! A read endpoint on `ikam watch`'s notice feed (E964; off unless
//! `watch.feed.listen` is set): `GET /feed?since=N` answers the notices
//! after feed number N and the checks open now, so a reader keeps its own
//! cursor and asks for what it has not seen. Made to sit behind a proxy that
//! publishes it, such as Tailscale Funnel, so it asks a lot of its callers:
//!
//! - **Signed in:** every request needs `Authorization: Bearer <token>`,
//!   the token read from the environment variable `watch.feed.token_env`
//!   (32 characters at least; the watcher refuses to start without it).
//!   Any other request gets 401, whatever its path.
//! - **Read only:** GET and HEAD on `/feed`; anything else is 405 or 404.
//! - **Rate limited:** `watch.feed.rate` answers a minute in all (default
//!   30), and 5 refused sign-ins a minute; over either, 429.
//! - **One address:** `watch.feed.listen` is one IP:PORT, never every
//!   address; 127.0.0.1 is what Funnel proxies to.
//! - **Quick to hang up:** a request's head must arrive whole, at most
//!   8 KB, within 2 s, and at most eight are read at once.
//! - **Small:** at most `watch.feed.max` notices an answer (default 200)
//!   from the last `watch.feed.keep` kept in memory (default 1000; the
//!   record keeps them all); `watch.feed.detail: false` leaves the checks'
//!   details out.
//!
//! The answer: `{"ikam":"watch-feed/1","watch","at","head","from","to",
//! "more","notices":[{"seq","at","check","state","since","detail"}],
//! "open":[{"check","since","detail"}]}`. `from` and `to` are the feed
//! numbers covered: a `from` above the caller's cursor plus one means the
//! notices between fell out of memory and are on the record only.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ikam_kernel::spec::{Key, Ty, Value};

use crate::json::quote;
use crate::watch::Alert;
use crate::watchsub::Item;

macro_rules! key {
    ($n:expr, $t:expr, $d:expr, $doc:expr) => {
        Key {
            name: $n,
            ty: $t,
            default: $d,
            doc: $doc,
            since: "E964",
        }
    };
}

pub const FEED: &[Key] = &[
    key!(
        "watch.feed.listen",
        Ty::Str,
        "\"\"",
        "IP:PORT the feed is read on (empty: no endpoint)"
    ),
    key!(
        "watch.feed.token_env",
        Ty::Str,
        "\"\"",
        "the environment variable holding the readers' bearer token"
    ),
    key!(
        "watch.feed.rate",
        Ty::Int,
        "30",
        "answers a minute at most, all callers together"
    ),
    key!(
        "watch.feed.max",
        Ty::Int,
        "200",
        "notices in one answer at most"
    ),
    key!(
        "watch.feed.keep",
        Ty::Int,
        "1000",
        "notices kept in memory for readers"
    ),
    key!(
        "watch.feed.detail",
        Ty::Bool,
        "true",
        "answer the checks' details (false: left empty)"
    ),
];

#[derive(Clone, Debug, PartialEq)]
pub struct FeedSpec {
    pub listen: SocketAddr,
    pub token_env: String,
    pub rate: u32,
    pub max: usize,
    pub keep: usize,
    pub detail: bool,
}

/// `watch.feed.*` from a locked spec's values; `None` when no address is set.
pub fn feed(v: &BTreeMap<String, Value>) -> Result<Option<FeedSpec>, String> {
    let s = |k: &str| match v.get(k) {
        Some(Value::Str(s) | Value::Word(s)) => s.clone(),
        _ => String::new(),
    };
    let n = |k: &str, d: u64| match v.get(k) {
        Some(Value::Num(x)) if *x > 0.0 => *x as u64,
        _ => d,
    };
    let listen = s("watch.feed.listen");
    if listen.is_empty() {
        return Ok(None);
    }
    let addr: SocketAddr = listen
        .parse()
        .map_err(|_| format!("watch.feed.listen: {listen} is not IP:PORT"))?;
    if addr.ip().is_unspecified() {
        return Err(format!(
            "watch.feed.listen: {listen}: give the one address to answer on, not every address"
        ));
    }
    let token_env = s("watch.feed.token_env");
    if token_env.is_empty() {
        return Err("watch.feed.token_env must name a variable: the feed is never open".into());
    }
    Ok(Some(FeedSpec {
        listen: addr,
        token_env,
        rate: n("watch.feed.rate", 30) as u32,
        max: n("watch.feed.max", 200) as usize,
        keep: n("watch.feed.keep", 1000) as usize,
        detail: !matches!(v.get("watch.feed.detail"), Some(Value::Bool(false))),
    }))
}

/// What readers see: the newest notices and the open checks, updated by the
/// watcher after each tick.
#[derive(Default)]
pub struct View {
    items: VecDeque<Item>,
    open: Vec<(String, u64, String)>,
    head: u64,
}

impl View {
    /// Take the items after the view's head, keeping `keep`, and the open
    /// checks.
    pub fn update(&mut self, items: &[Item], alerts: &BTreeMap<String, Alert>, keep: usize) {
        for it in items {
            if it.seq > self.head {
                self.head = it.seq;
                self.items.push_back(it.clone());
            }
        }
        while self.items.len() > keep {
            self.items.pop_front();
        }
        self.open = alerts
            .iter()
            .filter(|(_, a)| a.place == "firing")
            .map(|(k, a)| (k.clone(), a.since, a.detail.clone()))
            .collect();
    }

    /// The answer to `?since=N`.
    pub fn answer(&self, watch: &str, since: u64, max: usize, detail: bool, now: u64) -> String {
        let after: Vec<&Item> = self.items.iter().filter(|i| i.seq > since).collect();
        let more = after.len() > max;
        let got = &after[..after.len().min(max)];
        let from = got.first().map_or(since + 1, |i| i.seq);
        let to = got.last().map_or(since, |i| i.seq);
        let notices: Vec<String> = got.iter().map(|i| i.json(detail)).collect();
        let open: Vec<String> = self
            .open
            .iter()
            .map(|(k, s, d)| {
                format!(
                    "{{\"check\":{},\"since\":{s},\"detail\":{}}}",
                    quote(k),
                    quote(if detail { d } else { "" })
                )
            })
            .collect();
        format!(
            "{{\"ikam\":\"watch-feed/1\",\"watch\":{},\"at\":{now},\"head\":{},\"from\":{from},\"to\":{to},\"more\":{more},\"notices\":[{}],\"open\":[{}]}}",
            quote(watch),
            self.head,
            notices.join(","),
            open.join(",")
        )
    }
}

/// A bucket of `per_min` answers a minute.
struct Bucket {
    left: f64,
    per_min: f64,
    at: Instant,
}

impl Bucket {
    fn new(per_min: u32) -> Bucket {
        Bucket {
            left: per_min as f64,
            per_min: per_min.max(1) as f64,
            at: Instant::now(),
        }
    }
    fn take(&mut self) -> bool {
        let dt = self.at.elapsed().as_secs_f64();
        self.at = Instant::now();
        self.left = (self.left + dt * self.per_min / 60.0).min(self.per_min);
        if self.left >= 1.0 {
            self.left -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Equal without telling, by its time, how much of a guess was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

struct Shared {
    view: Arc<Mutex<View>>,
    token: Vec<u8>,
    watch: String,
    spec: FeedSpec,
    all: Mutex<Bucket>,
    refused: Mutex<Bucket>,
    busy: AtomicUsize,
}

/// Start the endpoint on its own threads. The token is read once, here.
pub fn start(spec: &FeedSpec, watch: &str, view: Arc<Mutex<View>>) -> Result<SocketAddr, String> {
    let token = std::env::var(&spec.token_env)
        .map_err(|_| format!("watch.feed: {} is not set", spec.token_env))?;
    serve(spec, watch, view, token)
}

fn serve(
    spec: &FeedSpec,
    watch: &str,
    view: Arc<Mutex<View>>,
    token: String,
) -> Result<SocketAddr, String> {
    if token.len() < 32 {
        return Err(format!(
            "watch.feed: {} holds fewer than 32 characters",
            spec.token_env
        ));
    }
    let listener = TcpListener::bind(spec.listen).map_err(|e| format!("{}: {e}", spec.listen))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let shared = Arc::new(Shared {
        view,
        token: token.into_bytes(),
        watch: watch.into(),
        spec: spec.clone(),
        all: Mutex::new(Bucket::new(spec.rate)),
        refused: Mutex::new(Bucket::new(5)),
        busy: AtomicUsize::new(0),
    });
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { continue };
            // At most eight readers at once; more are closed unanswered.
            if shared.busy.fetch_add(1, Ordering::SeqCst) >= 8 {
                shared.busy.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let sh = shared.clone();
            std::thread::spawn(move || {
                handle(s, &sh);
                sh.busy.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    say!("watch feed: GET /feed on http://{addr}/, signed in");
    Ok(addr)
}

/// Read a request's head, at most 8 KB, within 2 s in all: a caller that
/// sends slowly or never finishes holds a slot for 2 s at most.
fn read_head(s: &mut TcpStream) -> Option<String> {
    use std::io::Read;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let left = deadline.checked_duration_since(Instant::now())?;
        if left.is_zero() || buf.len() > 8192 {
            return None;
        }
        s.set_read_timeout(Some(left)).ok()?;
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8(buf).ok()
}

fn handle(mut s: TcpStream, sh: &Shared) {
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(head) = read_head(&mut s) else {
        return;
    };
    let mut lines = head.split("\r\n");
    let line = lines.next().unwrap_or("").to_string();
    let mut auth = String::new();
    for h in lines {
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("authorization")
        {
            auth = v.trim().to_string();
        }
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (code, body) = answer(sh, method, target, &auth);
    let reason = match code {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Too Many Requests",
    };
    let mut head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if code == 401 {
        head.push_str("WWW-Authenticate: Bearer\r\n");
    }
    head.push_str("\r\n");
    let body = if method == "HEAD" { "" } else { body.as_str() };
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body.as_bytes());
}

fn err(m: &str) -> String {
    format!("{{\"error\":{}}}", quote(m))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The status and body for one request.
fn answer(sh: &Shared, method: &str, target: &str, auth: &str) -> (u16, String) {
    let given = auth.strip_prefix("Bearer ").unwrap_or("").as_bytes();
    if !same(given, &sh.token) {
        if !lock(&sh.refused).take() {
            return (429, err("too many refused sign-ins; wait a minute"));
        }
        return (401, err("sign in with Authorization: Bearer"));
    }
    if !lock(&sh.all).take() {
        return (429, err("too many requests; wait a minute"));
    }
    if method != "GET" && method != "HEAD" {
        return (405, err("read only: GET /feed?since=N"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/feed" {
        return (404, err("only GET /feed?since=N"));
    }
    let mut since = 0;
    let mut max = sh.spec.max;
    for kv in query.split('&') {
        match kv.split_once('=') {
            Some(("since", v)) => match v.parse() {
                Ok(n) => since = n,
                Err(_) => return (404, err("since is a feed number")),
            },
            Some(("limit", v)) => max = v.parse::<usize>().unwrap_or(max).clamp(1, sh.spec.max),
            _ => {}
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let body = lock(&sh.view).answer(&sh.watch, since, max, sh.spec.detail, now);
    (200, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::{Watcher, http_request, open_store, parse};

    /// Another test's process start can hold a copy of the store's lock for
    /// a moment (fork copies every open file, exec closes them), so a
    /// reopen right after a drop is tried for up to 2 s.
    fn reopen(at: &str) -> ikam_kernel::Repo<ikam_kernel::backends::PackStore> {
        let t = std::time::Instant::now();
        loop {
            match open_store(at) {
                Ok(r) => return r,
                Err(e) if t.elapsed() > std::time::Duration::from_secs(2) => panic!("{e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn spec_with(dir: &std::path::Path, feed: &str) -> crate::watch::WatchSpec {
        let d = dir.display();
        let text = format!(
            "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: node\nspec:\n  watch:\n    every: 1\n{feed}    check:\n      collect:\n        kind: command\n        run: [/bin/sh, \"-c\", 'test ! -e {d}/bad']\n        fail_after: 1\n    notify:\n      out:\n        kind: file\n        path: {d}/out\n"
        );
        parse("w.yaml", &text).unwrap()
    }

    const FEED_ON: &str = "    feed:\n      listen: \"127.0.0.1:0\"\n      token_env: IKAM_TEST_FEED\n      rate: 100\n";

    fn get(addr: SocketAddr, method: &str, path: &str, token: Option<&str>) -> (u16, String) {
        let auth = token.map(|t| format!("Bearer {t}"));
        let (s, b) = http_request(
            method,
            &format!("http://{addr}{path}"),
            auth.as_deref(),
            &[],
            b"",
            Duration::from_secs(5),
        )
        .unwrap();
        (s, String::from_utf8_lossy(&b).into())
    }

    fn tick<S: ikam_kernel::Store>(w: &mut Watcher<S>, now: u64) {
        for n in w.tick_checks(now, true) {
            w.queue(n);
        }
        w.save(now);
        w.publish();
        w.flush();
        w.flush_subs(now);
    }

    #[test]
    fn the_feed_is_never_open_and_answers_one_address() {
        let dir = tempfile::tempdir().unwrap();
        assert!(spec_with(dir.path(), "").feed.is_none());
        let f = spec_with(dir.path(), FEED_ON).feed.unwrap();
        assert_eq!((f.rate, f.max, f.keep, f.detail), (100, 200, 1000, true));
        for (bad, why) in [
            (
                "    feed:\n      listen: \"127.0.0.1:9\"\n",
                "token_env must name",
            ),
            (
                "    feed:\n      listen: \"0.0.0.0:9\"\n      token_env: X\n",
                "not every address",
            ),
            (
                "    feed:\n      listen: here\n      token_env: X\n",
                "not IP:PORT",
            ),
        ] {
            let d = dir.path().display();
            let text = format!(
                "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: n\nspec:\n  watch:\n{bad}    notify:\n      out:\n        kind: file\n        path: {d}/o\n"
            );
            let e = parse("w.yaml", &text).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        let v = Arc::new(Mutex::new(View::default()));
        assert!(
            serve(&f, "n", v.clone(), "short".into())
                .unwrap_err()
                .contains("fewer than 32")
        );
        assert!(
            start(&f, "n", v)
                .unwrap_err()
                .contains("IKAM_TEST_FEED is not set")
        );
    }

    /// E964: a reader signs in, reads from its cursor, and reads again after
    /// the watcher restarts; strangers, writes and floods are refused.
    #[test]
    fn a_signed_in_reader_follows_the_feed_from_its_cursor_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let at = p.join("store");
        let at = at.to_str().unwrap();
        let s = spec_with(p, FEED_ON);
        let f = s.feed.clone().unwrap();
        let mut w = Watcher::open(s.clone(), reopen(at)).unwrap();
        let addr = serve(&f, "node", w.view.clone().unwrap(), TOKEN.into()).unwrap();
        tick(&mut w, 100);
        std::fs::write(p.join("bad"), "").unwrap();
        tick(&mut w, 101);
        let (code, body) = get(addr, "GET", "/feed?since=0", Some(TOKEN));
        assert_eq!(code, 200, "{body}");
        let j = crate::json::parse(&body).unwrap();
        assert_eq!(j.get("notices").unwrap().as_arr().len(), 1);
        assert_eq!(j.get("open").unwrap().as_arr().len(), 1);
        assert_eq!(j.get("to").unwrap().encode(), "1");
        std::fs::remove_file(p.join("bad")).unwrap();
        tick(&mut w, 102);
        let (_, body) = get(addr, "GET", "/feed?since=1", Some(TOKEN));
        let j = crate::json::parse(&body).unwrap();
        let n = j.get("notices").unwrap().as_arr();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].get("state").unwrap().as_str(), Some("recovered"));
        assert!(j.get("open").unwrap().as_arr().is_empty());
        // Refused: no token, a wrong one, a write, another path.
        assert_eq!(get(addr, "GET", "/feed?since=0", None).0, 401);
        let wrong = "x".repeat(32);
        let (c, b) = get(addr, "GET", "/feed", Some(&wrong));
        assert_eq!(c, 401);
        assert!(!b.contains("collect"), "a stranger learns nothing: {b}");
        assert_eq!(get(addr, "POST", "/feed", Some(TOKEN)).0, 405);
        assert_eq!(get(addr, "GET", "/history", Some(TOKEN)).0, 404);
        // The watcher stops and starts again: the view comes from the record.
        drop(w);
        let w = Watcher::open(s, reopen(at)).unwrap();
        let v = w.view.clone().unwrap();
        let body = v.lock().unwrap().answer("node", 0, 200, true, 0);
        let j = crate::json::parse(&body).unwrap();
        assert_eq!(j.get("notices").unwrap().as_arr().len(), 2);
        assert_eq!(j.get("head").unwrap().encode(), "2");
    }

    /// Eight callers that open a connection and send nothing hold the
    /// endpoint for 2 s at most; a reader then gets its answer.
    #[test]
    fn slow_callers_cannot_hold_every_slot() {
        let dir = tempfile::tempdir().unwrap();
        let f = spec_with(dir.path(), FEED_ON).feed.unwrap();
        let v = Arc::new(Mutex::new(View::default()));
        let addr = serve(&f, "n", v, TOKEN.into()).unwrap();
        let mut idle: Vec<TcpStream> = (0..8)
            .map(|_| {
                let mut c = TcpStream::connect(addr).unwrap();
                c.write_all(b"GET /feed HTTP/1.1\r\nX: ").unwrap();
                c
            })
            .collect();
        std::thread::sleep(Duration::from_millis(2600));
        let t = Instant::now();
        assert_eq!(get(addr, "GET", "/feed", Some(TOKEN)).0, 200);
        assert!(t.elapsed() < Duration::from_secs(1));
        // A head that trickles in never finishes within the 2 s.
        for c in &mut idle {
            let _ = c.write_all(b"y");
        }
    }

    #[test]
    fn floods_and_guessing_are_held_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = spec_with(dir.path(), FEED_ON).feed.unwrap();
        f.rate = 3;
        let v = Arc::new(Mutex::new(View::default()));
        let addr = serve(&f, "n", v, TOKEN.into()).unwrap();
        let codes: Vec<u16> = (0..4)
            .map(|_| get(addr, "GET", "/feed", Some(TOKEN)).0)
            .collect();
        assert_eq!(codes, vec![200, 200, 200, 429]);
        let bad = "y".repeat(32);
        let codes: Vec<u16> = (0..7)
            .map(|_| get(addr, "GET", "/feed", Some(&bad)).0)
            .collect();
        assert_eq!(codes, vec![401, 401, 401, 401, 401, 429, 429]);
        // A limit on answers, and `more` when there are more.
        let mut view = View::default();
        let items: Vec<Item> = (1..=5).map(crate::watchsub::test_item).collect();
        view.update(&items, &BTreeMap::new(), 3);
        let j = crate::json::parse(&view.answer("n", 0, 2, false, 0)).unwrap();
        // Only the last 3 are kept: a cursor at 0 sees from 3, a gap it can tell.
        assert_eq!(j.get("from").unwrap().encode(), "3");
        assert_eq!(j.get("to").unwrap().encode(), "4");
        assert_eq!(j.get("more").unwrap().encode(), "true");
    }
}
