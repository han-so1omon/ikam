//! What `ikam live` needs to be reached from other machines safely: names it
//! answers to besides 127.0.0.1 (`--allow-host`), an optional password on
//! every request (HTTP basic auth, which Finder's WebDAV client can send), and
//! a clean stop on SIGTERM, SIGINT or SIGHUP that commits pending edits
//! first and says which signal stopped it.
//!
//! The password is kept as `IKAM_AUTH=user:salt:hash`, made by `ikam passwd`,
//! where hash is BLAKE3 over salt and the password. BLAKE3 is fast, so the
//! line should stay in a file only its owner can read.
//!
//! Failed sign-ins ([`Fails`], E592 for `ikam host`, E570 for `ikam live`
//! and `ikam db serve`, off unless asked) are counted by the name a request
//! sends, so a password cannot be guessed faster than a set rate.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::http::{Request, Response};
use crate::tokens::{Bucket, Rate};

/// Hosts a request may name: 127.0.0.1 and localhost on the port, and each
/// allowed name with or without a port (a proxy such as Tailscale Serve may
/// send the name alone).
pub struct Hosts {
    local: [String; 2],
    names: Vec<String>,
}

impl Hosts {
    pub fn new(port: u16, names: Vec<String>) -> Hosts {
        Hosts {
            local: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            names: names.into_iter().map(|n| n.to_ascii_lowercase()).collect(),
        }
    }

    pub fn ok(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        if self.local.contains(&host) {
            return true;
        }
        let name = match host.rsplit_once(':') {
            Some((n, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => n,
            _ => host.as_str(),
        };
        self.names.iter().any(|n| n == name)
    }
}

pub struct Auth {
    user: String,
    salt: Vec<u8>,
    hash: blake3::Hash,
}

impl Auth {
    /// From `IKAM_AUTH`; none when it is unset or empty.
    pub fn from_env() -> Result<Option<Auth>, String> {
        match std::env::var("IKAM_AUTH") {
            Ok(v) if !v.is_empty() => Auth::parse(&v).map(Some),
            _ => Ok(None),
        }
    }

    pub fn parse(line: &str) -> Result<Auth, String> {
        let bad = || "IKAM_AUTH: expected user:salt:hash from `ikam passwd`".to_string();
        let mut parts = line.trim().splitn(3, ':');
        let (Some(user), Some(salt), Some(hash)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        if user.is_empty() {
            return Err(bad());
        }
        Ok(Auth {
            user: user.into(),
            salt: unhex(salt).ok_or_else(bad)?,
            hash: blake3::Hash::from_hex(hash).map_err(|_| bad())?,
        })
    }

    /// The `IKAM_AUTH` value for `user` and `password`, with a fresh salt.
    pub fn line(user: &str, password: &str) -> Result<String, String> {
        if user.is_empty() || user.contains(':') {
            return Err("the user name must be non-empty and have no ':'".into());
        }
        let mut salt = [0u8; 16];
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut salt))
            .map_err(|e| format!("random salt: {e}"))?;
        let salt_hex: String = salt.iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!("{user}:{salt_hex}:{}", digest(&salt, password)))
    }

    /// E590: the user this line lets in.
    pub fn user(&self) -> &str {
        &self.user
    }

    pub(crate) fn accepts(&self, user: &str, password: &str) -> bool {
        // blake3::Hash compares in constant time; the user check is not
        // secret enough to need it.
        let same_hash = digest(&self.salt, password) == self.hash;
        same_hash && user == self.user
    }

    /// None if the request carries the right user and password; otherwise
    /// the 401 that asks for them.
    pub fn check(&self, req: &Request) -> Option<Response> {
        let ok = req
            .header("authorization")
            .and_then(|h| {
                let (scheme, rest) = h.split_once(' ')?;
                scheme.eq_ignore_ascii_case("basic").then_some(rest.trim())
            })
            .and_then(base64)
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| {
                let (u, p) = s.split_once(':')?;
                Some(self.accepts(u, p))
            })
            .unwrap_or(false);
        if ok {
            None
        } else {
            Some(Response::text(401, "password required").with(
                "WWW-Authenticate",
                "Basic realm=\"ikam\", charset=\"UTF-8\"",
            ))
        }
    }
}

/// The most names whose failed sign-ins are counted at once (E592).
pub const FAIL_NAMES: usize = 4096;

/// Failed sign-ins counted by the name a request sends: `auth-fails N/m`
/// in an `ikam host` config (E592), `--auth-fails N/m` or a spec's
/// `auth.fails` for `ikam live` and `ikam db serve` (E570). Each name may
/// fail N times at once, then once more each minute/N (a [`Bucket`]); past
/// that, every request naming it, the right password included, gets
/// [`Fails::paused`]'s 429 before any password is checked. Any name sent is
/// counted, known or not, so the answers do not tell which names exist.
pub struct Fails {
    rate: Rate,
    by: Mutex<HashMap<String, Bucket>>,
}

