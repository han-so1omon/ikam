//! A small HTTP/1.1 server for `ikam live`: keep-alive, Content-Length and
//! chunked bodies, `Expect: 100-continue`, one thread per connection. Only
//! 127.0.0.1 is bound. `Limits` bounds what one client can make it hold: a
//! body over `max_body` gets 413 without being read, a connection past
//! `max_conns` gets 503, and header lines and counts are capped always.
//! E585: a request's head must arrive within `idle` of the connection
//! waiting for it, so a client sending its header slowly cannot hold the
//! connection; `conn_key` caps the connections the requests of one key
//! (such as one hosted project) hold at once; and a connection the system
//! will not give a thread is closed, not the server stopped.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A header line longer than this, or more headers than `MAX_HEADERS`, ends
/// the connection with 431.
const MAX_LINE: usize = 16 << 10;
const MAX_HEADERS: usize = 100;

/// The body limit for a request, from its Host header ("" when it has
/// none) and its path (still percent-encoded); none for no limit.
pub type BodyLimit = dyn Fn(&str, &str) -> Option<usize> + Send + Sync;

/// E585: from a request's Host header and path, the key its connection is
/// counted under and the connections that key may hold at once; none for
/// a request counted under no key.
pub type ConnKey = dyn Fn(&str, &str) -> Option<(String, usize)> + Send + Sync;

#[derive(Clone, Copy)]
pub struct Limits {
    /// Largest request body read, in bytes; none for no limit.
    pub max_body: Option<usize>,
    /// When set, the limit for each request, in place of `max_body`.
    pub body_limit: Option<&'static BodyLimit>,
    /// Connections served at once; more get 503 and are closed.
    pub max_conns: Option<usize>,
    /// E585: when set, each request's key and that key's cap on
    /// connections; a request past it gets 503 and its connection closes.
    pub conn_key: Option<&'static ConnKey>,
    /// How long a connection may sit idle between requests; a request's
    /// head must also arrive within it (E585).
    pub idle: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_body: None,
            body_limit: None,
            max_conns: None,
            conn_key: None,
            idle: Duration::from_secs(120),
        }
    }
}

pub struct Request {
    pub method: String,
    /// Path as sent, still percent-encoded, without the query.
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn param(&self, key: &str) -> Option<String> {
        self.query
            .split('&')
            .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| decode(v, true))
    }

    /// Every value of `key`, in order (`filter=A&filter=B`).
    pub fn params(&self, key: &str) -> Vec<String> {
        self.query
            .split('&')
            .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| decode(v, true))
            .collect()
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with(mut self, k: &str, v: impl Into<String>) -> Response {
        self.headers.push((k.into(), v.into()));
        self
    }

    pub fn body(mut self, kind: &str, body: impl Into<Vec<u8>>) -> Response {
        self.body = body.into();
        self.with("Content-Type", kind)
    }

    pub fn html(body: String) -> Response {
        Response::new(200).body("text/html; charset=utf-8", body)
    }

    pub fn text(status: u16, msg: impl Into<String>) -> Response {
        Response::new(status).body("text/plain; charset=utf-8", msg.into())
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        303 => "See Other",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Status",
    }
}

pub type Handler = dyn Fn(Request) -> Response + Send + Sync;

pub fn serve(port: u16, handler: Arc<Handler>, limits: Limits) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let open = Arc::new(AtomicUsize::new(0));
    let keys: Keys = Arc::new(Mutex::new(HashMap::new()));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            // E585: out of file descriptors, say, the next accept fails at
            // once too; wait a little rather than spin.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if limits
            .max_conns
            .is_some_and(|max| open.load(Ordering::SeqCst) >= max)
        {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = stream.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            // Read what the client already sent, briefly, so closing does not
            // reset the connection before it reads the 503.
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let _ = stream.read(&mut [0u8; 4096]);
            continue;
        }
        let handler = handler.clone();
        let slot = Slot::take(&open);
        let held = Held {
            keys: keys.clone(),
            key: None,
        };
        // E585: a thread the system will not start drops the connection
        // (and its place) here, and the server serves on.
        let started = std::thread::Builder::new().spawn(move || {
            let result = connection(stream, &*handler, limits, slot, held);
            if let Err(e) = result
                && !matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                )
            {
                say!("{} connection: {e}", crate::live::stamp());
            }
        });
        if let Err(e) = started {
            say!("{} connection refused: {e}", crate::live::stamp());
        }
    }
    Ok(())
}

/// E585: connections held under each key.
type Keys = Arc<Mutex<HashMap<String, usize>>>;

