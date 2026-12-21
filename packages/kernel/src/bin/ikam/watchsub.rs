//! Subscriptions on `ikam watch` (E961; off unless a spec names one):
//! every notice is kept on the watcher's own record as a numbered feed
//! item, and a subscription is a reader of that feed with its own cursor.
//!
//! ```yaml
//! spec:
//!   watch:
//!     notify:
//!       mail:
//!         kind: command
//!         run: [/path/to/send-mail.sh]
//!     subscribe:
//!       claude:
//!         via: mail
//!         every: 3600
//!         states: [firing, recovered]
//! ```
//!
//! - **The feed** (`w/feed/<seq>` on the record, `w/feed-head` the last
//!   number): one item per notice, written in the tick's commit, so a
//!   notice that a sink missed or a restart lost from memory is still
//!   there to send. Nothing is written unless a subscription is set.
//! - **A subscription** (`watch.subscribe.NAME.*`) names a notify channel
//!   in `via`, the sink, and which items it takes (`checks`, `states`). It
//!   sends one digest of everything after its cursor at most each `every`
//!   seconds, and with `idle_every` one even when nothing happened, so a
//!   silent sink means a broken sink. The cursor (`w/sub/NAME`) moves only
//!   once the sink took the digest: delivery is at least once, and the item
//!   numbers in a digest let a reader drop what it saw and see a gap:
//!   `from` and `to` are the feed numbers the digest covers, items it does
//!   not take included, so each digest starts where the last one ended.
//! - **A digest** says what changed and what is open now, as lines from the
//!   channel's own templates and one JSON document a program or Claude can
//!   read (`"ikam": "watch-digest/1"`). Its title and body are templates
//!   (`title.digest`, `text.digest`). A channel a subscription names is that
//!   subscription's: checks whose `notify` is the default (all) leave it out.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use ikam_kernel::spec::{Key, Ty, Value};
use ikam_kernel::{Error, Store};

use crate::json::quote;
use crate::watch::{Alert, Notice, NotifySpec, Record, WatchSpec};

macro_rules! key {
    ($n:expr, $t:expr, $d:expr, $doc:expr) => {
        Key {
            name: $n,
            ty: $t,
            default: $d,
            doc: $doc,
            since: "E961",
        }
    };
}

pub const SUBSCRIBE: &[Key] = &[
    key!("via", Ty::Str, "\"\"", "the notify channel digests go to"),
    key!(
        "checks",
        Ty::List(&Ty::Str),
        "[]",
        "the checks it takes (default: all)"
    ),
    key!(
        "states",
        Ty::List(&Ty::Str),
        "[firing, recovered]",
        "the notice states it takes: firing, repeat, recovered"
    ),
    key!(
        "every",
        Ty::Int,
        "0",
        "seconds between digests at most (0: each tick with news)"
    ),
    key!(
        "idle_every",
        Ty::Int,
        "0",
        "seconds after which a digest goes even with no news (0: never)"
    ),
    key!("max", Ty::Int, "200", "items in one digest at most"),
    key!(
        "title.digest",
        Ty::Str,
        "\"{watch}: {count} new, {open} open\"",
        "a digest's title"
    ),
    key!(
        "text.digest",
        Ty::Str,
        "\"{lines}\\n\\nOpen now: {open_checks}\\n\\n--- ikam watch digest ---\\n{json}\\n--- end ---\"",
        "a digest's body"
    ),
];

const TITLE_VARS: &[&str] = &["watch", "count", "open", "from", "to"];
const TEXT_VARS: &[&str] = &[
    "watch",
    "count",
    "open",
    "from",
    "to",
    "lines",
    "open_checks",
    "json",
];

#[derive(Clone, Debug, PartialEq)]
pub struct SubSpec {
    pub name: String,
    pub via: String,
    pub checks: Vec<String>,
    pub states: Vec<String>,
    pub every: u64,
    pub idle_every: u64,
    pub max: usize,
    pub title: String,
    pub text: String,
}

