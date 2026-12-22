//! E991: what access scopes as data cost (`ikam_kernel::access`).
//!
//! `cargo run --release --example e991_access`
//!
//! Synthetic policies (no real data): 2,000 users, 100 groups of 40
//! (every fifth group also a member of another), grants on path prefixes
//! and globs, one in twenty a deny. For each policy size it prints one JSON
//! line: parse time, time per check (fastest of 5 passes over 200,000
//! random requests), who-can time, sentence length, and the policy as a
//! graph in a store: stored bytes, bytes a one-grant change adds, and the
//! time to read it back.

use std::time::Instant;

use ikam_kernel::access::{Policy, Resource};
use ikam_kernel::{MemStore, Repo, Store};

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

const USERS: u64 = 2_000;
const GROUPS: u64 = 100;
const DIRS: u64 = 200;
const NOW: u64 = 1_798_000_000;

fn policy(grants: u64, r: &mut Rng) -> String {
    let mut s = String::from(
        "apiVersion: ikam/v1\nkind: Access\nspec:\n  roles:\n    reviewer: [propose]\n  groups:\n",
    );
    for g in 0..GROUPS {
        let mut m: Vec<String> = (0..40)
            .map(|_| format!("user:u{}", r.next(USERS)))
            .collect();
        if g % 5 == 0 && g > 0 {
            m.push(format!("group:g{}", r.next(g)));
        }
        m.sort();
        m.dedup();
        s += &format!("    g{g}: [{}]\n", m.join(", "));
    }
    s += "  grants:\n";
    for i in 0..grants {
        let who = if r.next(2) == 0 {
            format!("user:u{}", r.next(USERS))
        } else {
            format!("group:g{}", r.next(GROUPS))
        };
        let can = ["viewer", "editor", "reviewer", "read", "write"][r.next(5) as usize];
        let d = r.next(DIRS);
        let on = match r.next(3) {
            0 => format!("path:d{d}/"),
            1 => format!("path:d{d}/s{}/**", r.next(10)),
            _ => format!("\"path:d{d}/*.md\""),
        };
        let effect = if r.next(20) == 0 { "deny" } else { "allow" };
        let until = if r.next(4) == 0 {
            ", until: 2027-06-30"
        } else {
            ""
        };
        s += &format!("    - {{name: g{i}, {effect}: [{who}], can: [{can}], on: {on}{until}}}\n");
    }
    s
}

fn bytes(s: &MemStore) -> usize {
    s.ids()
        .unwrap()
        .iter()
        .map(|i| s.stored_len(i).unwrap())
        .sum()
}

fn main() {
    for grants in [10u64, 100, 1_000, 10_000] {
        let mut r = Rng(grants);
        let text = policy(grants, &mut r);
        let t = Instant::now();
        let p = Policy::parse(&text).expect("policy");
        let parse_ms = t.elapsed().as_secs_f64() * 1e3;

        let reqs: Vec<(String, &str, Resource)> = (0..200_000)
            .map(|_| {
                let f = format!("d{}/s{}/f{}.md", r.next(DIRS), r.next(10), r.next(50));
                let verb = ["read", "propose", "write"][r.next(3) as usize];
                (format!("user:u{}", r.next(USERS)), verb, Resource::File(f))
            })
            .collect();
        let (mut best, mut allowed, mut denied) = (f64::MAX, 0, 0);
        for _ in 0..5 {
            let t = Instant::now();
            let (mut a, mut d) = (0, 0);
            for (who, verb, res) in &reqs {
                let x = p.check(who, verb, res, NOW);
                a += x.allowed as usize;
                d += (!x.allowed && x.by.is_some()) as usize;
            }
            best = best.min(t.elapsed().as_secs_f64());
            (allowed, denied) = (a, d);
        }
        let ns_check = best * 1e9 / reqs.len() as f64;

        let t = Instant::now();
        let mut listed = 0;
        for (_, _, res) in reqs.iter().take(100) {
            listed += p.who_can("read", res, NOW).len();
        }
        let who_can_us = t.elapsed().as_secs_f64() * 1e6 / 100.0;

        let t = Instant::now();
        let chars: usize = p.grants.iter().map(|g| p.explain(g).len()).sum();
        let explain_us = t.elapsed().as_secs_f64() * 1e6 / grants as f64;

        let mut repo = Repo::new(MemStore::default());
        let nodes = p.to_nodes();
        let root = repo.put_graph(nodes.clone()).unwrap();
        let stored = bytes(repo.store());
        let one_more =
            format!("{text}    - {{name: extra, allow: [user:u1], can: [viewer], on: path:d1/}}\n");
        let q = Policy::parse(&one_more).unwrap();
        repo.put_graph(q.to_nodes()).unwrap();
        let added = bytes(repo.store()) - stored;
        let t = Instant::now();
        let back = Policy::from_nodes(&repo.graph_nodes(&root).unwrap()).unwrap();
        let load_ms = t.elapsed().as_secs_f64() * 1e3;
        assert_eq!(back.grants.len(), p.grants.len());
        let same = reqs.iter().take(20_000).all(|(w, v, res)| {
            back.check(w, v, res, NOW).allowed == p.check(w, v, res, NOW).allowed
        });
        assert!(same, "the graph form decides as the document does");

        println!(
            "{{\"grants\": {grants}, \"yaml_bytes\": {}, \"parse_ms\": {parse_ms:.2}, \
             \"ns_per_check\": {ns_check:.0}, \"allowed\": {allowed}, \"denied_by_deny\": {denied}, \
             \"requests\": {}, \"who_can_us\": {who_can_us:.1}, \"who_can_mean\": {:.1}, \
             \"sentence_chars\": {:.0}, \"explain_us\": {explain_us:.1}, \"nodes\": {}, \
             \"graph_bytes\": {stored}, \"one_grant_adds\": {added}, \"load_ms\": {load_ms:.2}}}",
            text.len(),
            reqs.len(),
            listed as f64 / 100.0,
            chars as f64 / grants as f64,
            nodes.len(),
        );
    }
}