/// E585: the key a connection is counted under, given back when the
/// connection's next request names another key or none, or it closes.
struct Held {
    keys: Keys,
    key: Option<String>,
}

impl Held {
    /// Count the connection under `key` (none: under no key); false, and
    /// the connection counted under none, when `key` holds `max` already.
    fn move_to(&mut self, key: Option<(String, usize)>) -> bool {
        if self.key.as_deref() == key.as_ref().map(|(k, _)| k.as_str()) {
            return true;
        }
        let mut keys = self.keys.lock().unwrap();
        if let Some(old) = self.key.take()
            && let Some(n) = keys.get_mut(&old)
        {
            *n -= 1;
            if *n == 0 {
                keys.remove(&old);
            }
        }
        let Some((k, max)) = key else { return true };
        let n = keys.entry(k.clone()).or_insert(0);
        if *n >= max {
            if *n == 0 {
                keys.remove(&k);
            }
            return false;
        }
        *n += 1;
        self.key = Some(k);
        true
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.move_to(None);
    }
}

/// One line, at most `MAX_LINE` bytes; none at the end of input.
fn line(input: &mut BufReader<TcpStream>) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = input
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            TOO_LONG,
        ));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

const TOO_LONG: &str = "header line too long";
/// E585: the answer past a key's connections.
const BUSY: &str = "too many connections for this project; try again";
const TOO_LARGE: &str = "body too large";

/// A connection's place under `max_conns`. It is given back before the
/// socket closes, or before a refusal is drained, so a client that has
/// read its whole response never finds its own connection still counted.
struct Slot {
    open: Arc<AtomicUsize>,
    held: AtomicBool,
}

impl Slot {
    fn take(open: &Arc<AtomicUsize>) -> Self {
        open.fetch_add(1, Ordering::SeqCst);
        Slot {
            open: open.clone(),
            held: AtomicBool::new(true),
        }
    }

    fn release(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            self.open.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release();
    }
}