/// Read `watch.subscribe.NAME.*` from a locked spec's values.
pub fn sub(
    v: &BTreeMap<String, Value>,
    n: &str,
    at: &dyn Fn(&str) -> String,
) -> Result<SubSpec, String> {
    let s = |k: &str| match v.get(&at(k)) {
        Some(Value::Str(s) | Value::Word(s)) => s.clone(),
        _ => String::new(),
    };
    let num = |k: &str| match v.get(&at(k)) {
        Some(Value::Num(x)) if *x > 0.0 => *x as u64,
        _ => 0,
    };
    let list = |k: &str| match v.get(&at(k)) {
        Some(Value::List(l)) => l
            .iter()
            .map(|x| match x {
                Value::Str(s) | Value::Word(s) => s.clone(),
                o => o.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    };
    let via = s("via");
    if via.is_empty() {
        return Err(format!("{} is not set", at("via")));
    }
    let states: Vec<String> = list("states");
    if let Some(bad) = states
        .iter()
        .find(|x| !["firing", "repeat", "recovered"].contains(&x.as_str()))
    {
        return Err(format!(
            "{}: {bad} is not firing, repeat or recovered",
            at("states")
        ));
    }
    let out = SubSpec {
        name: n.into(),
        via,
        checks: list("checks"),
        states,
        every: num("every"),
        idle_every: num("idle_every"),
        max: (num("max") as usize).max(1),
        title: s("title.digest"),
        text: s("text.digest"),
    };
    for (k, t, vars) in [
        ("title.digest", &out.title, TITLE_VARS),
        ("text.digest", &out.text, TEXT_VARS),
    ] {
        let probe: Vec<(&str, String)> = vars.iter().map(|x| (*x, "x".into())).collect();
        crate::watch::fill(t, &probe).map_err(|m| format!("{}: {m}", at(k)))?;
    }
    Ok(out)
}

/// One feed item: a notice and its number.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub seq: u64,
    pub notice: Notice,
    written: bool,
}

impl Item {
    pub fn json(&self, detail: bool) -> String {
        let n = &self.notice;
        format!(
            "{{\"seq\":{},\"at\":{},\"check\":{},\"state\":{},\"since\":{},\"detail\":{}}}",
            self.seq,
            n.at,
            quote(&n.check),
            quote(n.state),
            n.since,
            quote(if detail { &n.detail } else { "" })
        )
    }
}

/// A sink for one digest: the channel, its title, body and JSON.
pub type Send = dyn Fn(&NotifySpec, &str, &str, &str) -> Result<(), String>;

/// An item for tests elsewhere.
#[cfg(test)]
pub fn test_item(seq: u64) -> Item {
    Item {
        seq,
        notice: Notice {
            check: "c".into(),
            state: "firing",
            detail: "d".into(),
            since: seq,
            at: seq,
            channels: Vec::new(),
        },
        written: true,
    }
}

/// The feed and the subscriptions' cursors, in memory first.
#[derive(Default)]
pub struct Subs {
    pub feed: Vec<Item>,
    pub cursor: HashMap<String, u64>,
    /// The first feed number no sent digest has covered yet: items a
    /// subscription does not take move its cursor, and the next digest it
    /// sends still names them as covered, so a reader sees no false gap.
    from: HashMap<String, u64>,
    last_sent: HashMap<String, u64>,
    /// When the watcher started hearing each subscription, for `idle_every`
    /// before its first digest.
    quiet_from: HashMap<String, u64>,
    next_seq: u64,
    cursor_dirty: bool,
}

fn state_word(s: &str) -> &'static str {
    match s {
        "firing" => "firing",
        "recovered" => "recovered",
        _ => "repeat",
    }
}