impl Fails {
    pub fn new(rate: Rate) -> Fails {
        Fails {
            rate,
            by: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `name` may try to sign in now; if not, how long until it may.
    pub fn ready(&self, name: &str) -> Result<(), Duration> {
        let now = Instant::now();
        match self.by.lock().unwrap().get_mut(name) {
            Some(b) => b.ready(now),
            None => Ok(()),
        }
    }

    /// The answer to a request naming `name` while it has no failures
    /// left: 429 with `Retry-After` in whole seconds.
    pub fn paused(&self, name: &str) -> Option<Response> {
        let wait = self.ready(name).err()?;
        let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
        Some(
            Response::text(429, "too many failed sign-ins; try again later")
                .with("Retry-After", secs.to_string()),
        )
    }

    /// Count a failed sign-in by `name`.
    pub fn failed(&self, name: &str) {
        let now = Instant::now();
        let mut by = self.by.lock().unwrap();
        if !by.contains_key(name) && by.len() >= FAIL_NAMES {
            // Forget the name with the fewest failures, so names sent once
            // each cannot push out one being guessed.
            let most = by
                .iter_mut()
                .map(|(k, b)| (b.left(now), k.clone()))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, k)| k);
            if let Some(k) = most {
                by.remove(&k);
            }
        }
        let b = by
            .entry(name.to_string())
            .or_insert_with(|| Bucket::new(self.rate, now));
        if b.take(now).is_ok() && b.left(now) < 1.0 {
            say!(
                "{} sign-ins for {} paused after {} failures",
                crate::live::stamp(),
                name.escape_debug(),
                self.rate.per
            );
        }
    }
}

/// Whom a request's credentials name: `user NAME` for a password or
/// `token PREFIX` for a bearer token (its id part), cut short so a long
/// header cannot fill memory (E592).
pub fn named(req: &Request) -> Option<String> {
    let (scheme, rest) = req.header("authorization")?.split_once(' ')?;
    let rest = rest.trim();
    if scheme.eq_ignore_ascii_case("basic") {
        let s = String::from_utf8(base64(rest)?).ok()?;
        let (u, _) = s.split_once(':')?;
        Some(format!("user {}", &u[..u.floor_char_boundary(64)]))
    } else if scheme.eq_ignore_ascii_case("bearer") {
        Some(format!("token {}", &rest[..rest.floor_char_boundary(20)]))
    } else {
        None
    }
}

fn digest(salt: &[u8], password: &str) -> blake3::Hash {
    let mut h = blake3::Hasher::new_derive_key("ikam live basic auth v1");
    h.update(salt);
    h.update(password.as_bytes());
    h.finalize()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.is_empty() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Standard base64, padding optional.
pub(crate) fn base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]),
            3 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8]),
            2 => out.push((n >> 16) as u8),
            _ => return None,
        }
    }
    Some(out)
}