/// E585: the refusal's head and body, then this end of the connection
/// closed for writing; the client's place is given back.
fn refuse_now(out: &mut TcpStream, slot: &Slot, status: u16, msg: &str) -> std::io::Result<()> {
    let retry = if status == 503 {
        "Retry-After: 1\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        reason(status),
        msg.len()
    );
    out.write_all(head.as_bytes())?;
    out.flush()?;
    slot.release();
    let _ = out.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn refuse(out: &mut TcpStream, slot: &Slot, status: u16, msg: &str) -> std::io::Result<()> {
    refuse_now(out, slot, status, msg)?;
    // Take a little of what is still coming, so closing does not reset the
    // connection before the client reads the refusal.
    let _ = out.set_read_timeout(Some(Duration::from_millis(100)));
    let mut sink = [0u8; 8192];
    for _ in 0..8 {
        if !matches!(out.read(&mut sink), Ok(n) if n > 0) {
            break;
        }
    }
    Ok(())
}

fn is(e: &std::io::Error, what: &str) -> bool {
    e.kind() == std::io::ErrorKind::InvalidData && e.to_string() == what
}

fn connection(
    stream: TcpStream,
    handler: &Handler,
    limits: Limits,
    slot: Slot,
    held: Held,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(limits.idle))?;
    let _ = stream.set_nodelay(true);
    let mut out = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    // Declared after the streams, so they are dropped (given back) before
    // they close the socket.
    let slot = slot;
    let mut held = held;
    loop {
        // E585: the whole head within `idle` of waiting for it: each line
        // is read with what is left of that time.
        let deadline = Instant::now() + limits.idle;
        let left = |input: &mut BufReader<TcpStream>| -> std::io::Result<bool> {
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return Ok(false);
            }
            input.get_ref().set_read_timeout(Some(rest))?;
            Ok(true)
        };
        if !left(&mut input)? {
            return Ok(());
        }
        let line = match line(&mut input) {
            Ok(Some(l)) => l,
            Ok(None) => return Ok(()),
            Err(e) if is(&e, TOO_LONG) => {
                return refuse(&mut out, &slot, 431, "request line too long");
            }
            Err(e) => return Err(e),
        };
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let version = parts.next().unwrap_or("HTTP/1.0").to_string();
        let mut headers = Vec::new();
        loop {
            if !left(&mut input)? {
                return Ok(());
            }
            let h = match self::line(&mut input) {
                Ok(Some(h)) => h,
                Ok(None) => return Ok(()),
                Err(e) if is(&e, TOO_LONG) => {
                    return refuse(&mut out, &slot, 431, "header line too long");
                }
                Err(e) => return Err(e),
            };
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if headers.len() >= MAX_HEADERS {
                return refuse(&mut out, &slot, 431, "too many headers");
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        // The body is read with the connection's idle time per read, as
        // before: a slow upload is not a slow header.
        input.get_ref().set_read_timeout(Some(limits.idle))?;
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _): &&(String, String)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        let is_chunked =
            get("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked"));
        let length: Option<usize> = if is_chunked {
            None
        } else {
            match get("content-length") {
                None => Some(0),
                Some(n) => match n.parse() {
                    Ok(n) => Some(n),
                    Err(_) => return refuse(&mut out, &slot, 400, "bad Content-Length"),
                },
            }
        };
        if let Some(f) = limits.conn_key {
            let key = f(
                get("host").as_deref().unwrap_or(""),
                target.split('?').next().unwrap_or(""),
            );
            if !held.move_to(key) {
                if length == Some(0) {
                    // Nothing of this request is left unread, so the
                    // answer goes without waiting for the client to read
                    // it: a flood of refused connections holds no files.
                    return refuse_now(&mut out, &slot, 503, BUSY);
                }
                return refuse(&mut out, &slot, 503, BUSY);
            }
        }
        let max_body = match limits.body_limit {
            Some(f) => f(
                get("host").as_deref().unwrap_or(""),
                target.split('?').next().unwrap_or(""),
            ),
            None => limits.max_body,
        };
        let too_large = |n: usize| max_body.is_some_and(|max| n > max);
        if length.is_some_and(too_large) {
            // Refused before reading it (or sending 100 Continue).
            return refuse(&mut out, &slot, 413, &too_large_msg(max_body));
        }
        if get("expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
            out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let body = match length {
            None => match chunked(&mut input, max_body) {
                Ok(b) => b,
                Err(e) if is(&e, TOO_LARGE) => {
                    return refuse(&mut out, &slot, 413, &too_large_msg(max_body));
                }
                Err(e) => return Err(e),
            },
            Some(n) => {
                let mut body = Vec::new();
                read_more(&mut input, &mut body, n)?;
                body
            }
        };
        let close = get("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"))
            || (version == "HTTP/1.0"
                && !get("connection").is_some_and(|c| c.eq_ignore_ascii_case("keep-alive")));
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (target.clone(), String::new()),
        };
        let head_only = method == "HEAD";
        let req = Request {
            method,
            path,
            query,
            headers,
            body,
        };
        let resp = handler(req);
        let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
        for (k, v) in &resp.headers {
            head += &format!("{k}: {v}\r\n");
        }
        if !resp
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        {
            head += &format!("Content-Length: {}\r\n", resp.body.len());
        }
        head += if close {
            "Connection: close\r\n\r\n"
        } else {
            "\r\n"
        };
        out.write_all(head.as_bytes())?;
        if !head_only && resp.status != 204 && resp.status != 304 {
            out.write_all(&resp.body)?;
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn too_large_msg(max_body: Option<usize>) -> String {
    format!(
        "uploads are limited to {} bytes here",
        max_body.unwrap_or(0)
    )
}

/// Read `n` more bytes onto `body`, growing it only as they arrive (E594).
/// A length the client merely claims, in Content-Length or a chunk size,
/// never sizes an allocation: a claim of a terabyte, with no limit set,
/// aborted the whole process (every tenant of a host) before any sign-in.
fn read_more(input: &mut impl Read, body: &mut Vec<u8>, mut n: usize) -> std::io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    while n > 0 {
        let want = n.min(buf.len());
        match input.read(&mut buf[..want]) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(k) => {
                body.extend_from_slice(&buf[..k]);
                n -= k;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn chunked(input: &mut BufReader<TcpStream>, max: Option<usize>) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let size = line(input)?.unwrap_or_default();
        let size = size.trim().split(';').next().unwrap_or("0");
        let n = usize::from_str_radix(size, 16)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
        if n == 0 {
            // Trailers, then the blank line.
            for _ in 0..MAX_HEADERS {
                match line(input)? {
                    None => return Ok(body),
                    Some(t) if t.trim().is_empty() => return Ok(body),
                    Some(_) => {}
                }
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                TOO_LONG,
            ));
        }
        if max.is_some_and(|max| body.len().saturating_add(n) > max) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                TOO_LARGE,
            ));
        }
        read_more(input, &mut body, n)?;
        let mut crlf = [0u8; 2];
        input.read_exact(&mut crlf)?;
    }
}

/// Percent-decode; with `plus`, `+` reads as a space (form encoding).
pub fn decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'+' if plus => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into()
}