/// An item as the record keeps it, read back.
fn parse_item(seq: u64, text: &str) -> Option<Item> {
    let j = crate::json::parse(text).ok()?;
    let num = |k: &str| match j.get(k) {
        Some(crate::json::Json::Num(x)) if *x >= 0.0 => Some(*x as u64),
        _ => None,
    };
    let s = |k: &str| j.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Some(Item {
        seq,
        notice: Notice {
            check: s("check"),
            state: state_word(&s("state")),
            detail: s("detail"),
            since: num("since")?,
            at: num("at")?,
            channels: Vec::new(),
        },
        written: true,
    })
}

/// Whether the spec keeps a feed: a subscription or a read endpoint.
pub fn on(spec: &WatchSpec) -> bool {
    !spec.subscribe.is_empty() || spec.feed.is_some()
}

/// The newest `n` items on the record.
pub fn recent<S: Store>(rec: &Record<S>, n: usize) -> Result<Vec<Item>, Error> {
    let head: u64 = rec
        .get("w/feed-head")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut out = Vec::new();
    for seq in (head.saturating_sub(n as u64) + 1)..=head {
        if let Some(text) = rec.get(&feed_key(seq))?
            && let Some(item) = parse_item(seq, &text)
        {
            out.push(item);
        }
    }
    Ok(out)
}

fn feed_key(seq: u64) -> String {
    format!("w/feed/{seq:012}")
}

impl Subs {
    /// Read the head, the cursors and the items not every subscription
    /// has had. With no subscription it reads nothing.
    pub fn load<S: Store>(spec: &WatchSpec, rec: &Record<S>) -> Result<Subs, Error> {
        let mut s = Subs::default();
        if !on(spec) {
            return Ok(s);
        }
        let head: u64 = rec
            .get("w/feed-head")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        s.next_seq = head + 1;
        for sub in &spec.subscribe {
            // A new subscription starts at the head: it hears what comes.
            let c = match rec
                .get(&format!("w/sub/{}", sub.name))?
                .and_then(|v| v.parse().ok())
            {
                Some(c) => c,
                None => {
                    s.cursor_dirty = true;
                    head
                }
            };
            s.cursor.insert(sub.name.clone(), c);
            if let Some(f) = rec
                .get(&format!("w/sub-from/{}", sub.name))?
                .and_then(|v| v.parse().ok())
            {
                s.from.insert(sub.name.clone(), f);
            }
        }
        let from = s.cursor.values().min().copied().unwrap_or(head);
        for seq in (from + 1)..=head {
            if let Some(text) = rec.get(&feed_key(seq))?
                && let Some(item) = parse_item(seq, &text)
            {
                s.feed.push(item);
            }
        }
        Ok(s)
    }

    /// Number a notice and keep it in memory; [`Subs::write`] records it.
    pub fn add(&mut self, spec: &WatchSpec, n: &Notice) {
        if !on(spec) {
            return;
        }
        self.next_seq = self.next_seq.max(1);
        self.feed.push(Item {
            seq: self.next_seq,
            notice: Notice {
                channels: Vec::new(),
                ..n.clone()
            },
            written: false,
        });
        self.next_seq += 1;
    }

    /// Write the items and cursors the record lacks (part of the tick's
    /// commit).
    pub fn write<S: Store>(&mut self, rec: &mut Record<S>) -> Result<(), Error> {
        let mut head = None;
        for it in self.feed.iter_mut().filter(|i| !i.written) {
            rec.put(&feed_key(it.seq), &it.json(true))?;
            it.written = true;
            head = Some(it.seq);
        }
        if let Some(h) = head {
            rec.put("w/feed-head", &h.to_string())?;
        }
        if self.cursor_dirty {
            for (name, c) in &self.cursor {
                rec.put(&format!("w/sub/{name}"), &c.to_string())?;
                let f = self.from.get(name).copied().unwrap_or(c + 1);
                rec.put(&format!("w/sub-from/{name}"), &f.to_string())?;
            }
            self.cursor_dirty = false;
        }
        Ok(())
    }