static STOP: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Ask for SIGTERM (what launchd and systemd send), SIGINT (Ctrl-C) and
/// SIGHUP (the terminal that started the server closed) to set a flag
/// instead of killing the process; `stopping` reads it and `stop_signal`
/// names the signal. Before E374 a SIGHUP ended a server at once with no
/// line logged and, for `live`, without committing pending edits. With
/// `keep_on_hangup` (E374, off by default: `--keep-on-hangup`) SIGHUP is
/// ignored instead, as `nohup` would, so a server started from a terminal
/// outlives it.
pub fn catch_stop_signals(keep_on_hangup: bool) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        extern "C" fn on_signal(sig: i32) {
            SIGNAL.store(sig, Ordering::SeqCst);
            STOP.store(true, Ordering::SeqCst);
        }
        // SIGHUP, SIGINT and SIGTERM are 1, 2 and 15 on Linux and macOS
        // alike; SIG_IGN is 1.
        for sig in [1, 2, 15] {
            let handler = match sig == 1 && keep_on_hangup {
                true => 1,
                false => on_signal as extern "C" fn(i32) as usize,
            };
            unsafe {
                signal(sig, handler);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = keep_on_hangup;
}

/// The name of the signal that asked for a stop, if one did.
pub fn stop_signal() -> &'static str {
    match SIGNAL.load(Ordering::SeqCst) {
        1 => "SIGHUP",
        2 => "SIGINT",
        15 => "SIGTERM",
        _ => "a signal",
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An `Authorization` value for `user` and `password` (HTTP Basic).
    pub(crate) fn basic(user: &str, password: &str) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::from("Basic ");
        for c in format!("{user}:{password}").as_bytes().chunks(3) {
            let n = (c[0] as u32) << 16
                | (*c.get(1).unwrap_or(&0) as u32) << 8
                | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                out.push(match i <= c.len() {
                    true => T[(n >> (18 - 6 * i) & 63) as usize] as char,
                    false => '=',
                });
            }
        }
        out
    }

    fn req(auth: Option<&str>) -> Request {
        Request {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: auth
                .map(|a| vec![("Authorization".into(), a.into())])
                .unwrap_or_default(),
            body: Vec::new(),
        }
    }

    #[test]
    fn fails_keep_a_name_being_guessed_within_the_bound() {
        let f = Fails::new(Rate::parse("3/m").unwrap());
        assert!(f.paused("user victim").is_none());
        for _ in 0..3 {
            f.failed("user victim");
        }
        let r = f.paused("user victim").expect("paused");
        assert_eq!(r.status, 429);
        let wait: u64 = r
            .headers
            .iter()
            .find(|(k, _)| k == "Retry-After")
            .map(|(_, v)| v.parse().unwrap())
            .unwrap();
        assert!((1..=20).contains(&wait), "{wait}");
        // Names failed once each push out one another, not a name being
        // guessed (E592).
        for i in 0..FAIL_NAMES + 500 {
            f.failed(&format!("user n{i}"));
        }
        assert!(f.by.lock().unwrap().len() <= FAIL_NAMES);
        assert!(f.ready("user victim").is_err());
        assert!(f.ready("user n1").is_ok());
    }

    #[test]
    fn a_stop_names_its_signal() {
        for (sig, name) in [
            (1, "SIGHUP"),
            (2, "SIGINT"),
            (15, "SIGTERM"),
            (0, "a signal"),
        ] {
            SIGNAL.store(sig, Ordering::SeqCst);
            assert_eq!(stop_signal(), name);
        }
        SIGNAL.store(0, Ordering::SeqCst);
    }

    #[test]
    fn hosts() {
        let h = Hosts::new(8737, vec!["Mac.tail1234.ts.net".into()]);
        assert!(h.ok("127.0.0.1:8737"));
        assert!(h.ok("localhost:8737"));
        assert!(h.ok("mac.tail1234.ts.net"));
        assert!(h.ok("mac.tail1234.ts.net:443"));
        assert!(!h.ok("127.0.0.1:9999"));
        assert!(!h.ok("127.0.0.1"));
        assert!(!h.ok("evil.example"));
        assert!(!h.ok("mac.tail1234.ts.net.evil.example"));
        assert!(!h.ok("mac.tail1234.ts.net:443x"));
        assert!(!Hosts::new(8737, vec![]).ok("mac.tail1234.ts.net"));
    }

    #[test]
    fn base64_decodes() {
        assert_eq!(base64("YWxpY2U6aHVudGVyMg==").unwrap(), b"alice:hunter2");
        assert_eq!(base64("YQ==").unwrap(), b"a");
        assert_eq!(base64("YWI=").unwrap(), b"ab");
        assert!(base64("Y").is_none());
        assert!(base64("!!!!").is_none());
    }

    #[test]
    fn password_check() {
        let auth = Auth::parse(&Auth::line("alice", "hunter2:with colon").unwrap()).unwrap();
        let enc = |s: &str| {
            const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for c in s.as_bytes().chunks(3) {
                let n = (c[0] as u32) << 16
                    | (*c.get(1).unwrap_or(&0) as u32) << 8
                    | *c.get(2).unwrap_or(&0) as u32;
                for i in 0..4 {
                    if i <= c.len() {
                        out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                    } else {
                        out.push('=');
                    }
                }
            }
            out
        };
        assert!(
            auth.check(&req(Some(&format!(
                "Basic {}",
                enc("alice:hunter2:with colon")
            ))))
            .is_none()
        );
        for bad in [
            None,
            Some(format!("Basic {}", enc("alice:hunter3"))),
            Some(format!("Basic {}", enc("bob:hunter2:with colon"))),
            Some(format!("Bearer {}", enc("alice:hunter2:with colon"))),
            Some("Basic not-base64".into()),
        ] {
            let r = auth.check(&req(bad.as_deref())).expect("refused");
            assert_eq!(r.status, 401);
        }
        // A fresh salt each time.
        assert_ne!(
            Auth::line("alice", "x").unwrap(),
            Auth::line("alice", "x").unwrap()
        );
        assert!(Auth::parse("alice:zz:00").is_err());
        assert!(Auth::line("a:b", "x").is_err());
    }
}