/// Percent-encode a path (keeping `/`) or a query value.
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_and_plus() {
        assert_eq!(decode("a%20b+c", true), "a b c");
        assert_eq!(decode("a%20b+c", false), "a b+c");
        assert_eq!(decode("100%", false), "100%");
        assert_eq!(decode("%C3%A9", false), "é");
        assert_eq!(decode(&enc("dir/a b é.txt"), false), "dir/a b é.txt");
    }

    fn start(limits: Limits) -> u16 {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let handler: Arc<Handler> = Arc::new(|req: Request| {
            if req.path == "/slow" {
                std::thread::sleep(Duration::from_millis(600));
            }
            Response::text(200, format!("got {}", req.body.len()))
        });
        std::thread::spawn(move || serve(port, handler, limits));
        for _ in 0..100 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return port;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("server did not start");
    }

    fn send(port: u16, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = s.write_all(raw);
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn a_body_limit_per_host_applies_before_the_body_is_read() {
        let limit: &'static BodyLimit = Box::leak(Box::new(|h: &str, _: &str| match h {
            "small" => Some(4),
            "open" => None,
            _ => Some(0),
        }));
        let port = start(Limits {
            max_body: Some(1),
            body_limit: Some(limit),
            ..Limits::default()
        });
        let put = |host: &str, body: &str| {
            let raw = format!(
                "PUT /a HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            send(port, raw.as_bytes())
        };
        assert!(put("small", "abcd").ends_with("got 4"));
        assert!(put("small", "abcde").starts_with("HTTP/1.1 413"));
        // The per-host limit replaces max_body, in both directions.
        assert!(put("open", "abcdefgh").ends_with("got 8"));
        assert!(put("other", "a").starts_with("HTTP/1.1 413"));
        let r = send(
            port,
            b"PUT /a HTTP/1.1\r\nHost: small\r\nContent-Length: 999999999\r\nExpect: 100-continue\r\n\r\n",
        );
        assert!(
            r.starts_with("HTTP/1.1 413") && !r.contains("100 Continue"),
            "{r}"
        );
    }

    /// A connection with one answered request, still open.
    fn kept(port: u16, host: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 512];
        while !got.ends_with(b"got 0") && !got.ends_with(b"try again") {
            let n = s.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert!(
            got.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&got)
        );
        s
    }

    /// Ask until `f` holds or five seconds pass (a closed connection is
    /// given back once the server reads the close).
    fn eventually(f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if f() {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_key_holds_only_its_cap_of_connections_and_others_are_served() {
        // E585: "a" may hold two connections, "b" one; "x" is under no key.
        let key: &'static ConnKey = Box::leak(Box::new(|h: &str, _: &str| match h {
            "a" => Some(("a".to_string(), 2)),
            "b" => Some(("b".to_string(), 1)),
            _ => None,
        }));
        let port = start(Limits {
            conn_key: Some(key),
            ..Limits::default()
        });
        let get = |host: &str| {
            send(
                port,
                format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
            )
        };
        let (a1, a2) = (kept(port, "a"), kept(port, "a"));
        let r = get("a");
        assert!(
            r.starts_with("HTTP/1.1 503") && r.contains("Retry-After: 1"),
            "{r}"
        );
        // Another key, and no key, are served while "a" is full.
        let b1 = kept(port, "b");
        assert!(get("b").starts_with("HTTP/1.1 503"));
        assert!(get("x").starts_with("HTTP/1.1 200"));
        // A connection whose next request names another key moves: b1 now
        // counts under "a", which is full, so it is refused and closed.
        let mut b1 = b1;
        b1.write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        let mut got = Vec::new();
        let _ = b1.read_to_end(&mut got);
        assert!(
            got.starts_with(b"HTTP/1.1 503"),
            "{}",
            String::from_utf8_lossy(&got)
        );
        assert!(eventually(|| get("b").starts_with("HTTP/1.1 200")));
        drop(a1);
        assert!(eventually(|| get("a").starts_with("HTTP/1.1 200")));
        drop(a2);
    }

    #[test]
    fn a_head_sent_slowly_does_not_hold_its_connection() {
        // E585: a header line every 150 ms keeps each read alive, but the
        // whole head must come within `idle`.
        let port = start(Limits {
            idle: Duration::from_millis(600),
            ..Limits::default()
        });
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let start = Instant::now();
        s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap();
        let mut closed = false;
        for i in 0..40 {
            std::thread::sleep(Duration::from_millis(150));
            if s.write_all(format!("X-{i}: v\r\n").as_bytes()).is_err() {
                closed = true;
                break;
            }
            let mut buf = [0u8; 64];
            s.set_nonblocking(true).unwrap();
            let r = s.read(&mut buf);
            s.set_nonblocking(false).unwrap();
            if matches!(r, Ok(0) | Err(_))
                && !matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            {
                closed = true;
                break;
            }
        }
        assert!(closed, "still open after {:?}", start.elapsed());
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        // A body sent slowly is an upload, not a slow head: it is read.
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(
            b"PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(150));
            s.write_all(b"z").unwrap();
        }
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        assert!(String::from_utf8_lossy(&out).ends_with("got 8"));
    }

    #[test]
    fn limits_refuse_large_bodies_long_headers_and_extra_connections() {
        let port = start(Limits {
            max_body: Some(100),
            max_conns: Some(2),
            idle: Duration::from_secs(2),
            ..Limits::default()
        });
        let ok = send(
            port,
            b"PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        );
        assert!(
            ok.starts_with("HTTP/1.1 200") && ok.ends_with("got 5"),
            "{ok}"
        );
        // Refused from the header alone: no body sent, no 100 Continue.
        let r = send(port, b"PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: 999999999\r\nExpect: 100-continue\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 413"), "{r}");
        assert!(!r.contains("100 Continue"), "{r}");
        let mut chunks =
            b"PUT /a HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..5 {
            chunks.extend_from_slice(b"20\r\n");
            chunks.extend_from_slice(&[b'z'; 32]);
            chunks.extend_from_slice(b"\r\n");
        }
        chunks.extend_from_slice(b"0\r\n\r\n");
        let r = send(port, &chunks);
        assert!(r.starts_with("HTTP/1.1 413"), "{r}");
        let mut long = b"GET / HTTP/1.1\r\nX-Long: ".to_vec();
        long.extend(std::iter::repeat_n(b'a', MAX_LINE + 10));
        long.extend_from_slice(b"\r\n\r\n");
        let r = send(port, &long);
        assert!(r.starts_with("HTTP/1.1 431"), "{r}");
        let mut many = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..=MAX_HEADERS {
            many.extend_from_slice(format!("X-{i}: v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        let r = send(port, &many);
        assert!(r.starts_with("HTTP/1.1 431"), "{r}");
        // Two idle connections fill the cap; a third is turned away.
        let open = || {
            // One answered request each, so both are being served.
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 512];
            while !got.ends_with(b"got 0") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "closed early");
                got.extend_from_slice(&buf[..n]);
            }
            s
        };
        let a = open();
        let b = open();
        let r = send(
            port,
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        );
        assert!(r.starts_with("HTTP/1.1 503"), "{r}");
        // Closed by the client, so the server frees their places only once
        // it reads the close; on a busy machine that can take a while.
        drop((a, b));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let r = loop {
            std::thread::sleep(Duration::from_millis(50));
            let r = send(
                port,
                b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            );
            if !r.starts_with("HTTP/1.1 503") || std::time::Instant::now() > deadline {
                break r;
            }
        };
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    }

    #[test]
    fn a_claimed_length_sizes_nothing_until_the_bytes_come() {
        // E594: with no limit, a request that only claims a huge body (by
        // Content-Length or by chunk size) and then hangs up ends its own
        // connection, not the server.
        let port = start(Limits::default());
        for head in [
            format!("PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", 1u64 << 62),
            format!("PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\nabc", 1u64 << 40),
            "PUT /a HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n4000000000000000\r\nabc"
                .to_string(),
            "PUT /a HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc"
                .to_string(),
        ] {
            // Sends the claim, then hangs up its side.
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.write_all(head.as_bytes()).unwrap();
            c.shutdown(std::net::Shutdown::Write).unwrap();
            let mut r = Vec::new();
            let _ = c.read_to_end(&mut r);
            assert!(!r.starts_with(b"HTTP/1.1 200"), "{head}");
            let ok = send(port, b"PUT /b HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nConnection: close\r\n\r\nxyz");
            assert!(ok.ends_with("got 3"), "{head}: {ok}");
        }
        // Chunked bodies still add up as before.
        let r = send(
            port,
            b"PUT /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        );
        assert!(r.ends_with("got 5"), "{r}");
    }

    #[test]
    fn no_limits_by_default() {
        let port = start(Limits::default());
        let mut raw =
            b"PUT /a HTTP/1.1\r\nHost: x\r\nContent-Length: 300000\r\nConnection: close\r\n\r\n"
                .to_vec();
        raw.extend(std::iter::repeat_n(b'q', 300_000));
        let r = send(port, &raw);
        assert!(r.ends_with("got 300000"), "{}", &r[..r.len().min(200)]);
    }
}