    /// Send each subscription that is due its digest; a sink that fails
    /// keeps its cursor and is tried again next tick. Returns how many
    /// digests went.
    pub fn flush(
        &mut self,
        spec: &WatchSpec,
        alerts: &BTreeMap<String, Alert>,
        now: u64,
        send: &Send,
    ) -> usize {
        let mut sent = 0;
        for sub in &spec.subscribe {
            let Some(ch) = spec.notify.iter().find(|c| c.name == sub.via) else {
                continue;
            };
            let cur = self.cursor.get(&sub.name).copied().unwrap_or(0);
            let after: Vec<&Item> = self.feed.iter().filter(|i| i.seq > cur).collect();
            let take = |i: &&Item| {
                (sub.checks.is_empty() || sub.checks.contains(&i.notice.check))
                    && sub.states.iter().any(|s| s == i.notice.state)
            };
            let mine: Vec<&Item> = after.iter().copied().filter(take).take(sub.max).collect();
            let last = self.last_sent.get(&sub.name).copied();
            let due = last.is_none_or(|t| now.saturating_sub(t) >= sub.every);
            let quiet_from = *self.quiet_from.entry(sub.name.clone()).or_insert(now);
            let idle = sub.idle_every > 0
                && now.saturating_sub(last.unwrap_or(quiet_from)) >= sub.idle_every;
            // Items it does not take move its cursor with nothing sent.
            let upto = match mine.len() == sub.max {
                true => mine.last().map_or(cur, |i| i.seq),
                false => after.last().map_or(cur, |i| i.seq),
            };
            let from = *self.from.entry(sub.name.clone()).or_insert(cur + 1);
            if mine.is_empty() && !idle {
                if upto != cur {
                    self.cursor.insert(sub.name.clone(), upto);
                    self.cursor_dirty = true;
                }
                continue;
            }
            if !due && !idle {
                continue;
            }
            let (title, text, json) = digest(spec, sub, ch, &mine, (from, upto), alerts, now);
            match send(ch, &title, &text, &json) {
                Ok(()) => {
                    self.from.insert(sub.name.clone(), upto + 1);
                    self.cursor.insert(sub.name.clone(), upto);
                    self.cursor_dirty = true;
                    self.last_sent.insert(sub.name.clone(), now);
                    sent += 1;
                }
                Err(e) => say!(
                    "{} subscribe {} via {}: {e}",
                    crate::live::stamp(),
                    sub.name,
                    sub.via
                ),
            }
        }
        // Items every subscription has had are dropped from memory (they
        // stay on the record).
        let low = self.cursor.values().min().copied().unwrap_or(u64::MAX);
        self.feed.retain(|i| i.seq > low || !i.written);
        sent
    }
}

/// The title, body and JSON document of one digest.
fn digest(
    spec: &WatchSpec,
    sub: &SubSpec,
    ch: &NotifySpec,
    items: &[&Item],
    (from, to): (u64, u64),
    alerts: &BTreeMap<String, Alert>,
    now: u64,
) -> (String, String, String) {
    let open: Vec<(&String, &Alert)> = alerts.iter().filter(|(_, a)| a.place == "firing").collect();
    let open_json: Vec<String> = open
        .iter()
        .map(|(k, a)| {
            format!(
                "{{\"check\":{},\"since\":{},\"detail\":{}}}",
                quote(k),
                a.since,
                quote(if ch.detail { &a.detail } else { "" })
            )
        })
        .collect();
    let json = format!(
        "{{\"ikam\":\"watch-digest/1\",\"watch\":{},\"subscription\":{},\"sent_at\":{now},\"from\":{from},\"to\":{to},\"notices\":[{}],\"open\":[{}]}}",
        quote(&spec.name),
        quote(&sub.name),
        items
            .iter()
            .map(|i| i.json(ch.detail))
            .collect::<Vec<_>>()
            .join(","),
        open_json.join(",")
    );
    let lines: Vec<String> = items
        .iter()
        .map(|i| crate::watch::notice_line(spec, &i.notice, ch))
        .collect();
    let lines = if lines.is_empty() {
        "Nothing new.".to_string()
    } else {
        lines.join("\n")
    };
    let names: Vec<&str> = open.iter().map(|(k, _)| k.as_str()).collect();
    let mut vars = vec![
        ("watch", spec.name.clone()),
        ("count", items.len().to_string()),
        ("open", open.len().to_string()),
        ("from", from.to_string()),
        ("to", to.to_string()),
    ];
    let title = crate::watch::fill(&sub.title, &vars).unwrap_or_else(|e| e);
    vars.push(("lines", lines));
    vars.push((
        "open_checks",
        if names.is_empty() {
            "none".into()
        } else {
            names.join(", ")
        },
    ));
    vars.push(("json", json.clone()));
    let text = crate::watch::fill(&sub.text, &vars).unwrap_or_else(|e| e);
    (title, text, json)
}

/// A digest to one sink: a command gets the title, the body and the JSON
/// in `IKAM_WATCH_TITLE`, `IKAM_WATCH_MESSAGE` and `IKAM_WATCH_DIGEST`,
/// and the body on stdin; a file gets the JSON as one line; http gets the
/// body with a `Title` header.
pub fn send(ch: &NotifySpec, title: &str, text: &str, json: &str) -> Result<(), String> {
    use crate::watch::Channel;
    use std::io::Write;
    let t = std::time::Duration::from_secs(30);
    match &ch.channel {
        Channel::File(p) => append(p, &format!("{json}\n")),
        Channel::Command(run) => {
            let env = [
                ("IKAM_WATCH_TITLE", title.to_string()),
                ("IKAM_WATCH_MESSAGE", text.to_string()),
                ("IKAM_WATCH_DIGEST", json.to_string()),
                ("IKAM_WATCH_STATE", "digest".to_string()),
            ];
            let r = crate::watch::run_program(run, t, Some((&env, text)))?;
            match r.code {
                Some(0) => Ok(()),
                _ => {
                    let _ = std::io::stderr().write_all(&r.output);
                    Err(format!("{:?} exit", r.code))
                }
            }
        }
        Channel::Http(url, auth) => {
            let a = crate::watch::auth_header(auth.as_deref())?;
            match crate::watch::http_request(
                "POST",
                url,
                a.as_deref(),
                &[("Title", title)],
                text.as_bytes(),
                t,
            )? {
                (s, _) if (200..300).contains(&s) => Ok(()),
                (s, _) => Err(format!("http {s}")),
            }
        }
    }
}

fn append(p: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("{}: {e}", p.display()))
}

#[cfg(test)]
mod tests {
    use crate::watch::{Watcher, open_store, parse};
    use std::path::Path;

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

    /// A spec with one check that fails while `bad` exists, a phone channel
    /// and, with `sub`, a mail channel whose sink fails while `down` exists
    /// and a subscription on it.
    fn spec(dir: &Path, sub: &str) -> crate::watch::WatchSpec {
        let d = dir.display();
        let text = format!(
            "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: node\nspec:\n  watch:\n    every: 1\n    check:\n      collect:\n        kind: command\n        run: [/bin/sh, \"-c\", 'test ! -e {d}/bad']\n        fail_after: 1\n    notify:\n      phone:\n        kind: command\n        run: [/bin/sh, \"-c\", 'test ! -e {d}/down && cat >> {d}/phone && echo >> {d}/phone']\n      mail:\n        kind: command\n        run: [/bin/sh, \"-c\", 'test ! -e {d}/down && printf \"%s\\n\" \"$IKAM_WATCH_DIGEST\" >> {d}/mail']\n{sub}"
        );
        parse("w.yaml", &text).unwrap()
    }

    const SUB: &str = "    subscribe:\n      claude:\n        via: mail\n";

    fn digests(dir: &Path) -> Vec<crate::json::Json> {
        std::fs::read_to_string(dir.join("mail"))
            .unwrap_or_default()
            .lines()
            .map(|l| crate::json::parse(l).unwrap())
            .collect()
    }

    fn seqs(d: &crate::json::Json) -> Vec<(i64, String)> {
        d.get("notices")
            .unwrap()
            .as_arr()
            .iter()
            .map(|n| {
                let seq = n.get("seq").unwrap().encode().parse().unwrap();
                (seq, n.get("state").unwrap().as_str().unwrap().to_string())
            })
            .collect()
    }

    fn tick<S: ikam_kernel::Store>(w: &mut Watcher<S>, now: u64) {
        for n in w.tick_checks(now, true) {
            w.queue(n);
        }
        w.save(now);
        w.flush();
        w.flush_subs(now);
        w.save(now);
    }

    #[test]
    fn a_spec_checks_its_subscriptions() {
        let dir = tempfile::tempdir().unwrap();
        let s = spec(dir.path(), SUB);
        let sub = &s.subscribe[0];
        assert_eq!((sub.via.as_str(), sub.every), ("mail", 0));
        assert_eq!(sub.states, vec!["firing", "recovered"]);
        assert!(
            sub.text.contains("\n\nOpen now: {open_checks}\n"),
            "{}",
            sub.text
        );
        for (bad, why) in [
            ("        via: sms\n", "no notify channel sms"),
            (
                "        via: mail\n        states: [loud]\n",
                "loud is not firing",
            ),
            (
                "        via: mail\n        title.digest: \"{nope}\"\n",
                "{nope} is not a value here",
            ),
        ] {
            let d = dir.path().display();
            let text = format!(
                "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: n\nspec:\n  watch:\n    notify:\n      mail:\n        kind: file\n        path: {d}/m\n    subscribe:\n      c:\n{bad}"
            );
            let e = parse("w.yaml", &text).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    /// E961: a sink that is down while the check fires, and a watcher that
    /// restarts before the sink comes back. The phone channel (a notice
    /// queued in memory) loses the firing; the subscription sends it from
    /// the record once the sink works, then the recovery, with item
    /// numbers in order and nothing twice.
    #[test]
    fn a_subscription_misses_nothing_across_a_sink_outage_and_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let store = p.join("store");
        let at = store.to_str().unwrap();
        let s = spec(p, SUB);
        {
            let mut w = Watcher::open(s.clone(), reopen(at)).unwrap();
            tick(&mut w, 100);
            std::fs::write(p.join("bad"), "").unwrap();
            std::fs::write(p.join("down"), "").unwrap();
            tick(&mut w, 101); // fires; both sinks fail
            tick(&mut w, 102);
            assert!(digests(p).is_empty());
            assert_eq!(w.subs.feed.len(), 1);
        } // the watcher stops
        std::fs::remove_file(p.join("down")).unwrap();
        let mut w = Watcher::open(s.clone(), reopen(at)).unwrap();
        assert_eq!(w.alerts["collect"].place, "firing");
        tick(&mut w, 103);
        std::fs::remove_file(p.join("bad")).unwrap();
        tick(&mut w, 104); // recovers
        tick(&mut w, 105);
        drop(w);
        let w = Watcher::open(s, reopen(at)).unwrap();
        assert!(w.subs.feed.is_empty(), "every item was had");
        let d = digests(p);
        let all: Vec<(i64, String)> = d.iter().flat_map(seqs).collect();
        assert_eq!(
            all,
            vec![(1, "firing".to_string()), (2, "recovered".to_string())]
        );
        // The open list in the first digest says what was broken then.
        assert_eq!(d[0].get("open").unwrap().as_arr().len(), 1);
        assert_eq!(d[1].get("open").unwrap().as_arr().len(), 0);
        // The phone, a channel without a feed, got the recovery only.
        let phone = std::fs::read_to_string(p.join("phone")).unwrap();
        assert!(phone.contains("collect recovered"), "{phone}");
        assert!(
            !phone.lines().any(|l| l.starts_with("collect failing")),
            "{phone}"
        );
    }

    #[test]
    fn every_batches_a_flapping_check_into_one_digest_and_idle_every_still_writes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let sub = "    subscribe:\n      claude:\n        via: mail\n        every: 3600\n        idle_every: 7200\n";
        let s = spec(p, sub);
        let mut w =
            Watcher::open(s, ikam_kernel::Repo::new(ikam_kernel::MemStore::default())).unwrap();
        tick(&mut w, 1000);
        // Ten flaps in the hour: the first notice goes at once, the other 19
        // wait for the hour.
        for i in 0..10 {
            std::fs::write(p.join("bad"), "").unwrap();
            tick(&mut w, 1010 + i * 60);
            std::fs::remove_file(p.join("bad")).unwrap();
            tick(&mut w, 1040 + i * 60);
        }
        assert_eq!(digests(p).len(), 1);
        tick(&mut w, 1000 + 3600 + 10);
        let d = digests(p);
        assert_eq!(d.len(), 2);
        assert_eq!(seqs(&d[1]).len(), 19);
        // The phone got each notice (20 pushes); the mail channel got none
        // of its own, only digests.
        let phone = std::fs::read_to_string(p.join("phone")).unwrap();
        assert_eq!(phone.matches("collect failing since").count(), 10);
        // Nothing for two hours: a digest that says so.
        tick(&mut w, 1000 + 3600 + 10 + 7200);
        let d = digests(p);
        assert_eq!(d.len(), 3);
        assert!(seqs(&d[2]).is_empty());
    }

    /// A notice the subscription does not take moves its cursor, and the
    /// next digest still covers it, so the reader sees no gap (and none
    /// after a restart).
    #[test]
    fn filtered_notices_leave_no_false_gap() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let at = p.join("store");
        let at = at.to_str().unwrap();
        let sub = "    subscribe:\n      claude:\n        via: mail\n        states: [firing]\n";
        let s = spec(p, sub);
        {
            let mut w = Watcher::open(s.clone(), reopen(at)).unwrap();
            tick(&mut w, 100);
            std::fs::write(p.join("bad"), "").unwrap();
            tick(&mut w, 101); // item 1, firing: sent
            std::fs::remove_file(p.join("bad")).unwrap();
            tick(&mut w, 102); // item 2, recovered: not taken
        }
        let mut w = Watcher::open(s, reopen(at)).unwrap();
        std::fs::write(p.join("bad"), "").unwrap();
        tick(&mut w, 103); // item 3, firing: sent, covering 2 and 3
        let d = digests(p);
        let range = |d: &crate::json::Json| {
            (
                d.get("from").unwrap().encode(),
                d.get("to").unwrap().encode(),
            )
        };
        assert_eq!(range(&d[0]), ("1".into(), "1".into()));
        assert_eq!(range(&d[1]), ("2".into(), "3".into()));
        assert_eq!(seqs(&d[1]), vec![(3, "firing".to_string())]);
    }

    #[test]
    fn without_a_subscription_nothing_new_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let mut w = Watcher::open(
            spec(p, ""),
            ikam_kernel::Repo::new(ikam_kernel::MemStore::default()),
        )
        .unwrap();
        std::fs::write(p.join("bad"), "").unwrap();
        tick(&mut w, 10);
        assert!(w.rec.get("w/feed-head").unwrap().is_none());
        assert!(w.subs.feed.is_empty());
        // Both channels are plain channels again: the mail got the notice.
        assert!(p.join("mail").exists());
    }
}
