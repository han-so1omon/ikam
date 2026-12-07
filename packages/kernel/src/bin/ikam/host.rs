//! `ikam host --config FILE [PORT]`: one process serving several separate
//! projects (E313, E314). Each project is its own store, opened as `ikam
//! live` opens one, with its own users, limits and share key; nothing is
//! shared between stores. A project is chosen by the request's Host name
//! (the names in the config, and `NAME.localhost`). On a host name given
//! with `explorer HOSTNAME` (E440, `explorer.rs`), `/` lists the projects
//! the caller opens with their links, and `/p/NAME/...` serves project NAME
//! as its own host name would; its pages resolve their links from there
//! (WebDAV mounts still take the project's own host name).
//!
//! A request names one project and is checked against that project's users
//! only, so a password for one project opens no other. Unknown host names
//! and wrong passwords get the same answers whatever exists.
//!
//! Roles: `read` (GET, HEAD, PROPFIND), `write` (also edits and commits),
//! `owner` (also repack, gc, fsck and the project's shares). Crossing
//! between projects happens only through a share (`ikam_kernel::share`):
//!
//! - `POST /shares/issue?name=&to=&scope=&right=&expires=` (source owner):
//!   pin the current commit; `scope` is `path:PREFIX`, `section:PATH@A-B,..`,
//!   `fragments:ID,..`, `records:START..END` (END may be empty),
//!   `records-content:START..END` (E437: records, and the content each of
//!   them names, which a merge copies as `content/<id>`) or
//!   `graph:PATH:PREFIX`; `right` is `read`, `propose` or `merge`; `expires`
//!   is seconds from now.
//! - `GET /shares`, `POST /shares/revoke?name=`, `POST /shares/accept?name=`
//!   (source owner; accept merges a proposal branch into the project).
//! - E582: `GET /shares/proposals` (source owner) lists each proposal
//!   branch: the share's name, who it was issued to (if it is still
//!   logged), the branch's head, whether it waits (is not yet in the
//!   project's ref) and the paths it changes (`+`, `-`, `~`) against the
//!   project's ref. `POST /shares/reject?name=` deletes a proposal branch.
//!   `/shares/issue` refuses (409) a name whose proposal waits unless the
//!   share is issued again to the same project, so a re-issued name never
//!   hands one project's unreviewed proposal to another's accept. `GET
//!   /from/` on a receiving project (read role) lists the shares other
//!   projects have issued to it that it may use now: source, name, right,
//!   scope and expiry.
//! - `/from/SOURCE/SHARE/ACTION` on the receiving project: `files`,
//!   `read?path=[&range=A-B]`, `search?q=`, `records?start=&end=` (pairs
//!   `[key, value]`; a value that is not UTF-8 is `{"base64":"..."}`, E434),
//!   `fragment?id=`, `content?id=` (a records-content share), `nodes?prefix=`
//!   (read role), `propose?path=` with the
//!   new bytes as body (write role, propose right), and
//!   `merge[?into=REF][&at=FOLDER]` (receiver owner, merge right; E598:
//!   `at` puts what the share brings under FOLDER, so a project's own
//!   files at the same paths do not conflict). Every refusal of a share
//!   answers 404, as if the share did not exist.
//! - E560 (off): `view-specs NAME` draws NAME's files of kind View at
//!   `view?path=` (as `ikam live --view-specs` does).
//! - E900 (off): `project-page NAME [PATH]` has the explorer show NAME as
//!   its Project spec at PATH (default `project.yaml`) says: its runs as
//!   a gallery with a page each at `/projects/NAME/runs/RUN`, and its
//!   source (`explorer.rs`, `projectspec.rs`).
//! - E914 (off): `runner NAME RUNNER DIR [timeout=SECS] [scratch=DIR]
//!   ARGV...` gives NAME a runner: when NAME's Project spec says
//!   `runs.rerun: RUNNER`, a run whose spec is edited is made again by
//!   running ARGV in DIR, and the new run is committed over the old one
//!   (`rerun.rs`). Only this config says what runs; the tree only picks.
//! - E569 (off): `render-tools NAME` serves the render tools on NAME's
//!   `/api/tool/` (as `ikam live --render-tools`): writers draw and edit
//!   Render chains in the project; readers list a chain's nodes.
//! - E911 (off): `spec-patches NAME` takes edits to NAME's specs as JSON
//!   Patches at `POST /api/patch` and the `spec_patch` tool (writers):
//!   checked against the keys of each spec's kind, refused with named
//!   issues, drawn, then written as the file's next version; the
//!   explorer's and studio's spec saves go through it.
//! - E615 (off): `studio NAME` serves the studio at NAME's `/studio`
//!   (as `ikam live --studio`): one editor for its pages, fragments and
//!   graphs. Its edits go through WebDAV, the render tools and
//!   `POST /api/studio/graph`, so roles apply as they do there; readers
//!   see it without controls that change anything.
//! - E584: a Render spec drawn by `render` in a host may name `share:`
//!   sources (`file:share:SOURCE/SHARE/PATH`): before the call takes the
//!   project's lock, the host reads each through the project's shares,
//!   one project at a time, and only through a share that gives the merge
//!   right, since the source's bytes are stored in the project as a merge
//!   stores them. A ref that cannot be read is refused by the render and
//!   nothing changes. Outside a host, share refs are refused.
//! - E583: `render-hand-edits NAME keep|absorb` keeps the project's hand
//!   edits to drawn artifacts (a writer's edit, an accepted proposal) when
//!   another writer's chain edit draws them again: `keep` refuses that
//!   edit, `absorb` takes a decomposed page's changes into its fragments
//!   first. The default, `replace`, replaces them (E569).
//! - E416 (off): `share-rank NAME` lets NAME's folder (`path:`) shares
//!   answer `GET /from/NAME/SHARE/rank?q=[&k=][&vector=X,Y,..][&fuse=rrf|
//!   convex][&alpha=]`: the scope's files ranked as `ikam mcp`'s `rank`
//!   tool ranks a tree (E388), with BM25 statistics from the scope's files
//!   alone, so the answer is the one a store holding only the scope would
//!   give and nothing outside the scope moves a score. `file-vectors NAME
//!   PREFIX` loads vectors for NAME's files (`--file-vectors`), which the
//!   ranking fuses when the query gives a vector.
//! - E417 (off): `lines=1` on `merge` or `/shares/accept` merges a file
//!   both sides changed line by line (`MergeOptions::lines`): edits to
//!   different lines are both kept, edits to the same lines answer 409.
//! - E590 (off): `attribute NAME` has each of NAME's commits name who made
//!   its edits, a `Changed-by:` line for each user (by name) or token (`token
//!   ID`) whose requests made them (`live.rs`); a merge through a share
//!   names who asked for it. A caller's own commit message may not hold such
//!   a line.
//!
//! Drafts (E580): a project's drafts are the whole project's, not one
//! caller's, since its users share one working tree. So only the owner opens,
//! promotes or discards one (`/api/tool/draft_open`, `draft_promote`,
//! `draft_discard`), and while a draft is open every user reads and writes
//! it. Shares never see a draft: `/shares/issue` pins the head of the
//! project's own ref (the one its config names), `/shares/accept` merges into
//! that ref, and a merge from a share goes there unless `into=` says
//! otherwise.
//!
//! A panic while serving one project is caught and answered 500; the other
//! projects keep serving. `--public` is refused: every request needs a user
//! or a token.
//!
//! Tokens and rates (E363, `tokens.rs`): `token NAME ROLE ID:HASH
//! [rate=N/s] [expires=SECS]` lets a program in with `Authorization: Bearer`
//! (`ikam token` makes one); `rate NAME N/s` limits all of a project's
//! callers together. Over a rate, a request gets 429 and `Retry-After`.
//! E599: `scope=SCOPE` on a read token (a share's scope: `path:pub`,
//! `section:PATH@A-B`, `fragments:..`, `records:..`, `graph:..`) holds it
//! to that part of the project: it reads it, as last saved, at
//! `GET /scope/ACTION` with a share's read actions (`files`, `read`,
//! `search`, `records`, `content`, `fragment`, `nodes`), and every other
//! request answers 403. A token without `scope=` is as before.
//!
//! Limits through shares (E581): a proposal through a share is written into
//! the source project, so the source's `max-body` and `max-store` hold for it
//! (413 and 507), as they do for the source's own users. `share-rate NAME
//! N/s` (off) gives each project that reads NAME's shares a bucket of its
//! own: over it, every `/from/NAME/...` request from that project gets 429.
//! Without the line, share requests take only the receiver's own rates.
//!
//! Heavy jobs (E362): `heavy-jobs N` lets at most N maintenance jobs
//! (`/api/repack`, `/api/gc`, `/api/fsck`) run at once across all projects;
//! the others wait their turn in order, for up to `heavy-wait SECS` (60 by
//! default), then get 503 with `Retry-After`. Without the line, as before,
//! every owner's job runs at once.
//!
//! Busy projects' commits (E418): one thread makes every project's timed
//! commit, in turn, and waits for each project's lock, so while one
//! project's repack holds its lock, no other project's edits are committed.
//! `skip-busy-commits` (off) passes over a project whose lock is held and
//! comes back to it on the next round (a quarter second later); when the
//! host stops, it still waits for every project.
//!
//! Edit journal (E591, off): `edit-journal NAME` syncs each of NAME's
//! answered edits to `<store>/live-journal` before the answer, as `ikam live
//! --edit-journal` does (E398), and the next start commits what a killed
//! host left there. Without it, edits answered in the moments before their
//! timed commit (and an agent's writes waiting for its `commit`) are lost
//! when the host is killed or the machine loses power; a host stopped by
//! SIGTERM or SIGHUP commits them first either way.
//!
//! Failed sign-ins (E592, off): `auth-fails N/m` lets each user name and
//! each token make N failed sign-ins a minute (a burst of N, then one every
//! minute/N); past that, every request naming it, the right password
//! included, is answered 429 with `Retry-After` until one is allowed again,
//! so a password cannot be guessed faster than that. It counts any name
//! sent, known or not, so the answers still do not tell which names exist,
//! and it holds the explorer as well as each project. At most 4,096 names
//! are counted at once; when more fail, the one with the fewest failures is
//! forgotten first. Without the line, as before, a wrong password costs
//! only a 401.
//!
//! Write paths (E593, off): a `write` user or token line may end with
//! `paths=notes/agent,out`; that caller then writes only those paths and
//! below (by WebDAV, the page or the tools; anything else is 403 or a tool
//! error, and a change with any part outside is refused whole), may not
//! open, promote or discard a draft (which moves the whole project) and may
//! not propose to another project through a share. It still reads the
//! whole project. Without `paths=`, a writer writes anywhere, as before.
//!
//! Framing (E610, off): `frame-ancestors SOURCE...` says which sites may
//! show the host's pages in a frame, for every project and the explorer:
//! each answer gets `Content-Security-Policy: frame-ancestors SOURCE...`,
//! `X-Frame-Options` (`DENY` for `'none'`, `SAMEORIGIN` for `'self'`) for
//! browsers that read only that, and `X-Content-Type-Options: nosniff`.
//! Without the line any site may frame the pages, as before. A source is
//! `'none'` (alone), `'self'`, a scheme such as `https:`, or a host such as
//! `https://example-host` or `https://*.example-host`.
//!
//! Memory (E418): each project caches every tree version it reads, so a
//! host's memory grows with the number of edits, not with the files kept.
//! `tree-cache ENTRIES` (off) empties a project's tree cache when it would
//! hold more than ENTRIES entries.
//!
//! Users and tokens read again (E601): `reload-auth SECS` (off) reads the
//! config file every SECS seconds and, when it changed, swaps each
//! project's `user` and `token` lines for the new ones, so a leaked
//! password or token stops working without a restart and no other project
//! notices. Requests under way finish with the lines they started with. A
//! file that does not parse, or that adds, removes or moves a project, is
//! not used: the old lines stay and the host says why. Other lines (hosts,
//! limits, rates) still take a restart. A token whose line is unchanged
//! keeps its rate where it was.
//!
//! `heavy-nice N` (E418, off, Linux): a maintenance job runs on a thread of
//! its own at nice N (1 to 19), and the threads a repack starts inherit it,
//! so the scheduler serves other projects' reads first while it runs. The
//! job takes longer when the machine has other work.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use ikam_kernel::bm25::Bm25Mem;
use ikam_kernel::merge::{MergeOptions, Merged};
use ikam_kernel::share::{Refused, Right, SHARES_REF, Scope, Share, import_share_at};
use ikam_kernel::{Id, Kind};

use crate::auth::{self, Auth, Fails, named};
use crate::http::{self, Request, Response};
use crate::json::Json;
use crate::live::{self, Live};
use crate::tokens::{Bucket, Rate, Token};
use crate::{dav, explorer, projectspec, ui, viewspec};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Read,
    Write,
    Owner,
}

/// E440: a link on a project's explorer page, in a group such as
/// `project` or `demo` (any word; groups show in the order they first come).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub group: String,
    pub url: String,
    pub label: String,
}

/// One project as the config file declares it.
pub struct ProjectConfig {
    pub name: String,
    pub store: PathBuf,
    pub refname: String,
    pub hosts: Vec<String>,
    /// Role, the `ikam passwd` line and E593's `paths=`.
    pub users: Vec<(Role, String, Option<Vec<String>>)>,
    pub max_store: Option<u64>,
    pub max_body: Option<usize>,
    /// E363: role, `ID:HASH` and the words after it.
    pub tokens: Vec<(Role, String, Vec<String>)>,
    /// E363: a rate for all the project's callers together.
    pub rate: Option<Rate>,
    /// E581 (`share-rate NAME N/s`, off): the rate each receiving project
    /// gets for its requests through this project's shares.
    pub share_rate: Option<Rate>,
    /// E440: what the explorer shows for the project.
    pub title: Option<String>,
    pub about: Option<String>,
    pub links: Vec<Link>,
    /// E416: the project's folder shares answer ranked and vector search.
    pub share_rank: bool,
    /// E416: vectors for the project's files (`--file-vectors PREFIX`).
    pub file_vectors: Option<String>,
    /// E560 (`view-specs NAME`, off): the project's View files are drawn.
    pub view_specs: bool,
    /// E569 (`render-tools NAME`, off): the render tools are served.
    pub render_tools: bool,
    /// E911 (`spec-patches NAME`, off): edits to specs are checked JSON
    /// Patches at `POST /api/patch` and the `spec_patch` tool.
    pub spec_patches: bool,
    /// E583 (`render-hand-edits NAME MODE`): what a draw does with hand
    /// edits to its artifacts (default replace).
    pub hand_edits: crate::render::HandEdits,
    /// E615 (`studio NAME`, off): the studio is served at `/studio`.
    pub studio: bool,
    /// E900 (`project-page NAME [PATH]`, off): the explorer shows the
    /// project as the Project spec at PATH in its tree says (default
    /// `project.yaml`).
    pub project_page: Option<String>,
    /// E914 (`runner NAME RUNNER DIR [OPTIONS] ARGV...`, none): the
    /// runners a Project spec's `runs.rerun` may name.
    pub runners: Vec<crate::rerun::Runner>,
    /// E585 (`conns NAME N`, off): connections the project's requests hold
    /// at once.
    pub conns: Option<usize>,
    /// E590 (`attribute NAME`, off): commits name who made their edits.
    pub attribute: bool,
    /// E591 (`edit-journal NAME`, off): answered edits are synced to a
    /// journal, and a start commits what a killed host left there.
    pub edit_journal: bool,
}

pub struct Config {
    pub port: u16,
    pub projects: Vec<ProjectConfig>,
    /// E362: heavy jobs at once across the host, and how long one waits.
    pub heavy: Option<(usize, Duration)>,
    /// E440: host names that answer with the explorer.
    pub explorers: Vec<String>,
    /// E920 (`alerts LABEL PATH`, off): watcher outboxes (`ikam watch`'s
    /// `file` notify channel) the explorer lists at `/alerts` for owners.
    pub alerts: Vec<(String, std::path::PathBuf)>,
    /// E418: the commit round passes over a project whose lock is held.
    pub skip_busy_commits: bool,
    /// E418: tree entries each project may cache.
    pub tree_cache: Option<usize>,
    /// E418: the nice value maintenance jobs run at.
    pub heavy_nice: Option<i32>,
    /// E585 (`max-conns N`, off): connections the host serves at once.
    pub max_conns: Option<usize>,
    /// E585 (`idle SECS`, default 120): how long a connection may wait for
    /// its next request, and for that request's head.
    pub idle: Option<Duration>,
    /// E585 (`open-files N`, off): the open-files limit the host asks the
    /// system for at start (up to the hard limit).
    pub open_files: Option<u64>,
    /// E592 (`auth-fails N/m`, off): failed sign-ins each user name or
    /// token may make.
    pub auth_fails: Option<Rate>,
    /// E601: how often the config file is read again for users and tokens.
    pub reload_auth: Option<Duration>,
    /// E610: the sites that may frame the host's pages.
    pub frame_ancestors: Option<String>,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Config {
    /// Lines: `port N`, `project NAME STORE_DIR [REF]`, `host NAME HOSTNAME`,
    /// `user NAME ROLE USER:SALT:HASH` (from `ikam passwd`), `max-store NAME
    /// BYTES`, `max-body NAME BYTES`, `token NAME ROLE ID:HASH [rate=N/s]
    /// [expires=SECS]` and `rate NAME N/s` (E363); `explorer HOSTNAME`,
    /// `title NAME TEXT`, `about NAME TEXT` and `link NAME GROUP URL LABEL`
    /// (E440); `alerts LABEL PATH` (E920); `max-conns N`, `idle SECS`,
    /// `open-files N` and `conns NAME N` (E585); `paths=A,B` at the end of a write `user` or `token` line
    /// (E593); `#` starts a comment.
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut port = 8750;
        let mut projects: Vec<ProjectConfig> = Vec::new();
        let mut explorers: Vec<String> = Vec::new();
        let mut alerts: Vec<(String, std::path::PathBuf)> = Vec::new();
        let (mut heavy_jobs, mut heavy_wait) = (None, Duration::from_secs(60));
        let mut skip_busy_commits = false;
        let mut tree_cache = None;
        let mut heavy_nice = None;
        let (mut max_conns, mut idle, mut open_files) = (None, None, None);
        let mut auth_fails = None;
        let mut reload_auth = None;
        let mut frame_ancestors = None;
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let bad = |what: &str| format!("config line {}: {what}", n + 1);
            let words: Vec<&str> = line.split_whitespace().collect();
            let project = |projects: &mut Vec<ProjectConfig>, name: &str| {
                let i = projects.iter().position(|p| p.name == name);
                i.ok_or_else(|| bad(&format!("no project {name} declared above")))
            };
            match words.as_slice() {
                ["port", p] => port = p.parse().map_err(|_| bad("port N"))?,
                ["heavy-jobs", n] => match n.parse() {
                    Ok(n) if n > 0 => heavy_jobs = Some(n),
                    _ => return Err(bad("heavy-jobs N, at least 1")),
                },
                ["skip-busy-commits"] => skip_busy_commits = true,
                ["reload-auth", secs] => match secs.parse() {
                    Ok(s) if s > 0 => reload_auth = Some(Duration::from_secs(s)),
                    _ => return Err(bad("reload-auth SECS, at least 1")),
                },
                ["auth-fails", rate] => auth_fails = Some(Rate::parse(rate).map_err(|e| bad(&e))?),
                ["frame-ancestors", sources @ ..] => {
                    frame_ancestors = Some(frame_sources(sources).ok_or_else(|| {
                        bad(
                            "frame-ancestors 'none', or one or more of 'self', a scheme \
                             such as https: or a host such as https://example-host",
                        )
                    })?)
                }
                ["heavy-nice", n] => match n.parse() {
                    Ok(n) if (1..=19).contains(&n) && cfg!(target_os = "linux") => {
                        heavy_nice = Some(n)
                    }
                    _ => return Err(bad("heavy-nice N, 1 to 19 (Linux only)")),
                },
                ["tree-cache", n] => match n.parse() {
                    Ok(n) if n > 0 => tree_cache = Some(n),
                    _ => return Err(bad("tree-cache ENTRIES, at least 1")),
                },
                ["max-conns", n] => match n.parse() {
                    Ok(n) if n > 0 => max_conns = Some(n),
                    _ => return Err(bad("max-conns N, at least 1")),
                },
                ["idle", secs] => match secs.parse() {
                    Ok(s) if s > 0 => idle = Some(Duration::from_secs(s)),
                    _ => return Err(bad("idle SECS, at least 1")),
                },
                ["open-files", n] => match n.parse() {
                    Ok(n) if n >= 64 => open_files = Some(n),
                    _ => return Err(bad("open-files N, at least 64")),
                },
                ["heavy-wait", secs] => match secs.parse() {
                    Ok(s) => heavy_wait = Duration::from_secs(s),
                    _ => return Err(bad("heavy-wait SECS")),
                },
                ["project", name, store, rest @ ..] if rest.len() <= 1 => {
                    if !valid_name(name) {
                        return Err(bad("a project name is a-z, 0-9 and -"));
                    }
                    if projects.iter().any(|p| p.name == *name) {
                        return Err(bad(&format!("project {name} declared twice")));
                    }
                    let refname = rest.first().unwrap_or(&"main").to_string();
                    if reserved_ref(&refname) {
                        return Err(bad(&format!(
                            "ref {refname} is kept for shares, imports and proposals"
                        )));
                    }
                    projects.push(ProjectConfig {
                        name: name.to_string(),
                        store: PathBuf::from(store),
                        refname,
                        hosts: Vec::new(),
                        users: Vec::new(),
                        max_store: None,
                        max_body: None,
                        tokens: Vec::new(),
                        rate: None,
                        share_rate: None,
                        title: None,
                        about: None,
                        links: Vec::new(),
                        share_rank: false,
                        file_vectors: None,
                        view_specs: false,
                        render_tools: false,
                        spec_patches: false,
                        hand_edits: crate::render::HandEdits::Replace,
                        studio: false,
                        project_page: None,
                        runners: Vec::new(),
                        conns: None,
                        attribute: false,
                        edit_journal: false,
                    });
                }
                ["host", name, host] => {
                    let i = project(&mut projects, name)?;
                    projects[i].hosts.push(
                        host_name(host)
                            .ok_or_else(|| bad("host NAME HOSTNAME, a name without a port"))?,
                    );
                }
                ["explorer", host] => explorers.push(
                    host_name(host)
                        .ok_or_else(|| bad("explorer HOSTNAME, a name without a port"))?,
                ),
                ["alerts", label, path] => {
                    if !valid_name(label) {
                        return Err(bad("alerts LABEL PATH, a label of a-z, 0-9 and -"));
                    }
                    if !path.starts_with('/') {
                        return Err(bad(
                            "alerts LABEL PATH, an absolute path to a watcher's outbox",
                        ));
                    }
                    if alerts.iter().any(|(l, _)| l == label) {
                        return Err(bad(&format!("alerts {label} is in the config already")));
                    }
                    alerts.push((label.to_string(), path.into()));
                }
                ["title" | "about", name, text @ ..] if !text.is_empty() => {
                    let i = project(&mut projects, name)?;
                    let text = Some(text.join(" "));
                    if words[0] == "title" {
                        projects[i].title = text;
                    } else {
                        projects[i].about = text;
                    }
                }
                ["link", name, group, url, label @ ..] if !label.is_empty() => {
                    let i = project(&mut projects, name)?;
                    if !valid_name(group) {
                        return Err(bad("a link group is a-z, 0-9 and -"));
                    }
                    if !link_url(url) {
                        return Err(bad(
                            "a link is an http(s) URL, a /path, or a path inside the project",
                        ));
                    }
                    projects[i].links.push(Link {
                        group: group.to_string(),
                        url: url.to_string(),
                        label: label.join(" "),
                    });
                }
                ["user", name, role, line, rest @ ..] => {
                    let i = project(&mut projects, name)?;
                    let role =
                        parse_role(role).ok_or_else(|| bad("a role is read, write or owner"))?;
                    Auth::parse(line).map_err(|e| bad(&e))?;
                    let paths = match rest {
                        [] => None,
                        [w] => match w.strip_prefix("paths=") {
                            Some(list) => {
                                Some(crate::tokens::parse_paths(role, list).map_err(|e| bad(&e))?)
                            }
                            None => return Err(bad(&format!("not understood: {w}"))),
                        },
                        _ => return Err(bad("a user line ends with at most paths=")),
                    };
                    projects[i].users.push((role, line.to_string(), paths));
                }
                ["token", name, role, line, rest @ ..] => {
                    let i = project(&mut projects, name)?;
                    let role =
                        parse_role(role).ok_or_else(|| bad("a role is read, write or owner"))?;
                    let t = Token::parse(role, line, rest, std::time::Instant::now())
                        .map_err(|e| bad(&e))?;
                    if projects.iter().any(|p| {
                        p.tokens
                            .iter()
                            .any(|(_, l, _)| l.starts_with(&format!("{}:", t.id)))
                    }) {
                        return Err(bad("this token is in the config already"));
                    }
                    let rest = rest.iter().map(|w| w.to_string()).collect();
                    projects[i].tokens.push((role, line.to_string(), rest));
                }
                ["share-rank", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].share_rank = true;
                }
                ["conns", name, n] => {
                    let i = project(&mut projects, name)?;
                    match n.parse() {
                        Ok(n) if n > 0 => projects[i].conns = Some(n),
                        _ => return Err(bad("conns NAME N, at least 1")),
                    }
                }
                ["view-specs", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].view_specs = true;
                }
                ["render-tools", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].render_tools = true;
                }
                ["spec-patches", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].spec_patches = true;
                }
                ["studio", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].studio = true;
                }
                ["project-page", name, rest @ ..] if rest.len() <= 1 => {
                    let i = project(&mut projects, name)?;
                    let path =
                        live::norm(rest.first().copied().unwrap_or(projectspec::DEFAULT_PATH));
                    if path.is_empty() || path.split('/').any(|p| p == "..") {
                        return Err(bad(
                            "project-page NAME [PATH], a path in the project's tree",
                        ));
                    }
                    projects[i].project_page = Some(path);
                }
                ["runner", name, rest @ ..] => {
                    let i = project(&mut projects, name)?;
                    let r = crate::rerun::Runner::parse(rest).map_err(|e| bad(&e))?;
                    if projects[i].runners.iter().any(|x| x.name == r.name) {
                        return Err(bad(&format!("{name} has a runner {} already", r.name)));
                    }
                    projects[i].runners.push(r);
                }
                ["render-hand-edits", name, mode] => {
                    let i = project(&mut projects, name)?;
                    projects[i].hand_edits =
                        crate::render::HandEdits::parse(mode).map_err(|e| bad(&e))?;
                }
                ["attribute", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].attribute = true;
                }
                ["edit-journal", name] => {
                    let i = project(&mut projects, name)?;
                    projects[i].edit_journal = true;
                }
                ["file-vectors", name, prefix] => {
                    let i = project(&mut projects, name)?;
                    projects[i].file_vectors = Some(prefix.to_string());
                }
                ["rate", name, rate] => {
                    let i = project(&mut projects, name)?;
                    projects[i].rate = Some(Rate::parse(rate).map_err(|e| bad(&e))?);
                }
                ["share-rate", name, rate] => {
                    let i = project(&mut projects, name)?;
                    projects[i].share_rate = Some(Rate::parse(rate).map_err(|e| bad(&e))?);
                }
                ["max-store", name, bytes] | ["max-body", name, bytes] => {
                    let i = project(&mut projects, name)?;
                    let b = crate::parse_bytes(bytes).ok_or_else(|| bad("BYTES (such as 25M)"))?;
                    if words[0] == "max-store" {
                        projects[i].max_store = Some(b);
                    } else {
                        projects[i].max_body = Some(b as usize);
                    }
                }
                ["public", ..] => return Err(bad("host mode has no public projects")),
                _ => return Err(bad(&format!("not understood: {line}"))),
            }
        }
        if projects.is_empty() {
            return Err("the config declares no project".into());
        }
        let mut seen: BTreeMap<String, &str> = BTreeMap::new();
        for p in &projects {
            if !p.users.iter().any(|(r, _, _)| *r == Role::Owner) {
                return Err(format!("project {} has no owner", p.name));
            }
            let implicit = format!("{}.localhost", p.name);
            for h in p.hosts.iter().chain([&implicit]) {
                if let Some(other) = seen.insert(h.clone(), &p.name)
                    && other != p.name
                {
                    return Err(format!("host {h} is named by {other} and {}", p.name));
                }
            }
        }
        if let Some(h) = explorers.iter().find(|h| seen.contains_key(*h)) {
            return Err(format!("host {h} is named by {} and an explorer", seen[h]));
        }
        Ok(Config {
            port,
            projects,
            heavy: heavy_jobs.map(|n| (n, heavy_wait)),
            explorers,
            alerts,
            skip_busy_commits,
            tree_cache,
            heavy_nice,
            max_conns,
            idle,
            open_files,
            auth_fails,
            reload_auth,
            frame_ancestors,
        })
    }
}

/// E610: the sources of a `frame-ancestors` line, joined, or `None` when
/// one is not a source a browser reads there (or would end the header).
fn frame_sources(sources: &[&str]) -> Option<String> {
    let source = |s: &str| {
        matches!(s, "'self'")
            || (s.len() > 1
                && s.ends_with(':')
                && s[..s.len() - 1]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)))
            || s.split_once("://").is_some_and(|(scheme, rest)| {
                matches!(scheme, "http" | "https")
                    && !rest.is_empty()
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-.:*/".contains(&b))
            })
    };
    match sources {
        [] => None,
        ["'none'"] => Some("'none'".into()),
        all if all.iter().all(|s| source(s)) => Some(all.join(" ")),
        _ => None,
    }
}

/// E610: an answer with the `frame-ancestors` headers added: the policy
/// (as well as any policy the answer has), `X-Frame-Options` where one
/// value says the same, and `nosniff` unless the answer has it.
fn framed(mut r: Response, sources: &str) -> Response {
    let has = |r: &Response, k: &str| r.headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(k));
    r = r.with(
        "Content-Security-Policy",
        format!("frame-ancestors {sources}"),
    );
    if let Some(x) = match sources {
        "'none'" => Some("DENY"),
        "'self'" => Some("SAMEORIGIN"),
        _ => None,
    } && !has(&r, "X-Frame-Options")
    {
        r = r.with("X-Frame-Options", x);
    }
    if !has(&r, "X-Content-Type-Options") {
        r = r.with("X-Content-Type-Options", "nosniff");
    }
    r
}

/// A host name as the config gives it, lower case, without a port.
fn host_name(s: &str) -> Option<String> {
    let h = s.to_ascii_lowercase();
    (!h.is_empty() && !h.contains(['/', ':', '@'])).then_some(h)
}

/// E440: an explorer link: `http://` or `https://`, a path on this host
/// (`/...`, not `//`), or a path inside the project (`file?path=a.md`). Any
/// other scheme (`javascript:`) is refused.
fn link_url(u: &str) -> bool {
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return u.len() > lower.find("//").unwrap() + 2;
    }
    let head = u.split(['/', '?', '#']).next().unwrap_or("");
    // A path inside the project is served under /p/NAME/, so a `.` or `..`
    // segment (as a browser reads it, `%2e` included) could leave it.
    let path = u.split(['?', '#']).next().unwrap_or("");
    let dots = |seg: &str| {
        matches!(
            seg.to_ascii_lowercase().replace("%2e", ".").as_str(),
            "." | ".."
        )
    };
    let stays = u.starts_with('/') || !path.split('/').any(dots);
    !u.is_empty() && !u.starts_with("//") && !head.contains(':') && !u.contains('\\') && stays
}

fn parse_role(s: &str) -> Option<Role> {
    match s {
        "read" => Some(Role::Read),
        "write" => Some(Role::Write),
        "owner" => Some(Role::Owner),
        _ => None,
    }
}

/// Refs that shares write in each project's store: the share log, imports
/// (`import/SOURCE/SHARE`) and proposals (`proposals/SHARE`). A project's own
/// data ref may not be one of them, or a share would move it.
/// E580: the tools that move a project on or off a draft.
const DRAFT_TOOLS: &[&str] = &[
    "/api/tool/draft_open",
    "/api/tool/draft_promote",
    "/api/tool/draft_discard",
];

fn reserved_ref(name: &str) -> bool {
    name == SHARES_REF || name.starts_with("import/") || name.starts_with("proposals/")
}

pub struct Project {
    pub name: String,
    pub live: Arc<Mutex<Live>>,
    /// E601: who may use the project; swapped whole by `reload-auth`.
    access: RwLock<Arc<Access>>,
    /// The store as opened (canonical), so a reload can tell it moved.
    store: PathBuf,
    hosts: Vec<String>,
    max_body: Option<usize>,
    key: [u8; 32],
    bucket: Option<Mutex<Bucket>>,
    /// E581: the rate for each receiver's requests through this project's
    /// shares, and each receiver's bucket, by its name.
    share_rate: Option<(Rate, Mutex<BTreeMap<String, Bucket>>)>,
    pub title: Option<String>,
    pub about: Option<String>,
    pub links: Vec<Link>,
    /// E900: the Project spec's path in the tree, when the explorer shows
    /// the project by it.
    pub project_page: Option<String>,
    /// E914: the project's runners and the runs they are making; none
    /// without a `runner` line.
    pub reruns: Option<Arc<crate::rerun::Reruns>>,
    /// E416 (`share-rank`): the BM25 index of each recently ranked share's
    /// scope, by the share's encoding (which names its commit and scope),
    /// newest last. `None`: shares do not rank.
    ranked: Option<Ranked>,
    /// E585: connections the project's requests hold at once.
    conns: Option<usize>,
}

/// A user line as read: its role, how it signs in, and (E593) the paths
/// it may write.
type User = (Role, Auth, Option<Vec<String>>);

/// A project's users and tokens, as its config lines give them.
struct Access {
    users: Vec<User>,
    tokens: Vec<Token>,
    /// The lines the users and tokens were read from, in the same order.
    user_lines: Vec<(Role, String, Option<Vec<String>>)>,
    lines: Vec<(Role, String, Vec<String>)>,
}

impl Access {
    /// From a project's config lines. A token whose line is the same as
    /// one in `old` carries over that token's rate (E601).
    fn new(p: &ProjectConfig, old: Option<&Access>, now: Instant) -> Result<Access, String> {
        let users = p
            .users
            .iter()
            .map(|(r, line, paths)| Auth::parse(line).map(|a| (*r, a, paths.clone())))
            .collect::<Result<_, _>>()?;
        let mut tokens: Vec<Token> = p
            .tokens
            .iter()
            .map(|(r, line, words)| {
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                Token::parse(*r, line, &words, now)
            })
            .collect::<Result<_, _>>()?;
        if let Some(old) = old {
            for (t, line) in tokens.iter_mut().zip(&p.tokens) {
                let same = old.lines.iter().position(|l| l == line);
                if let Some(b) = same.and_then(|i| old.tokens[i].bucket.as_ref()) {
                    t.bucket = Some(Mutex::new(b.lock().unwrap().clone()));
                }
            }
        }
        Ok(Access {
            users,
            tokens,
            user_lines: p.users.clone(),
            lines: p.tokens.clone(),
        })
    }
}

impl Project {
    fn access(&self) -> Arc<Access> {
        self.access.read().unwrap().clone()
    }
}

/// E416: scope indexes by share encoding, newest last.
type Ranked = Mutex<VecDeque<(Vec<u8>, Arc<Bm25Mem>)>>;

/// E416: scope indexes a project keeps for ranking through its shares.
const RANKED_SCOPES: usize = 8;

pub struct Host {
    pub projects: BTreeMap<String, Project>,
    port: u16,
    heavy: Option<Heavy>,
    explorers: Vec<String>,
    /// E920: watcher outboxes listed at `/alerts`.
    alerts: Vec<(String, std::path::PathBuf)>,
    skip_busy_commits: bool,
    heavy_nice: Option<i32>,
    /// E592: failed sign-ins by the name or token they named.
    fails: Option<Fails>,
    /// E601: how often the config is read again for users and tokens.
    pub reload_auth: Option<Duration>,
    /// E610: `frame-ancestors` sources, added to every answer.
    frame_ancestors: Option<String>,
}

/// E362: at most `max` heavy jobs at once across the host's projects; the
/// rest wait in the order they came, each for up to `wait`.
pub struct Heavy {
    max: usize,
    wait: Duration,
    state: Mutex<HeavyState>,
    turn: Condvar,
}

#[derive(Default)]
struct HeavyState {
    running: usize,
    waiting: VecDeque<u64>,
    next: u64,
}

/// A running heavy job; its place is given up when dropped.
pub struct Permit<'a>(&'a Heavy);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().running -= 1;
        self.0.turn.notify_all();
    }
}

impl Heavy {
    pub fn new(max: usize, wait: Duration) -> Heavy {
        Heavy {
            max,
            wait,
            state: Mutex::new(HeavyState::default()),
            turn: Condvar::new(),
        }
    }

    /// Wait for a turn; none if `wait` passed first.
    pub fn enter(&self) -> Option<Permit<'_>> {
        let mut s = self.state.lock().unwrap();
        let me = s.next;
        s.next += 1;
        s.waiting.push_back(me);
        let deadline = std::time::Instant::now() + self.wait;
        loop {
            if s.waiting.front() == Some(&me) && s.running < self.max {
                s.waiting.pop_front();
                s.running += 1;
                self.turn.notify_all();
                return Some(Permit(self));
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                s.waiting.retain(|t| *t != me);
                self.turn.notify_all();
                return None;
            }
            s = self.turn.wait_timeout(s, deadline - now).unwrap().0;
        }
    }

    /// Jobs running and waiting.
    #[cfg(test)]
    pub fn load(&self) -> (usize, usize) {
        let s = self.state.lock().unwrap();
        (s.running, s.waiting.len())
    }
}

/// Set the calling thread's nice value (Linux: nice is per thread, and new
/// threads inherit it). Best effort: a failure leaves the thread as it was.
#[cfg(target_os = "linux")]
fn set_nice(n: i32) {
    // SAFETY: plain system calls on the calling thread's own id.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, n);
    }
}

#[cfg(not(target_os = "linux"))]
fn set_nice(_: i32) {}

/// The project's share key, kept in `STORE/share.key`, made on first use.
fn share_key(store: &std::path::Path) -> Result<[u8; 32], String> {
    let path = store.join("share.key");
    if let Ok(b) = std::fs::read(&path) {
        return b
            .try_into()
            .map_err(|_| format!("{}: not a 32-byte key", path.display()));
    }
    let mut key = [0u8; 32];
    use std::io::{Read, Write};
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut key))
        .map_err(|e| format!("random key: {e}"))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&path)
        .and_then(|mut f| f.write_all(&key).and_then(|_| f.sync_all()))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(key)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A host name without its port, lower case.
fn bare_host(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    match host.rsplit_once(':') {
        Some((n, p)) if p.bytes().all(|b| b.is_ascii_digit()) => n.to_string(),
        _ => host,
    }
}

/// The caller's role in a project, from a token or the best user whose
/// password matches, the token if one let them in, and (E590) who they
/// are: `token ID` or the user's name.
fn role<'a>(a: &'a Access, req: &Request) -> (Option<Role>, Option<&'a Token>, Option<String>) {
    let token = crate::tokens::bearer(&a.tokens, req.header("authorization"), now());
    match token {
        Some(t) => (Some(t.role), Some(t), Some(format!("token {}", t.id))),
        None => {
            let best = a
                .users
                .iter()
                .filter(|(_, a, _)| a.check(req).is_none())
                .max_by_key(|(r, _, _)| *r);
            (
                best.map(|(r, _, _)| *r),
                None,
                best.map(|(_, a, _)| a.user().to_string()),
            )
        }
    }
}

/// E593: the paths a caller with `role` may write: its token's, or, for a
/// password, those of its matching lines with that role (none if any of
/// them has no `paths=`).
fn write_paths(
    a: &Access,
    req: &Request,
    role: Role,
    token: Option<&Token>,
) -> Option<Vec<String>> {
    if let Some(t) = token {
        return t.paths.clone();
    }
    let mut out: Vec<String> = Vec::new();
    for (r, a, paths) in &a.users {
        if *r != role || a.check(req).is_some() {
            continue;
        }
        out.extend(paths.as_ref()?.iter().cloned());
    }
    (!out.is_empty()).then_some(out)
}

fn password_required() -> Response {
    Response::text(401, "password required").with(
        "WWW-Authenticate",
        "Basic realm=\"ikam\", charset=\"UTF-8\"",
    )
}

/// E440: a MOVE or COPY Destination under the explorer (`/p/NAME/dav/..`,
/// or a URL with that path) as the project sees it (`/dav/..`). One outside
/// the project is left as it is, and WebDAV refuses it.
fn local_destination(d: &str, base: &str) -> String {
    let path = match d.find("://") {
        Some(i) => {
            let after = &d[i + 3..];
            &after[after.find('/').unwrap_or(after.len())..]
        }
        None => d,
    };
    match path.strip_prefix(base) {
        Some(rest) if rest.starts_with('/') => rest.to_string(),
        _ => d.to_string(),
    }
}

/// E440: a page of the project served under the explorer resolves its
/// links from the project's path, not from `/`.
fn set_base(r: &mut Response, base: &str) {
    const ROOT: &[u8] = b"<base href=\"/\">";
    let html = r
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("text/html"));
    let head = &r.body[..r.body.len().min(256)];
    if let Some(i) = html
        .then(|| head.windows(ROOT.len()).position(|w| w == ROOT))
        .flatten()
    {
        let tag = format!("<base href=\"{}\">", http::esc(base));
        r.body.splice(i..i + ROOT.len(), tag.into_bytes());
    }
}

fn ok_json(j: Json) -> Response {
    Response::new(200).body("application/json", j.encode())
}

/// E589: `path` with each run of slashes made one.
fn one_slash(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    out
}

/// E612: how long the shared-with-us page waits, in all, for the other
/// projects it opens.
const SHARED_PAGE_WAIT: Duration = Duration::from_millis(500);

/// E613: how long the list of shares issued to a project waits, in all,
/// for the other projects it opens.
const INBOUND_WAIT: Duration = Duration::from_millis(500);

/// E612, E613: `m` locked, or `None` if another call still holds it at
/// `until`.
fn lock_until<T>(m: &Mutex<T>, until: std::time::Instant) -> Option<std::sync::MutexGuard<'_, T>> {
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(_)) => return Some(m.lock().unwrap()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if std::time::Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn no_share() -> Response {
    Response::text(404, "no such share")
}

impl Host {
    pub fn open(config: Config) -> Result<Host, String> {
        let mut projects = BTreeMap::new();
        let mut stores: BTreeMap<PathBuf, String> = BTreeMap::new();
        for p in config.projects {
            let dir = p.store.to_str().ok_or("a store path must be UTF-8")?;
            let mut l = Live::open(dir, &p.refname)?;
            let real = std::fs::canonicalize(&p.store).map_err(|e| e.to_string())?;
            if let Some(other) = stores.insert(real.clone(), p.name.clone()) {
                return Err(format!(
                    "projects {other} and {} name the same store; each project needs its own",
                    p.name
                ));
            }
            l.max_store = p.max_store;
            l.tree_cache_max = config.tree_cache;
            l.view_specs = p.view_specs;
            l.render_tools = p.render_tools;
            l.spec_patches = p.spec_patches;
            l.render_hand_edits = p.hand_edits;
            l.studio = p.studio;
            l.attribute = p.attribute;
            if p.edit_journal {
                // E591: commit what a killed host answered and left here.
                let n = l.open_journal()?;
                if n > 0 {
                    say!(
                        "{} {}: edit journal: {n} edit(s) a stopped host answered were committed",
                        live::stamp(),
                        p.name
                    );
                }
            }
            l.index_all(false)?;
            if let Some(prefix) = &p.file_vectors {
                l.load_file_vectors(prefix)?;
            }
            let key = share_key(&p.store)?;
            let start = std::time::Instant::now();
            let access = Access::new(&p, None, start)?;
            let mut hosts = p.hosts.clone();
            hosts.push(format!("{}.localhost", p.name));
            projects.insert(
                p.name.clone(),
                Project {
                    name: p.name,
                    live: Arc::new(Mutex::new(l)),
                    access: RwLock::new(Arc::new(access)),
                    store: real,
                    hosts,
                    max_body: p.max_body,
                    key,
                    bucket: p.rate.map(|r| Mutex::new(Bucket::new(r, start))),
                    share_rate: p.share_rate.map(|r| (r, Mutex::new(BTreeMap::new()))),
                    title: p.title,
                    about: p.about,
                    links: p.links,
                    project_page: p.project_page,
                    reruns: (!p.runners.is_empty())
                        .then(|| Arc::new(crate::rerun::Reruns::new(p.runners))),
                    ranked: p.share_rank.then(|| Mutex::new(VecDeque::new())),
                    conns: p.conns,
                },
            );
        }
        Ok(Host {
            projects,
            port: config.port,
            heavy: config.heavy.map(|(n, wait)| Heavy::new(n, wait)),
            explorers: config.explorers,
            alerts: config.alerts,
            skip_busy_commits: config.skip_busy_commits,
            heavy_nice: config.heavy_nice,
            reload_auth: config.reload_auth,
            fails: config.auth_fails.map(Fails::new),
            frame_ancestors: config.frame_ancestors,
        })
    }

    /// E601: read `text` (the config file again) and give each project the
    /// users and tokens it now lists. Refused, changing nothing, when the
    /// text does not parse, a user or token line is not understood, or the
    /// projects are not the same ones in the same stores. The number of
    /// projects whose lines changed.
    pub fn reload_access(&self, text: &str) -> Result<usize, String> {
        let config = Config::parse(text)?;
        let same = config.projects.len() == self.projects.len()
            && config.projects.iter().all(|c| {
                self.projects
                    .get(&c.name)
                    .is_some_and(|p| std::fs::canonicalize(&c.store).is_ok_and(|s| s == p.store))
            });
        if !same {
            return Err(
                "its projects are not the ones running (adding, removing or \
                 moving a project takes a restart)"
                    .into(),
            );
        }
        let now = Instant::now();
        let mut next = Vec::new();
        for c in &config.projects {
            let p = &self.projects[&c.name];
            let old = p.access();
            if old.lines == c.tokens && old.user_lines == c.users {
                continue;
            }
            next.push((p, Access::new(c, Some(&old), now)?));
        }
        let changed = next.len();
        for (p, a) in next {
            *p.access.write().unwrap() = Arc::new(a);
        }
        Ok(changed)
    }

    /// One round of timed commits over every project (`now` when stopping:
    /// commit whatever is pending). True if a commit failed. With
    /// `skip-busy-commits` (E418), a project whose lock is held is passed
    /// over unless `now`; the next round tries it again.
    pub fn commit_round(&self, now: bool) -> bool {
        let mut failed = false;
        for p in self.projects.values() {
            let l = if self.skip_busy_commits && !now {
                match p.live.try_lock() {
                    Ok(l) => Ok(l),
                    Err(std::sync::TryLockError::WouldBlock) => continue,
                    Err(std::sync::TryLockError::Poisoned(e)) => Err(e),
                }
            } else {
                p.live.lock()
            };
            let Ok(mut l) = l else { continue };
            if let Err(e) = l.flush(now) {
                say!("{} {}: commit failed: {e}", live::stamp(), p.name);
                failed = true;
            }
        }
        failed
    }

    /// E914: one look at each project that reruns its runs (a project
    /// with a runner and a Project spec); `stop`: stop the jobs running.
    pub fn rerun_round(&self, stop: bool) {
        for p in self.projects.values() {
            let Some(r) = &p.reruns else { continue };
            if stop {
                r.stop();
            } else if let Some(page) = &p.project_page {
                r.round(&p.name, &p.live, page);
            }
        }
    }

    /// The project a Host header names.
    fn project(&self, host: Option<&str>) -> Option<&Project> {
        let name = bare_host(host?);
        self.projects.values().find(|p| p.hosts.contains(&name))
    }

    /// E440: the project an explorer path (`/p/NAME/...`) names, with the
    /// rest of the path.
    fn explorer_project<'a>(&self, host: &str, path: &'a str) -> Option<(&Project, &'a str)> {
        if !self.explorers.contains(&bare_host(host)) {
            return None;
        }
        let rest = path.strip_prefix("/p/")?;
        let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
        Some((self.projects.get(name)?, tail))
    }

    /// The body limit for a request: its project's, by host name or by
    /// explorer path; none at all for a host that names no project.
    fn body_limit(&self, host: &str, path: &str) -> Option<usize> {
        match self.explorer_project(host, path) {
            Some((p, _)) => p.max_body,
            None => self.project(Some(host)).map_or(Some(0), |p| p.max_body),
        }
    }

    /// E585: the key a request's connection is counted under (its
    /// project's name, by host name or explorer path) and the project's
    /// cap; none for a project without `conns`, or a request that names
    /// none. Counted before the caller is known, so a flood that names a
    /// project uses up that project's connections, not the host's.
    fn conn_key(&self, host: &str, path: &str) -> Option<(String, usize)> {
        // E589: the same spelling of the path as `handle` reads.
        let p = match self.explorer_project(host, &one_slash(path)) {
            Some((p, _)) => p,
            None => self.project(Some(host))?,
        };
        Some((p.name.clone(), p.conns?))
    }

    pub fn handle(&self, req: Request) -> Response {
        let r = self.answer(req);
        match &self.frame_ancestors {
            Some(sources) => framed(r, sources),
            None => r,
        }
    }

    /// E610: the answer before the framing headers.
    fn answer(&self, mut req: Request) -> Response {
        // E589: one spelling of each path. The project's pages read `//api/x`
        // as `/api/x`, so the checks below must too, or a writer reaches an
        // owner's call by doubling a slash.
        if req.path.contains("//") {
            req.path = one_slash(&req.path);
        }
        // E592: a name past its failed sign-ins waits, whatever it sends.
        let name = self.fails.as_ref().and_then(|_| named(&req));
        if let (Some(f), Some(n)) = (&self.fails, &name)
            && let Some(r) = f.paused(n)
        {
            return r;
        }
        let r = self.route_host(req);
        if r.status == 401
            && let (Some(f), Some(n)) = (&self.fails, &name)
        {
            f.failed(n);
        }
        r
    }

    /// The explorer, or the project the Host header names.
    fn route_host(&self, req: Request) -> Response {
        if self
            .explorers
            .contains(&bare_host(req.header("host").unwrap_or("")))
        {
            return self.explore(req);
        }
        let Some(p) = self.project(req.header("host")) else {
            return Response::text(404, "no such project");
        };
        self.serve(p, req)
    }

    /// E440: the explorer: `/` lists the projects the caller's user or token
    /// opens, `/projects/NAME` is one project's page with its links, and
    /// `/p/NAME/...` is the project itself, as its own host name serves it.
    /// A project the caller cannot open, or that does not exist, asks for a
    /// password, as a wrong password does.
    fn explore(&self, mut req: Request) -> Response {
        if req.path == "/robots.txt" {
            return Response::text(200, "User-agent: *\nDisallow: /\n");
        }
        if req.path.starts_with("/p/") {
            let host = req.header("host").unwrap_or("");
            let Some((p, tail)) = self.explorer_project(host, &req.path) else {
                return password_required();
            };
            let base = format!("/p/{}", p.name);
            let dav = tail == "dav" || tail.starts_with("dav/");
            req.path = format!("/{tail}");
            for (k, v) in req.headers.iter_mut() {
                if k.eq_ignore_ascii_case("destination") {
                    *v = local_destination(v, &base);
                }
            }
            let mut r = self.serve(p, req);
            if !dav {
                set_base(&mut r, &format!("{base}/"));
            }
            return r;
        }
        let open: Vec<(&Project, Role)> = self
            .projects
            .values()
            .filter_map(|p| Some((p, role(&p.access(), &req).0?)))
            .collect();
        if open.is_empty() {
            return password_required();
        }
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return Response::text(405, "the explorer only reads");
        }
        // E920: the alerts page is for callers who own a project here.
        let alerts = !self.alerts.is_empty() && open.iter().any(|(_, r)| *r == Role::Owner);
        match req.path.as_str() {
            "/" => explorer::index(&open, alerts),
            "/alerts" if alerts => explorer::alerts(&self.alerts, false),
            "/alerts.json" if alerts => explorer::alerts(&self.alerts, true),
            path => match path.strip_prefix("/projects/") {
                Some(rest) => {
                    // E900: `/projects/NAME/runs/RUN` is one run's page.
                    let (name, run) = match rest.split_once("/runs/") {
                        Some((n, r)) => (n, Some(http::decode(r, false))),
                        None => (rest, None),
                    };
                    match (open.iter().find(|(p, _)| p.name == name), run) {
                        (Some((p, r)), None) => explorer::project(p, *r, &req),
                        (Some((p, r)), Some(run)) if !run.is_empty() && !run.contains('/') => {
                            explorer::run(p, *r, &run, &req)
                        }
                        (Some(_), Some(_)) => Response::text(404, "no such run"),
                        (None, _) => Response::text(404, "no such project"),
                    }
                }
                None => Response::text(404, "no such page"),
            },
        }
    }

    /// One request to one project: its user or token, rates, body limit,
    /// then the route, with a panic answered 500.
    fn serve(&self, p: &Project, req: Request) -> Response {
        if req.path == "/robots.txt" {
            return Response::text(200, "User-agent: *\nDisallow: /\n");
        }
        let access = p.access();
        let (role, token, who) = role(&access, &req);
        let Some(role) = role else {
            return password_required();
        };
        // E363: the project's rate, then the token's.
        let at = std::time::Instant::now();
        let buckets = [p.bucket.as_ref(), token.and_then(|t| t.bucket.as_ref())];
        for b in buckets.into_iter().flatten() {
            if let Err(wait) = b.lock().unwrap().take(at) {
                let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
                return Response::text(429, "too many requests for this project")
                    .with("Retry-After", secs.to_string());
            }
        }
        if p.max_body.is_some_and(|m| req.body.len() > m) {
            return Response::text(413, "body too large for this project");
        }
        // E590: the edits this request makes are its caller's; E593: only
        // inside its paths, if it has some; E599: a scoped token reads its
        // scope at `/scope/` and nothing else.
        let paths = write_paths(&access, &req, role, token);
        let scope = token.and_then(|t| t.scope.as_deref());
        match catch_unwind(AssertUnwindSafe(|| match scope {
            Some(spec) => scoped(p, spec, &req),
            None => live::as_caller(who, || {
                live::writing_within(paths, || self.route(p, role, &req))
            }),
        })) {
            Ok(r) => r,
            Err(_) => {
                say!("{} {}: request failed", live::stamp(), p.name);
                Response::text(500, "this project failed to answer")
            }
        }
    }

    fn route(&self, p: &Project, role: Role, req: &Request) -> Response {
        let post = req.method == "POST";
        if post && req.header("x-ikam").is_none() {
            return Response::text(403, "missing X-Ikam header");
        }
        if let Some(rest) = req.path.strip_prefix("/shares") {
            if role < Role::Owner {
                return Response::text(403, "the project's owner manages its shares");
            }
            return match (req.method.as_str(), rest) {
                ("GET", "" | "/") => self.list(p),
                ("GET", "/proposals") => self.proposals(p),
                ("POST", "/reject") => {
                    let name = req.param("name").unwrap_or_default();
                    let mut l = p.live.lock().unwrap();
                    match l.repo.share_reject(&name) {
                        Ok(true) => {
                            l.log(format!("rejected the proposal on {name}"));
                            Response::text(200, format!("rejected the proposal on {name}"))
                        }
                        Ok(false) => Response::text(404, "no such proposal"),
                        Err(e) => Response::text(500, e.to_string()),
                    }
                }
                ("GET" | "HEAD", "/page") => self.shares_page(p),
                ("POST", "/issue") => self.issue(p, req),
                ("POST", "/revoke") => {
                    let name = req.param("name").unwrap_or_default();
                    match p.live.lock().unwrap().repo.share_revoke(&name) {
                        Ok(true) => Response::text(200, format!("revoked {name}")),
                        Ok(false) => no_share(),
                        Err(e) => Response::text(500, e.to_string()),
                    }
                }
                ("POST", "/accept") => self.accept(p, req),
                _ => Response::text(404, "no such page"),
            };
        }
        if let Some(rest) = req.path.strip_prefix("/from/") {
            if rest.is_empty() && matches!(req.method.as_str(), "GET" | "HEAD") {
                return self.inbound(p);
            }
            return self.from(p, role, req, rest);
        }
        // E609: any user of the project sees what others share with it.
        if req.path == "/shared" && matches!(req.method.as_str(), "GET" | "HEAD") {
            return self.shared_page(p, role == Role::Owner);
        }
        let admin = post && matches!(req.path.as_str(), "/api/repack" | "/api/gc" | "/api/fsck");
        if admin && role < Role::Owner {
            return Response::text(403, "the project's owner runs maintenance");
        }
        // E362: a heavy job waits for its turn across the host.
        let _turn = match (&self.heavy, admin) {
            (Some(h), true) => match h.enter() {
                Some(p) => Some(p),
                None => {
                    let secs = h.wait.as_secs().max(1).to_string();
                    return Response::text(503, "the host is busy with maintenance; try again")
                        .with("Retry-After", &secs);
                }
            },
            _ => None,
        };
        if crate::writes(req) && role < Role::Write {
            return Response::text(403, "this user may only read");
        }
        // E360: promoting a draft writes the project's main ref, as a merge
        // does. E580: opening or discarding one moves every user of the
        // project, so the owner does those too.
        if DRAFT_TOOLS.contains(&req.path.as_str()) && role < Role::Owner {
            return Response::text(
                403,
                "the project's owner opens, promotes and discards drafts",
            );
        }
        if let (Some(n), true) = (self.heavy_nice, admin) {
            // E418: on a thread of its own, which takes the nice value and
            // passes it to the threads the job starts, and ends with it (an
            // unprivileged thread cannot lower its nice value again).
            return std::thread::scope(|s| {
                s.spawn(|| {
                    set_nice(n);
                    ui::with_rights(true, true, || {
                        ui::with_owner(role == Role::Owner, || {
                            ui::hosted(|| ui::handle(&p.live, req))
                        })
                    })
                })
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e))
            });
        }
        if req.path == dav::PREFIX || req.path.starts_with("/dav/") {
            dav::handle(&mut p.live.lock().unwrap(), req)
        } else if post && req.path == "/api/tool/render" {
            match self.render_shares(p, req) {
                Ok(shared) => {
                    crate::render::with_shared(shared, || ui::hosted(|| ui::handle(&p.live, req)))
                }
                Err(r) => r,
            }
        } else {
            // E911: a spec patch that draws a Render spec into its graph
            // reads the chain's `share:` sources as `render` does.
            let rendered = match self.patch_preview(p, req) {
                Some((text, true)) => match self.render_refs(p, &text) {
                    Ok(m) => m,
                    Err(r) => return r,
                },
                _ => BTreeMap::new(),
            };
            // E611: pages leave off the controls this user may not use.
            let draw = || {
                ui::with_rights(role >= Role::Write, role == Role::Owner, || {
                    ui::with_owner(role == Role::Owner, || {
                        ui::hosted(|| ui::handle(&p.live, req))
                    })
                })
            };
            let draw = || crate::render::with_shared(rendered, draw);
            match self.view_shares(p, req) {
                Ok(Some(shared)) => viewspec::with_shared(shared, draw),
                Ok(None) => draw(),
                Err(r) => r,
            }
        }
    }

    /// E911: for a spec patch (`POST /api/patch`, or the `spec_patch`
    /// tool), the text it would write, and whether it draws a Render spec
    /// into a graph; `None` when patches are off or the ask cannot be read.
    fn patch_preview(&self, p: &Project, req: &Request) -> Option<(String, bool)> {
        let tool = match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/patch") => false,
            ("POST", "/api/tool/spec_patch") => true,
            _ => return None,
        };
        let mut l = p.live.lock().unwrap();
        if !l.spec_patches {
            return None;
        }
        let body = crate::json::parse(&String::from_utf8_lossy(&req.body)).ok()?;
        let query: Vec<(&str, Option<String>)> = if tool {
            Vec::new()
        } else {
            ["expect", "message", "dry_run", "graph"]
                .into_iter()
                .map(|k| (k, req.param(k)))
                .collect()
        };
        let path = if tool { None } else { req.param("path") };
        let ask = crate::specpatch::Ask::from_json(path, &body, &query).ok()?;
        let text = crate::specpatch::preview(&mut l, &ask)?;
        Some((text, ask.graph.is_some() && l.render_tools))
    }

    /// E584: the `share:` sources of the Render spec a `render` call names,
    /// read through `p`'s shares that give the merge right (a source's
    /// bytes are stored in `p`, as a merge stores them). Each project is
    /// locked on its own, one after the other, so a render never holds
    /// two projects at once; a ref that cannot be read is left out and the
    /// render refuses it. Each read takes the source's share rate for `p`
    /// (E581), as a read through `/from/` does.
    fn render_shares(
        &self,
        p: &Project,
        req: &Request,
    ) -> Result<BTreeMap<String, Vec<u8>>, Response> {
        let out = BTreeMap::new();
        let body = String::from_utf8_lossy(&req.body);
        let Some(spec) = crate::json::parse(&body)
            .ok()
            .and_then(|j| j.get("spec").and_then(|v| v.as_str().map(live::norm)))
        else {
            return Ok(out);
        };
        let text = {
            let mut l = p.live.lock().unwrap();
            if !l.render_tools {
                return Ok(out);
            }
            match l.stat(&spec) {
                Ok(Some((Kind::File, id))) => l.read(&id).ok(),
                _ => None,
            }
        };
        let Some(text) = text.and_then(|b| String::from_utf8(b.to_vec()).ok()) else {
            return Ok(out);
        };
        self.render_refs(p, &text)
    }

    /// The `share:` sources a Render spec's text names, read as
    /// `render_shares` says.
    fn render_refs(&self, p: &Project, text: &str) -> Result<BTreeMap<String, Vec<u8>>, Response> {
        let mut out = BTreeMap::new();
        for (src, name, path) in crate::render::share_refs(text) {
            let Some(s) = self.projects.get(&src).filter(|s| s.name != p.name) else {
                continue;
            };
            if let Some(r) = throttled(s, p) {
                return Err(r);
            }
            let mut sl = s.live.lock().unwrap();
            let Some(share) = checked(&mut sl, s, &name, &p.name, Right::Merge) else {
                continue;
            };
            // E586: what a merge of the share would put at the path, so a
            // section share builds from its granted ranges and a fragments
            // share from `fragments/<id>`.
            if let Ok(b) = sl.repo.share_bytes(&share, &live::norm(&path)) {
                out.insert(format!("share:{src}/{name}/{path}"), b);
            }
        }
        Ok(out)
    }

    /// E603: for a View drawn (`GET view`) or previewed (`POST api/view`),
    /// and the views a design page draws (`GET design`, `POST api/design`,
    /// E606), the `share:` sources their specs name (and their designs'
    /// shared files, E605), read through `p`'s shares with any right: a
    /// whole file of a path share, only the granted part of a section or
    /// fragments share (E607). Each project is locked on its own, one after the other, so a drawing never holds two
    /// projects at once, and each read takes the source's share rate for
    /// `p` (E581), as `/from/` does. A new view's starting file (E609,
    /// `from=share:...`) is read the same way. `None`: not a view request, views are
    /// off, or the spec names no share.
    #[allow(clippy::type_complexity)]
    fn view_shares(
        &self,
        p: &Project,
        req: &Request,
    ) -> Result<Option<BTreeMap<String, Option<Vec<u8>>>>, Response> {
        // The view texts the request draws, and for a design preview the
        // unsaved design (E606), read in place of the file.
        let mut start: Option<String> = None;
        let mut draft: Option<(String, Vec<u8>)> = None;
        let texts: Vec<String> = match (req.method.as_str(), req.path.as_str()) {
            ("GET" | "HEAD", "/view") => {
                let mut l = p.live.lock().unwrap();
                if !l.view_specs {
                    return Ok(None);
                }
                let Some(path) = req.param("path").map(|p| live::norm(&p)) else {
                    return Ok(None);
                };
                match l.stat(&path) {
                    Ok(Some((Kind::File, id))) => {
                        match l
                            .read(&id)
                            .ok()
                            .and_then(|b| String::from_utf8(b.to_vec()).ok())
                        {
                            Some(t) => vec![t],
                            None => return Ok(None),
                        }
                    }
                    // E609: a new view over a file another project shares.
                    Ok(None) => {
                        start = req.param("from").filter(|f| f.starts_with("share:"));
                        if start.is_none() {
                            return Ok(None);
                        }
                        Vec::new()
                    }
                    _ => return Ok(None),
                }
            }
            // E910: the views a page of linked views draws, each by its path.
            ("GET" | "HEAD", "/views" | "/linked") => {
                let mut l = p.live.lock().unwrap();
                if !l.view_specs {
                    return Ok(None);
                }
                let mut texts = Vec::new();
                for path in req.params("path").iter().take(crate::linked::MAX_VIEWS) {
                    if let Ok(Some((Kind::File, id))) = l.stat(&live::norm(path))
                        && let Some(t) = l
                            .read(&id)
                            .ok()
                            .and_then(|b| String::from_utf8(b.to_vec()).ok())
                    {
                        texts.push(t);
                    }
                }
                texts
            }
            // E911: the View (or Design) a spec patch would write, drawn
            // to check it.
            ("POST", "/api/patch" | "/api/tool/spec_patch") => match self.patch_preview(p, req) {
                Some((text, _)) => vec![text],
                None => return Ok(None),
            },
            ("POST", "/api/view") => {
                if !p.live.lock().unwrap().view_specs {
                    return Ok(None);
                }
                match String::from_utf8(req.body.clone()) {
                    Ok(t) => vec![t],
                    Err(_) => return Ok(None),
                }
            }
            ("GET" | "HEAD", "/design") | ("POST", "/api/design") => {
                let mut l = p.live.lock().unwrap();
                if !l.view_specs {
                    return Ok(None);
                }
                let path = live::norm(&req.param("path").unwrap_or_default());
                if req.method == "POST" {
                    draft = Some((path.clone(), req.body.clone()));
                    let body = req.body.clone();
                    viewspec::with_draft(&path, body, || ui::design_drawn(&mut l, &path))
                } else {
                    ui::design_drawn(&mut l, &path)
                }
            }
            _ => return Ok(None),
        };
        // E605: the view's shares, its design's and the designs' own files,
        // each project locked on its own, one read at a time; the first
        // source over its rate stops the rest. Each shared file is read once
        // for the request, however many views name it.
        let mut limited: Option<Response> = None;
        let mut read: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        let mut shared = |src: &str, name: &str, path: &str| {
            let key = format!("share:{src}/{name}/{path}");
            if let Some(b) = read.get(&key) {
                return b.clone();
            }
            if limited.is_some() {
                return None;
            }
            let s = self.projects.get(src).filter(|s| s.name != p.name)?;
            if let Some(r) = throttled(s, p) {
                limited = Some(r);
                return None;
            }
            let mut sl = s.live.lock().unwrap();
            // E607: a section share gives its granted ranges, joined, and a
            // fragments share its `fragments/<id>`, as a merge of the share
            // would; nothing else of the file.
            let b = checked(&mut sl, s, name, &p.name, Right::Read)
                .and_then(|share| sl.repo.share_bytes(&share, &live::norm(path)).ok());
            read.insert(key, b.clone());
            b
        };
        let mut out: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        for text in &texts {
            out.extend(viewspec::share_closure(
                text,
                |path| {
                    if let Some((d, b)) = &draft
                        && *d == live::norm(path)
                    {
                        return Some(b.clone());
                    }
                    let mut l = p.live.lock().unwrap();
                    match l.stat(&live::norm(path)) {
                        Ok(Some((Kind::File, id))) => l.read(&id).ok().map(|b| b.to_vec()),
                        _ => None,
                    }
                },
                &mut shared,
            ));
        }
        // E609: the shared file a new view starts from.
        if let Some(key) = start {
            let parts: Vec<&str> = key["share:".len()..].splitn(3, '/').collect();
            let bytes = match parts[..] {
                [src, name, path] => shared(src, name, path),
                _ => None,
            };
            out.insert(key, bytes);
        }
        match limited {
            Some(r) => Err(r),
            None => Ok((!out.is_empty()).then_some(out)),
        }
    }

    /// E609: what other projects of the host share with `p`, for any of
    /// its users: each share (from, name, right, what it covers, when it
    /// ends) and its files, a data file with a link that starts a view
    /// over it in `p`, saved only when Save is pressed. Each project is
    /// locked on its own, one after the other.
    fn shared_page(&self, p: &Project, owner: bool) -> Response {
        const LISTED: usize = 200;
        let mut found: Vec<(String, Share, Vec<String>)> = Vec::new();
        // Listing reads the source's store, so a source that shares with
        // this project counts the visit against its share rate (E581), as
        // any read through its shares does; one over the rate is left out.
        let mut busy: Vec<String> = Vec::new();
        // E612: every other project is opened to find what it shares with
        // this one, so a project held by a long job (a repack, a commit)
        // is passed over after a short wait rather than holding the page
        // until the job ends. Its name is not shown: it may share nothing
        // with this project.
        let until = std::time::Instant::now() + SHARED_PAGE_WAIT;
        let mut held = 0;
        for s in self.projects.values().filter(|s| s.name != p.name) {
            let Some(mut sl) = lock_until(&s.live, until) else {
                held += 1;
                continue;
            };
            let Ok(rows) = sl.repo.shares() else {
                continue;
            };
            let to_us: Vec<Share> = rows
                .iter()
                .filter_map(|(_, b)| Share::decode(b))
                .filter(|share| share.to == p.name)
                .collect();
            if to_us.is_empty() {
                continue;
            }
            if throttled(s, p).is_some() {
                busy.push(s.name.clone());
                continue;
            }
            for share in to_us {
                let Some(share) = checked(&mut sl, s, &share.name, &p.name, Right::Read) else {
                    continue;
                };
                let files = match &share.scope {
                    Scope::Fragments(ids) => ids
                        .iter()
                        .map(|i| format!("fragments/{}", i.to_hex()))
                        .collect(),
                    _ => sl
                        .repo
                        .share_files(&share)
                        .map(|f| f.into_iter().map(|(path, _)| path).collect())
                        .unwrap_or_default(),
                };
                found.push((s.name.clone(), share, files));
            }
        }
        let mut l = p.live.lock().unwrap();
        let at = now();
        let mut taken: Vec<String> = Vec::new();
        let mut body = String::from(
            "<p class=s>Files other projects of this host share with this one, as they were \
             when shared. Chart starts a view here over a data file; nothing is saved until Save.</p>",
        );
        if held > 0 {
            body.push_str(
                "<p>Some other projects were busy, so what they share with this one may be \
                 missing. Try again in a minute.</p>",
            );
        } else if found.is_empty() && busy.is_empty() {
            body.push_str("<p>Nothing is shared with this project.</p>");
        }
        if !busy.is_empty() {
            body.push_str(&format!(
                "<p>Not listed now: shares from {}, past the rate {} for this project. \
                 Try again in a minute.</p>",
                http::esc(&busy.join(", ")),
                if busy.len() == 1 {
                    "it allows"
                } else {
                    "they allow"
                },
            ));
        }
        for (src, share, files) in &found {
            let covers = match &share.scope {
                Scope::Path(p) if p.is_empty() => "the whole project".to_string(),
                Scope::Path(p) => format!("the folder or file {p}"),
                Scope::Section { path, .. } => format!("part of {path}"),
                Scope::Fragments(ids) => format!("{} fragments", ids.len()),
                Scope::Records { start, end, .. } => {
                    format!("records {start} to {}", end.as_deref().unwrap_or("the end"))
                }
                Scope::Graph { path, prefix } => format!("graph {path}, {prefix}"),
            };
            let ends = share.expires.saturating_sub(at);
            let ends = if ends < 7200 {
                format!("{} min", ends.div_ceil(60))
            } else if ends < 2 * 86400 {
                format!("{} h", ends / 3600)
            } else {
                format!("{} days", ends / 86400)
            };
            body.push_str(&format!(
                "<h2>{} from {}</h2><p class=s>{} · {} · ends in {}</p><ul>",
                http::esc(&share.name),
                http::esc(src),
                http::esc(&format!("{:?}", share.right).to_lowercase()),
                http::esc(&covers),
                ends,
            ));
            for f in files.iter().take(LISTED) {
                let key = format!("share:{src}/{}/{f}", share.name);
                let data = f.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase());
                let chart = if l.view_specs
                    && matches!(data.as_deref(), Some("csv" | "tsv" | "jsonl" | "ndjson"))
                {
                    let file = f.rsplit('/').next().unwrap_or(f);
                    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
                    let view = (1..100)
                        .map(|n| match n {
                            1 => format!("{stem}.view.yaml"),
                            n => format!("{stem}-{n}.view.yaml"),
                        })
                        .find(|v| !taken.contains(v) && matches!(l.stat(v), Ok(None)));
                    match view {
                        Some(v) => {
                            let link = format!(
                                " · <a href=\"view?path={}&amp;from={}\">chart</a>",
                                http::enc(&v),
                                http::enc(&key)
                            );
                            taken.push(v);
                            link
                        }
                        None => String::new(),
                    }
                } else {
                    String::new()
                };
                body.push_str(&format!("<li><code>{}</code>{chart}</li>", http::esc(f)));
            }
            if files.len() > LISTED {
                body.push_str(&format!("<li>and {} more</li>", files.len() - LISTED));
            }
            body.push_str("</ul>");
        }
        drop(l);
        let page = ui::with_owner(owner, || {
            ui::hosted(|| ui::page("Shared with this project", &body))
        });
        Response::new(200).body("text/html; charset=utf-8", page)
    }

    fn list(&self, p: &Project) -> Response {
        let mut l = p.live.lock().unwrap();
        let states = match share_states(&mut l) {
            Ok(r) => r,
            Err(e) => return Response::text(500, e),
        };
        let shares = states
            .into_iter()
            .map(|st| {
                let s = st.share;
                Json::Obj(vec![
                    ("name".into(), Json::Str(s.name)),
                    ("to".into(), Json::Str(s.to)),
                    ("commit".into(), Json::Str(s.commit.to_hex())),
                    (
                        "right".into(),
                        Json::Str(format!("{:?}", s.right).to_lowercase()),
                    ),
                    ("scope".into(), Json::Str(format!("{:?}", s.scope))),
                    // E608: the scope as `/shares/issue` takes it, and
                    // whether the share still gives what the owner sees.
                    ("scope_text".into(), Json::Str(scope_text(&s.scope))),
                    ("expires".into(), Json::Num(s.expires as f64)),
                    ("expired".into(), Json::Bool(st.expired)),
                    ("behind".into(), Json::Bool(st.behind)),
                    ("changed".into(), Json::Bool(st.changed)),
                ])
            })
            .collect();
        ok_json(Json::Arr(shares))
    }

    /// E608: the owner's page of the project's shares: who has what, until
    /// when, whether each still gives the current version, and for a
    /// section share the text its ranges give; revoke, and issue or issue
    /// again from a form.
    fn shares_page(&self, p: &Project) -> Response {
        let mut l = p.live.lock().unwrap();
        let states = match share_states(&mut l) {
            Ok(r) => r,
            Err(e) => return Response::text(500, e),
        };
        let at = now();
        let mut rows = String::new();
        let mut to: Vec<String> = Vec::new();
        for st in &states {
            let s = &st.share;
            if !to.contains(&s.to) {
                to.push(s.to.clone());
            }
            let right = format!("{:?}", s.right).to_lowercase();
            let scope = scope_text(&s.scope);
            let state = if st.expired {
                "expired"
            } else if st.changed {
                "its file changed: these ranges cover other bytes now"
            } else if st.behind {
                "gives an older version; issue again for the current one"
            } else {
                "current"
            };
            let mut gives = String::new();
            if let Scope::Section { path, id, ranges } = &s.scope {
                let now_id = match home_head(&l).ok().flatten() {
                    Some(h) if st.changed => match stat_at(&mut l, h, path) {
                        Ok(Some((Kind::File, i))) => Some(i),
                        _ => None,
                    },
                    _ => None,
                };
                let mut line = |label: &str, id: &Id| {
                    let mut bytes = Vec::new();
                    for r in ranges {
                        if let Ok((b, _)) = l.repo.read_range(id, r.start, r.end - r.start) {
                            bytes.extend(b);
                        }
                    }
                    gives.push_str(&format!(
                        "<div class=ev>{label}: {}</div>",
                        http::esc(&preview(&bytes))
                    ));
                };
                line("gives", id);
                if let Some(i) = now_id {
                    line("issued again now, would give", &i);
                }
            }
            let data = |k: &str, v: &str| format!(" data-{k}=\"{}\"", http::esc(v));
            rows.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td><code>{}</code>{gives}</td><td>{}</td><td>{}</td><td>{}</td>\
                 <td><button onclick=\"edit(this)\"{}{}{}{}>Edit</button> \
                 <button onclick=\"revoke(this.dataset.name)\"{}>Revoke</button></td></tr>",
                http::esc(&s.name),
                http::esc(&s.to),
                http::esc(&scope),
                http::esc(&right),
                http::esc(&expiry(s.expires, at)),
                http::esc(state),
                data("name", &s.name),
                data("to", &s.to),
                data("scope", &scope),
                data("right", &right),
                data("name", &s.name),
            ));
        }
        let table = if rows.is_empty() {
            "<p>No shares yet.</p>".to_string()
        } else {
            format!(
                "<table><tr><th>name</th><th>to</th><th>scope</th><th>right</th><th>expires</th>\
                 <th>state</th><th></th></tr>{rows}</table>"
            )
        };
        let projects: String = to
            .iter()
            .map(|t| format!("<option value=\"{}\">", http::esc(t)))
            .collect();
        let body = format!(
            "<p class=s>A share gives another project of this host part of this one, as it was when \
             the share was issued. Issuing a name again replaces that share.</p>{table}\
             <h2>Issue a share</h2><form id=issue onsubmit=\"issue(this); return false\">\
             <p><label>name <input name=name required pattern=\"[a-z0-9-]+\"></label> \
             <label>to <input name=to required list=to-projects></label><datalist id=to-projects>{projects}</datalist> \
             <label>right <select name=right><option>read<option>propose<option>merge</select></label> \
             <label>for <select name=expires><option value=3600>1 hour<option value=86400 selected>1 day\
             <option value=604800>7 days<option value=2592000>30 days</select></label></p>\
             <p><label>scope <input name=scope required size=48 \
             placeholder=\"path:docs, section:data.csv@0-120, fragments:ID, records:A..B\"></label> \
             <button>Issue</button></p></form><script>{SHARES_SCRIPT}</script>"
        );
        drop(l);
        let page = ui::with_owner(true, || ui::hosted(|| ui::page("Shares", &body)));
        Response::new(200).body("text/html; charset=utf-8", page)
    }

    fn issue(&self, p: &Project, req: &Request) -> Response {
        let r = (|| -> Result<Response, String> {
            let param = |k: &str| req.param(k).ok_or(format!("missing {k}="));
            let name = param("name")?;
            if !valid_name(&name) {
                return Err("a share name is a-z, 0-9 and -".into());
            }
            let to = param("to")?;
            if to == p.name || !self.projects.contains_key(&to) {
                return Err(format!("no other project {to}"));
            }
            let right = match param("right")?.as_str() {
                "read" => Right::Read,
                "propose" => Right::Propose,
                "merge" => Right::Merge,
                _ => return Err("right is read, propose or merge".into()),
            };
            let secs: u64 = param("expires")?
                .parse()
                .map_err(|_| "expires=SECONDS from now")?;
            let mut l = p.live.lock().unwrap();
            l.flush(true)?;
            // E580: the project's own ref, never a draft that is open.
            let commit = home_head(&l)?.ok_or("the project has no commit yet")?;
            // E582: a waiting proposal stays with the project it came from.
            let waiting = waiting_proposal(&mut l, &name)?;
            let same = l.repo.share_named(&name).map_err(|e| e.to_string())?;
            if waiting && same.as_ref().is_none_or(|s| s.to != to) {
                return Ok(Response::text(
                    409,
                    format!("a proposal waits on {name}; accept or reject it first"),
                ));
            }
            let scope = parse_scope(&mut l, &param("scope")?, commit)?;
            // E608: issuing a section share again after its file changed
            // would give the same byte ranges of the new version, which may
            // be other rows; say so unless the owner has checked them.
            if let (Scope::Section { path, id, .. }, Some(old)) = (&scope, &same)
                && let Scope::Section {
                    path: was, id: had, ..
                } = &old.scope
                && was == path
                && had != id
                && req.param("checked").as_deref() != Some("1")
            {
                return Ok(Response::text(
                    409,
                    format!(
                        "{path} changed since {name} was issued: the same byte ranges now \
                         cover other bytes. Check what they give on the shares page, then \
                         issue with checked=1."
                    ),
                ));
            }
            let share = Share {
                name,
                from: p.name.clone(),
                to,
                commit,
                scope,
                right,
                expires: now().saturating_add(secs),
            };
            let tag = l
                .repo
                .share_issue(&share, &p.key)
                .map_err(|e| e.to_string())?;
            l.log(format!("shared {} with {}", share.name, share.to));
            Ok(ok_json(Json::Obj(vec![
                ("name".into(), Json::Str(share.name)),
                ("commit".into(), Json::Str(commit.to_hex())),
                ("tag".into(), Json::Str(Id::from_bytes(tag).to_hex())),
            ])))
        })();
        r.unwrap_or_else(|e| Response::text(400, e))
    }

    /// E582: the project's proposal branches, for its owner to review.
    fn proposals(&self, p: &Project) -> Response {
        let mut l = p.live.lock().unwrap();
        let r = (|| -> Result<Vec<Json>, String> {
            l.flush(true)?;
            let home =
                ikam_kernel::Store::get_ref(l.repo.store(), &l.home).map_err(|e| e.to_string())?;
            let rows = l.repo.share_proposals().map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for (name, head) in rows {
                let to = l
                    .repo
                    .share_named(&name)
                    .map_err(|e| e.to_string())?
                    .map(|s| s.to);
                let base = match home {
                    Some(h) => l.repo.merge_base(head, h).map_err(|e| e.to_string())?,
                    None => None,
                };
                let tree = |l: &Live, c: Option<Id>| -> Result<Option<Id>, String> {
                    match c {
                        Some(c) => match l.repo.get(&c).map_err(|e| e.to_string())? {
                            ikam_kernel::Object::Commit(c) => Ok(Some(c.tree)),
                            _ => Err("a proposal ref names no commit".into()),
                        },
                        None => Ok(None),
                    }
                };
                let (a, b) = (tree(&l, base)?, tree(&l, Some(head))?);
                let mut paths = Vec::new();
                l.diff(a, b, "", &mut paths)?;
                out.push(Json::Obj(vec![
                    ("name".into(), Json::Str(name)),
                    ("to".into(), to.map_or(Json::Null, Json::Str)),
                    ("head".into(), Json::Str(head.to_hex())),
                    ("waiting".into(), Json::Bool(base != Some(head))),
                    (
                        "paths".into(),
                        Json::Arr(paths.into_iter().map(Json::Str).collect()),
                    ),
                ]));
            }
            Ok(out)
        })();
        match r {
            Ok(rows) => ok_json(Json::Arr(rows)),
            Err(e) => Response::text(500, e),
        }
    }

    /// E582: the shares other projects issued to `p` that it may use now.
    /// Each source is locked in turn, never two at once.
    ///
    /// E613: every other project is opened, so one held by a long job (a
    /// repack, a commit) would hold this answer until the job ends, though
    /// it may share nothing with `p`. The other projects get
    /// `INBOUND_WAIT` in all; if one is still busy the answer is 503 with
    /// `Retry-After`, naming no project, rather than a list that silently
    /// leaves its shares out.
    fn inbound(&self, p: &Project) -> Response {
        let until = std::time::Instant::now() + INBOUND_WAIT;
        let mut out = Vec::new();
        for s in self.projects.values().filter(|s| s.name != p.name) {
            let Some(mut sl) = lock_until(&s.live, until) else {
                return Response::text(503, "another project is busy; try again shortly")
                    .with("Retry-After", "5");
            };
            let rows = match sl.repo.shares() {
                Ok(r) => r,
                Err(e) => return Response::text(500, e.to_string()),
            };
            for share in rows.iter().filter_map(|(_, b)| Share::decode(b)) {
                if share.to != p.name
                    || checked(&mut sl, s, &share.name, &p.name, Right::Read).is_none()
                {
                    continue;
                }
                out.push(Json::Obj(vec![
                    ("from".into(), Json::Str(s.name.clone())),
                    ("name".into(), Json::Str(share.name)),
                    (
                        "right".into(),
                        Json::Str(format!("{:?}", share.right).to_lowercase()),
                    ),
                    ("scope".into(), Json::Str(format!("{:?}", share.scope))),
                    ("expires".into(), Json::Num(share.expires as f64)),
                ]));
            }
        }
        ok_json(Json::Arr(out))
    }

    /// Merge the proposal branch of share `name` into the source project.
    fn accept(&self, p: &Project, req: &Request) -> Response {
        let name = req.param("name").unwrap_or_default();
        let mut l = p.live.lock().unwrap();
        if let Err(e) = l.flush(true) {
            return Response::text(500, e);
        }
        let branch = format!("proposals/{name}");
        if l.repo.resolve(&branch).is_err() {
            return Response::text(404, "no such proposal");
        }
        let into = l.home.clone();
        let msg = format!("accept proposal {name}");
        // E590: an accepted proposal names the owner who accepted it.
        let msg = l.signed(&msg, &live::caller().into_iter().collect::<Vec<_>>());
        let out = l.repo.merge_with(&into, &branch, &msg, merge_options(req));
        let _ = l.sync();
        merged(out.map_err(|e| e.to_string()))
    }

    /// `/from/SOURCE/SHARE/ACTION` on the receiving project `p`.
    fn from(&self, p: &Project, role: Role, req: &Request, rest: &str) -> Response {
        let mut parts = rest.splitn(3, '/');
        let (Some(src), Some(name), Some(action)) = (parts.next(), parts.next(), parts.next())
        else {
            return no_share();
        };
        let Some(s) = self.projects.get(src).filter(|s| s.name != p.name) else {
            return no_share();
        };
        if let Some(r) = throttled(s, p) {
            return r;
        }
        let need = match (req.method.as_str(), action) {
            ("POST", "propose") => (Role::Write, Right::Propose),
            ("POST", "merge") => (Role::Owner, Right::Merge),
            ("GET" | "HEAD", _) => (Role::Read, Right::Read),
            _ => return Response::text(405, "method not allowed"),
        };
        if role < need.0 {
            return Response::text(403, "this user may not do that through a share");
        }
        // E593: a caller limited to some paths writes only those, here.
        if need.1 == Right::Propose && live::write_limited() {
            return Response::text(
                403,
                format!("{}: it may not propose to another project", live::OUTSIDE),
            );
        }
        if need.1 == Right::Merge {
            return self.merge(s, p, name, req);
        }
        let mut sl = s.live.lock().unwrap();
        let share = match checked(&mut sl, s, name, &p.name, need.1) {
            Some(share) => share,
            None => return no_share(),
        };
        let refused = |e: Refused| match e {
            Refused::Store(e) => Response::text(500, e),
            _ => no_share(),
        };
        if action == "rank" {
            return match &s.ranked {
                Some(cache) => rank(&mut sl, cache, &share, req).unwrap_or_else(refused),
                None => no_share(),
            };
        }
        // E590: a proposal names its caller, with the project they are in,
        // when the source's commits name who made them.
        let proposal = sl.signed(
            &format!("proposal from {} through {name}", p.name),
            &live::caller()
                .map(|c| format!("{c} in {}", p.name))
                .into_iter()
                .collect::<Vec<_>>(),
        );
        let repo = &mut sl.repo;
        if let Some(r) = share_get(repo, &share, action, req) {
            return r.unwrap_or_else(refused);
        }
        let r = match action {
            "propose" => {
                // E581: the proposal is written into the source, so the
                // source's limits hold for it.
                if s.max_body.is_some_and(|m| req.body.len() > m) {
                    return Response::text(413, "body too large for that project");
                }
                if !sl.has_room(req.body.len()) {
                    return Response::text(507, "that project's store is full");
                }
                let repo = &mut sl.repo;
                let path = live::norm(&req.param("path").unwrap_or_default());
                repo.share_propose(&share, &[(path, req.body.clone())], &proposal)
                    .map(|_| Response::text(200, format!("proposed on proposals/{name}")))
            }
            _ => return no_share(),
        };
        r.unwrap_or_else(refused)
    }

    /// Merge share `name` of `s` into `p`, holding both projects (E600:
    /// taken by [`lock_both`], so neither waits on the other's work).
    fn merge(&self, s: &Project, p: &Project, name: &str, req: &Request) -> Response {
        let (mut sl, mut pl) = lock_both(&s.live, &p.live);
        let Some(share) = checked(&mut sl, s, name, &p.name, Right::Merge) else {
            return no_share();
        };
        if let Err(e) = pl.flush(true) {
            return Response::text(500, e);
        }
        let into = req.param("into").unwrap_or_else(|| pl.home.clone());
        if reserved_ref(&into) {
            return Response::text(400, "that ref is kept for shares");
        }
        match sl.repo.share_import_bytes(&share) {
            Ok(n) if !pl.has_room(n) => {
                return Response::text(507, "this project's store is full");
            }
            Ok(_) => {}
            Err(Refused::NotMergeable) => {
                return Response::text(409, "this kind of scope can be read but not merged");
            }
            Err(Refused::Store(e)) => return Response::text(500, e),
            Err(_) => return no_share(),
        }
        // E598: `at=FOLDER` puts what the share brings under that folder.
        let at = live::norm(&req.param("at").unwrap_or_default());
        if !at.is_empty() {
            if ikam_kernel::worktree::split_path(&at).is_err() {
                return Response::text(400, "at= is a folder in this project, such as from/acme");
            }
            if matches!(share.scope, Scope::Records { .. }) {
                return Response::text(
                    400,
                    "a records share goes to the project's records: leave at= out",
                );
            }
        }
        let msg = if at.is_empty() {
            format!("merge {name} from {}", s.name)
        } else {
            format!("merge {name} from {} at {at}", s.name)
        };
        // E590: a merge is whoever asked for it.
        let msg = pl.signed(&msg, &live::caller().into_iter().collect::<Vec<_>>());
        let opts = merge_options(req);
        let out = import_share_at(&mut sl.repo, &share, &mut pl.repo, &into, &msg, opts, &at);
        let _ = pl.sync();
        match out {
            Ok(m) => merged(Ok(m)),
            Err(Refused::NotMergeable) => {
                Response::text(409, "this kind of scope can be read but not merged")
            }
            Err(Refused::Store(e)) => Response::text(500, e),
            Err(_) => no_share(),
        }
    }
}

/// E416: `GET /from/SOURCE/SHARE/rank` on a folder share, after its check:
/// the scope's files at the share's commit ranked for `q` (and `vector`),
/// with BM25 over those files alone. Any other scope is refused (404).
fn rank(l: &mut Live, cache: &Ranked, share: &Share, req: &Request) -> Result<Response, Refused> {
    if !matches!(share.scope, Scope::Path(_)) {
        return Err(Refused::Outside);
    }
    let q = req.param("q").unwrap_or_default();
    let k = match req.param("k").map(|k| k.parse::<usize>()) {
        None => 10,
        Some(Ok(k)) => k.clamp(1, 1000),
        Some(Err(_)) => return Ok(Response::text(400, "k=N")),
    };
    let vector: Option<Vec<f32>> = match req.param("vector").filter(|v| !v.is_empty()) {
        None => None,
        Some(v) => match v
            .split(',')
            .map(|x| x.trim().parse::<f32>())
            .collect::<Result<Vec<f32>, _>>()
        {
            Ok(v) if v.iter().all(|x| x.is_finite()) => Some(v),
            _ => return Ok(Response::text(400, "vector=X,Y,.. (finite numbers)")),
        },
    };
    let fuse = match (req.param("fuse").as_deref(), req.param("alpha")) {
        (Some("rrf"), _) => live::Fuse::Rrf,
        (Some("convex") | None, None) => live::Fuse::Convex(ikam_kernel::fusion::DEFAULT_ALPHA),
        (Some("convex") | None, Some(a)) => match a.parse::<f32>() {
            Ok(a) if (0.0..=1.0).contains(&a) => live::Fuse::Convex(a),
            _ => return Ok(Response::text(400, "alpha is a number from 0 to 1")),
        },
        _ => return Ok(Response::text(400, "fuse is convex or rrf")),
    };
    let files: BTreeMap<String, Id> = l.repo.share_files(share)?.into_iter().collect();
    let key = share.encode();
    let found = {
        let c = cache.lock().unwrap();
        c.iter().find(|(k, _)| *k == key).map(|(_, i)| i.clone())
    };
    let index = match found {
        Some(i) => i,
        None => {
            let i = Arc::new(l.scope_index(&files).map_err(Refused::Store)?);
            let mut c = cache.lock().unwrap();
            if c.len() >= RANKED_SCOPES {
                c.pop_front();
            }
            c.push_back((key, i.clone()));
            i
        }
    };
    let empty = std::collections::HashMap::new();
    let (vectors, dim) = match &l.ranker {
        Some(r) => (&r.vectors, r.dim),
        None => (&empty, 0),
    };
    let hybrid = vector.is_some() && dim > 0;
    match live::rank_in(&index, &files, vectors, dim, &q, vector.as_deref(), k, fuse) {
        Ok(hits) => Ok(ok_json(Json::Obj(vec![
            ("hybrid".into(), Json::Bool(hybrid)),
            (
                "hits".into(),
                Json::Arr(
                    hits.into_iter()
                        .map(|(p, s)| Json::Arr(vec![Json::Str(p), Json::Num(s as f64)]))
                        .collect(),
                ),
            ),
        ]))),
        Err(e) => Ok(Response::text(400, e)),
    }
}

/// E580: the commit the project's own ref points at, whatever ref its
/// working tree is on.
fn home_head(l: &Live) -> Result<Option<Id>, String> {
    ikam_kernel::Store::get_ref(l.repo.store(), &l.home).map_err(|e| e.to_string())
}

/// E582: whether share `name` has a proposal branch not yet in the
/// project's ref.
fn waiting_proposal(l: &mut Live, name: &str) -> Result<bool, String> {
    let err = |e: ikam_kernel::Error| e.to_string();
    let store = l.repo.store();
    let Some(head) =
        ikam_kernel::Store::get_ref(store, &format!("proposals/{name}")).map_err(err)?
    else {
        return Ok(false);
    };
    let Some(home) = ikam_kernel::Store::get_ref(store, &l.home).map_err(err)? else {
        return Ok(true);
    };
    Ok(l.repo.merge_base(head, home).map_err(err)? != Some(head))
}

/// E580: the entry at `path` in `commit`'s tree.
fn stat_at(l: &mut Live, commit: Id, path: &str) -> Result<Option<(Kind, Id)>, String> {
    let mut cur = match l.repo.get(&commit).map_err(|e| e.to_string())? {
        ikam_kernel::Object::Commit(c) => (Kind::Tree, c.tree),
        _ => return Err("the project's ref names no commit".into()),
    };
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if cur.0 != Kind::Tree {
            return Ok(None);
        }
        match l.entries(&cur.1)?.iter().find(|e| e.name == part) {
            Some(e) => cur = (e.kind, e.id),
            None => return Ok(None),
        }
    }
    Ok(Some(cur))
}

/// E581: the source `s`'s rate for receiver `p`, when it sets one: a 429
/// once `p` has used it up.
fn throttled(s: &Project, p: &Project) -> Option<Response> {
    let (rate, buckets) = s.share_rate.as_ref()?;
    let at = std::time::Instant::now();
    let mut buckets = buckets.lock().unwrap();
    let b = buckets
        .entry(p.name.clone())
        .or_insert_with(|| Bucket::new(*rate, at));
    let wait = b.take(at).err()?;
    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
    Some(
        Response::text(429, "too many requests through that project's shares")
            .with("Retry-After", secs.to_string()),
    )
}

/// E600: both locks, never waiting for one while holding the other: wait
/// for one, try the other, and if it is held, let go and wait for that one
/// instead. Two merges in opposite directions cannot wait on each other,
/// and a project is not held while the other one finishes a long job (a
/// repack, a big search or draw): before, a merge took the two locks in
/// name order and held the first while it waited, so the receiver's own
/// readers waited for the source's job too.
fn lock_both<'a>(
    a: &'a Mutex<Live>,
    b: &'a Mutex<Live>,
) -> (
    std::sync::MutexGuard<'a, Live>,
    std::sync::MutexGuard<'a, Live>,
) {
    use std::sync::TryLockError;
    let mut a_first = true;
    loop {
        if a_first {
            let ga = a.lock().unwrap();
            match b.try_lock() {
                Ok(gb) => return (ga, gb),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(e)) => panic!("{e}"),
            }
        } else {
            let gb = b.lock().unwrap();
            match a.try_lock() {
                Ok(ga) => return (ga, gb),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(e)) => panic!("{e}"),
            }
        }
        a_first = !a_first;
        std::thread::yield_now();
    }
}

/// The logged share `name` of `s`, if it lets project `to` use `right` now.
fn checked(l: &mut Live, s: &Project, name: &str, to: &str, right: Right) -> Option<Share> {
    let share = l.repo.share_named(name).ok()??;
    if share.from != s.name {
        return None;
    }
    let tag = share.seal(&s.key);
    l.repo
        .share_check(&share, &tag, &s.key, to, right, now())
        .ok()?;
    Some(share)
}

fn merged(out: Result<Merged, String>) -> Response {
    match out {
        Ok(Merged::UpToDate) => Response::text(200, "up to date"),
        Ok(Merged::FastForward(c)) | Ok(Merged::Commit(c)) => {
            Response::text(200, format!("merged as {}", c.to_hex()))
        }
        Ok(Merged::Conflicts(c)) => Response::text(
            409,
            c.iter()
                .map(|c| format!("conflict: {c:?}\n"))
                .collect::<String>(),
        ),
        Err(e) => Response::text(500, e),
    }
}

/// E417 (off): `lines=1` on a merge or an accept merges a file both sides
/// changed line by line; without it, any such file is a conflict.
fn merge_options(req: &Request) -> MergeOptions {
    MergeOptions {
        lines: req.param("lines").as_deref() == Some("1"),
    }
}

/// `A-B` as the byte range A..B.
fn parse_range(s: &str) -> Option<std::ops::Range<u64>> {
    let (a, b) = s.split_once('-')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a <= b).then_some(a..b)
}

/// A share's read actions (`files`, `read`, `search`, `records`,
/// `content`, `fragment`, `nodes`) on `share`; none for another action.
fn share_get(
    repo: &mut ikam_kernel::Repo<ikam_kernel::FsStore>,
    share: &Share,
    action: &str,
    req: &Request,
) -> Option<Result<Response, Refused>> {
    Some(match action {
        "files" => repo.share_files(share).map(|f| {
            ok_json(Json::Arr(
                f.into_iter().map(|(p, _)| Json::Str(p)).collect(),
            ))
        }),
        "read" => {
            let path = live::norm(&req.param("path").unwrap_or_default());
            let range = match req.param("range").map(|r| parse_range(&r)) {
                Some(Some(r)) => Some(r),
                Some(None) => return Some(Ok(Response::text(400, "range=START-END"))),
                None => None,
            };
            repo.share_read(share, &path, range)
                .map(|b| Response::new(200).body("application/octet-stream", b))
        }
        "search" => {
            let q = req.param("q").unwrap_or_default();
            repo.share_search(share, q.as_bytes())
                .map(|h| ok_json(Json::Arr(h.into_iter().map(Json::Str).collect())))
        }
        "records" => {
            let start = req.param("start").unwrap_or_default();
            let end = req.param("end").filter(|e| !e.is_empty());
            repo.share_records(share, &start, end.as_deref())
                .map(|rows| {
                    ok_json(Json::Arr(
                        rows.into_iter()
                            .map(|(k, v)| Json::Arr(vec![Json::Str(k), crate::json::value(&v)]))
                            .collect(),
                    ))
                })
        }
        "content" => match req.param("id").and_then(|i| i.parse::<Id>().ok()) {
            Some(id) => repo
                .share_content(share, &id)
                .map(|b| Response::new(200).body("application/octet-stream", b)),
            None => Ok(Response::text(400, "id=HEX")),
        },
        "fragment" => match req.param("id").and_then(|i| i.parse::<Id>().ok()) {
            Some(id) => repo
                .share_fragment(share, &id)
                .map(|b| Response::new(200).body("application/octet-stream", b)),
            None => Ok(Response::text(400, "id=HEX")),
        },
        "nodes" => {
            let prefix = req.param("prefix").unwrap_or_default();
            repo.share_nodes(share, &prefix).map(|n| {
                ok_json(Json::Arr(
                    n.into_iter().map(|n| Json::Str(n.label)).collect(),
                ))
            })
        }
        _ => return None,
    })
}

/// E599: a request with a scoped token: `GET /scope/ACTION`, a share's read
/// actions over the token's scope, read in the project's last commit (a
/// section is the file as last saved). Every other request is refused, so
/// the token reaches no file, page or tool outside its scope.
fn scoped(p: &Project, spec: &str, req: &Request) -> Response {
    let refuse = || {
        Response::text(
            403,
            "this token reads only its scope: GET /scope/files, read, search, records, \
             content, fragment or nodes",
        )
    };
    let Some(action) = req.path.strip_prefix("/scope/") else {
        return refuse();
    };
    if !matches!(req.method.as_str(), "GET" | "HEAD") {
        return refuse();
    }
    let outside = || Response::text(404, "not in this token's scope");
    let mut l = p.live.lock().unwrap();
    // E580: the project's own ref, never a draft that is open.
    let commit = match home_head(&l) {
        Ok(Some(c)) => c,
        Ok(None) => return outside(),
        Err(e) => return Response::text(500, e),
    };
    // A section is pinned to its file in that commit (E580's parse_scope).
    let scope = match parse_scope(&mut l, spec, commit) {
        Ok(scope) => scope,
        Err(_) => return outside(),
    };
    let share = Share {
        name: "scope".into(),
        from: p.name.clone(),
        to: p.name.clone(),
        commit,
        scope,
        right: Right::Read,
        expires: u64::MAX,
    };
    match share_get(&mut l.repo, &share, action, req) {
        Some(Ok(r)) => r,
        Some(Err(Refused::Store(e))) => Response::text(500, e),
        Some(Err(_)) | None => outside(),
    }
}

/// `commit` is the commit the share pins: a section's file is the one there
/// (E580), not the working tree's.
fn parse_scope(l: &mut Live, s: &str, commit: Id) -> Result<Scope, String> {
    let (kind, rest) = s.split_once(':').ok_or("scope is KIND:VALUE")?;
    Ok(match kind {
        "path" => Scope::Path(live::norm(rest)),
        "section" => {
            let (path, ranges) = rest.split_once('@').ok_or("section:PATH@A-B,..")?;
            let path = live::norm(path);
            let id = match stat_at(l, commit, &path)? {
                Some((Kind::File, id)) => id,
                _ => return Err(format!("no file {path}")),
            };
            let ranges = ranges
                .split(',')
                .map(parse_range)
                .collect::<Option<Vec<_>>>()
                .ok_or("section:PATH@A-B,..")?;
            Scope::Section { path, id, ranges }
        }
        "fragments" => Scope::Fragments(
            rest.split(',')
                .map(|i| i.parse::<Id>().map_err(|_| format!("not an id: {i}")))
                .collect::<Result<_, _>>()?,
        ),
        "records" | "records-content" => {
            let (start, end) = rest.split_once("..").ok_or("records:START..END")?;
            Scope::Records {
                start: start.into(),
                end: (!end.is_empty()).then(|| end.into()),
                content: kind == "records-content",
            }
        }
        "graph" => {
            let (path, prefix) = rest.split_once(':').ok_or("graph:PATH:PREFIX")?;
            Scope::Graph {
                path: live::norm(path),
                prefix: prefix.into(),
            }
        }
        _ => {
            return Err(
                "scope kinds: path, section, fragments, records, records-content, graph".into(),
            );
        }
    })
}

/// E585: the process's open-files limit (soft), first raised to `want`
/// (no higher than the hard limit) when given; none where it cannot be read.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[allow(clippy::unnecessary_cast)] // rlim_t is not u64 everywhere
fn open_files(want: Option<u64>) -> Option<u64> {
    let mut r = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit on this process, with a valid struct.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
            return None;
        }
        if let Some(w) = want {
            let w = (w as libc::rlim_t).min(r.rlim_max);
            if w > r.rlim_cur {
                let raised = libc::rlimit {
                    rlim_cur: w,
                    rlim_max: r.rlim_max,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                    r.rlim_cur = w;
                }
            }
        }
    }
    Some(r.rlim_cur as u64)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn open_files(_: Option<u64>) -> Option<u64> {
    None
}

/// E585: the files a connection holds (its socket, and the copy its
/// answers are written through).
const FILES_PER_CONN: u64 = 2;
/// E585: files kept for the projects' stores and logs.
const FILES_KEPT: u64 = 64;

/// E585: a warning when the open-files limit leaves fewer connections
/// than `max-conns` asks for, or none is set: past the limit, new
/// connections fail and so do every project's commits.
fn files_warning(files: Option<u64>, max_conns: Option<usize>) -> Option<String> {
    let files = files?;
    let room = files.saturating_sub(FILES_KEPT) / FILES_PER_CONN;
    match max_conns {
        Some(m) if (m as u64) <= room => None,
        Some(m) => Some(format!(
            "max-conns {m} is more than the open-files limit ({files}) leaves room for (about {room}); lower it, or raise the limit with open-files N"
        )),
        None => Some(format!(
            "the open-files limit ({files}) leaves room for about {room} connections and no max-conns is set: past that, every project's requests and commits fail; set max-conns {room} or lower"
        )),
    }
}

/// E601 (`reload-auth SECS`): reads the config file every `every` and, when
/// its text changed, gives the projects its users and tokens.
struct AuthWatch {
    file: String,
    seen: String,
    every: Duration,
    last: Instant,
}

impl AuthWatch {
    fn new(file: &str, text: String, every: Duration) -> AuthWatch {
        AuthWatch {
            file: file.to_string(),
            seen: text,
            every,
            last: Instant::now(),
        }
    }

    /// Reads the file if `every` has passed; what happened, if anything.
    fn tick(&mut self, host: &Host, now: Instant) -> Option<Result<usize, String>> {
        if now.duration_since(self.last) < self.every {
            return None;
        }
        self.last = now;
        let text = match std::fs::read_to_string(&self.file) {
            Ok(t) if t != self.seen => t,
            Ok(_) => return None,
            Err(e) => {
                let e = format!("{}: {e}", self.file);
                say!("{} config not read again: {e}", live::stamp());
                return Some(Err(e));
            }
        };
        self.seen = text;
        let r = host.reload_access(&self.seen);
        match &r {
            Ok(n) => say!(
                "{} users and tokens read again: {n} projects changed",
                live::stamp()
            ),
            Err(e) => say!(
                "{} config not read again, users and tokens stay as they were: {e}",
                live::stamp()
            ),
        }
        Some(r)
    }
}

/// E608: one issued share, with what its owner needs to see of it.
struct ShareState {
    share: Share,
    expired: bool,
    /// The project has commits since the share's, so it gives an older
    /// version than the owner sees.
    behind: bool,
    /// A section share whose file is another version now: issued again,
    /// its ranges would cover other bytes.
    changed: bool,
}

fn share_states(l: &mut Live) -> Result<Vec<ShareState>, String> {
    let rows = l.repo.shares().map_err(|e| e.to_string())?;
    // E580: the project's own ref, never a draft that is open, as issuing
    // reads it.
    let head = home_head(l)?;
    let at = now();
    let mut out = Vec::new();
    for share in rows.iter().filter_map(|(_, b)| Share::decode(b)) {
        let changed = match (&share.scope, head) {
            (Scope::Section { path, id, .. }, Some(h)) => {
                !matches!(stat_at(l, h, path), Ok(Some((Kind::File, now))) if now == *id)
            }
            _ => false,
        };
        out.push(ShareState {
            expired: share.expires <= at,
            behind: head.is_some_and(|h| h != share.commit),
            changed,
            share,
        });
    }
    Ok(out)
}

/// E608: a scope as `/shares/issue` takes it.
fn scope_text(s: &Scope) -> String {
    let list = |v: Vec<String>| v.join(",");
    match s {
        Scope::Path(p) => format!("path:{p}"),
        Scope::Section { path, ranges, .. } => format!(
            "section:{path}@{}",
            list(
                ranges
                    .iter()
                    .map(|r| format!("{}-{}", r.start, r.end))
                    .collect()
            )
        ),
        Scope::Fragments(ids) => format!(
            "fragments:{}",
            list(ids.iter().map(|i| i.to_hex()).collect())
        ),
        Scope::Records {
            start,
            end,
            content,
        } => format!(
            "{}:{start}..{}",
            if *content {
                "records-content"
            } else {
                "records"
            },
            end.as_deref().unwrap_or("")
        ),
        Scope::Graph { path, prefix } => format!("graph:{path}:{prefix}"),
    }
}

/// E608: the first bytes a section gives, on one line.
fn preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out: String = text
        .chars()
        .take(160)
        .collect::<String>()
        .replace('\n', " ⏎ ");
    if text.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// E608: when a share ends, against now.
fn expiry(expires: u64, at: u64) -> String {
    let span = |s: u64| match s {
        s if s < 3600 => format!("{} min", s.div_ceil(60)),
        s if s < 2 * 86400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86400),
    };
    if expires > at {
        format!("in {}", span(expires - at))
    } else {
        format!("ended {} ago", span(at - expires))
    }
}

/// E608: the shares page's calls, with `X-Ikam` and the host's own message
/// on a refusal.
const SHARES_SCRIPT: &str = r#"
async function call(path) {
  const r = await fetch(path, {method: 'POST', headers: {'X-Ikam': '1'}});
  return [r.status, await r.text()];
}
async function revoke(name) {
  if (!confirm('Revoke ' + name + '? The other project loses it at once.')) return;
  const [s, t] = await call('shares/revoke?name=' + encodeURIComponent(name));
  if (s != 200) alert(t);
  location.reload();
}
function edit(b) {
  const f = document.getElementById('issue');
  for (const k of ['name', 'to', 'scope', 'right']) f[k].value = b.dataset[k];
  f.scope.focus();
}
async function issue(f, checked) {
  const q = new URLSearchParams();
  for (const k of ['name', 'to', 'scope', 'right', 'expires']) q.set(k, f[k].value);
  if (checked) q.set('checked', '1');
  const [s, t] = await call('shares/issue?' + q);
  if (s == 409 && !checked && confirm(t + '\n\nIssue it anyway?')) return issue(f, true);
  if (s != 200) { alert(t); return; }
  location.reload();
}
"#;

/// `ikam host --config FILE [--keep-on-hangup] [PORT]`: serve until stopped
/// (SIGTERM, SIGINT or SIGHUP; `--keep-on-hangup` ignores SIGHUP, E374).
pub fn host_cmd(args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if args.iter().any(|a| a == "--public") {
        return Err("ikam host has no --public: every request needs a project's user".into());
    }
    let keep_on_hangup = crate::take_switch(&mut args, "--keep-on-hangup");
    let file = crate::take_flag(&mut args, "--config")
        .ok_or("usage: ikam host --config FILE [--keep-on-hangup] [PORT]")?;
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
    let mut config = Config::parse(&text)?;
    if let Some(p) = args.first() {
        config.port = p.parse().map_err(|_| "PORT must be a number")?;
    }
    let (max_conns, idle) = (config.max_conns, config.idle);
    let want_files = config.open_files;
    let files = open_files(want_files);
    let host = Arc::new(Host::open(config)?);
    auth::catch_stop_signals(keep_on_hangup);
    {
        let host = host.clone();
        let mut watch = host
            .reload_auth
            .map(|every| AuthWatch::new(&file, text, every));
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                if let Some(w) = &mut watch {
                    w.tick(&host, Instant::now());
                }
                let stopping = auth::stopping();
                host.rerun_round(stopping);
                let failed = host.commit_round(stopping);
                if stopping {
                    say!("{} stopped ({})", live::stamp(), auth::stop_signal());
                    std::process::exit(failed as i32);
                }
            }
        });
    }
    let t = live::stamp();
    for p in host.projects.values() {
        say!("{t} project {}: {}", p.name, p.hosts.join(", "));
    }
    if !host.explorers.is_empty() {
        say!("{t} explorer: {}", host.explorers.join(", "));
    }
    say!("{t} host on 127.0.0.1:{}", host.port);
    if let (Some(w), Some(f)) = (want_files, files)
        && f < w
    {
        say!("{t} open-files {w}: the system allows {f}");
    }
    if let Some(w) = files_warning(files, max_conns) {
        say!("{t} {w}");
    }
    // Each project's body limit applies before its body is read: the
    // server asks for the limit of the project the Host header names. An
    // unknown host gets no body at all; its answer is 404 either way.
    let b = host.clone();
    let body_limit: &'static http::BodyLimit =
        Box::leak(Box::new(move |h: &str, path: &str| b.body_limit(h, path)));
    let k = host.clone();
    let conn_key: &'static http::ConnKey =
        Box::leak(Box::new(move |h: &str, path: &str| k.conn_key(h, path)));
    let limits = http::Limits {
        body_limit: Some(body_limit),
        max_conns,
        conn_key: Some(conn_key),
        idle: idle.unwrap_or(http::Limits::default().idle),
        ..http::Limits::default()
    };
    let port = host.port;
    let h = host.clone();
    http::serve(port, Arc::new(move |req| h.handle(req)), limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ikam-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn user(name: &str, pw: &str) -> String {
        Auth::line(name, pw).unwrap()
    }

    fn b64(s: &str) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let b = s.as_bytes();
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16
                | (*c.get(1).unwrap_or(&0) as u32) << 8
                | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    fn req(
        method: &str,
        host: &str,
        who: Option<(&str, &str)>,
        target: &str,
        body: &[u8],
    ) -> Request {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut headers = vec![("Host".to_string(), format!("{host}:8750"))];
        if let Some((u, p)) = who {
            headers.push((
                "Authorization".into(),
                format!("Basic {}", b64(&format!("{u}:{p}"))),
            ));
        }
        if method == "POST" {
            headers.push(("X-Ikam".into(), "1".into()));
        }
        Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers,
            body: body.to_vec(),
        }
    }

    /// Projects a and b, each with an owner, a writer and a reader, and c
    /// with an owner only; a holds public and private files.
    fn host(name: &str) -> (Host, Vec<PathBuf>) {
        host_with(name, "")
    }

    /// `host` with more config lines.
    fn host_with(name: &str, extra: &str) -> (Host, Vec<PathBuf>) {
        let dirs: Vec<PathBuf> = ["a", "b", "c"]
            .iter()
            .map(|p| dir(&format!("{name}-{p}")))
            .collect();
        let mut text = String::from("# test\nport 8750\n");
        for (p, d) in ["a", "b", "c"].iter().zip(&dirs) {
            text += &format!("project {p} {}\n", d.display());
            text += &format!("host {p} {p}.example-host\n");
            text += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
            if *p != "c" {
                text += &format!("user {p} write {}\n", user(&format!("{p}-writer"), "pw"));
                text += &format!("user {p} read {}\n", user(&format!("{p}-reader"), "pw"));
            }
        }
        text += "max-body c 1K\n";
        text += extra;
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            l.apply(vec![
                live::Op::Put("pub/one.md".into(), b"alpha shared\n".to_vec()),
                live::Op::Put("pub/two.md".into(), b"beta\n".to_vec()),
                live::Op::Put("priv/secret.md".into(), b"alpha private\n".to_vec()),
            ])
            .unwrap();
            l.flush(true).unwrap();
        }
        (h, dirs)
    }

    fn done(dirs: Vec<PathBuf>) {
        for d in dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn frame_ancestors_says_which_sites_may_frame_the_pages() {
        // E610: off, no answer says who may frame it; on, every answer of
        // every project and the explorer does, with nosniff once.
        let head = |r: &Response, k: &str| {
            r.headers
                .iter()
                .filter(|(h, _)| h.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        let (h, dirs) = host_with("frames-off", "");
        let r = h.handle(req(
            "GET",
            "a.example-host",
            Some(("a-owner", "pw")),
            "/",
            b"",
        ));
        assert_eq!(r.status, 200);
        assert!(
            head(&r, "Content-Security-Policy").is_empty()
                && head(&r, "X-Frame-Options").is_empty()
        );
        done(dirs);
        let (h, dirs) = host_with(
            "frames",
            "frame-ancestors 'none'\nexplorer explore.example-host\n",
        );
        let answers = [
            h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-owner", "pw")),
                "/",
                b"",
            )),
            h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-owner", "pw")),
                "/shares",
                b"",
            )),
            h.handle(req(
                "GET",
                "b.example-host",
                Some(("b-reader", "pw")),
                "/file?path=x",
                b"",
            )),
            h.handle(req("GET", "a.example-host", None, "/", b"")),
            h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-owner", "nope")),
                "/",
                b"",
            )),
            h.handle(req("GET", "zz.example-host", None, "/", b"")),
            h.handle(req(
                "GET",
                "explore.example-host",
                Some(("a-owner", "pw")),
                "/",
                b"",
            )),
            h.handle(req(
                "GET",
                "explore.example-host",
                Some(("a-owner", "pw")),
                "/p/a/",
                b"",
            )),
            h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-reader", "pw")),
                "/dav/pub/one.md",
                b"",
            )),
        ];
        for r in &answers {
            let csp = head(r, "Content-Security-Policy");
            assert!(
                csp.iter().any(|v| v == "frame-ancestors 'none'")
                    && head(r, "X-Frame-Options") == ["DENY"]
                    && head(r, "X-Content-Type-Options") == ["nosniff"],
                "{} {:?}",
                r.status,
                r.headers
            );
        }
        // WebDAV keeps its own sandbox policy beside the framing one.
        assert!(
            head(&answers[8], "Content-Security-Policy")
                .iter()
                .any(|v| v == "sandbox")
        );
        let statuses: Vec<u16> = answers.iter().map(|r| r.status).collect();
        assert_eq!(statuses, [200, 200, 404, 401, 401, 404, 200, 200, 200]);
        done(dirs);
        for (line, xfo) in [
            ("'self'", Some("SAMEORIGIN")),
            ("'self' https://*.example-host https:", None),
        ] {
            let (h, dirs) = host_with("frames-self", &format!("frame-ancestors {line}\n"));
            let r = h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-owner", "pw")),
                "/",
                b"",
            ));
            assert_eq!(
                head(&r, "Content-Security-Policy"),
                [format!("frame-ancestors {line}")]
            );
            assert_eq!(head(&r, "X-Frame-Options").first().map(String::as_str), xfo);
            done(dirs);
        }
        for bad in [
            "frame-ancestors",
            "frame-ancestors 'none' 'self'",
            "frame-ancestors https://x;script-src",
            "frame-ancestors https://a,b",
            "frame-ancestors example-host",
            "frame-ancestors 'unsafe-inline'",
            "frame-ancestors ftp://example-host",
            "frame-ancestors https://",
        ] {
            let err = Config::parse(bad).err().unwrap_or_default();
            assert!(err.contains("frame-ancestors 'none'"), "{bad}: {err}");
        }
    }

    const OA: Option<(&str, &str)> = Some(("a-owner", "pw"));
    const OB: Option<(&str, &str)> = Some(("b-owner", "pw"));

    /// E589: the owner's calls stay the owner's however their path is
    /// spelled; the pages read `//api/gc` as `/api/gc`, and so do the checks.
    #[test]
    fn owner_only_calls_hold_under_any_spelling_of_their_path() {
        let (h, dirs) = host_with("slashes", "explorer explore.example-host\n");
        let r = |m: &str, host: &str, who: &str, path: &str, body: &str| {
            h.handle(req(m, host, Some((who, "pw")), path, body.as_bytes()))
                .status
        };
        let a = "a.example-host";
        for path in [
            "//api/gc",
            "//api/fsck",
            "///api/repack",
            "/api//fsck",
            "//api/tool/draft_promote",
            "//api//tool//draft_promote",
        ] {
            assert_eq!(r("POST", a, "a-writer", path, ""), 403, "{path}");
            assert_eq!(r("POST", a, "a-reader", path, ""), 403, "{path}");
        }
        let e = "explore.example-host";
        for path in ["/p/a//api/fsck", "//p/a/api/gc", "/p//a/api/fsck"] {
            assert_eq!(r("POST", e, "a-writer", path, ""), 403, "{path}");
        }
        assert_eq!(r("POST", a, "a-owner", "//api/fsck", ""), 200);
        assert_eq!(r("POST", e, "a-owner", "/p/a//api/fsck", ""), 200);
        // A writer's own calls still work when spelled so.
        assert_eq!(r("PUT", a, "a-writer", "//dav//pub/three.md", "c"), 201);
        assert_eq!(r("GET", a, "a-reader", "/dav/pub/three.md", ""), 200);
        assert_eq!(one_slash("//a///b/"), "/a/b/");
        done(dirs);
    }

    #[test]
    fn attributed_commits_name_who_made_their_edits() {
        // E590: with `attribute a`, a's commits name their callers and a
        // caller cannot name another; b, without it, is as before.
        let (line, secret) = crate::tokens::make().unwrap();
        let id = line.split(':').next().unwrap().to_string();
        let (h, dirs) = host_with("attribute", &format!("attribute a\ntoken a write {line}\n"));
        let call = |host: &str, who: &str, method: &str, path: &str, body: &[u8]| {
            let r = h.handle(req(method, host, Some((who, "pw")), path, body));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        let last = |p: &str| {
            let mut l = h.projects[p].live.lock().unwrap();
            l.history(1).unwrap().remove(0).1
        };
        // A writer's save waits; the owner's commit through the tools takes it
        // and says so.
        let a = "a.localhost";
        assert_eq!(call(a, "a-writer", "PUT", "/dav/pub/w.md", b"w\n").0, 201);
        let (st, text) = call(
            a,
            "a-owner",
            "POST",
            "/api/tool/commit",
            br#"{"message":"owner tidies"}"#,
        );
        assert_eq!(st, 200, "{text}");
        assert!(text.contains("also holds edits by a-writer"), "{text}");
        assert_eq!(last("a"), "owner tidies\n\nChanged-by: a-writer");
        // A message naming someone else is refused and nothing is committed.
        assert_eq!(
            call(
                a,
                "a-writer",
                "POST",
                "/api/tool/write",
                br#"{"path":"pub/x.md","content":"x"}"#
            )
            .0,
            200
        );
        let (_, text) = call(
            a,
            "a-writer",
            "POST",
            "/api/tool/commit",
            br#"{"message":"raise it\n\nchanged-by: a-owner"}"#,
        );
        assert!(text.contains("may not have a Changed-by: line"), "{text}");
        assert_eq!(h.projects["a"].live.lock().unwrap().pending(), 1);
        let (_, text) = call(
            a,
            "a-writer",
            "POST",
            "/api/tool/commit",
            br#"{"message":"raise it"}"#,
        );
        assert!(!text.contains("also holds"), "{text}");
        assert_eq!(last("a"), "raise it\n\nChanged-by: a-writer");
        let (_, text) = call(a, "a-reader", "GET", "/api/tool/history?limit=2", b"");
        assert!(text.contains("raise it [changed by a-writer]"), "{text}");
        let (_, page) = call(a, "a-reader", "GET", "/log", b"");
        assert!(page.contains("<p>changed by a-writer</p>"), "{page}");
        // Two callers in one timed commit, a token among them.
        let mut r = req("PUT", a, None, "/dav/pub/t.md", b"t\n");
        r.headers
            .push(("Authorization".into(), format!("Bearer {secret}")));
        assert_eq!(h.handle(r).status, 201);
        call(a, "a-owner", "PUT", "/dav/pub/o.md", b"o\n");
        h.projects["a"].live.lock().unwrap().flush(true).unwrap();
        assert_eq!(
            last("a"),
            format!("live: 2 change(s)\n\nChanged-by: token {id}\nChanged-by: a-owner")
        );
        // A proposal from b names its caller and project; accepting names
        // the owner who accepted.
        call(
            a,
            "a-owner",
            "POST",
            "/shares/issue?name=p&to=b&scope=path:pub&right=propose&expires=600",
            b"",
        );
        let (st, text) = call(
            "b.localhost",
            "b-writer",
            "POST",
            "/from/a/p/propose?path=pub/two.md",
            b"beta, edited\n",
        );
        assert_eq!(st, 200, "{text}");
        {
            let l = h.projects["a"].live.lock().unwrap();
            let tip = l.repo.resolve("proposals/p").unwrap();
            let msg = l.repo.log(tip).unwrap().remove(0).1.message;
            assert_eq!(
                msg,
                "proposal from b through p\n\nChanged-by: b-writer in b"
            );
        }
        // a moves on, so accepting makes a merge commit.
        call(a, "a-writer", "PUT", "/dav/pub/one.md", b"alpha, moved\n");
        h.projects["a"].live.lock().unwrap().flush(true).unwrap();
        assert_eq!(
            call(a, "a-owner", "POST", "/shares/accept?name=p", b"").0,
            200
        );
        assert_eq!(
            last("a"),
            "accept proposal p\n\nChanged-by: a-owner",
            "{}",
            last("a")
        );
        // b names no one, and takes a message with such a line as it is.
        let b = "b.localhost";
        call(b, "b-writer", "PUT", "/dav/w.md", b"w\n");
        let (_, text) = call(
            b,
            "b-owner",
            "POST",
            "/api/tool/commit",
            br#"{"message":"plain\n\nChanged-by: someone"}"#,
        );
        assert!(!text.contains("also holds"), "{text}");
        assert_eq!(last("b"), "plain\n\nChanged-by: someone");
        let (_, text) = call(b, "b-reader", "GET", "/api/tool/history?limit=1", b"");
        assert!(!text.contains("[changed by"), "{text}");
        done(dirs);
    }

    #[test]
    fn a_journaled_project_keeps_what_a_killed_host_answered() {
        // E591: a and b each answer a save and an agent's write, then the
        // host is gone without committing (as a kill leaves it). Started
        // again, a, with `edit-journal a`, has both; b has neither.
        let (da, db) = (dir("journal-a"), dir("journal-b"));
        let text = format!(
            "project a {}\nuser a owner {}\nproject b {}\nuser b owner {}\nedit-journal a\n",
            da.display(),
            user("a-writer", "pw"),
            db.display(),
            user("b-writer", "pw")
        );
        let open = || Host::open(Config::parse(&text).unwrap()).unwrap();
        let h = open();
        for (p, who) in [("a", "a-writer"), ("b", "b-writer")] {
            let host = format!("{p}.localhost");
            let put = h.handle(req(
                "PUT",
                &host,
                Some((who, "pw")),
                "/dav/save.md",
                b"saved\n",
            ));
            assert!(put.status < 300, "{}", put.status);
            let write = h.handle(req(
                "POST",
                &host,
                Some((who, "pw")),
                "/api/tool/write",
                br#"{"path":"agent.md","content":"an agent's draft"}"#,
            ));
            assert_eq!(write.status, 200);
        }
        // Gone without a commit: neither the timed one nor the one on stop.
        std::mem::forget(h);
        let h = open();
        let get = |p: &str, who: &str, path: &str| {
            let r = h.handle(req(
                "GET",
                &format!("{p}.localhost"),
                Some((who, "pw")),
                path,
                b"",
            ));
            (r.status, r.body)
        };
        assert_eq!(
            get("a", "a-writer", "/dav/save.md"),
            (200, b"saved\n".to_vec())
        );
        assert_eq!(get("a", "a-writer", "/dav/agent.md").0, 200);
        assert_eq!(get("b", "b-writer", "/dav/save.md").0, 404);
        assert_eq!(get("b", "b-writer", "/dav/agent.md").0, 404);
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            assert_eq!(l.pending(), 0);
            let msg = l.history(1).unwrap().remove(0).1;
            assert!(msg.contains("recovered after a restart"), "{msg}");
        }
        drop(h);
        done(vec![da, db]);
    }

    /// E611: each role's pages offer only what the role may do. A reader's
    /// pages have no control the host would refuse, a writer's have no
    /// Repack (the owner's maintenance), and the host still refuses a
    /// reader's writes.
    #[test]
    fn pages_offer_only_what_the_user_may_do() {
        let (h, dirs) = host_with("e611", "view-specs a\n");
        for (path, body) in [
            ("/dav/pub/u.csv", &b"region,units\nnorth,4\n"[..]),
            (
                "/dav/pub/u.view.yaml",
                b"source: u.csv\nmark: bar\nx: region\ny: units\n",
            ),
        ] {
            assert!(
                h.handle(req("PUT", "a.example-host", OA, path, body))
                    .status
                    < 300
            );
        }
        let controls = [
            "Upload</button>",
            "Commit now",
            "Repack</button>",
            ">move</button>",
            ">delete</button>",
            "href=\"edit?path=",
            ">Save</button>",
            ">Preview</button>",
        ];
        let pages = [
            "/",
            "/?dir=pub",
            "/file?path=pub/one.md",
            "/edit?path=pub/one.md",
            "/view?path=pub/u.view.yaml",
        ];
        let shown = |who: &str| {
            let mut found: Vec<&str> = Vec::new();
            let mut all = String::new();
            for target in pages {
                let r = h.handle(req("GET", "a.example-host", Some((who, "pw")), target, b""));
                assert_eq!(r.status, 200, "{who} {target}");
                all += &String::from_utf8(r.body).unwrap();
            }
            for c in controls {
                if all.contains(c) {
                    found.push(c);
                }
            }
            (found, all)
        };
        let (owner, _) = shown("a-owner");
        assert_eq!(owner, controls);
        let (writer, _) = shown("a-writer");
        assert_eq!(writer.len(), controls.len() - 1);
        assert!(!writer.contains(&"Repack</button>"));
        let (reader, page) = shown("a-reader");
        assert!(reader.is_empty(), "{reader:?}");
        assert!(page.contains("You may read this project but not change it."));
        assert!(page.contains("You may move the sliders but not change or save the spec."));
        assert!(page.contains("<textarea id=body rows=30 readonly>alpha shared"));
        let put = req(
            "PUT",
            "a.example-host",
            Some(("a-reader", "pw")),
            "/dav/pub/one.md",
            b"x",
        );
        assert_eq!(h.handle(put).status, 403);
        done(dirs);
    }

    #[test]
    fn config_refuses_what_would_join_projects() {
        let u = user("x", "pw");
        let bad = [
            "project a /tmp/x\n".to_string(),
            format!("project a /tmp/x\nuser a owner {u}\nproject a /tmp/y\nuser a owner {u}\n"),
            format!(
                "project a /tmp/x\nuser a owner {u}\nproject b /tmp/y\nuser b owner {u}\nhost a same\nhost b same\n"
            ),
            format!("project a /tmp/x\nuser a owner {u}\npublic a\n"),
            format!("project A /tmp/x\nuser A owner {u}\n"),
            format!("project a /tmp/x\nuser a admin {u}\n"),
            format!("user a owner {u}\n"),
            format!(
                "project a /tmp/x\nuser a owner {u}\nproject b /tmp/y\nuser b owner {u}\nhost b a.localhost\n"
            ),
            // A share would move these refs.
            format!("project a /tmp/x shares\nuser a owner {u}\n"),
            format!("project a /tmp/x import/b/pub\nuser a owner {u}\n"),
            format!("project a /tmp/x proposals/pub\nuser a owner {u}\n"),
        ];
        for t in bad {
            assert!(Config::parse(&t).is_err(), "{t}");
        }
        let d = dir("same");
        let t = format!(
            "project a {0}\nuser a owner {u}\nproject b {0}/.\nuser b owner {u}\n",
            d.display()
        );
        assert!(Host::open(Config::parse(&t).unwrap()).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn explorer_lines_are_checked() {
        let base = format!("project a /x\nuser a owner {}\n", user("o", "pw"));
        let parse = |more: &str| Config::parse(&format!("{base}{more}"));
        let c = parse(
            "explorer Explorer.Example\ntitle a The  A project\nabout a What a is.\n\
             link a demo https://x.example/a Demo one\nlink a project file?path=a.md The file\n\
             link a demo /projects/a Its page\nlink a demo file?path=../a.md A query with dots\n",
        )
        .unwrap();
        assert_eq!(c.explorers, ["explorer.example"]);
        assert!(
            c.alerts.is_empty(),
            "no alerts page unless a line names one"
        );
        let al = parse("alerts web /x/alerts.jsonl\nalerts store /y/alerts.jsonl\n").unwrap();
        assert_eq!(al.alerts.len(), 2);
        assert_eq!(al.alerts[0].0, "web");
        for bad in [
            "alerts Bad /x",
            "alerts a relative/path",
            "alerts a /x\nalerts a /y",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let p = &c.projects[0];
        assert_eq!(p.title.as_deref(), Some("The A project"));
        assert_eq!(p.about.as_deref(), Some("What a is."));
        assert_eq!(p.links.len(), 4);
        assert_eq!(p.links[1].label, "The file");
        for bad in [
            "explorer a.localhost",
            "host a a.example\nexplorer a.example",
            "explorer x.example:8443",
            "link a demo javascript:alert(1) x",
            "link a demo JAVASCRIPT:alert(1) x",
            "link a demo //elsewhere.example/ x",
            "link a demo https:// x",
            "link a Demo https://x.example/ x",
            "link a demo https://x.example/",
            "link b demo https://x.example/ x",
            "link a demo ../b/file x",
            "link a demo dir/../../b x",
            "link a demo ./file x",
            "link a demo %2E%2e/b x",
            "link a demo .%2e/b?x=1 x",
            "title a",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn connection_limits_are_config_lines_and_off_by_default() {
        // E585.
        let owner = user("o", "pw");
        let base = format!("project a st\nuser a owner {owner}\nhost a a.example-host\n");
        let c = Config::parse(&base).unwrap();
        assert_eq!((c.max_conns, c.idle, c.open_files), (None, None, None));
        assert_eq!(c.projects[0].conns, None);
        let c = Config::parse(&format!(
            "{base}max-conns 100\nidle 15\nopen-files 4096\nconns a 20\n"
        ))
        .unwrap();
        assert_eq!(c.max_conns, Some(100));
        assert_eq!(c.idle, Some(Duration::from_secs(15)));
        assert_eq!(c.open_files, Some(4096));
        assert_eq!(c.projects[0].conns, Some(20));
        for bad in [
            "max-conns 0",
            "max-conns x",
            "idle 0",
            "open-files 10",
            "conns a 0",
            "conns b 5",
            "conns a",
        ] {
            assert!(Config::parse(&format!("{base}{bad}\n")).is_err(), "{bad}");
        }
        // The key is the project, by host name or explorer path; none for
        // a project without conns, or a request that names none.
        let (h, dirs) = host_with("conns", "explorer explorer.example\nconns a 3\n");
        assert_eq!(
            h.conn_key("a.example-host", "/dav/x"),
            Some(("a".to_string(), 3))
        );
        assert_eq!(
            h.conn_key("explorer.example", "/p/a/dav/x"),
            Some(("a".to_string(), 3))
        );
        assert_eq!(h.conn_key("b.example-host", "/dav/x"), None);
        assert_eq!(h.conn_key("explorer.example", "/"), None);
        assert_eq!(h.conn_key("z.example-host", "/"), None);
        done(dirs);
        // The warning: none when max-conns fits the open-files limit.
        assert_eq!(files_warning(Some(4096), Some(100)), None);
        assert_eq!(files_warning(None, None), None);
        assert!(
            files_warning(Some(256), None)
                .unwrap()
                .contains("about 96 connections")
        );
        assert!(
            files_warning(Some(256), Some(500))
                .unwrap()
                .contains("max-conns 500")
        );
        // Raising the limit never lowers it, and stays under the hard limit.
        if let Some(now) = open_files(None) {
            assert!(open_files(Some(64)).unwrap() >= now.min(64));
            assert!(open_files(Some(now)).unwrap() >= now);
        }
    }

    #[test]
    fn the_explorer_shows_and_serves_only_the_projects_a_caller_opens() {
        let (h, dirs) = host_with(
            "explorer",
            "explorer explorer.example\ntitle a Alpha <lab>\nabout a Notes & files.\n\
             link a project https://a.example/run The running one\n\
             link a demo file?path=pub/one.md The first note\n\
             link b demo https://b.example/ Beta demo\n",
        );
        let ex = "explorer.example";
        let ar = Some(("a-reader", "pw"));
        let aw = Some(("a-writer", "pw"));
        let text = |r: Response| (r.status, String::from_utf8_lossy(&r.body).into_owned());
        // No password, a wrong one, or a project it does not open: 401.
        let r = h.handle(req("GET", ex, None, "/", b""));
        assert_eq!(r.status, 401);
        assert!(r.headers.iter().any(|(k, _)| k == "WWW-Authenticate"));
        assert_eq!(
            h.handle(req("GET", ex, Some(("a-reader", "no")), "/", b""))
                .status,
            401
        );
        assert_eq!(h.handle(req("GET", ex, ar, "/p/b/", b"")).status, 401);
        assert_eq!(h.handle(req("GET", ex, ar, "/p/nope/", b"")).status, 401);
        // The list holds a only, escaped, with its links.
        let (st, list) = text(h.handle(req("GET", ex, ar, "/", b"")));
        assert_eq!(st, 200);
        assert!(list.contains("Alpha &lt;lab&gt;") && list.contains("Notes &amp; files."));
        assert!(
            list.contains("href=\"/p/a/file?path=pub/one.md\""),
            "{list}"
        );
        assert!(list.contains("href=\"https://a.example/run\""));
        assert!(!list.contains("/projects/b") && !list.contains("Beta demo"));
        let (st, page) = text(h.handle(req("GET", ex, ar, "/projects/a", b"")));
        assert_eq!(st, 200);
        assert!(
            page.contains("<h2>project <span class=count>1</span></h2>")
                && page.contains("<h2>demo <span class=count>1</span></h2>"),
            "{page}"
        );
        assert!(page.contains("your role: read"));
        assert_eq!(h.handle(req("GET", ex, ar, "/projects/b", b"")).status, 404);
        assert_eq!(h.handle(req("GET", ex, OB, "/projects/a", b"")).status, 404);
        assert_eq!(h.handle(req("POST", ex, ar, "/", b"")).status, 405);
        // The project under its path: pages resolve links from there.
        let (st, files) = text(h.handle(req("GET", ex, ar, "/p/a/", b"")));
        assert_eq!(st, 200);
        assert!(files.contains("<base href=\"/p/a/\">") && files.contains("pub"));
        let (st, note) = text(h.handle(req("GET", ex, ar, "/p/a/dav/pub/one.md", b"")));
        assert_eq!((st, note.as_str()), (200, "alpha shared\n"));
        assert_eq!(
            h.handle(req("PUT", ex, ar, "/p/a/dav/pub/x.md", b"x"))
                .status,
            403
        );
        assert_eq!(
            h.handle(req("PUT", ex, aw, "/p/a/dav/pub/x.md", b"x"))
                .status,
            201
        );
        // MOVE: a Destination in the project, as a URL or a path, lands in
        // it; one in another project is refused.
        let mv = |to: &str| {
            let mut r = req("MOVE", ex, aw, "/p/a/dav/pub/x.md", b"");
            r.headers.push(("Destination".into(), to.into()));
            h.handle(r).status
        };
        assert_eq!(mv("/p/b/dav/x.md"), 400);
        assert_eq!(mv("https://explorer.example/p/a/dav/pub/y.md"), 201);
        let mut l = h.projects["a"].live.lock().unwrap();
        assert!(matches!(l.stat("pub/y.md"), Ok(Some((Kind::File, _)))));
        assert!(matches!(l.stat("pub/x.md"), Ok(None)));
        drop(l);
        // The project's own host name serves as before, with the root base.
        let (st, own) = text(h.handle(req("GET", "a.example-host", ar, "/", b"")));
        assert_eq!(st, 200);
        assert!(own.contains("<base href=\"/\">"));
        // Body limits follow the project the path names.
        assert_eq!(
            h.body_limit("explorer.example:8750", "/p/c/dav/big"),
            Some(1024)
        );
        assert_eq!(h.body_limit("explorer.example", "/p/a/dav/x"), None);
        assert_eq!(h.body_limit("explorer.example", "/"), Some(0));
        assert_eq!(h.body_limit("c.example-host", "/dav/x"), Some(1024));
        done(dirs);
    }

    #[test]
    fn a_run_page_links_its_views_and_redraws_only_those_a_brush_reaches() {
        // E910 (off unless a view names a selection): `runs.linked` draws
        // tabs side by side; a drag on one asks `views` for the others.
        let (h, dirs) = host_with(
            "linkedviews",
            "explorer explorer.example\nview-specs a\nproject-page a\n",
        );
        let ex = "explorer.example";
        let ar = Some(("a-reader", "pw"));
        let text = |r: Response| {
            let kind = r
                .headers
                .iter()
                .find(|(k, _)| k == "Content-Type")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            (
                r.status,
                kind,
                String::from_utf8_lossy(&r.body).into_owned(),
            )
        };
        let get = |path: &str| text(h.handle(req("GET", ex, ar, path, b"")));
        let page = "apiVersion: ikam/v1\nkind: Project\nspec:\n  runs:\n    from: runs\n    \
             picture: Shape=views/shape.yaml\n    views: [Numbers=views/numbers.yaml, Plain=views/plain.yaml]\n    \
             linked: [Together=Shape, Numbers, Plain]\n";
        let view = |extra: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Shape\n  source:\n    s:\n      \
                 from: file:runs/one/data/shape.tsv\n  mark: line\n  x: {{field: x}}\n  \
                 y: {{field: y}}\n{extra}"
            )
        };
        let shape = b"step\tx\ty\n1\t0\t0\n2\t1\t1\n3\t2\t1\n4\t3\t0\n";
        let shape_view = view("  select:\n    along: {as: interval-x}\n");
        let numbers_view = view("  filter:\n    along: {mode: highlight}\n");
        let plain_view = view("");
        put_files(
            &h,
            "a",
            &[
                ("project.yaml", page.as_bytes()),
                ("runs/one/data/shape.tsv", shape),
                ("runs/one/views/shape.yaml", shape_view.as_bytes()),
                ("runs/one/views/numbers.yaml", numbers_view.as_bytes()),
                ("runs/one/views/plain.yaml", plain_view.as_bytes()),
            ],
        );
        let (st, _, one) = get("/projects/a/runs/one");
        assert_eq!(st, 200, "{one}");
        assert!(
            one.contains("<a class=\"btn \" href=\"/projects/a/runs/one?tab=3\">Together</a>"),
            "{one}"
        );
        let (st, _, tab) = get("/projects/a/runs/one?tab=3");
        assert_eq!(st, 200, "{tab}");
        assert!(
            tab.contains("class=linked") && tab.contains("const LINK="),
            "{tab}"
        );
        for (i, v) in ["shape", "numbers", "plain"].iter().enumerate() {
            assert!(
                tab.contains(&format!("id=lv-{i} data-path=\"runs/one/views/{v}.yaml\"")),
                "{v}"
            );
        }
        assert!(tab.contains("\"base\":\"/p/a/\""), "{tab}");
        assert_eq!(tab.matches("class=\"ikam-select\"").count(), 1);
        assert!(tab.contains("id=lclear disabled"));
        // The page's selections come from its address, and are drawn.
        let clause = "sel.along.runs%2Fone%2Fviews%2Fshape.yaml=%7B%22field%22%3A%22x%22%2C%22range%22%3A%5B0.5%2C2.5%5D%7D";
        let (st, _, brushed) = get(&format!("/projects/a/runs/one?tab=3&{clause}"));
        assert_eq!(st, 200);
        assert_eq!(brushed.matches("class=\"ikam-brush\"").count(), 1);
        assert_eq!(
            brushed.matches("<g opacity=\"0.45\">").count(),
            1,
            "numbers greys"
        );
        assert!(!brushed.contains("id=lclear disabled"));
        // The brush asks for the views it reaches: numbers reads `along`;
        // shape wrote it and plain names no selection.
        let paths = "path=runs/one/views/shape.yaml&path=runs/one/views/numbers.yaml&path=runs/one/views/plain.yaml";
        let ask = format!(
            "/p/a/views?{paths}&set.style.scheme=auto&{clause}&changed=along&by=runs/one/views/shape.yaml"
        );
        let counts = |body: &str| {
            let done = body
                .split("event: ikam-done\ndata: ")
                .nth(1)
                .unwrap_or_else(|| panic!("{body}"));
            let j = crate::json::parse(done.trim()).unwrap();
            let n = |k: &str| match j.get(k) {
                Some(crate::json::Json::Num(n)) => *n as usize,
                other => panic!("{k}: {other:?}"),
            };
            (n("drawn"), n("cached"), n("skipped"))
        };
        let (st, kind, first) = get(&ask);
        assert_eq!(st, 200, "{first}");
        assert!(kind.starts_with("text/event-stream"), "{kind}");
        assert!(
            first.contains(
                "event: datastar-patch-elements\ndata: selector #lv-1\ndata: mode inner\n"
            )
        );
        assert!(!first.contains("#lv-0") && !first.contains("#lv-2"));
        assert!(first.contains("data: elements <svg"), "{first}");
        let (drawn, cached, skipped) = counts(&first);
        assert_eq!((drawn + cached, skipped), (1, 2));
        // The same brush again is taken from the cache, the same drawing.
        let (_, _, again) = get(&ask);
        assert_eq!(counts(&again), (0, 1, 2));
        let patch = |b: &str| b.split("event: ikam-done").next().unwrap().to_string();
        assert_eq!(patch(&first), patch(&again));
        // As a cold draw of the view with the page's clauses.
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            let sel = viewspec::Selection {
                client: "runs/one/views/numbers.yaml".into(),
                clauses: viewspec::clauses_from(clause).unwrap(),
            };
            let auto = [("style.scheme".to_string(), "auto".to_string())];
            let cold = viewspec::draw_with(&mut l, &numbers_view, &auto, None, &sel).unwrap();
            assert!(patch(&first).contains(&cold.svg.replace('\n', "\ndata: elements ")));
        }
        // Without a change named, every view; with own=1, its writer too.
        let (_, _, all) = get(&format!(
            "/p/a/views?{paths}&set.style.scheme=auto&{clause}"
        ));
        assert!(all.contains("#lv-0") && all.contains("#lv-1") && all.contains("#lv-2"));
        assert_eq!(counts(&all).2, 0);
        let (_, _, own) = get(&format!("{ask}&own=1"));
        assert!(own.contains("#lv-0") && own.contains("#lv-1") && !own.contains("#lv-2"));
        // A clause that cannot be read, or no views, is refused.
        assert_eq!(
            get("/p/a/views?path=runs/one/views/shape.yaml&sel.along.x={").0,
            422
        );
        assert_eq!(get("/p/a/views").0, 422);
        let many: Vec<String> = (0..=crate::linked::MAX_VIEWS)
            .map(|_| "path=runs/one/views/plain.yaml".to_string())
            .collect();
        assert_eq!(get(&format!("/p/a/views?{}", many.join("&"))).0, 422);
        // A missing view says so in its place; the others are drawn.
        let (st, _, gone) =
            get("/p/a/views?path=runs/one/views/nope.yaml&path=runs/one/views/plain.yaml");
        assert_eq!(st, 200);
        assert!(
            gone.contains("selector #lv-0") && gone.contains("no file runs/one/views/nope.yaml")
        );
        // The project's own page of linked views.
        let (st, _, lp) = get(&format!("/p/a/linked?{paths}&{clause}"));
        assert_eq!(st, 200, "{lp}");
        assert!(lp.contains("class=linked") && lp.contains("\"base\":\"\""));
        // A linked tab must name tabs the run has.
        put_files(
            &h,
            "a",
            &[(
                "project.yaml",
                page.replace("Numbers, Plain]", "Numbers, Nope]").as_bytes(),
            )],
        );
        let (_, _, broken) = get("/projects/a");
        assert!(
            broken.contains("runs.linked: no tab \\\"Nope\\\"")
                || broken.contains("runs.linked: no tab &quot;Nope&quot;"),
            "{broken}"
        );
        done(dirs);
        // Views off: no `views`.
        let (h, dirs) = host_with(
            "linkedviews-off",
            "explorer explorer.example\nproject-page a\n",
        );
        let r = h.handle(req("GET", ex, ar, "/p/a/views?path=x.yaml", b""));
        assert_eq!(r.status, 404);
        done(dirs);
    }

    #[test]
    fn a_project_page_shows_its_runs_and_where_each_came_from() {
        // E900-E902 (off): `project-page a` reads a's project.yaml; its runs
        // are cards, each run a page with its views and the spec it kept.
        let (h, dirs) = host_with(
            "projectpage",
            "explorer explorer.example\nview-specs a\nproject-page a\n",
        );
        let ex = "explorer.example";
        let ar = Some(("a-reader", "pw"));
        let aw = Some(("a-writer", "pw"));
        let text = |r: Response| (r.status, String::from_utf8_lossy(&r.body).into_owned());
        let get = |who, path: &str| text(h.handle(req("GET", ex, who, path, b"")));
        let page = "apiVersion: ikam/v1\nkind: Project\nspec:\n  title: Bends <lab>\n  \
             about: Strips bent and let go.\n  runs:\n    from: runs\n    label: title\n    \
             picture: Shape=views/shape.yaml\n    views: [Numbers=views/numbers.yaml]\n    \
             table: data/summary.tsv\n    verdict: verdict\n    \
             tones: [within=good, cracks=bad]\n    facts: [Stretch=stretch]\n    \
             spec: spec.yaml\n    source: specs/{name}.yaml\n  source:\n    \
             paths: [specs, project.yaml, missing]\n    mirror: https://example.org/repo\n";
        let kept = |name: &str, steps: u32| {
            format!(
                "# kept\napiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: {name}\n  \
                 annotations:\n    made-from: specs/{name}.yaml\nspec:\n  title: \"Bend <{name}>\"\n  \
                 steps: {steps}\n"
            )
        };
        let now = |name: &str, steps: u32| {
            format!(
                "apiVersion: ikam/v1\nkind: Build\nmetadata:\n  name: {name}\nspec:\n  \
                 steps: {steps}\n  title: Bend <{name}>\n"
            )
        };
        let view = |run: &str, file: &str, replay: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Shape\n  source:\n    s:\n      \
                 from: file:runs/{run}/data/{file}\n  mark: line\n  x: {{field: x}}\n  \
                 y: {{field: y}}\n{replay}"
            )
        };
        let shape = b"step\tx\ty\n1\t0\t0\n2\t1\t1\n3\t2\t1\n";
        let mut files: Vec<(String, Vec<u8>)> = vec![
            ("project.yaml".into(), page.as_bytes().to_vec()),
            ("specs/one.yaml".into(), now("one", 3).into_bytes()),
            ("specs/two.yaml".into(), now("two", 4).into_bytes()),
        ];
        for (run, verdict) in [("one", "within both limits"), ("two", "outer face cracks")] {
            let d = format!("runs/{run}");
            let stretch = if run == "one" {
                "1.2%"
            } else {
                "1.6% (limit 1.5%)"
            };
            let summary = format!("quantity\tvalue\nverdict\t{verdict}\nstretch\t{stretch}\n");
            files.push((format!("{d}/spec.yaml"), kept(run, 3).into_bytes()));
            files.push((format!("{d}/data/summary.tsv"), summary.into_bytes()));
            files.push((format!("{d}/data/shape.tsv"), shape.to_vec()));
            let replay = "  replay: {field: step}\n";
            files.push((
                format!("{d}/views/shape.yaml"),
                view(run, "shape.tsv", replay).into_bytes(),
            ));
            files.push((
                format!("{d}/views/numbers.yaml"),
                view(run, "shape.tsv", "").into_bytes(),
            ));
        }
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        put_files(&h, "a", &refs);
        // The list takes the page's title and counts the runs.
        let (st, list) = get(ar, "/");
        assert_eq!(st, 200);
        assert!(
            list.contains("Bends &lt;lab&gt;") && list.contains("2 runs"),
            "{list}"
        );
        // The gallery: a card per run, its verdict toned, its spec's drift.
        let (st, g) = get(ar, "/projects/a");
        assert_eq!(st, 200);
        assert!(
            g.contains("<h2>Runs <span class=count>2</span><span class=seg"),
            "{g}"
        );
        assert!(g.contains("href=\"/projects/a/runs/one\"") && g.contains("Bend &lt;one&gt;"));
        assert!(g.contains("<span class=\"badge good\">within both limits</span>"));
        assert!(g.contains("<span class=\"badge bad\">outer face cracks</span>"));
        assert_eq!(g.matches("spec changed since").count(), 1);
        assert!(g.contains("<dt>Stretch</dt><dd>1.2%</dd>"));
        // E904: each card's picture is drawn into the page for both
        // schemes, and the page has its theme switch.
        assert_eq!(
            g.matches("<div class=pic aria-hidden=true><svg").count(),
            2,
            "{g}"
        );
        assert!(g.contains("@media (prefers-color-scheme:dark)") && g.contains(" class=\"it\""));
        assert!(g.contains("<div class=theme role=group") && g.contains("localStorage"));
        // E907: the same runs as one table to compare.
        assert!(g.contains("<a aria-current=page href=\"/projects/a\">Cards</a>"));
        let (st, t) = get(ar, "/projects/a?runs=table");
        assert_eq!(st, 200);
        assert!(
            t.contains("<table class=runs>") && !t.contains("<div class=grid>"),
            "{t}"
        );
        assert!(t.contains("<a aria-current=page href=\"/projects/a?runs=table\">Table</a>"));
        assert!(
            t.contains("<th scope=col class=n>Stretch</th>") && t.contains("<td class=n>1.2%</td>")
        );
        assert!(
            t.contains("<th scope=row><a href=\"/projects/a/runs/two\">Bend &lt;two&gt;</a></th>")
        );
        // A fact's closing parenthetical stays whole, so a narrow column
        // breaks before it.
        assert!(t.contains("<td class=n>1.6% <span class=lim>(limit 1.5%)</span></td>"));
        assert!(t.contains("<td>the same</td>") && t.contains("changed since</span></td>"));
        // Spec keys appear only where the runs differ (the label key aside).
        assert!(!t.contains("class=k>steps<") && !t.contains("class=k>title<"));
        let pic = "/p/a/view?path=runs/one/views/shape.yaml&as=svg";
        assert!(g.contains("href=\"/p/a/?dir=specs\"") && !g.contains(">missing<"));
        assert!(g.contains("href=\"https://example.org/repo\""));
        let (st, svg) = get(ar, pic);
        assert!(st == 200 && svg.contains("<svg"), "{st} {svg}");
        // A run: its picture drawn with Play, the spec it kept, and the spec
        // as it is now; a reader may view it, a writer edit it.
        let (st, one) = get(ar, "/projects/a/runs/one");
        assert_eq!(st, 200, "{one}");
        assert!(one.contains("<h1>Bend &lt;one&gt;</h1>") && one.contains("<svg xmlns"));
        assert!(
            one.contains("id=play") && one.contains("const VIEW=\"runs/one/views/shape.yaml\"")
        );
        assert!(one.contains("&set.style.scheme=auto&frame=") && one.contains("<style>#iv"));
        assert!(one.contains("The same spec as specs/one.yaml now."));
        assert!(one.contains("<dt>made-from</dt><dd>specs/one.yaml</dd>"));
        assert!(one.contains("View the spec") && !one.contains("Edit the spec"));
        let (_, w) = get(aw, "/projects/a/runs/one");
        assert!(w.contains("href=\"/p/a/edit?path=specs/one.yaml\""));
        let (st, tab) = get(ar, "/projects/a/runs/one?tab=1");
        assert_eq!(st, 200);
        assert!(
            tab.contains("<a class=\"btn on\" href=\"/projects/a/runs/one?tab=1\">Numbers</a>")
        );
        assert!(tab.contains("<svg xmlns") && !tab.contains("id=play"));
        let (_, first) = get(ar, "/projects/a/runs/one?frame=0");
        assert!(
            first.contains("max=2 value=0") && first.contains("id=framelabel>step 1<"),
            "{first}"
        );
        let (_, two) = get(ar, "/projects/a/runs/two");
        assert!(two.contains("specs/two.yaml has changed since this run."));
        assert!(two.contains("<li>steps: 3 → 4</li>"), "{two}");
        for bad in [
            "/projects/a/runs/nope",
            "/projects/a/runs/",
            "/projects/a/runs/one%2Fx",
        ] {
            assert_eq!(get(ar, bad).0, 404, "{bad}");
        }
        assert_eq!(get(OB, "/projects/a/runs/one").0, 404);
        // No folder of runs yet: the gallery says so.
        put_files(
            &h,
            "a",
            &[(
                "project.yaml",
                page.replace("from: runs", "from: none").as_bytes(),
            )],
        );
        let (_, empty) = get(ar, "/projects/a");
        assert!(empty.contains("No runs yet") && empty.contains("<span class=count>0</span>"));
        // A spec it cannot read is named on the page; its runs are gone.
        put_files(
            &h,
            "a",
            &[(
                "project.yaml",
                b"apiVersion: ikam/v1\nkind: Project\nspec:\n  colour: red\n",
            )],
        );
        let (st, broken) = get(ar, "/projects/a");
        assert_eq!(st, 200);
        assert!(
            broken.contains("<div class=notice>project.yaml: "),
            "{broken}"
        );
        assert_eq!(get(ar, "/projects/a/runs/one").0, 404);
        done(dirs);
        // Views off: the runs show, the pictures say what turns them on.
        let (h, dirs) = host_with(
            "projectpage-off",
            "explorer explorer.example\nproject-page a\n",
        );
        put_files(&h, "a", &refs);
        let (_, g) = text(h.handle(req("GET", ex, ar, "/projects/a", b"")));
        assert!(
            g.contains("view-specs a") && !g.contains("<svg xmlns"),
            "{g}"
        );
        let (_, one) = text(h.handle(req("GET", ex, ar, "/projects/a/runs/one", b"")));
        assert!(one.contains("view-specs a") && !one.contains("<svg xmlns"));
        done(dirs);
        // The config line: the default path, another, none outside the tree.
        let owner = user("o", "pw");
        let c =
            |extra: &str| Config::parse(&format!("project a st\nuser a owner {owner}\n{extra}"));
        assert_eq!(c("").unwrap().projects[0].project_page, None);
        assert_eq!(
            c("project-page a\n").unwrap().projects[0]
                .project_page
                .as_deref(),
            Some("project.yaml")
        );
        assert_eq!(
            c("project-page a /docs/page.yaml\n").unwrap().projects[0]
                .project_page
                .as_deref(),
            Some("docs/page.yaml")
        );
        assert!(c("project-page a ../page.yaml\n").is_err());
        assert!(c("project-page b\n").is_err());
        assert!(c("project-page a x y\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_edited_spec_makes_its_run_again() {
        // E914 (off): `runs.rerun: make` in a's Project spec and a `runner a
        // make ...` line: a run whose spec is edited is made again by the
        // runner and committed over the old run; a new spec gets a run; a
        // failure is marked and not tried again until the spec changes.
        let work = dir("rerun-runner");
        std::fs::create_dir_all(&work).unwrap();
        let script = "spec=\"$1\"; out=\"$2\"; name=\"$3\"\n\
            if grep -q 'fail: true' \"$spec\"; then echo \"$spec: the bend would not settle\" >&2; \
            for i in 1 2 3 4 5 6; do echo \"   $i: a frame\" >&2; done; echo 'note: frames left out' >&2; exit 3; fi\n\
            mkdir -p \"$out/runs/$name/data\"\n\
            cp \"$spec\" \"$out/runs/$name/spec.yaml\"\n\
            steps=$(sed -n 's/^ *steps: *//p' \"$spec\")\n\
            printf 'quantity\\tvalue\\nverdict\\twithin\\nsteps\\t%s\\npath\\t%s\\n' \"$steps\" \"$IKAM_PATH\" > \"$out/runs/$name/data/summary.tsv\"\n";
        std::fs::write(work.join("make.sh"), script).unwrap();
        let (h, dirs) = host_with(
            "rerun",
            &format!(
                "explorer explorer.example\nproject-page a\nrunner a make {} timeout=30 sh make.sh {{spec}} {{out}} {{name}}\n",
                work.display()
            ),
        );
        let ex = "explorer.example";
        let ar = Some(("a-reader", "pw"));
        let page = |rerun: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: Project\nspec:\n  runs:\n    from: runs\n    \
                 table: data/summary.tsv\n    verdict: verdict\n    facts: [Steps=steps]\n    \
                 spec: spec.yaml\n    source: specs/{{name}}.yaml\n    rerun: {rerun}\n"
            )
        };
        let spec = |steps: u32, extra: &str| {
            format!("apiVersion: ikam/v1\nkind: Build\nspec:\n  steps: {steps}\n{extra}")
        };
        put_files(
            &h,
            "a",
            &[
                ("project.yaml", page("make").as_bytes()),
                ("specs/one.yaml", spec(3, "").as_bytes()),
                ("runs/one/spec.yaml", spec(3, "").as_bytes()),
                (
                    "runs/one/data/summary.tsv",
                    b"quantity\tvalue\nverdict\twithin\nsteps\t3\n",
                ),
            ],
        );
        let reruns = h.projects["a"].reruns.clone().unwrap();
        let settle = |name: &str| {
            for _ in 0..300 {
                h.rerun_round(false);
                match reruns.job(name).map(|j| j.state) {
                    Some(crate::rerun::State::Queued | crate::rerun::State::Running) | None => {
                        std::thread::sleep(Duration::from_millis(50))
                    }
                    Some(s) => return s,
                }
            }
            panic!("{name} was not made");
        };
        let read = |path: &str| {
            let mut l = h.projects["a"].live.lock().unwrap();
            let id = match l.stat(path).unwrap() {
                Some((_, id)) => id,
                None => return None,
            };
            Some(String::from_utf8(l.read(&id).unwrap().to_vec()).unwrap())
        };
        let gallery = || {
            let r = h.handle(req("GET", ex, ar, "/projects/a", b""));
            String::from_utf8_lossy(&r.body).into_owned()
        };
        // Nothing changed: nothing is made.
        h.rerun_round(false);
        std::thread::sleep(Duration::from_millis(200));
        assert!(reruns.jobs().is_empty());
        // An edit: the run is made again from it, in a commit of its own.
        put_files(&h, "a", &[("specs/one.yaml", spec(5, "").as_bytes())]);
        assert!(matches!(settle("one"), crate::rerun::State::Done(Some(_))));
        assert_eq!(read("runs/one/spec.yaml").unwrap(), spec(5, ""));
        let summary = read("runs/one/data/summary.tsv").unwrap();
        assert!(
            summary.contains("steps\t5\npath\tspecs/one.yaml"),
            "{summary}"
        );
        let log = h.projects["a"].live.lock().unwrap().history(1).unwrap();
        assert_eq!(log[0].1, "rerun one (from specs/one.yaml)");
        let g = gallery();
        assert!(
            !g.contains("spec changed since") && g.contains("<dd>5</dd>"),
            "{g}"
        );
        // Made once per version: another look makes nothing new.
        h.rerun_round(false);
        assert!(matches!(
            reruns.job("one").unwrap().state,
            crate::rerun::State::Done(_)
        ));
        // A new spec gets a run.
        put_files(&h, "a", &[("specs/two.yaml", spec(7, "").as_bytes())]);
        assert!(matches!(settle("two"), crate::rerun::State::Done(Some(_))));
        assert!(
            read("runs/two/data/summary.tsv")
                .unwrap()
                .contains("steps\t7")
        );
        // A failure is marked with what the runner said, and kept.
        put_files(
            &h,
            "a",
            &[("specs/one.yaml", spec(6, "  fail: true\n").as_bytes())],
        );
        let crate::rerun::State::Failed(e) = settle("one") else {
            panic!("one did not fail");
        };
        assert!(
            e.contains("exit 3")
                && e.contains("would not settle")
                && e.contains("frames left out")
                && !e.contains("a frame")
                && e.contains("specs/one.yaml: the bend")
                && !e.contains("ikam-rerun-"),
            "{e}"
        );
        assert_eq!(read("runs/one/spec.yaml").unwrap(), spec(5, ""));
        let g = gallery();
        assert!(
            g.contains("rerun failed") && !g.contains("spec changed since"),
            "{g}"
        );
        let r = h.handle(req("GET", ex, ar, "/projects/a/runs/one", b""));
        let one = String::from_utf8_lossy(&r.body).into_owned();
        assert!(
            one.contains("Making this run again from specs/one.yaml failed"),
            "{one}"
        );
        h.rerun_round(false);
        assert!(matches!(
            reruns.job("one").unwrap().state,
            crate::rerun::State::Failed(_)
        ));
        // A runner the host does not give the project: edits are marked.
        put_files(
            &h,
            "a",
            &[
                ("project.yaml", page("other").as_bytes()),
                ("specs/two.yaml", spec(8, "").as_bytes()),
            ],
        );
        h.rerun_round(false);
        std::thread::sleep(Duration::from_millis(200));
        assert!(matches!(
            reruns.job("two").unwrap().state,
            crate::rerun::State::Done(_)
        ));
        let g = gallery();
        assert!(
            g.contains("gives this project none by that name") && g.contains("spec changed since"),
            "{g}"
        );
        done(dirs);
        let _ = std::fs::remove_dir_all(&work);
        // The config line.
        let owner = user("o", "pw");
        let c =
            |extra: &str| Config::parse(&format!("project a st\nuser a owner {owner}\n{extra}"));
        assert!(c("").unwrap().projects[0].runners.is_empty());
        let r = &c("runner a make /path/to/repo cargo run -- {spec}\n")
            .unwrap()
            .projects[0]
            .runners;
        assert_eq!(r[0].argv, ["cargo", "run", "--", "{spec}"]);
        assert!(c("runner b make /path/to/repo sh\n").is_err());
        assert!(c("runner a make /path/to/repo\n").is_err());
        assert!(c("runner a make d sh\nrunner a make d sh\n").is_err());
    }

    #[test]
    fn projects_are_separate() {
        let (h, dirs) = host("separate");
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        assert_eq!(get("a.example-host", OA, "/dav/pub/one.md").status, 200);
        assert_eq!(get("a.localhost", OA, "/dav/pub/one.md").status, 200);
        // b's users and b's host name see none of a.
        assert_eq!(get("a.example-host", OB, "/dav/pub/one.md").status, 401);
        assert_eq!(get("b.example-host", OB, "/dav/pub/one.md").status, 404);
        assert_eq!(get("b.example-host", OA, "/dav/").status, 401);
        let listing = h.handle(req("PROPFIND", "b.example-host", OB, "/dav/", b""));
        assert!(!String::from_utf8_lossy(&listing.body).contains("pub"));
        // Unknown names, no name and a wrong password answer alike.
        let unknown = get("z.example-host", OA, "/dav/");
        assert_eq!(
            (unknown.status, unknown.body.clone()),
            (404, b"no such project".to_vec())
        );
        assert_eq!(
            h.handle(Request {
                headers: vec![],
                ..req("GET", "", None, "/", b"")
            })
            .status,
            404
        );
        let wrong = get("a.example-host", Some(("a-owner", "nope")), "/dav/");
        let none = get("a.example-host", None, "/dav/");
        assert_eq!((wrong.status, wrong.body), (none.status, none.body));
        // Search in b finds nothing of a.
        let s = get("b.example-host", OB, "/api/search?q=alpha");
        assert!(!String::from_utf8_lossy(&s.body).contains("pub/one.md"));
        done(dirs);
    }

    fn bearer(method: &str, host: &str, token: &str, target: &str, body: &[u8]) -> Request {
        let mut r = req(method, host, None, target, body);
        r.headers
            .push(("Authorization".into(), format!("Bearer {token}")));
        r
    }

    #[test]
    fn a_merge_does_not_hold_the_receiver_while_the_source_is_busy() {
        // E600: c (the source) is held, as by a long repack, while b's owner
        // merges c's share; b's reader must still be answered meanwhile.
        let (h, dirs) = host("merge-locks");
        let c_owner = Some(("c-owner", "pw"));
        let rb = Some(("b-reader", "pw"));
        put_files(&h, "c", &[("pub/c.md", b"from c\n")]);
        put_files(&h, "b", &[("own.md", b"b's own\n")]);
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=merge&expires=600";
        assert_eq!(
            h.handle(req("POST", "c.localhost", c_owner, issue, b""))
                .status,
            200
        );
        let held = h.projects["c"].live.lock().unwrap();
        let h = &h;
        std::thread::scope(|sc| {
            let merge = sc.spawn(|| {
                h.handle(req("POST", "b.localhost", OB, "/from/c/s/merge", b""))
                    .status
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            let (tx, rx) = std::sync::mpsc::channel();
            sc.spawn(move || {
                let _ = tx.send(h.handle(req("GET", "b.localhost", rb, "/dav/own.md", b"")));
            });
            let r = rx.recv_timeout(std::time::Duration::from_secs(5));
            drop(held);
            let r = r.expect("b's reader waited for c's lock");
            assert_eq!((r.status, r.body.as_slice()), (200, &b"b's own\n"[..]));
            assert_eq!(merge.join().unwrap(), 200);
        });
        assert_eq!(
            h.handle(req("GET", "b.localhost", rb, "/dav/pub/c.md", b""))
                .body,
            b"from c\n"
        );
        done(dirs);
    }

    #[test]
    fn merges_in_both_directions_at_once_finish() {
        // E600: a takes b's share while b takes a's, many times over.
        let (h, dirs) = host("merge-both");
        put_files(&h, "b", &[("pub/b.md", b"from b\n")]);
        for (from, to, who) in [("a", "b", OA), ("b", "a", OB)] {
            let issue =
                format!("/shares/issue?name=s&to={to}&scope=path:pub&right=merge&expires=600");
            assert_eq!(
                h.handle(req("POST", &format!("{from}.localhost"), who, &issue, b""))
                    .status,
                200
            );
        }
        std::thread::scope(|sc| {
            let one = sc.spawn(|| {
                (0..30)
                    .map(|_| {
                        h.handle(req("POST", "b.localhost", OB, "/from/a/s/merge", b""))
                            .status
                    })
                    .collect::<Vec<_>>()
            });
            let two = sc.spawn(|| {
                (0..30)
                    .map(|_| {
                        h.handle(req("POST", "a.localhost", OA, "/from/b/s/merge", b""))
                            .status
                    })
                    .collect::<Vec<_>>()
            });
            for st in one.join().unwrap().into_iter().chain(two.join().unwrap()) {
                assert!(st == 200 || st == 409, "{st}");
            }
        });
        done(dirs);
    }

    #[test]
    fn a_scoped_token_reads_its_scope_and_nothing_else() {
        // E599: a read token held to `pub`, one held to a section of
        // pub/one.md, and a plain read token for comparison.
        let (pubs, tpub) = crate::tokens::make().unwrap();
        let (sec, tsec) = crate::tokens::make().unwrap();
        let (all, tall) = crate::tokens::make().unwrap();
        let extra = format!(
            "token a read {pubs} scope=path:pub\ntoken a read {sec} scope=section:pub/one.md@0-5\n\
             token a read {all}\n"
        );
        let (h, dirs) = host_with("scoped", &extra);
        let get = |t: &str, path: &str| {
            let r = h.handle(bearer("GET", "a.localhost", t, path, b""));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        // The plain read token reads the private file, as before.
        assert_eq!(get(&tall, "/dav/priv/secret.md").0, 200);
        // The scoped one lists and reads pub, and searches only there.
        let (st, files) = get(&tpub, "/scope/files");
        assert_eq!(
            (st, files.as_str()),
            (200, r#"["pub/one.md","pub/two.md"]"#)
        );
        assert_eq!(
            get(&tpub, "/scope/read?path=pub/one.md"),
            (200, "alpha shared\n".into())
        );
        assert_eq!(
            get(&tpub, "/scope/search?q=alpha"),
            (200, r#"["pub/one.md"]"#.into())
        );
        assert_eq!(get(&tpub, "/scope/read?path=priv/secret.md").0, 404);
        assert_eq!(get(&tpub, "/scope/read?path=pub/../priv/secret.md").0, 404);
        // Nothing else answers it: files, pages, tools, shares, writes.
        for path in [
            "/dav/priv/secret.md",
            "/dav/pub/one.md",
            "/",
            "/api/search?q=alpha",
            "/api/tool/read?path=priv/secret.md",
            "/shares",
            "/from/b/x/files",
            "/scope",
            "/scope/propose",
        ] {
            let (st, body) = get(&tpub, path);
            assert!(st == 403 || st == 404, "{path}: {st}");
            assert!(!body.contains("alpha private"), "{path}");
        }
        for m in ["PROPFIND", "PUT", "DELETE", "POST"] {
            let mut r = bearer(m, "a.localhost", &tpub, "/dav/priv/secret.md", b"x");
            r.headers.push(("X-Ikam".into(), "1".into()));
            assert_eq!(h.handle(r).status, 403, "{m}");
        }
        let mut r = bearer(
            "POST",
            "a.localhost",
            &tpub,
            "/scope/read?path=pub/one.md",
            b"",
        );
        r.headers.push(("X-Ikam".into(), "1".into()));
        assert_eq!(h.handle(r).status, 403);
        // It opens project a only.
        assert_eq!(
            h.handle(bearer("GET", "b.localhost", &tpub, "/scope/files", b""))
                .status,
            401
        );
        // It follows what the project saves.
        put_files(&h, "a", &[("pub/three.md", b"gamma\n")]);
        assert!(get(&tpub, "/scope/files").1.contains("pub/three.md"));
        // A section: its granted bytes only, as last saved.
        assert_eq!(
            get(&tsec, "/scope/read?path=pub/one.md&range=0-5"),
            (200, "alpha".into())
        );
        assert_eq!(get(&tsec, "/scope/read?path=pub/one.md&range=0-6").0, 404);
        assert_eq!(get(&tsec, "/scope/read?path=pub/one.md").0, 404);
        assert_eq!(get(&tsec, "/scope/read?path=pub/two.md&range=0-2").0, 404);
        put_files(&h, "a", &[("pub/one.md", b"omega shared\n")]);
        assert_eq!(
            get(&tsec, "/scope/read?path=pub/one.md&range=0-5"),
            (200, "omega".into())
        );
        // A write or owner token cannot be scoped.
        let (w, _) = crate::tokens::make().unwrap();
        let text = format!(
            "project z {}\ntoken z write {w} scope=path:pub\n",
            dirs[0].display()
        );
        let e = Config::parse(&text).err().unwrap_or_default();
        assert!(e.contains("scope="), "{e}");
        done(dirs);
    }

    #[test]
    fn reload_auth_swaps_users_and_tokens_and_nothing_else() {
        // E601: a leaked token is taken out of the config and stops
        // working without a restart; the other project does not notice.
        let dirs: Vec<PathBuf> = ["a", "b"]
            .iter()
            .map(|p| dir(&format!("reload-{p}")))
            .collect();
        let (leaked, t_leaked) = crate::tokens::make().unwrap();
        let (fresh, t_fresh) = crate::tokens::make().unwrap();
        let (slow, t_slow) = crate::tokens::make().unwrap();
        let mut base = String::new();
        for (p, d) in ["a", "b"].iter().zip(&dirs) {
            base += &format!("project {p} {}\n", d.display());
            base += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
        }
        base += &format!("token a write {slow} rate=1/m\n");
        let before = format!("{base}token a read {leaked}\nreload-auth 1\n");
        assert!(Config::parse(&before.replace("reload-auth 1", "reload-auth 0")).is_err());
        let h = Host::open(Config::parse(&before).unwrap()).unwrap();
        assert_eq!(h.reload_auth, Some(Duration::from_secs(1)));
        let st = |r: Request| h.handle(r).status;
        put_files(&h, "a", &[("notes.md", b"a's notes\n")]);
        assert_eq!(
            st(bearer(
                "GET",
                "a.localhost",
                &t_leaked,
                "/dav/notes.md",
                b""
            )),
            200
        );
        assert_eq!(st(bearer("GET", "a.localhost", &t_slow, "/", b"")), 200);
        assert_eq!(st(bearer("GET", "a.localhost", &t_slow, "/", b"")), 429);
        // The same text changes nothing.
        assert_eq!(h.reload_access(&before), Ok(0));
        // Out goes the leaked token, in come a new token and a new reader.
        let reader = user("a-reader", "pw2");
        let after = format!("{base}token a read {fresh}\nuser a read {reader}\nreload-auth 1\n");
        assert_eq!(h.reload_access(&after), Ok(1));
        assert_eq!(
            st(bearer(
                "GET",
                "a.localhost",
                &t_leaked,
                "/dav/notes.md",
                b""
            )),
            401
        );
        assert_eq!(
            st(bearer("GET", "a.localhost", &t_fresh, "/dav/notes.md", b"")),
            200
        );
        let ra = Some(("a-reader", "pw2"));
        assert_eq!(st(req("GET", "a.localhost", ra, "/dav/notes.md", b"")), 200);
        assert_eq!(st(req("PUT", "a.localhost", ra, "/dav/x.md", b"x")), 403);
        assert_eq!(st(req("GET", "b.localhost", ra, "/", b"")), 401);
        // The unchanged rate-limited token kept its rate.
        assert_eq!(st(bearer("GET", "a.localhost", &t_slow, "/", b"")), 429);
        assert_eq!(st(req("GET", "a.localhost", OA, "/", b"")), 200);
        assert_eq!(st(req("GET", "b.localhost", OB, "/", b"")), 200);
        // Refused, changing nothing: a bad line, a project gone, a project
        // added, a project's store moved.
        let bad = [
            format!("{after}token a read nope\n"),
            after
                .replace(&format!("project b {}\n", dirs[1].display()), "")
                .lines()
                .filter(|l| !l.starts_with("user b"))
                .map(|l| format!("{l}\n"))
                .collect::<String>(),
            format!(
                "{after}project c {}\nuser c owner {}\n",
                dirs[0].join("c").display(),
                user("c-owner", "pw")
            ),
            after.replace(
                &dirs[1].display().to_string(),
                &dirs[0].join("elsewhere").display().to_string(),
            ),
        ];
        for text in bad {
            assert!(h.reload_access(&text).is_err(), "{text}");
            assert_eq!(st(bearer("GET", "a.localhost", &t_fresh, "/", b"")), 200);
            assert_eq!(st(req("GET", "a.localhost", ra, "/", b"")), 200);
        }
        done(dirs);
    }

    #[test]
    fn reload_auth_reads_the_file_when_it_changes() {
        // E601: the watch reads the file every period and only when it
        // changed; a file that does not parse leaves the users as they were.
        let d = dir("reload-file");
        std::fs::create_dir_all(&d).unwrap();
        let store = d.join("a");
        let file = d.join("host.conf");
        let owner = user("a-owner", "pw");
        let one = format!(
            "project a {}\nuser a owner {owner}\nreload-auth 5\n",
            store.display()
        );
        std::fs::write(&file, &one).unwrap();
        let h = Host::open(Config::parse(&one).unwrap()).unwrap();
        let t0 = Instant::now();
        let mut w = AuthWatch::new(file.to_str().unwrap(), one.clone(), Duration::from_secs(5));
        w.last = t0;
        let reader = user("a-reader", "pw");
        std::fs::write(&file, format!("{one}user a read {reader}\n")).unwrap();
        let ra = Some(("a-reader", "pw"));
        assert_eq!(w.tick(&h, t0 + Duration::from_secs(1)), None);
        assert_eq!(
            h.handle(req("GET", "a.localhost", ra, "/", b"")).status,
            401
        );
        assert_eq!(w.tick(&h, t0 + Duration::from_secs(5)), Some(Ok(1)));
        assert_eq!(
            h.handle(req("GET", "a.localhost", ra, "/", b"")).status,
            200
        );
        assert_eq!(w.tick(&h, t0 + Duration::from_secs(10)), None);
        std::fs::write(&file, format!("{one}user a read nope\n")).unwrap();
        assert!(matches!(
            w.tick(&h, t0 + Duration::from_secs(15)),
            Some(Err(_))
        ));
        assert_eq!(
            h.handle(req("GET", "a.localhost", ra, "/", b"")).status,
            200
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn tokens_open_one_project_with_their_role_and_rates_answer_429() {
        let dirs: Vec<PathBuf> = ["a", "b"]
            .iter()
            .map(|p| dir(&format!("tok-{p}")))
            .collect();
        let (ra, ta) = crate::tokens::make().unwrap();
        let (wa, twa) = crate::tokens::make().unwrap();
        let (old, told) = crate::tokens::make().unwrap();
        let (rb, tb) = crate::tokens::make().unwrap();
        let mut text = String::new();
        for (p, d) in ["a", "b"].iter().zip(&dirs) {
            text += &format!("project {p} {}\n", d.display());
            text += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
        }
        text += &format!("token a read {ra}\ntoken a write {wa} rate=3/m\n");
        text += &format!("token a owner {old} expires=1000\ntoken b read {rb}\n");
        text += "rate b 5/m\n";
        // One token in two projects would join them.
        let twice = format!("{text}token b read {ra}\n");
        assert!(Config::parse(&twice).is_err());
        assert!(Config::parse(&format!("{text}token a read nope\n")).is_err());
        assert!(Config::parse(&format!("{text}rate a 5\n")).is_err());
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        let st = |r: Request| h.handle(r).status;
        // A read token reads its project only, and writes nothing.
        assert_eq!(st(req("GET", "a.localhost", OA, "/", b"")), 200);
        assert_eq!(st(bearer("GET", "a.localhost", &ta, "/", b"")), 200);
        assert_eq!(
            st(bearer("PUT", "a.localhost", &ta, "/dav/x.md", b"x")),
            403
        );
        assert_eq!(st(bearer("GET", "b.localhost", &ta, "/", b"")), 401);
        assert_eq!(st(bearer("GET", "a.localhost", &tb, "/", b"")), 401);
        // An expired owner token, a wrong secret, an owner action with a
        // write token.
        assert_eq!(st(bearer("GET", "a.localhost", &told, "/", b"")), 401);
        let wrong = format!("{}0", &ta[..ta.len() - 1]);
        let wrong = if wrong == ta {
            format!("{}1", &ta[..ta.len() - 1])
        } else {
            wrong
        };
        assert_eq!(st(bearer("GET", "a.localhost", &wrong, "/", b"")), 401);
        assert_eq!(st(bearer("POST", "a.localhost", &twa, "/api/gc", b"")), 403);
        // The write token's own rate: 3 a minute, the first taken above.
        assert_eq!(
            st(bearer("PUT", "a.localhost", &twa, "/dav/w.md", b"w")),
            201
        );
        assert_eq!(
            st(bearer("GET", "a.localhost", &twa, "/dav/w.md", b"")),
            200
        );
        let over = h.handle(bearer("GET", "a.localhost", &twa, "/dav/w.md", b""));
        assert_eq!(over.status, 429);
        let retry: u64 = over
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .unwrap()
            .1
            .parse()
            .unwrap();
        assert!((1..=20).contains(&retry), "{retry}");
        // Others in a are not slowed by it.
        assert_eq!(st(bearer("GET", "a.localhost", &ta, "/dav/w.md", b"")), 200);
        // b's rate counts its token and its owner together.
        for _ in 0..3 {
            assert_eq!(st(bearer("GET", "b.localhost", &tb, "/", b"")), 200);
        }
        let ob = Some(("b-owner", "pw"));
        assert_eq!(st(req("GET", "b.localhost", ob, "/", b"")), 200);
        assert_eq!(st(req("GET", "b.localhost", ob, "/", b"")), 200);
        assert_eq!(st(req("GET", "b.localhost", ob, "/", b"")), 429);
        assert_eq!(st(bearer("GET", "b.localhost", &tb, "/", b"")), 429);
        // A wrong password is not counted, and still gets 401.
        assert_eq!(
            st(req("GET", "b.localhost", Some(("b-owner", "no")), "/", b"")),
            401
        );
        assert_eq!(st(req("GET", "a.localhost", OA, "/", b"")), 200);
        done(dirs);
    }

    #[test]
    fn skip_busy_commits_commits_the_others_while_one_project_is_busy() {
        // E418: project a's lock is held (as by a long repack); b's pending
        // edit is committed in the same round with the option, and still
        // when the host stops.
        let (hst, dirs) = host("busy");
        let mut text = String::from("skip-busy-commits\n");
        for (p, d) in ["a", "b"].iter().zip(&dirs) {
            text += &format!("project {p} {}\n", d.display());
            text += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
        }
        drop(hst);
        assert!(
            !Config::parse(&text.replace("skip-busy-commits\n", ""))
                .unwrap()
                .skip_busy_commits
        );
        let h = Arc::new(Host::open(Config::parse(&text).unwrap()).unwrap());
        let edit = |p: &str, path: &str| {
            let mut l = h.projects[p].live.lock().unwrap();
            l.commit_after = Duration::ZERO;
            l.apply(vec![live::Op::Put(path.into(), b"x\n".to_vec())])
                .unwrap();
            l.head()
        };
        let (a0, b0) = (edit("a", "one.md"), edit("b", "one.md"));
        let (hold, release) = std::sync::mpsc::channel::<()>();
        let (held, is_held) = std::sync::mpsc::channel::<()>();
        let h2 = h.clone();
        let busy = std::thread::spawn(move || {
            let _l = h2.projects["a"].live.lock().unwrap();
            held.send(()).unwrap();
            release.recv().unwrap();
        });
        is_held.recv().unwrap();
        let t = std::time::Instant::now();
        assert!(!h.commit_round(false));
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the round waited for a"
        );
        assert_ne!(
            h.projects["b"].live.lock().unwrap().head(),
            b0,
            "b committed"
        );
        hold.send(()).unwrap();
        busy.join().unwrap();
        assert_eq!(
            h.projects["a"].live.lock().unwrap().head(),
            a0,
            "a was passed over"
        );
        assert!(!h.commit_round(false));
        assert_ne!(
            h.projects["a"].live.lock().unwrap().head(),
            a0,
            "a on the next round"
        );
        // Stopping waits for a busy project.
        let a1 = edit("a", "two.md");
        let (hold, release) = std::sync::mpsc::channel::<()>();
        let h2 = h.clone();
        let (held, is_held) = std::sync::mpsc::channel::<()>();
        let busy = std::thread::spawn(move || {
            let _l = h2.projects["a"].live.lock().unwrap();
            held.send(()).unwrap();
            release.recv().unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });
        is_held.recv().unwrap();
        hold.send(()).unwrap();
        assert!(!h.commit_round(true));
        assert_ne!(
            h.projects["a"].live.lock().unwrap().head(),
            a1,
            "a committed at stop"
        );
        busy.join().unwrap();
        drop(h);
        done(dirs);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn heavy_nice_runs_maintenance_niced_and_leaves_the_caller_as_it_was() {
        // E418: the job's thread is niced; the thread that served the
        // request is not.
        fn nice() -> i32 {
            // SAFETY: reads the calling thread's own nice value.
            unsafe {
                let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
                libc::getpriority(libc::PRIO_PROCESS, tid)
            }
        }
        let before = nice();
        assert_eq!(
            std::thread::spawn(move || {
                set_nice(before + 7);
                let inner = std::thread::spawn(nice).join().unwrap();
                (nice(), inner)
            })
            .join()
            .unwrap(),
            (before + 7, before + 7),
            "a niced thread's own threads inherit it"
        );
        let (hst, dirs) = host("nice");
        let mut text = String::from("heavy-nice 10\n");
        for (p, d) in ["a", "b"].iter().zip(&dirs) {
            text += &format!("project {p} {}\n", d.display());
            text += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
        }
        drop(hst);
        for bad in ["heavy-nice 0\n", "heavy-nice 20\n", "heavy-nice x\n"] {
            assert!(
                Config::parse(&text.replace("heavy-nice 10\n", bad)).is_err(),
                "{bad}"
            );
        }
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        for path in ["/api/fsck", "/api/gc", "/api/repack"] {
            let r = h.handle(req("POST", "a.localhost", OA, path, b""));
            assert_eq!(r.status, 200, "{path}");
        }
        assert_eq!(nice(), before, "the serving thread keeps its nice value");
        assert_eq!(
            h.handle(req("GET", "a.localhost", OA, "/", b"")).status,
            200
        );
        drop(h);
        done(dirs);
    }

    #[test]
    fn heavy_jobs_take_turns_across_projects() {
        let ms = Duration::from_millis;
        let h = Heavy::new(1, ms(50));
        let first = h.enter().unwrap();
        assert_eq!(h.load(), (1, 0));
        let t = std::time::Instant::now();
        assert!(h.enter().is_none());
        assert!(t.elapsed() >= ms(50));
        assert_eq!(h.load(), (1, 0), "a waiter that gave up leaves the queue");
        // A waiter goes in once the running job ends.
        let h = Arc::new(Heavy::new(1, Duration::from_secs(10)));
        let held = h.enter().unwrap();
        let h2 = h.clone();
        let waiter = std::thread::spawn(move || {
            let t = std::time::Instant::now();
            h2.enter().map(|_| t.elapsed())
        });
        std::thread::sleep(ms(100));
        assert_eq!(h.load(), (1, 1));
        drop(held);
        let waited = waiter.join().unwrap().unwrap();
        assert!(waited >= ms(90), "{waited:?}");
        assert_eq!(h.load(), (0, 0));
        let two = Heavy::new(2, ms(10));
        let (_a, _b) = (two.enter().unwrap(), two.enter().unwrap());
        assert!(two.enter().is_none());
        drop(first);
        // Through the host: a heavy job past the wait gets 503; other
        // requests do not wait.
        let (hst, dirs) = host("heavy");
        let mut text = String::from("heavy-jobs 1\nheavy-wait 0\n");
        for (p, d) in ["a", "b"].iter().zip(&dirs) {
            text += &format!("project {p} {}\n", d.display());
            text += &format!("user {p} owner {}\n", user(&format!("{p}-owner"), "pw"));
        }
        drop(hst);
        assert!(Config::parse("heavy-jobs 0\n").is_err());
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        assert_eq!(
            h.handle(req("POST", "b.localhost", OB, "/api/fsck", b""))
                .status,
            200
        );
        let busy = h.heavy.as_ref().unwrap().enter().unwrap();
        let r = h.handle(req("POST", "b.localhost", OB, "/api/fsck", b""));
        assert_eq!(r.status, 503);
        assert!(
            r.headers
                .iter()
                .any(|(k, v)| k == "Retry-After" && v == "1")
        );
        assert_eq!(
            h.handle(req("GET", "a.localhost", OA, "/", b"")).status,
            200
        );
        drop(busy);
        assert_eq!(
            h.handle(req("POST", "a.localhost", OA, "/api/fsck", b""))
                .status,
            200
        );
        done(dirs);
    }

    #[test]
    fn roles_limit_what_a_user_does() {
        let (h, dirs) = host("roles");
        let r = |m: &str, who: &str, path: &str| {
            h.handle(req(m, "a.example-host", Some((who, "pw")), path, b"x"))
                .status
        };
        assert_eq!(r("GET", "a-reader", "/dav/pub/one.md"), 200);
        assert_eq!(r("PUT", "a-reader", "/dav/new.md"), 403);
        assert_eq!(r("PUT", "a-writer", "/dav/new.md"), 201);
        assert_eq!(r("POST", "a-writer", "/api/gc"), 403);
        assert_eq!(
            r(
                "POST",
                "a-writer",
                "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=60"
            ),
            403
        );
        assert_eq!(r("GET", "a-writer", "/shares"), 403);
        assert_eq!(r("POST", "a-owner", "/api/fsck"), 200);
        // E360: the agent tools follow the same roles; promoting a draft
        // writes the main ref, so it is the owner's.
        assert_eq!(r("GET", "a-reader", "/api/tool/status"), 200);
        assert_eq!(r("POST", "a-reader", "/api/tool/write"), 403);
        assert_eq!(r("POST", "a-writer", "/api/tool/draft_promote"), 403);
        assert_eq!(r("POST", "a-owner", "/api/tool/draft_promote"), 400);
        // Per-project body limit.
        let big = vec![b'x'; 2048];
        assert_eq!(
            h.handle(req(
                "PUT",
                "c.localhost",
                Some(("c-owner", "pw")),
                "/dav/big",
                &big
            ))
            .status,
            413
        );
        assert_eq!(
            h.handle(req("PUT", "a.localhost", OA, "/dav/big", &big))
                .status,
            201
        );
        done(dirs);
    }

    #[test]
    fn records_shares_answer_binary_values_exactly() {
        let (h, dirs) = host("records-b64");
        let rows = crate::dbserve::tests::binary_values();
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            let refname = l.refname.clone();
            let events: Vec<ikam_kernel::Event> = rows
                .iter()
                .map(|(k, v)| ikam_kernel::Event::upsert(k, v, k))
                .collect();
            let db = l.repo.db_empty().unwrap();
            let db = l.repo.db_append(&db, &events).unwrap();
            l.repo.db_commit(&refname, &db, "records").unwrap();
            l.sync().unwrap();
        }
        let issue = h.handle(req(
            "POST",
            "a.localhost",
            OA,
            "/shares/issue?name=rec&to=b&scope=records:..&right=read&expires=600",
            b"",
        ));
        assert_eq!(
            issue.status,
            200,
            "{}",
            String::from_utf8_lossy(&issue.body)
        );
        let get = |q: &str| h.handle(req("GET", "b.localhost", OB, q, b""));
        let r = get("/from/a/rec/records");
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let j = crate::json::parse(std::str::from_utf8(&r.body).unwrap()).unwrap();
        let back: Vec<(String, Vec<u8>)> = j
            .as_arr()
            .iter()
            .map(|p| {
                let p = p.as_arr();
                let k = p[0].as_str().unwrap().to_string();
                (k, crate::json::value_bytes(&p[1]).unwrap())
            })
            .collect();
        assert_eq!(back, rows);
        // UTF-8 values answer as they did before E434, byte for byte.
        let utf8 = get("/from/a/rec/records?start=u/");
        assert_eq!(
            String::from_utf8(utf8.body).unwrap(),
            r#"[["u/empty",""],["u/marker","{\"base64\":\"AAEC\"}"],["u/text","plain été 😀 \"q\"\n"]]"#
        );
        let lone = get("/from/a/rec/records?start=b/lone&end=b/lone0");
        assert_eq!(
            String::from_utf8(lone.body).unwrap(),
            r#"[["b/lone",{"base64":"gA=="}]]"#
        );
        done(dirs);
    }

    #[test]
    fn records_content_shares_serve_and_merge_named_content() {
        let (h, dirs) = host("records-content");
        let (named, other) = {
            let mut l = h.projects["a"].live.lock().unwrap();
            let named = l.repo.put_content(b"a state").unwrap().id;
            let other = l.repo.put_content(b"not named").unwrap().id;
            let refname = l.refname.clone();
            let db = l.repo.db_empty().unwrap();
            let events = [
                ikam_kernel::Event::upsert("runs/1/state", named.as_bytes(), "1"),
                ikam_kernel::Event::upsert("lab/1/state", other.as_bytes(), "2"),
            ];
            let db = l.repo.db_append(&db, &events).unwrap();
            l.repo.db_commit(&refname, &db, "records").unwrap();
            l.sync().unwrap();
            (named, other)
        };
        let issue = h.handle(req(
            "POST",
            "a.localhost",
            OA,
            "/shares/issue?name=rc&to=b&scope=records-content:runs/..runs0&right=merge&expires=600",
            b"",
        ));
        assert_eq!(
            issue.status,
            200,
            "{}",
            String::from_utf8_lossy(&issue.body)
        );
        let get = |q: &str| h.handle(req("GET", "b.localhost", OB, q, b""));
        let r = get(&format!("/from/a/rc/content?id={named}"));
        assert_eq!((r.status, r.body), (200, b"a state".to_vec()));
        assert_eq!(get(&format!("/from/a/rc/content?id={other}")).status, 404);
        let m = h.handle(req("POST", "b.localhost", OB, "/from/a/rc/merge", b""));
        assert_eq!(m.status, 200, "{}", String::from_utf8_lossy(&m.body));
        let mut l = h.projects["b"].live.lock().unwrap();
        l.sync().unwrap();
        assert_eq!(l.repo.read_content(&named).unwrap(), b"a state");
        assert!(!l.repo.has_content(&other).unwrap());
        assert!(l.repo.fsck().unwrap().is_empty());
        drop(l);
        done(dirs);
    }

    #[test]
    fn shares_hold_the_sources_limits() {
        // E581: a has a body limit, a store limit (set below) and a share
        // rate; b has none of them.
        let (h, dirs) = host_with("sharelimits", "max-body a 1K\nshare-rate a 4/m\n");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let issue = "/shares/issue?name=pub&to=b&scope=path:pub&right=propose&expires=600";
        assert_eq!(post("a.localhost", OA, issue, b"").status, 200);
        let bw = Some(("b-writer", "pw"));
        // A body a's own writer may not send may not reach a through a share.
        let big = vec![b'x'; 2048];
        let put = h.handle(req(
            "PUT",
            "a.localhost",
            Some(("a-writer", "pw")),
            "/dav/pub/big.md",
            &big,
        ));
        assert_eq!(put.status, 413);
        let p = post(
            "b.localhost",
            bw,
            "/from/a/pub/propose?path=pub/big.md",
            &big,
        );
        assert_eq!(p.status, 413, "{}", String::from_utf8_lossy(&p.body));
        let p = post(
            "b.localhost",
            bw,
            "/from/a/pub/propose?path=pub/two.md",
            b"b's\n",
        );
        assert_eq!(p.status, 200, "{}", String::from_utf8_lossy(&p.body));
        // A full source takes no proposal.
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            let used = l.used_bytes();
            l.max_store = Some(used + 16);
        }
        let p = post(
            "b.localhost",
            bw,
            "/from/a/pub/propose?path=pub/two.md",
            &[b'y'; 100],
        );
        assert_eq!(p.status, 507, "{}", String::from_utf8_lossy(&p.body));
        // Four requests a minute from b through a's shares: the fifth waits.
        assert_eq!(get("b.localhost", OB, "/from/a/pub/files").status, 200);
        let over = get("b.localhost", OB, "/from/a/pub/files");
        assert_eq!(over.status, 429);
        assert!(over.headers.iter().any(|(k, _)| k == "Retry-After"));
        // Each receiver has its own bucket, and a's own users and b's other
        // routes are not counted.
        let c = get("c.localhost", Some(("c-owner", "pw")), "/from/a/pub/files");
        assert_eq!(c.status, 404);
        assert_eq!(get("a.localhost", OA, "/dav/pub/one.md").status, 200);
        assert_eq!(get("b.localhost", OB, "/api/status").status, 200);
        // Without the line, as before: b sets no share rate.
        assert!(Config::parse("project b st\nshare-rate b 0/m\n").is_err());
        drop(h);
        done(dirs);
    }

    #[test]
    fn proposals_are_reviewed_and_stay_with_the_project_that_made_them() {
        // E582: list, reject, re-issue and the receiver's list of shares.
        let (h, dirs) = host("proposals");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let text = |r: Response| (r.status, String::from_utf8_lossy(&r.body).into_owned());
        let oc = Some(("c-owner", "pw"));
        let issue = |to: &str| {
            format!("/shares/issue?name=p&to={to}&scope=path:pub&right=propose&expires=600")
        };
        assert_eq!(post("a.localhost", OA, &issue("b"), b"").status, 200);
        let bw = Some(("b-writer", "pw"));
        let p = post(
            "b.localhost",
            bw,
            "/from/a/p/propose?path=pub/two.md",
            b"from b\n",
        );
        assert_eq!(p.status, 200);
        // a's owner sees what waits, from whom and what it changes.
        let (st, list) = text(get("a.localhost", OA, "/shares/proposals"));
        assert_eq!(st, 200);
        for part in [
            r#""name":"p""#,
            r#""to":"b""#,
            r#""waiting":true"#,
            r#""paths":["~ pub/two.md"]"#,
        ] {
            assert!(list.contains(part), "{part} in {list}");
        }
        assert_eq!(
            get("a.localhost", Some(("a-writer", "pw")), "/shares/proposals").status,
            403
        );
        assert_eq!(
            post(
                "a.localhost",
                Some(("a-writer", "pw")),
                "/shares/reject?name=p",
                b""
            )
            .status,
            403
        );
        // While it waits, the name is not issued to another project, even
        // once its share is revoked; to b again (a longer share) it is.
        assert_eq!(post("a.localhost", OA, &issue("c"), b"").status, 409);
        assert_eq!(post("a.localhost", OA, &issue("b"), b"").status, 200);
        assert_eq!(
            post("a.localhost", OA, "/shares/revoke?name=p", b"").status,
            200
        );
        assert_eq!(post("a.localhost", OA, &issue("c"), b"").status, 409);
        // The owner says no: the branch goes, and accept has nothing to take.
        assert_eq!(
            post("a.localhost", OA, "/shares/reject?name=p", b"").status,
            200
        );
        assert_eq!(
            post("a.localhost", OA, "/shares/reject?name=p", b"").status,
            404
        );
        assert_eq!(text(get("a.localhost", OA, "/shares/proposals")).1, "[]");
        assert_eq!(
            post("a.localhost", OA, "/shares/accept?name=p", b"").status,
            404
        );
        // Now c may have the name, and only c's proposal is accepted.
        assert_eq!(post("a.localhost", OA, &issue("c"), b"").status, 200);
        let p = post(
            "c.localhost",
            oc,
            "/from/a/p/propose?path=pub/one.md",
            b"from c\n",
        );
        assert_eq!(p.status, 200);
        assert_eq!(
            post("a.localhost", OA, "/shares/accept?name=p", b"").status,
            200
        );
        assert_eq!(get("a.localhost", OA, "/dav/pub/one.md").body, b"from c\n");
        assert_eq!(get("a.localhost", OA, "/dav/pub/two.md").body, b"beta\n");
        let (_, list) = text(get("a.localhost", OA, "/shares/proposals"));
        assert!(list.contains(r#""waiting":false"#), "{list}");
        // Accepted, it waits no more, so the name may move on.
        assert_eq!(post("a.localhost", OA, &issue("b"), b"").status, 200);
        // Each receiver lists the shares it may use now, and no others.
        let gone = "/shares/issue?name=gone&to=c&scope=path:pub&right=read&expires=0";
        assert_eq!(post("a.localhost", OA, gone, b"").status, 200);
        let (st, inbound) = text(get("b.localhost", Some(("b-reader", "pw")), "/from/"));
        assert_eq!(st, 200);
        assert!(
            inbound.contains(r#""from":"a","name":"p","right":"propose""#),
            "{inbound}"
        );
        assert_eq!(text(get("c.localhost", oc, "/from/")).1, "[]");
        drop(h);
        done(dirs);
    }

    #[test]
    fn shares_open_only_their_scope_and_merge_on_the_owners_word() {
        let (h, dirs) = host("shares");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let issue = post(
            "a.localhost",
            OA,
            "/shares/issue?name=pub&to=b&scope=path:pub&right=merge&expires=600",
            b"",
        );
        assert_eq!(
            issue.status,
            200,
            "{}",
            String::from_utf8_lossy(&issue.body)
        );
        // b reads inside the scope, nothing outside; c and a's own users not at all.
        let one = get(
            "b.localhost",
            Some(("b-reader", "pw")),
            "/from/a/pub/read?path=pub/one.md",
        );
        assert_eq!((one.status, one.body), (200, b"alpha shared\n".to_vec()));
        assert_eq!(
            get(
                "b.localhost",
                OB,
                "/from/a/pub/read?path=pub/one.md&range=0-5"
            )
            .body,
            b"alpha"
        );
        for path in [
            "priv/secret.md",
            "pub/../priv/secret.md",
            "pub",
            "pubx/one.md",
        ] {
            assert_eq!(
                get("b.localhost", OB, &format!("/from/a/pub/read?path={path}")).status,
                404,
                "{path}"
            );
        }
        assert_eq!(
            get(
                "c.localhost",
                Some(("c-owner", "pw")),
                "/from/a/pub/read?path=pub/one.md"
            )
            .status,
            404
        );
        assert_eq!(get("a.localhost", OA, "/from/a/pub/files").status, 404);
        assert_eq!(get("b.localhost", OB, "/from/a/missing/files").status, 404);
        let files = get("b.localhost", OB, "/from/a/pub/files");
        assert_eq!(files.body, br#"["pub/one.md","pub/two.md"]"#);
        let hits = get("b.localhost", OB, "/from/a/pub/search?q=alpha");
        assert_eq!(hits.body, br#"["pub/one.md"]"#);
        // Only b's owner merges; the copy is b's own.
        assert_eq!(
            post(
                "b.localhost",
                Some(("b-writer", "pw")),
                "/from/a/pub/merge",
                b""
            )
            .status,
            403
        );
        let m = post("b.localhost", OB, "/from/a/pub/merge", b"");
        assert_eq!(m.status, 200, "{}", String::from_utf8_lossy(&m.body));
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/one.md").body,
            b"alpha shared\n"
        );
        assert_eq!(get("b.localhost", OB, "/dav/priv/secret.md").status, 404);
        // A read-only share cannot be merged or proposed to.
        post(
            "a.localhost",
            OA,
            "/shares/issue?name=ro&to=b&scope=path:pub&right=read&expires=600",
            b"",
        );
        assert_eq!(post("b.localhost", OB, "/from/a/ro/merge", b"").status, 404);
        assert_eq!(
            post(
                "b.localhost",
                OB,
                "/from/a/ro/propose?path=pub/two.md",
                b"x"
            )
            .status,
            404
        );
        // Revoked: reads stop at once; what was merged stays.
        assert_eq!(
            post("a.localhost", OA, "/shares/revoke?name=pub", b"").status,
            200
        );
        assert_eq!(get("b.localhost", OB, "/from/a/pub/files").status, 404);
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/one.md").body,
            b"alpha shared\n"
        );
        // Expired shares refuse; an issue for an unknown project is refused.
        post(
            "a.localhost",
            OA,
            "/shares/issue?name=gone&to=b&scope=path:pub&right=read&expires=0",
            b"",
        );
        assert_eq!(get("b.localhost", OB, "/from/a/gone/files").status, 404);
        assert_eq!(
            post(
                "a.localhost",
                OA,
                "/shares/issue?name=x&to=zz&scope=path:pub&right=read&expires=60",
                b""
            )
            .status,
            400
        );
        done(dirs);
    }

    /// E416: `hits` of a `rank` answer, as (path, score).
    fn hits(body: &[u8]) -> (bool, Vec<(String, f32)>) {
        let j = crate::json::parse(std::str::from_utf8(body).unwrap()).unwrap();
        let hybrid = matches!(j.get("hybrid"), Some(Json::Bool(true)));
        let hits = j
            .get("hits")
            .unwrap()
            .as_arr()
            .iter()
            .map(|h| match h.as_arr() {
                [Json::Str(p), Json::Num(s)] => (p.clone(), *s as f32),
                _ => panic!("{h:?}"),
            })
            .collect();
        (hybrid, hits)
    }

    #[test]
    fn ranked_and_vector_search_through_a_share_stays_in_its_scope() {
        let owner = user("o", "pw");
        let c = Config::parse(&format!(
            "project a st\nuser a owner {owner}\nshare-rank a\nfile-vectors a v\n"
        ))
        .unwrap();
        assert!(c.projects[0].share_rank);
        assert_eq!(c.projects[0].file_vectors.as_deref(), Some("v"));
        let c = Config::parse(&format!("project a st\nuser a owner {owner}\n")).unwrap();
        assert!(!c.projects[0].share_rank && c.projects[0].file_vectors.is_none());
        assert!(!c.projects[0].view_specs);
        let c = Config::parse(&format!(
            "project a st\nuser a owner {owner}\nview-specs a\n"
        ))
        .unwrap();
        assert!(c.projects[0].view_specs && !c.projects[0].render_tools);
        let c = Config::parse(&format!(
            "project a st\nuser a owner {owner}\nrender-tools a\n"
        ))
        .unwrap();
        assert!(c.projects[0].render_tools && !c.projects[0].view_specs);
        assert!(!c.projects[0].studio);
        assert_eq!(c.projects[0].hand_edits, crate::render::HandEdits::Replace);
        assert!(!c.projects[0].spec_patches);
        let c = Config::parse(&format!(
            "project a st\nuser a owner {owner}\nspec-patches a\n"
        ))
        .unwrap();
        assert!(c.projects[0].spec_patches && !c.projects[0].render_tools);
        assert!(
            Config::parse(&format!(
                "project a st\nuser a owner {owner}\nspec-patches b\n"
            ))
            .is_err()
        );
        let c = Config::parse(&format!("project a st\nuser a owner {owner}\nstudio a\n")).unwrap();
        assert!(c.projects[0].studio && !c.projects[0].render_tools);
        assert!(Config::parse(&format!("project a st\nuser a owner {owner}\nstudio b\n")).is_err());
        let c = Config::parse(&format!(
            "project a st\nuser a owner {owner}\nrender-hand-edits a absorb\n"
        ))
        .unwrap();
        assert_eq!(c.projects[0].hand_edits, crate::render::HandEdits::Absorb);
        assert!(
            Config::parse(&format!(
                "project a st\nuser a owner {owner}\nrender-hand-edits a always\n"
            ))
            .is_err()
        );
        assert!(
            Config::parse(&format!(
                "project a st\nuser a owner {owner}\nshare-rank b\n"
            ))
            .is_err()
        );
        let (h, dirs) = host_with("rank", "share-rank a\n");
        let post = |host: &str, who, path: &str| h.handle(req("POST", host, who, path, b""));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        // a's files (with near matches outside pub/), and c holding only
        // a's pub/ files: the answer through the share must be c's own.
        let files: &[(&str, &[u8], [f32; 2])] = &[
            ("pub/one.md", b"alpha shared\n", [1.0, 0.0]),
            ("pub/two.md", b"beta\n", [0.0, 1.0]),
            ("pub/three.md", b"alpha alpha gamma\n", [0.5, 0.5]),
            ("priv/secret.md", b"alpha private\n", [1.0, 0.1]),
            ("priv/near.md", b"alpha alpha alpha gamma\n", [0.9, 0.0]),
            ("pubx/side.md", b"alpha gamma gamma\n", [1.0, 0.0]),
        ];
        let vecs = format!("{}.vecs", dirs[0].display());
        let paths: String = files.iter().map(|f| format!("{}\n", f.0)).collect();
        std::fs::write(format!("{vecs}.paths"), paths).unwrap();
        let flat: Vec<f32> = files.iter().flat_map(|f| f.2).collect();
        std::fs::write(
            format!("{vecs}.f32"),
            ikam_kernel::vectors::from_f32s(&flat),
        )
        .unwrap();
        let vecs = vecs.as_str();
        for (p, only_pub) in [("a", false), ("c", true)] {
            let mut l = h.projects[p].live.lock().unwrap();
            let ops = files
                .iter()
                .filter(|f| !only_pub || f.0.starts_with("pub/"))
                .map(|f| live::Op::Put(f.0.into(), f.1.to_vec()))
                .collect();
            l.apply(ops).unwrap();
            l.flush(true).unwrap();
            assert!(l.load_file_vectors(vecs).unwrap() >= 3);
        }
        let issue = "/shares/issue?name=pub&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(post("a.localhost", OA, issue).status, 200);
        let want = |q: &str, v: Option<&[f32]>, k: usize, fuse: live::Fuse| {
            let mut c = h.projects["c"].live.lock().unwrap();
            c.rank_files(q, v, k, fuse).unwrap()
        };
        let convex = live::Fuse::Convex(ikam_kernel::fusion::DEFAULT_ALPHA);
        type Case<'a> = (&'a str, &'a str, Option<&'a [f32]>, usize, live::Fuse);
        let cases: &[Case] = &[
            ("alpha", "", None, 10, convex),
            ("alpha gamma", "&k=1", None, 1, convex),
            ("alpha", "&vector=1,0", Some(&[1.0, 0.0]), 10, convex),
            (
                "gamma",
                "&vector=0.2,1&alpha=0.3",
                Some(&[0.2, 1.0]),
                10,
                live::Fuse::Convex(0.3),
            ),
            (
                "alpha",
                "&vector=1,0&fuse=rrf",
                Some(&[1.0, 0.0]),
                10,
                live::Fuse::Rrf,
            ),
        ];
        for (q, more, v, k, fuse) in cases {
            let r = get(
                "b.localhost",
                Some(("b-reader", "pw")),
                &format!("/from/a/pub/rank?q={}{more}", q.replace(' ', "+")),
            );
            assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
            let (hybrid, got) = hits(&r.body);
            assert_eq!(hybrid, v.is_some());
            assert!(got.iter().all(|(p, _)| p.starts_with("pub/")), "{got:?}");
            assert!(!got.is_empty());
            assert_eq!(got, want(q, *v, *k, *fuse), "{q}{more}");
        }
        // Files outside the scope move no score: a's private files change
        // and a's owner shares again; the answer is the same.
        let before = get("b.localhost", OB, "/from/a/pub/rank?q=alpha&vector=1,0").body;
        put_files(&h, "a", &[("priv/more.md", b"alpha alpha beta beta\n")]);
        assert_eq!(post("a.localhost", OA, issue).status, 200);
        assert_eq!(
            get("b.localhost", OB, "/from/a/pub/rank?q=alpha&vector=1,0").body,
            before
        );
        // A malformed query after the check is a 400.
        assert_eq!(
            get("b.localhost", OB, "/from/a/pub/rank?q=a&vector=1").status,
            400
        );
        assert_eq!(
            get("b.localhost", OB, "/from/a/pub/rank?q=a&vector=x").status,
            400
        );
        for bad in ["NaN,0", "inf,0", "1,-inf"] {
            assert_eq!(
                get(
                    "b.localhost",
                    OB,
                    &format!("/from/a/pub/rank?q=a&vector={bad}")
                )
                .status,
                400,
                "{bad}"
            );
        }
        // Refusals stay 404: another project, the source itself, an unknown
        // share, a scope that is not a folder, a project without
        // `share-rank`, and a revoked or expired share.
        let c_owner = Some(("c-owner", "pw"));
        assert_eq!(
            get("c.localhost", c_owner, "/from/a/pub/rank?q=alpha").status,
            404
        );
        assert_eq!(
            get("a.localhost", OA, "/from/a/pub/rank?q=alpha").status,
            404
        );
        assert_eq!(
            get("b.localhost", OB, "/from/a/nope/rank?q=alpha").status,
            404
        );
        let sec = "/shares/issue?name=sec&to=b&scope=section:pub/one.md@0-5&right=read&expires=600";
        assert_eq!(post("a.localhost", OA, sec).status, 200);
        assert_eq!(
            get(
                "b.localhost",
                OB,
                "/from/a/sec/read?path=pub/one.md&range=0-5"
            )
            .status,
            200
        );
        assert_eq!(
            get("b.localhost", OB, "/from/a/sec/rank?q=alpha").status,
            404
        );
        let cs = "/shares/issue?name=cs&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(post("c.localhost", c_owner, cs).status, 200);
        assert_eq!(get("b.localhost", OB, "/from/c/cs/files").status, 200);
        assert_eq!(
            get("b.localhost", OB, "/from/c/cs/rank?q=alpha").status,
            404
        );
        let gone = "/shares/issue?name=gone&to=b&scope=path:pub&right=read&expires=0";
        assert_eq!(post("a.localhost", OA, gone).status, 200);
        assert_eq!(
            get("b.localhost", OB, "/from/a/gone/rank?q=alpha").status,
            404
        );
        assert_eq!(
            post("a.localhost", OA, "/shares/revoke?name=pub").status,
            200
        );
        assert_eq!(
            get("b.localhost", OB, "/from/a/pub/rank?q=alpha").status,
            404
        );
        for ext in ["paths", "f32"] {
            let _ = std::fs::remove_file(format!("{vecs}.{ext}"));
        }
        done(dirs);
    }

    #[test]
    fn views_draw_what_a_share_gives() {
        // E603: b's view draws a file a shares with b (read right), for b's
        // readers too; not a path outside the share, not for a project the
        // share is not to, not after it is revoked.
        let (h, dirs) = host_with("viewshare", "view-specs b\nview-specs c\n");
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        put_files(
            &h,
            "a",
            &[
                ("pub/data.csv", b"month,units\njan,4\nfeb,9\n"),
                ("priv/secret.csv", b"month,units\njan,777\n"),
            ],
        );
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(post("a.localhost", OA, issue, b"").status, 200);
        let view = |src: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Partner units\n  source:\n    s:\n      \
                 from: file:share:{src}\n  mark: bar\n  x: {{field: month}}\n  y: {{field: units}}\n"
            )
        };
        let (shared, secret) = (view("a/s/pub/data.csv"), view("a/s/priv/secret.csv"));
        put_files(
            &h,
            "b",
            &[
                ("views/a.yaml", shared.as_bytes()),
                ("views/secret.yaml", secret.as_bytes()),
            ],
        );
        put_files(&h, "c", &[("views/a.yaml", shared.as_bytes())]);
        let rb = Some(("b-reader", "pw"));
        let body = |r: Response| (r.status, String::from_utf8(r.body).unwrap());
        let (st, vl) = body(get(
            "b.localhost",
            rb,
            "/view?path=views/a.yaml&as=vega-lite",
        ));
        assert!(
            st == 200 && vl.contains("\"units\":9") && !vl.contains("777"),
            "{st} {vl}"
        );
        assert_eq!(
            get("b.localhost", rb, "/view?path=views/a.yaml&as=svg").status,
            200
        );
        let (st, page) = body(get("b.localhost", rb, "/view?path=views/a.yaml"));
        assert!(st == 200 && page.contains("<svg") && !page.contains("not readable"));
        // A preview of unsaved text reads the share too.
        let edited = shared.replace("Partner units", "Edited");
        let (st, pre) = body(post("b.localhost", OB, "/api/view", edited.as_bytes()));
        assert!(st == 200 && pre.contains(">Edited<"), "{st} {pre}");
        // Refused: a path the share does not cover, a project it is not to.
        let (st, e) = body(get(
            "b.localhost",
            OB,
            "/view?path=views/secret.yaml&as=svg",
        ));
        assert!(
            st == 422 && e.contains("not readable") && !e.contains("777"),
            "{st} {e}"
        );
        let oc = Some(("c-owner", "pw"));
        let (st, e) = body(get("c.localhost", oc, "/view?path=views/a.yaml&as=svg"));
        assert!(st == 422 && e.contains("not readable"), "{st} {e}");
        // Revoked: refused.
        assert_eq!(
            post("a.localhost", OA, "/shares/revoke?name=s", b"").status,
            200
        );
        let (st, e) = body(get("b.localhost", rb, "/view?path=views/a.yaml&as=svg"));
        assert!(st == 422 && e.contains("not readable"), "{st} {e}");
        // Nothing of a's was stored in b.
        let mut l = h.projects["b"].live.lock().unwrap();
        assert!(l.stat("pub/data.csv").unwrap().is_none());
        drop(l);
        done(dirs);
    }

    #[test]
    fn spec_patches_check_a_view_with_what_a_share_gives() {
        // E911: a patch to b's view over a file a shares is drawn with the
        // share to check it; a reader cannot patch; after the share is
        // revoked the same patch is refused and nothing is written.
        let (h, dirs) = host_with("patchshare", "spec-patches b\n");
        let post = |who, path: &str, body: &[u8]| {
            h.handle(req("POST", "b.localhost", Some((who, "pw")), path, body))
        };
        put_files(&h, "a", &[("pub/data.csv", b"month,units\njan,4\nfeb,9\n")]);
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(
            h.handle(req("POST", "a.localhost", OA, issue, b"")).status,
            200
        );
        let view = "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Partner units\n  source:\n    s:\n      \
                    from: file:share:a/s/pub/data.csv\n  mark: bar\n  x: {field: month}\n  y: {field: units}\n";
        put_files(&h, "b", &[("views/a.yaml", view.as_bytes())]);
        let edit = br#"[{"op":"replace","path":"/spec/title","value":"Edited"}]"#;
        let at = "/api/patch?path=views/a.yaml";
        assert_eq!(post("b-reader", at, edit).status, 403);
        let r = post("b-writer", at, edit);
        let text = String::from_utf8_lossy(&r.body).to_string();
        assert!(
            r.status == 200 && text.contains("\"title\":\"Edited\""),
            "{} {text}",
            r.status
        );
        // The tool route reads the share the same way.
        let tool = br#"{"path":"views/a.yaml","patch":[{"op":"replace","path":"/spec/mark","value":"point"}]}"#;
        let r = post("b-writer", "/api/tool/spec_patch", tool);
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        assert_eq!(
            h.handle(req("POST", "a.localhost", OA, "/shares/revoke?name=s", b""))
                .status,
            200
        );
        let again = br#"[{"op":"replace","path":"/spec/title","value":"Again"}]"#;
        let r = post("b-writer", at, again);
        let text = String::from_utf8_lossy(&r.body).to_string();
        assert!(
            r.status == 422 && text.contains("\"code\":\"draw\""),
            "{} {text}",
            r.status
        );
        let mut l = h.projects["b"].live.lock().unwrap();
        let (_, id) = l.stat("views/a.yaml").unwrap().unwrap();
        let now = String::from_utf8(l.read(&id).unwrap().to_vec()).unwrap();
        assert!(
            now.contains("title: Edited") && !now.contains("Again"),
            "{now}"
        );
        assert!(l.stat("pub/data.csv").unwrap().is_none());
        drop(l);
        done(dirs);
    }

    #[test]
    fn views_use_designs_a_share_gives() {
        // E605: b's view takes a's brand design through a share, with the
        // CSS and base design next to it in a; not b's files of the same
        // names, not a file outside the share, not for c, not after revoke.
        let (h, dirs) = host_with("designshare", "view-specs b\nview-specs c\n");
        let get = |host: &str, who, path: &str| {
            let r = h.handle(req("GET", host, who, path, b""));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        let post = |host: &str, path: &str| h.handle(req("POST", host, OA, path, b"")).status;
        let design = |name: &str, css: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: {name}\nspec:\n  \
                 use: file:designs/base.yaml\n  css.from: file:{css}\n  \
                 css.palette: [\"--chart-1\", \"--chart-2\"]\n"
            )
        };
        let (brand, leaky) = (
            design("brand", "designs/tokens.css"),
            design("leaky", "priv/tokens.css"),
        );
        let base =
            "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: base\nspec:\n  font.size: 13\n";
        put_files(
            &h,
            "a",
            &[
                ("designs/brand.yaml", brand.as_bytes()),
                ("designs/leaky.yaml", leaky.as_bytes()),
                ("designs/base.yaml", base.as_bytes()),
                (
                    "designs/tokens.css",
                    b":root { --chart-1: #0b6e4f; --chart-2: #c2410c; }\n",
                ),
                (
                    "priv/tokens.css",
                    b":root { --chart-1: #123456; --chart-2: #654321; }\n",
                ),
            ],
        );
        let issue = "/shares/issue?name=s&to=b&scope=path:designs&right=read&expires=600";
        assert_eq!(post("a.localhost", issue), 200);
        let view = |d: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Units\n  design: file:{d}\n  \
                 source:\n    s:\n      from: file:data/s.csv\n  mark: line\n  x: {{field: step}}\n  \
                 y: {{field: units}}\n  color: {{field: team}}\n"
            )
        };
        let mine = "apiVersion: ikam/v1\nkind: Design\nmetadata:\n  name: mine\nspec:\n  \
            use: file:share:a/s/designs/brand.yaml\n  font.size: 17\n";
        let own: [(&str, &[u8]); 3] = [
            (
                "data/s.csv",
                b"step,units,team\n1,4,x\n2,9,x\n1,3,y\n2,5,y\n",
            ),
            (
                "designs/tokens.css",
                b":root { --chart-1: #ff00ff; --chart-2: #00ffff; }\n",
            ),
            (
                "designs/base.yaml",
                b"apiVersion: ikam/v1\nkind: Design\nspec:\n  font.size: 21\n",
            ),
        ];
        let views = [
            view("share:a/s/designs/brand.yaml"),
            view("share:a/s/designs/leaky.yaml"),
            view("designs/mine.yaml"),
        ];
        for p in ["b", "c"] {
            let mut files = own.to_vec();
            files.extend([
                ("views/brand.yaml", views[0].as_bytes()),
                ("views/leaky.yaml", views[1].as_bytes()),
                ("views/mine.yaml", views[2].as_bytes()),
                ("designs/mine.yaml", mine.as_bytes()),
            ]);
            put_files(&h, p, &files);
        }
        let rb = Some(("b-reader", "pw"));
        let svg = |p: &str, who, v: &str| {
            get(
                &format!("{p}.localhost"),
                who,
                &format!("/view?path=views/{v}.yaml&as=svg"),
            )
        };
        let (st, s) = svg("b", rb, "brand");
        assert!(
            st == 200 && s.contains("stroke=\"#0b6e4f\"") && s.contains("stroke=\"#c2410c\""),
            "{st} {s}"
        );
        assert!(
            s.contains("font-size=\"13\"")
                && !s.contains("#ff00ff")
                && !s.contains("font-size=\"21\"")
        );
        let (st, page) = get("b.localhost", rb, "/view?path=views/brand.yaml");
        assert!(st == 200 && page.contains("#0b6e4f"), "{st}");
        let (st, s) = svg("b", rb, "mine");
        assert!(
            st == 200 && s.contains("#0b6e4f") && s.contains("font-size=\"17\""),
            "{st} {s}"
        );
        // CSS outside the share's scope, and a project the share is not to.
        let (st, e) = svg("b", OB, "leaky");
        assert!(
            st == 422 && e.contains("not readable") && !e.contains("#123456"),
            "{st} {e}"
        );
        let oc = Some(("c-owner", "pw"));
        let (st, e) = svg("c", oc, "brand");
        assert!(st == 422 && e.contains("not readable"), "{st} {e}");
        // A share is pinned: a's new color shows once a issues it again.
        put_files(
            &h,
            "a",
            &[(
                "designs/tokens.css",
                b":root { --chart-1: #1d4ed8; --chart-2: #c2410c; }\n",
            )],
        );
        assert!(svg("b", rb, "brand").1.contains("#0b6e4f"));
        assert_eq!(post("a.localhost", issue), 200);
        let (st, s) = svg("b", rb, "brand");
        assert!(
            st == 200 && s.contains("#1d4ed8") && !s.contains("#0b6e4f"),
            "{st} {s}"
        );
        // E606: b's design page draws b's views over the shared design, and
        // a preview of b's design reads the share too; each file once.
        let (st, page) = get("b.localhost", rb, "/design?path=designs/mine.yaml");
        assert!(
            st == 200 && page.contains("Views that use it (1)") && page.contains("#1d4ed8"),
            "{st} {page}"
        );
        let draft = mine.replace("17", "19");
        let r = h.handle(req(
            "POST",
            "b.localhost",
            OB,
            "/api/design?path=designs/mine.yaml",
            draft.as_bytes(),
        ));
        let out = String::from_utf8(r.body).unwrap();
        assert!(
            r.status == 200 && out.contains("font-size=\"19\"") && out.contains("#1d4ed8"),
            "{out}"
        );
        assert_eq!(post("a.localhost", "/shares/revoke?name=s"), 200);
        let (st, e) = svg("b", rb, "mine");
        assert!(st == 422 && e.contains("not readable"), "{st} {e}");
        done(dirs);
    }

    #[test]
    fn views_draw_the_part_of_a_file_a_section_gives() {
        // E607: a section share draws its granted rows and nothing past
        // them; a fragments share draws its fragment; not another file
        // through either share, not after revoke.
        let (h, dirs) = host_with("sectionview", "view-specs b\n");
        let get = |path: &str| {
            let r = h.handle(req("GET", "b.localhost", OB, path, b""));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        let post = |path: &str| h.handle(req("POST", "a.localhost", OA, path, b"")).status;
        let (head, open) = ("region,units\n", "north,4\nsouth,9\n");
        let units = format!("{head}{open}east,777\nwest,888\n");
        put_files(
            &h,
            "a",
            &[
                ("pub/units.csv", units.as_bytes()),
                ("pub/q4.csv", b"region,units\nnorth,5\nsouth,6\n"),
                ("pub/other.csv", b"region,units\nnorth,555\n"),
            ],
        );
        let q4 = match h.projects["a"].live.lock().unwrap().stat("pub/q4.csv") {
            Ok(Some((_, id))) => id.to_hex(),
            _ => panic!("no pub/q4.csv"),
        };
        let end = head.len() + open.len();
        for (name, scope) in [
            ("sec", format!("section:pub/units.csv@0-{end}")),
            ("frag", format!("fragments:{q4}")),
        ] {
            let issue =
                format!("/shares/issue?name={name}&to=b&scope={scope}&right=read&expires=600");
            assert_eq!(post(&issue), 200);
        }
        let view = |src: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: View\nspec:\n  title: Partner units\n  source:\n    s:\n      \
                 from: file:share:{src}\n  mark: bar\n  x: {{field: region}}\n  y: {{field: units}}\n"
            )
        };
        // A fragment has no file name, so its view says how to read it.
        let frag = view(&format!("a/frag/fragments/{q4}"))
            .replace("\n  mark:", "\n      as: csv\n  mark:");
        let views = [
            view("a/sec/pub/units.csv"),
            frag,
            view("a/sec/pub/other.csv"),
            view("a/frag/pub/q4.csv"),
        ];
        put_files(
            &h,
            "b",
            &[
                ("views/sec.yaml", views[0].as_bytes()),
                ("views/frag.yaml", views[1].as_bytes()),
                ("views/other.yaml", views[2].as_bytes()),
                ("views/path.yaml", views[3].as_bytes()),
            ],
        );
        let vl = |v: &str| get(&format!("/view?path=views/{v}.yaml&as=vega-lite"));
        let (st, sec) = vl("sec");
        assert!(
            st == 200
                && sec.contains("\"units\":4")
                && sec.contains("\"units\":9")
                && !sec.contains("777")
                && !sec.contains("888"),
            "{st} {sec}"
        );
        let (st, frag) = vl("frag");
        assert!(
            st == 200 && frag.contains("\"units\":5") && frag.contains("\"units\":6"),
            "{st} {frag}"
        );
        for v in ["other", "path"] {
            let (st, e) = vl(v);
            assert!(
                st == 422 && e.contains("not readable") && !e.contains("555"),
                "{v} {st} {e}"
            );
        }
        assert_eq!(post("/shares/revoke?name=sec"), 200);
        let (st, e) = vl("sec");
        assert!(st == 422 && e.contains("not readable"), "{st} {e}");
        done(dirs);
    }

    #[test]
    fn owners_see_and_change_shares_on_a_page() {
        // E608: the owner's shares page lists each share's scope as issued,
        // its state and what a section gives; others get 403 and no link.
        // Issuing a section again after its file changed is refused unless
        // the owner checked the ranges.
        let (h, dirs) = host_with("sharepage", "");
        let call = |who: &str, method: &str, path: &str| {
            let r = h.handle(req(method, "a.localhost", Some((who, "pw")), path, b""));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        let put = |text: &str| {
            let mut l = h.projects["a"].live.lock().unwrap();
            l.apply(vec![live::Op::Put("pub/units.csv".into(), text.into())])
                .unwrap();
            l.flush(true).unwrap();
        };
        put("region,units\nnorth,4\nsouth,9\neast,777\n");
        let one = match h.projects["a"].live.lock().unwrap().stat("pub/one.md") {
            Ok(Some((_, id))) => id.to_hex(),
            _ => panic!("no pub/one.md"),
        };
        let scopes = [
            ("sec", "section:pub/units.csv@0-29".to_string()),
            ("whole", "path:pub".to_string()),
            ("frag", format!("fragments:{one}")),
            ("rec", "records:a..b".to_string()),
        ];
        let issue = |name: &str, scope: &str, extra: &str| {
            call(
                "a-owner",
                "POST",
                &format!(
                    "/shares/issue?name={name}&to=b&scope={scope}&right=read&expires=600{extra}"
                ),
            )
        };
        for (name, scope) in &scopes {
            assert_eq!(issue(name, scope, "").0, 200, "{name}");
        }
        assert_eq!(issue("old", "path:pub", "").0, 200);
        assert_eq!(
            call(
                "a-owner",
                "POST",
                "/shares/issue?name=old&to=b&scope=path:pub&right=read&expires=0"
            )
            .0,
            200
        );
        let list = |name: &str| {
            let (st, body) = call("a-owner", "GET", "/shares");
            assert_eq!(st, 200);
            body.split("},{")
                .find(|r| r.contains(&format!("\"name\":\"{name}\"")))
                .unwrap_or_default()
                .to_string()
        };
        for (name, scope) in &scopes {
            let row = list(name);
            assert!(
                row.contains(&format!("\"scope_text\":\"{scope}\""))
                    && row.contains("\"expired\":false")
                    && row.contains("\"behind\":false")
                    && row.contains("\"changed\":false"),
                "{row}"
            );
        }
        assert!(list("old").contains("\"expired\":true"));
        let (st, page) = call("a-owner", "GET", "/shares/page");
        assert!(
            st == 200
                && page.contains("section:pub/units.csv@0-29")
                && page.contains("gives: region,units ⏎ north,4 ⏎ south,9")
                && page.contains(">current<")
                && page.contains("ended ")
                && !page.contains("east,777"),
            "{st} {page}"
        );
        for who in ["a-writer", "a-reader"] {
            assert_eq!(call(who, "GET", "/shares/page").0, 403);
            assert!(!call(who, "GET", "/").1.contains("shares/page"));
        }
        assert!(call("a-owner", "GET", "/").1.contains("shares/page"));
        // A private row goes in at the top of the shared file.
        put("region,units\nboard-pay,999\nnorth,4\nsouth,9\neast,777\n");
        assert!(list("sec").contains("\"changed\":true"));
        assert!(list("whole").contains("\"behind\":true"));
        let (_, page) = call("a-owner", "GET", "/shares/page");
        assert!(
            page.contains("would give: region,units ⏎ board-pay,999")
                && page.contains("its file changed"),
            "{page}"
        );
        let (st, e) = issue("sec", "section:pub/units.csv@0-29", "");
        assert!(st == 409 && e.contains("changed since sec"), "{st} {e}");
        // The share still gives what it gave.
        let r = h.handle(req(
            "GET",
            "b.localhost",
            OB,
            "/from/a/sec/read?path=pub/units.csv&range=0-29",
            b"",
        ));
        assert_eq!(r.body, b"region,units\nnorth,4\nsouth,9\n");
        // Ranges the owner checked, or a new name, are issued.
        assert_eq!(
            issue("sec", "section:pub/units.csv@0-13,27-43", "&checked=1").0,
            200
        );
        assert!(list("sec").contains("\"changed\":false"));
        assert_eq!(issue("sec2", "section:pub/units.csv@0-29", "").0, 200);
        assert_eq!(call("a-owner", "POST", "/shares/revoke?name=whole").0, 200);
        let (_, page) = call("a-owner", "GET", "/shares/page");
        assert!(!page.contains("data-name=\"whole\""));
        done(dirs);
    }

    #[test]
    fn the_shared_page_counts_each_sources_share_rate() {
        // Listing what a shares reads a's store, so it takes a's share rate
        // like any read through a's shares; c shares nothing with b, so a
        // visit costs c nothing.
        let (h, dirs) = host_with("sharedrate", "share-rate a 1/m\nshare-rate c 1/m\n");
        let call = |p: &str, who: &str, method: &str, path: &str| {
            let r = h.handle(req(
                method,
                &format!("{p}.localhost"),
                Some((who, "pw")),
                path,
                b"",
            ));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        put_files(&h, "a", &[("pub/units.csv", b"region,units\nnorth,4\n")]);
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(call("a", "a-owner", "POST", issue).0, 200);
        let (st, page) = call("b", "b-reader", "GET", "/shared");
        assert!(
            st == 200 && page.contains("s from a") && !page.contains("Not listed"),
            "{st} {page}"
        );
        let (st, page) = call("b", "b-reader", "GET", "/shared");
        assert!(
            st == 200
                && page.contains("Not listed now: shares from a,")
                && !page.contains("units.csv")
                && !page.contains("Nothing is shared"),
            "{st} {page}"
        );
        // The visit took a's place for b: a read through the share waits too.
        let read = call("b", "b-reader", "GET", "/from/a/s/files").0;
        assert_eq!(read, 429);
        done(dirs);
    }

    #[test]
    fn the_shared_page_does_not_wait_for_a_busy_project() {
        // E612: c is held by a long job; b's shared-with-us page still
        // answers soon, lists a's share, and says some projects were busy
        // without naming c.
        let (h, dirs) = host_with("sharedbusy", "view-specs b\n");
        let call = |p: &str, who: &str, method: &str, path: &str| {
            let r = h.handle(req(
                method,
                &format!("{p}.localhost"),
                Some((who, "pw")),
                path,
                b"",
            ));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(call("a", "a-owner", "POST", issue).0, 200);
        let (_, page) = call("b", "b-reader", "GET", "/shared");
        assert!(
            page.contains("s from a") && !page.contains("busy"),
            "{page}"
        );
        let held = std::sync::Barrier::new(2);
        std::thread::scope(|t| {
            t.spawn(|| {
                let _job = h.projects["c"].live.lock().unwrap();
                held.wait();
                std::thread::sleep(Duration::from_secs(3));
            });
            held.wait();
            let t0 = std::time::Instant::now();
            let (st, page) = call("b", "b-reader", "GET", "/shared");
            let took = t0.elapsed();
            assert!(took < Duration::from_secs(2), "{took:?}");
            assert!(
                st == 200
                    && page.contains("s from a")
                    && page.contains("Some other projects were busy")
                    && !page.contains("from c"),
                "{st} {page}"
            );
        });
        done(dirs);
    }

    #[test]
    fn views_start_from_files_shared_with_the_project() {
        // E609: b's users list what other projects share with b and start
        // a view over a shared data file; nothing of other shares, nothing
        // for c, nothing after revoke.
        let (h, dirs) = host_with("sharedpage", "view-specs b\nview-specs c\n");
        let call = |p: &str, who: &str, method: &str, path: &str, body: &[u8]| {
            let r = h.handle(req(
                method,
                &format!("{p}.localhost"),
                Some((who, "pw")),
                path,
                body,
            ));
            (r.status, String::from_utf8(r.body).unwrap())
        };
        put_files(
            &h,
            "a",
            &[(
                "pub/units.csv",
                b"region,units\nnorth,4\nsouth,9\neast,777\n",
            )],
        );
        for (name, to, scope) in [
            ("s", "b", "path:pub"),
            ("sec", "b", "section:pub/units.csv@0-29"),
            ("other", "c", "path:priv"),
        ] {
            let issue =
                format!("/shares/issue?name={name}&to={to}&scope={scope}&right=read&expires=600");
            assert_eq!(call("a", "a-owner", "POST", &issue, b"").0, 200);
        }
        let (st, page) = call("b", "b-reader", "GET", "/shared", b"");
        let chart = "view?path=units.view.yaml&amp;from=share%3Aa/s/pub/units.csv\">chart<";
        assert!(
            st == 200
                && page.contains("s from a")
                && page.contains("sec from a")
                && page.contains(chart)
                && page.contains("<code>pub/one.md</code></li>")
                && page.contains("part of pub/units.csv")
                && !page.contains("other from")
                && !page.contains("priv"),
            "{st} {page}"
        );
        // The section's chart gets the next free name.
        assert!(page.contains("view?path=units-2.view.yaml&amp;from=share%3Aa/sec/"));
        let (st, page) = call("c", "c-owner", "GET", "/shared", b"");
        assert!(st == 200 && page.contains("other from a") && !page.contains("units"));
        assert!(
            call("b", "b-reader", "GET", "/", b"")
                .1
                .contains("shared with us")
        );
        // Chart: the new view's page, its spec naming the share, drawn.
        let start = "/view?path=units.view.yaml&from=share:a/s/pub/units.csv";
        let (st, page) = call("b", "b-reader", "GET", start, b"");
        assert!(
            st == 200 && page.contains("file:share:a/s/pub/units.csv") && page.contains("<svg"),
            "{st} {page}"
        );
        let (st, spec) = call("b", "b-writer", "GET", &format!("{start}&as=spec"), b"");
        assert_eq!(st, 200);
        let (st, vl) = call(
            "b",
            "b-reader",
            "GET",
            &format!("{start}&as=vega-lite"),
            b"",
        );
        assert!(st == 200 && vl.contains("\"units\":777"), "{st} {vl}");
        let sec = "/view?path=units-2.view.yaml&from=share:a/sec/pub/units.csv&as=vega-lite";
        let (st, vl) = call("b", "b-reader", "GET", sec, b"");
        assert!(
            st == 200 && vl.contains("\"units\":9") && !vl.contains("777"),
            "{st} {vl}"
        );
        // Saved, it draws as any view; c cannot start one over b's share.
        let (st, _) = call(
            "b",
            "b-writer",
            "PUT",
            "/dav/units.view.yaml",
            spec.as_bytes(),
        );
        assert!(st == 201 || st == 204, "{st}");
        let (st, vl) = call(
            "b",
            "b-reader",
            "GET",
            "/view?path=units.view.yaml&as=vega-lite",
            b"",
        );
        assert!(st == 200 && vl.contains("\"units\":4"), "{st} {vl}");
        let (st, e) = call(
            "c",
            "c-owner",
            "GET",
            &start.replace("units.view", "x.view"),
            b"",
        );
        assert!(
            st == 422 && e.contains("not readable") && !e.contains("777"),
            "{st} {e}"
        );
        assert_eq!(
            call("a", "a-owner", "POST", "/shares/revoke?name=s", b"").0,
            200
        );
        let (_, page) = call("b", "b-reader", "GET", "/shared", b"");
        assert!(!page.contains("s from a</h2>") || page.contains("sec from a"));
        assert!(!page.contains("from=share%3Aa/s/"), "{page}");
        // Without view-specs the page lists the files and offers no chart.
        put_files(&h, "b", &[("t.csv", b"k,v\nx,1\n")]);
        let issue = "/shares/issue?name=back&to=a&scope=path:t.csv&right=read&expires=600";
        assert_eq!(call("b", "b-owner", "POST", issue, b"").0, 200);
        let (st, page) = call("a", "a-owner", "GET", "/shared", b"");
        assert!(
            st == 200 && page.contains("<code>t.csv</code></li>") && !page.contains("chart</a>"),
            "{st} {page}"
        );
        done(dirs);
    }

    fn put_files(h: &Host, p: &str, files: &[(&str, &[u8])]) {
        let mut l = h.projects[p].live.lock().unwrap();
        let ops = files
            .iter()
            .map(|f| live::Op::Put(f.0.into(), f.1.to_vec()))
            .collect();
        l.apply(ops).unwrap();
        l.flush(true).unwrap();
    }

    #[test]
    fn a_merge_at_a_folder_keeps_clear_of_the_receivers_own_files() {
        // E598: both projects have pub/notes.md; b takes a's in at from/a.
        let (h, dirs) = host("merge-at");
        let post = |host: &str, who, path: &str| {
            let r = h.handle(req("POST", host, who, path, b""));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        let put = |host: &str, who, path: &str, body: &[u8]| {
            let r = h.handle(req("PUT", host, who, path, body));
            assert!(r.status < 300, "{path}: {}", r.status);
        };
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        put("a.localhost", OA, "/dav/pub/notes.md", b"a's notes\n");
        put_files(&h, "b", &[("pub/notes.md", b"b's notes\n")]);
        let issue = "/shares/issue?name=pub&to=b&scope=path:pub&right=merge&expires=600";
        assert_eq!(post("a.localhost", OA, issue).0, 200);
        let (st, body) = post("b.localhost", OB, "/from/a/pub/merge");
        assert_eq!(st, 409, "{body}");
        for bad in ["..", "x/../y", "x/./.."] {
            let (st, body) = post("b.localhost", OB, &format!("/from/a/pub/merge?at={bad}"));
            assert_eq!(st, 400, "{bad}: {body}");
        }
        let (st, body) = post("b.localhost", OB, "/from/a/pub/merge?at=from/a");
        assert_eq!(st, 200, "{body}");
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/notes.md").body,
            b"b's notes\n"
        );
        assert_eq!(
            get("b.localhost", OB, "/dav/from/a/pub/notes.md").body,
            b"a's notes\n"
        );
        // a changes its notes and shares again; b takes them in again there.
        put("a.localhost", OA, "/dav/pub/notes.md", b"a's notes v2\n");
        assert_eq!(post("a.localhost", OA, issue).0, 200);
        assert_eq!(
            post("b.localhost", OB, "/from/a/pub/merge?at=from/a").0,
            200
        );
        assert_eq!(
            get("b.localhost", OB, "/dav/from/a/pub/notes.md").body,
            b"a's notes v2\n"
        );
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/notes.md").body,
            b"b's notes\n"
        );
        // A records share refuses a folder.
        let rec = "/shares/issue?name=rows&to=b&scope=records:a..&right=merge&expires=600";
        assert_eq!(post("a.localhost", OA, rec).0, 200);
        let (st, body) = post("b.localhost", OB, "/from/a/rows/merge?at=from/a");
        assert_eq!(st, 400, "{body}");
        done(dirs);
    }

    #[test]
    fn line_merges_through_shares_only_when_asked() {
        // E417: with `lines=1`, a merge or an accept keeps both sides'
        // edits to different lines of one file; the same lines answer 409.
        let (h, dirs) = host("lines");
        let post = |host: &str, who, path: &str, body: &[u8]| {
            let r = h.handle(req("POST", host, who, path, body));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        let put = |host: &str, who, path: &str, body: &[u8]| {
            let r = h.handle(req("PUT", host, who, path, body));
            assert!(r.status < 300, "{path}: {}", r.status);
        };
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b"")).body;
        let issue = "/shares/issue?name=pub&to=b&scope=path:pub&right=merge&expires=600";
        put(
            "a.localhost",
            OA,
            "/dav/pub/lines.md",
            b"one\ntwo\nthree\nfour\n",
        );
        assert_eq!(post("a.localhost", OA, issue, b"").0, 200);
        assert_eq!(post("b.localhost", OB, "/from/a/pub/merge", b"").0, 200);
        // b edits line 1, a edits line 4, and a shares again.
        put(
            "b.localhost",
            OB,
            "/dav/pub/lines.md",
            b"ONE\ntwo\nthree\nfour\n",
        );
        put(
            "a.localhost",
            OA,
            "/dav/pub/lines.md",
            b"one\ntwo\nthree\nFOUR\n",
        );
        assert_eq!(post("a.localhost", OA, issue, b"").0, 200);
        let (st, body) = post("b.localhost", OB, "/from/a/pub/merge", b"");
        assert_eq!(st, 409, "{body}");
        assert!(body.contains("Path(\"pub/lines.md\")"), "{body}");
        let (st, body) = post("b.localhost", OB, "/from/a/pub/merge?lines=1", b"");
        assert_eq!(st, 200, "{body}");
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/lines.md"),
            b"ONE\ntwo\nthree\nFOUR\n"
        );
        // Both edit line 2: refused, b's file as it was.
        put(
            "b.localhost",
            OB,
            "/dav/pub/lines.md",
            b"ONE\nb2\nthree\nFOUR\n",
        );
        put(
            "a.localhost",
            OA,
            "/dav/pub/lines.md",
            b"one\na2\nthree\nFOUR\n",
        );
        assert_eq!(post("a.localhost", OA, issue, b"").0, 200);
        let (st, body) = post("b.localhost", OB, "/from/a/pub/merge?lines=1", b"");
        assert_eq!(st, 409, "{body}");
        assert!(body.contains("Lines"), "{body}");
        assert_eq!(
            get("b.localhost", OB, "/dav/pub/lines.md"),
            b"ONE\nb2\nthree\nFOUR\n"
        );
        // A proposal accepted by a's owner merges by lines when asked.
        let prop = "/shares/issue?name=p&to=b&scope=path:pub&right=propose&expires=600";
        assert_eq!(post("a.localhost", OA, prop, b"").0, 200);
        let (st, _) = post(
            "b.localhost",
            Some(("b-writer", "pw")),
            "/from/a/p/propose?path=pub/lines.md",
            b"one\na2\nthree\nFOUR\nfive, from b\n",
        );
        assert_eq!(st, 200);
        put(
            "a.localhost",
            OA,
            "/dav/pub/lines.md",
            b"one, a\na2\nthree\nFOUR\n",
        );
        assert_eq!(post("a.localhost", OA, "/shares/accept?name=p", b"").0, 409);
        let (st, body) = post("a.localhost", OA, "/shares/accept?name=p&lines=1", b"");
        assert_eq!(st, 200, "{body}");
        assert_eq!(
            get("a.localhost", OA, "/dav/pub/lines.md"),
            b"one, a\na2\nthree\nFOUR\nfive, from b\n"
        );
        done(dirs);
    }

    #[test]
    fn a_merge_keeps_to_the_receivers_store_limit() {
        let (h, dirs) = host("quota");
        let post = |host: &str, who, path: &str| h.handle(req("POST", host, who, path, b""));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let issue = post(
            "a.localhost",
            OA,
            "/shares/issue?name=pub&to=b&scope=path:pub&right=merge&expires=600",
        );
        assert_eq!(issue.status, 200);
        {
            let mut b = h.projects["b"].live.lock().unwrap();
            let used = b.used_bytes();
            b.max_store = Some(used + 4);
        }
        assert_eq!(post("b.localhost", OB, "/from/a/pub/merge").status, 507);
        assert_eq!(get("b.localhost", OB, "/dav/pub/one.md").status, 404);
        assert_eq!(
            post("b.localhost", OB, "/from/a/pub/merge?into=shares").status,
            400
        );
        h.projects["b"].live.lock().unwrap().max_store = None;
        assert_eq!(post("b.localhost", OB, "/from/a/pub/merge").status, 200);
        assert_eq!(get("b.localhost", OB, "/dav/pub/one.md").status, 200);
        done(dirs);
    }

    #[test]
    fn section_and_fragment_merges_keep_to_the_store_limit() {
        let (h, dirs) = host("quota-scopes");
        let post = |host: &str, who, path: &str| h.handle(req("POST", host, who, path, b""));
        let two = match h.projects["a"].live.lock().unwrap().stat("pub/two.md") {
            Ok(Some((_, id))) => id,
            _ => panic!("no pub/two.md"),
        };
        for (name, scope) in [
            ("sec", "section:pub/one.md@0-12".to_string()),
            ("frag", format!("fragments:{}", two.to_hex())),
        ] {
            let issue =
                format!("/shares/issue?name={name}&to=b&scope={scope}&right=merge&expires=600");
            assert_eq!(post("a.localhost", OA, &issue).status, 200);
            let merge = format!("/from/a/{name}/merge");
            {
                let mut b = h.projects["b"].live.lock().unwrap();
                let used = b.used_bytes();
                b.max_store = Some(used + 4);
            }
            assert_eq!(post("b.localhost", OB, &merge).status, 507, "{name}");
            h.projects["b"].live.lock().unwrap().max_store = None;
            assert_eq!(post("b.localhost", OB, &merge).status, 200, "{name}");
        }
        done(dirs);
    }

    #[test]
    fn the_shares_in_list_does_not_wait_for_a_busy_project() {
        // E613: c is held by a long job; b's list of shares issued to it
        // answers soon, as 503 with Retry-After and no project named, and
        // lists a's share again once c is free.
        let (h, dirs) = host_with("inboundbusy", "");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let text = |r: Response| (r.status, String::from_utf8_lossy(&r.body).into_owned());
        let b = Some(("b-reader", "pw"));
        let issue = "/shares/issue?name=s&to=b&scope=path:pub&right=read&expires=600";
        assert_eq!(
            post("a.localhost", Some(("a-owner", "pw")), issue, b"").status,
            200
        );
        let (st, list) = text(get("b.localhost", b, "/from/"));
        assert!(
            st == 200 && list.contains(r#""from":"a","name":"s""#),
            "{st} {list}"
        );
        let held = std::sync::Barrier::new(2);
        std::thread::scope(|t| {
            t.spawn(|| {
                let _job = h.projects["c"].live.lock().unwrap();
                held.wait();
                std::thread::sleep(Duration::from_secs(3));
            });
            held.wait();
            let t0 = std::time::Instant::now();
            let r = get("b.localhost", b, "/from/");
            let took = t0.elapsed();
            assert!(took < Duration::from_secs(2), "{took:?}");
            assert!(
                r.headers
                    .iter()
                    .any(|(k, v)| k == "Retry-After" && v == "5"),
                "{:?}",
                r.headers
            );
            let (st, body) = text(r);
            assert!(
                st == 503 && body == "another project is busy; try again shortly",
                "{st} {body}"
            );
        });
        let (st, list) = text(get("b.localhost", b, "/from/"));
        assert!(
            st == 200 && list.contains(r#""from":"a","name":"s""#),
            "{st} {list}"
        );
        done(dirs);
    }

    #[test]
    fn proposals_wait_for_the_source_owner() {
        let (h, dirs) = host("propose");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        post(
            "a.localhost",
            OA,
            "/shares/issue?name=p&to=b&scope=path:pub&right=propose&expires=600",
            b"",
        );
        assert_eq!(
            post(
                "b.localhost",
                Some(("b-reader", "pw")),
                "/from/a/p/propose?path=pub/two.md",
                b"x"
            )
            .status,
            403
        );
        assert_eq!(
            post(
                "b.localhost",
                Some(("b-writer", "pw")),
                "/from/a/p/propose?path=priv/secret.md",
                b"x"
            )
            .status,
            404
        );
        let r = post(
            "b.localhost",
            Some(("b-writer", "pw")),
            "/from/a/p/propose?path=pub/two.md",
            b"beta, edited\n",
        );
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let get = |who, path: &str| h.handle(req("GET", "a.localhost", who, path, b""));
        assert_eq!(get(OA, "/dav/pub/two.md").body, b"beta\n");
        assert_eq!(
            post(
                "a.localhost",
                Some(("a-writer", "pw")),
                "/shares/accept?name=p",
                b""
            )
            .status,
            403
        );
        assert_eq!(
            post("a.localhost", OA, "/shares/accept?name=p", b"").status,
            200
        );
        assert_eq!(get(OA, "/dav/pub/two.md").body, b"beta, edited\n");
        done(dirs);
    }

    /// E580: drafts are the whole project's in a host, so only its owner
    /// opens one, and shares never see one: an issue pins the project's own
    /// ref, an accept merges into it, and so does a merge from a share.
    #[test]
    fn drafts_are_the_owners_and_shares_never_see_one() {
        let (h, dirs) = host("drafts");
        let post =
            |host: &str, who, path: &str, body: &[u8]| h.handle(req("POST", host, who, path, body));
        let get = |host: &str, who, path: &str| h.handle(req("GET", host, who, path, b""));
        let aw = Some(("a-writer", "pw"));
        let bw = Some(("b-writer", "pw"));
        let open = br#"{"name":"wip"}"#;
        // A writer can't move the project onto a draft, or off one.
        for tool in ["draft_open", "draft_promote", "draft_discard"] {
            let r = post("a.localhost", aw, &format!("/api/tool/{tool}"), open);
            assert_eq!(r.status, 403, "{tool}");
        }
        assert_eq!(get("a.localhost", aw, "/api/tool/drafts").status, 200);
        let main = home_head(&h.projects["a"].live.lock().unwrap()).unwrap();
        // The owner opens one and writes unreviewed text on it.
        let r = post("a.localhost", OA, "/api/tool/draft_open", open);
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let w = br#"{"path":"pub/one.md","content":"unreviewed\n"}"#;
        assert_eq!(post("a.localhost", OA, "/api/tool/write", w).status, 200);
        let c = br#"{"message":"wip"}"#;
        assert_eq!(post("a.localhost", OA, "/api/tool/commit", c).status, 200);
        assert_eq!(
            get("a.localhost", OA, "/dav/pub/one.md").body,
            b"unreviewed\n"
        );
        // A section is cut from the project's ref too: on main, the draft's
        // file was granted and every read of the share answered 404.
        let sec = "/shares/issue?name=sec&to=b&scope=section:pub/one.md@0-5&right=read&expires=600";
        assert_eq!(post("a.localhost", OA, sec, b"").status, 200);
        let r = get(
            "b.localhost",
            OB,
            "/from/a/sec/read?path=pub/one.md&range=0-5",
        );
        assert_eq!((r.status, r.body), (200, b"alpha".to_vec()));
        // A share issued now pins the project's ref, not the draft.
        let iss = post(
            "a.localhost",
            OA,
            "/shares/issue?name=pub&to=b&scope=path:pub&right=propose&expires=600",
            b"",
        );
        assert_eq!(iss.status, 200, "{}", String::from_utf8_lossy(&iss.body));
        let pinned = main.unwrap().to_hex();
        assert!(String::from_utf8_lossy(&iss.body).contains(&pinned));
        assert_eq!(
            get("b.localhost", OB, "/from/a/pub/read?path=pub/one.md").body,
            b"alpha shared\n"
        );
        // An accepted proposal goes into the project's ref; the draft stays.
        let r = post(
            "b.localhost",
            bw,
            "/from/a/pub/propose?path=pub/two.md",
            b"b's\n",
        );
        assert_eq!(r.status, 200);
        assert_eq!(
            post("a.localhost", OA, "/shares/accept?name=pub", b"").status,
            200
        );
        let l = h.projects["a"].live.lock().unwrap();
        assert_eq!(l.refname, "drafts/wip");
        let head = home_head(&l).unwrap().unwrap();
        let tree = crate::corpus::tree(&l.repo, &head).unwrap();
        let two = crate::corpus::lookup(&l.repo, &format!("{}:pub/two.md", head.to_hex())).unwrap();
        assert_eq!(l.repo.read_content(&two).unwrap(), b"b's\n");
        let one = crate::corpus::lookup(&l.repo, &format!("{}:pub/one.md", head.to_hex())).unwrap();
        assert_eq!(l.repo.read_content(&one).unwrap(), b"alpha shared\n");
        assert_ne!(Some(tree), l.base_tree());
        drop(l);
        // The receiver's owner on a draft: a merge still lands on b's ref.
        post(
            "a.localhost",
            OA,
            "/shares/issue?name=m&to=b&scope=path:pub&right=merge&expires=600",
            b"",
        );
        assert_eq!(
            h.handle(req("PUT", "b.localhost", OB, "/dav/b.md", b"b\n"))
                .status,
            201
        );
        h.projects["b"].live.lock().unwrap().flush(true).unwrap();
        let r = post("b.localhost", OB, "/api/tool/draft_open", open);
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let m = post("b.localhost", OB, "/from/a/m/merge", b"");
        assert_eq!(m.status, 200, "{}", String::from_utf8_lossy(&m.body));
        let l = h.projects["b"].live.lock().unwrap();
        let head = home_head(&l).unwrap().unwrap();
        assert!(crate::corpus::lookup(&l.repo, &format!("{}:pub/two.md", head.to_hex())).is_ok());
        drop(l);
        assert_eq!(get("b.localhost", OB, "/dav/pub/two.md").status, 404);
        done(dirs);
    }

    #[test]
    fn a_failing_project_leaves_the_others_serving() {
        let (h, dirs) = host("fault");
        let live = h.projects["a"].live.clone();
        // Poison a's lock, as a panic while serving it would.
        let _ = std::thread::spawn(move || {
            let _l = live.lock().unwrap();
            panic!("a fails");
        })
        .join();
        assert_eq!(
            h.handle(req("GET", "a.localhost", OA, "/dav/pub/one.md", b""))
                .status,
            500
        );
        assert_eq!(
            h.handle(req("PUT", "b.localhost", OB, "/dav/x.md", b"x"))
                .status,
            201
        );
        assert_eq!(
            h.handle(req("GET", "b.localhost", OB, "/dav/x.md", b""))
                .body,
            b"x"
        );
        done(dirs);
    }

    /// E416 bench: ranking through a folder share against a project that
    /// holds only the scope (keys and scores), how often whole-store BM25
    /// statistics would order the scope differently, and the cost. Synthetic
    /// Zipf text; `E416_FILES` files a side (2,000), `E416_QUERIES` (300).
    /// `cargo test --release --features embed --bin ikam share_rank_bench --
    /// --ignored --nocapture`.
    #[test]
    #[ignore]
    fn share_rank_bench() {
        use std::time::Instant;
        let env = |k: &str, d: usize| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        let (n, nq) = (env("E416_FILES", 2000), env("E416_QUERIES", 300));
        let (h, dirs) = host_with("rankbench", "share-rank a\n");
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Zipf over 20,000 words: cumulative weights 1/(rank+1).
        let vocab: Vec<String> = (0..20_000).map(|i| format!("w{i:x}q")).collect();
        let mut cum = Vec::with_capacity(vocab.len());
        let mut t = 0.0f64;
        for r in 0..vocab.len() {
            t += 1.0 / (r as f64 + 1.0);
            cum.push(t);
        }
        let word = |rnd: &mut dyn FnMut() -> u64| {
            let x = (rnd() >> 11) as f64 / (1u64 << 53) as f64 * t;
            &vocab[cum.partition_point(|c| *c < x).min(vocab.len() - 1)]
        };
        let doc = |rnd: &mut dyn FnMut() -> u64| {
            let len = 100 + (rnd() % 500) as usize;
            (0..len)
                .map(|_| word(rnd).as_str())
                .collect::<Vec<_>>()
                .join(" ")
                + "\n"
        };
        const DIM: usize = 64;
        let embed = |text: &str| {
            let mut v = vec![0f32; DIM];
            for w in text.split_whitespace() {
                let h = blake3::hash(w.as_bytes()).as_bytes()[0] as usize % DIM;
                v[h] += 1.0;
            }
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            v.iter().map(|x| x / n).collect::<Vec<f32>>()
        };
        let mut files: Vec<(String, String)> = Vec::new();
        let mut queries: Vec<String> = Vec::new();
        for i in 0..n {
            let text = doc(&mut rnd);
            let ws: Vec<&str> = text.split_whitespace().collect();
            let q: Vec<&str> = (0..3).map(|_| ws[rnd() as usize % ws.len()]).collect();
            let q = q.join(" ");
            if i % 4 == 0 {
                // A near copy outside the scope that matches the query better.
                files.push((format!("priv/near{i}.md"), format!("{text}{q} {q}\n")));
            }
            if queries.len() < nq {
                queries.push(q);
            }
            files.push((format!("pub/d{i}.md"), text));
            files.push((format!("priv/p{i}.md"), doc(&mut rnd)));
            if i % 4 == 1 {
                files.push((format!("pubx/x{i}.md"), doc(&mut rnd)));
            }
        }
        let t0 = Instant::now();
        let vecs = format!("{}.vecs", dirs[0].display());
        let paths: String = files.iter().map(|f| format!("{}\n", f.0)).collect();
        std::fs::write(format!("{vecs}.paths"), paths).unwrap();
        let flat: Vec<f32> = files.iter().flat_map(|f| embed(&f.1)).collect();
        std::fs::write(
            format!("{vecs}.f32"),
            ikam_kernel::vectors::from_f32s(&flat),
        )
        .unwrap();
        for (p, only_pub) in [("a", false), ("c", true)] {
            let mut l = h.projects[p].live.lock().unwrap();
            // c gets exactly a's pub/ files, host()'s two included.
            let mut ops: Vec<live::Op> = files
                .iter()
                .filter(|f| !only_pub || f.0.starts_with("pub/"))
                .map(|f| live::Op::Put(f.0.clone(), f.1.clone().into_bytes()))
                .collect();
            if only_pub {
                ops.push(live::Op::Put(
                    "pub/one.md".into(),
                    b"alpha shared\n".to_vec(),
                ));
                ops.push(live::Op::Put("pub/two.md".into(), b"beta\n".to_vec()));
            }
            l.apply(ops).unwrap();
            l.flush(true).unwrap();
            l.load_file_vectors(&vecs).unwrap();
            l.index_files();
        }
        let load = t0.elapsed().as_secs_f64();
        let issue = "/shares/issue?name=pub&to=b&scope=path:pub&right=read&expires=6000";
        assert_eq!(
            h.handle(req("POST", "a.localhost", OA, issue, b"")).status,
            200
        );
        let convex = live::Fuse::Convex(ikam_kernel::fusion::DEFAULT_ALPHA);
        let mut report = String::new();
        let enc = |v: &[f32]| {
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let pct = |mut v: Vec<f64>, p: f64| {
            v.sort_by(f64::total_cmp);
            v[((v.len() as f64 - 1.0) * p).round() as usize] * 1e3
        };
        for (mode, more) in [("keyword", 0), ("fused convex", 1), ("fused rrf", 2)] {
            let (mut same, mut outside, mut share_t, mut ref_t, mut own_t) =
                (0, 0, Vec::new(), Vec::new(), Vec::new());
            let mut first = None;
            for q in &queries {
                let qv = embed(q);
                let (v, extra, fuse) = match more {
                    0 => (None, String::new(), convex),
                    1 => (Some(qv.as_slice()), format!("&vector={}", enc(&qv)), convex),
                    _ => (
                        Some(qv.as_slice()),
                        format!("&vector={}&fuse=rrf", enc(&qv)),
                        live::Fuse::Rrf,
                    ),
                };
                let target = format!("/from/a/pub/rank?q={}{extra}", q.replace(' ', "+"));
                let t = Instant::now();
                let r = h.handle(req("GET", "b.localhost", OB, &target, b""));
                let dt = t.elapsed().as_secs_f64();
                if first.is_none() {
                    first = Some(dt);
                } else {
                    share_t.push(dt);
                }
                assert_eq!(r.status, 200);
                let (_, got) = hits(&r.body);
                outside += got.iter().filter(|(p, _)| !p.starts_with("pub/")).count();
                let t = Instant::now();
                let want = h.projects["c"]
                    .live
                    .lock()
                    .unwrap()
                    .rank_files(q, v, 10, fuse)
                    .unwrap();
                ref_t.push(t.elapsed().as_secs_f64());
                same += (got == want) as usize;
                let t = Instant::now();
                let own = h.projects["a"]
                    .live
                    .lock()
                    .unwrap()
                    .rank_files(q, v, 10, fuse)
                    .unwrap();
                own_t.push(t.elapsed().as_secs_f64());
                let _ = own;
            }
            report += &format!(
                "{mode}: same keys and scores {same}/{}; hits outside the scope {outside}; first call {:.1} ms; share p50 {:.2} ms p95 {:.2} ms; reference (c, in process) p50 {:.2} ms; a's own whole-store rank p50 {:.2} ms\n",
                queries.len(),
                first.unwrap() * 1e3,
                pct(share_t.clone(), 0.5),
                pct(share_t, 0.95),
                pct(ref_t, 0.5),
                pct(own_t, 0.5),
            );
        }
        // Whole-store statistics, filtered to the scope: how often the top
        // 10 would be ordered differently, and does a private edit move them?
        let mut differ = 0;
        for q in &queries {
            let mut a = h.projects["a"].live.lock().unwrap();
            let all = a.rank_files(q, None, usize::MAX >> 1, convex).unwrap();
            let filtered: Vec<String> = all
                .iter()
                .filter(|(p, _)| p.starts_with("pub/"))
                .take(10)
                .map(|(p, _)| p.clone())
                .collect();
            drop(a);
            let want: Vec<String> = h.projects["c"]
                .live
                .lock()
                .unwrap()
                .rank_files(q, None, 10, convex)
                .unwrap()
                .into_iter()
                .map(|x| x.0)
                .collect();
            differ += (filtered != want) as usize;
        }
        report += &format!(
            "whole-store BM25 filtered to the scope: top 10 ordered differently for {differ}/{} queries\n",
            queries.len()
        );
        // A private file added: does an in-scope score move under each?
        let q = &queries[0];
        let score = |h: &Host, scoped: bool| -> f32 {
            if scoped {
                let r = h.handle(req(
                    "GET",
                    "b.localhost",
                    OB,
                    &format!("/from/a/pub/rank?q={}", q.replace(' ', "+")),
                    b"",
                ));
                hits(&r.body).1[0].1
            } else {
                let mut a = h.projects["a"].live.lock().unwrap();
                a.rank_files(q, None, usize::MAX >> 1, convex)
                    .unwrap()
                    .into_iter()
                    .find(|x| x.0.starts_with("pub/"))
                    .unwrap()
                    .1
            }
        };
        let (s0, g0) = (score(&h, true), score(&h, false));
        put_files(
            &h,
            "a",
            &[("priv/extra.md", format!("{q} {q} {q}\n").as_bytes())],
        );
        assert_eq!(
            h.handle(req("POST", "a.localhost", OA, issue, b"")).status,
            200
        );
        let (s1, g1) = (score(&h, true), score(&h, false));
        report += &format!(
            "one private file added: best in-scope score through the share {s0} -> {s1}; with whole-store statistics {g0} -> {g1}\n"
        );
        let (terms, postings) = {
            let mut a = h.projects["a"].live.lock().unwrap();
            let share = a.repo.share_named("pub").unwrap().unwrap();
            let files: BTreeMap<String, Id> =
                a.repo.share_files(&share).unwrap().into_iter().collect();
            let t = Instant::now();
            let idx = a.scope_index(&files).unwrap();
            report += &format!(
                "scope index build: {} files in {:.1} ms\n",
                files.len(),
                t.elapsed().as_secs_f64() * 1e3
            );
            idx.size()
        };
        report += &format!(
            "files: {} in a ({} under pub/), load {load:.1} s; scope index {terms} terms, {postings} postings\n",
            files.len() + 3,
            n + 2
        );
        println!("{report}");
        for ext in ["paths", "f32"] {
            let _ = std::fs::remove_file(format!("{vecs}.{ext}"));
        }
        done(dirs);
    }

    /// E363: what a token check and the rate buckets add to a request.
    /// `cargo test --release --bin ikam host::tests::token_overhead --
    /// --ignored --nocapture`.
    #[test]
    #[ignore]
    fn token_overhead() {
        let d = dir("tok-cost");
        let (line, token) = crate::tokens::make().unwrap();
        let (rated, rtoken) = crate::tokens::make().unwrap();
        let text = format!(
            "project a {}\nuser a owner {}\ntoken a read {line}\ntoken a read {rated} rate=1000000/s\n",
            d.display(),
            user("a-owner", "pw")
        );
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            l.apply(vec![live::Op::Put("one.md".into(), b"alpha\n".to_vec())])
                .unwrap();
            l.flush(true).unwrap();
        }
        let n = 20_000;
        let time = |make: &dyn Fn() -> Request, want: u16| {
            let reqs: Vec<Request> = (0..n).map(|_| make()).collect();
            let t = std::time::Instant::now();
            for r in reqs {
                assert_eq!(h.handle(r).status, want);
            }
            t.elapsed().as_secs_f64() * 1e6 / n as f64
        };
        for round in 0..3 {
            let pw = time(&|| req("GET", "a.localhost", OA, "/dav/one.md", b""), 200);
            let tk = time(
                &|| bearer("GET", "a.localhost", &token, "/dav/one.md", b""),
                200,
            );
            let rt = time(
                &|| bearer("GET", "a.localhost", &rtoken, "/dav/one.md", b""),
                200,
            );
            let bad = time(
                &|| bearer("GET", "a.localhost", &token[..20], "/dav/one.md", b""),
                401,
            );
            let mut b = crate::tokens::Bucket::new(
                crate::tokens::Rate::parse("1000000000/s").unwrap(),
                std::time::Instant::now(),
            );
            let t = std::time::Instant::now();
            for _ in 0..n {
                let _ = b.take(std::time::Instant::now());
            }
            let bk = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            println!(
                "round {round}: password {pw:.2} us, token {tk:.2} us, token with a rate {rt:.2} us, refused token {bad:.2} us, one bucket take {bk:.3} us"
            );
        }
        // A burst against a project rate: how fast 429s are answered.
        let text = format!("{text}rate a 100/s\n");
        let h = Host::open(Config::parse(&text).unwrap()).unwrap();
        let t = std::time::Instant::now();
        let (mut ok, mut limited) = (0, 0);
        for _ in 0..n {
            match h
                .handle(bearer("GET", "a.localhost", &token, "/dav/one.md", b""))
                .status
            {
                200 => ok += 1,
                429 => limited += 1,
                s => panic!("{s}"),
            }
        }
        let us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        println!(
            "burst of {n} at rate 100/s: {ok} answered, {limited} refused, {us:.2} us a request"
        );
        let _ = std::fs::remove_dir_all(d);
    }

    /// E313: what routing through the host adds to a request, against the
    /// same handlers called as `ikam live` calls them. Run with
    /// `cargo test --release --bin ikam host::tests::overhead -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn overhead() {
        let (h, dirs) = host("overhead");
        let n = 20_000;
        let reqs = |host: &str| {
            (0..n)
                .map(|_| req("GET", host, OA, "/dav/pub/one.md", b""))
                .collect::<Vec<_>>()
        };
        let live = h.projects["a"].live.clone();
        for round in 0..3 {
            let direct = reqs("a.localhost");
            let t = std::time::Instant::now();
            for r in &direct {
                assert_eq!(dav::handle(&mut live.lock().unwrap(), r).status, 200);
            }
            let d = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            let hosted = reqs("a.localhost");
            let t = std::time::Instant::now();
            for r in hosted {
                assert_eq!(h.handle(r).status, 200);
            }
            let w = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            let auth = Auth::parse(&user("a-owner", "pw")).unwrap();
            let one = req("GET", "a.localhost", OA, "/", b"");
            let t = std::time::Instant::now();
            for _ in 0..n {
                assert!(auth.check(&one).is_none());
            }
            let a = t.elapsed().as_secs_f64() * 1e6 / n as f64;
            println!(
                "round {round}: direct {d:.2} us, through the host {w:.2} us, one password check {a:.2} us"
            );
        }
        done(dirs);
    }

    #[test]
    fn an_accepted_proposal_to_a_drawn_page_survives_the_next_chain_edit() {
        // E583: with `render-hand-edits a absorb`, a proposal accepted into
        // a decomposed page goes into its fragments when a writer next
        // edits the chain, instead of being drawn over.
        let (h, dirs) = host_with("absorb", "render-tools a\nrender-hand-edits a absorb\n");
        let r = |m: &str, p: &str, who: &str, path: &str, body: &str| {
            h.handle(req(
                m,
                &format!("{p}.example-host"),
                Some((who, "pw")),
                path,
                body.as_bytes(),
            ))
        };
        let page = "<html><head><style>\nbody { color: #1a1a1a; }\n</style></head><body>\n<h1>Pricing</h1>\n<p>Three plans.</p>\n</body></html>\n";
        {
            let mut l = h.projects["a"].live.lock().unwrap();
            l.apply(vec![live::Op::Put(
                "pub/page.html".into(),
                page.as_bytes().to_vec(),
            )])
            .unwrap();
        }
        let ok = |w: Response| {
            let text = String::from_utf8_lossy(&w.body).to_string();
            assert_eq!(w.status, 200, "{text}");
            text
        };
        ok(r(
            "POST",
            "a",
            "a-writer",
            "/api/tool/render_decompose",
            r#"{"path":"pub/page.html","name":"page","graph":"render/site.graph","design":true}"#,
        ));
        ok(r(
            "POST",
            "a",
            "a-owner",
            "/shares/issue?name=p&to=b&scope=path:pub&right=propose&expires=600",
            "",
        ));
        let proposed = page.replace("Three plans.", "Three plans, and a free one.");
        ok(r(
            "POST",
            "b",
            "b-writer",
            "/from/a/p/propose?path=pub/page.html",
            &proposed,
        ));
        ok(r("POST", "a", "a-owner", "/shares/accept?name=p", ""));
        let text = ok(r(
            "POST",
            "a",
            "a-writer",
            "/api/tool/render_edit",
            r#"{"graph":"render/site.graph","node":"src/design_0","text":"<style>\nbody { color: #202830; }\n</style>"}"#,
        ));
        assert!(
            text.contains("took changes made by hand into the chain: pub/page.html"),
            "{text}"
        );
        let got = r("GET", "a", "a-reader", "/dav/pub/page.html", "");
        assert_eq!(
            String::from_utf8_lossy(&got.body),
            proposed.replace("#1a1a1a", "#202830")
        );
        done(dirs);
    }

    #[test]
    fn render_builds_from_a_share_only_with_its_merge_right() {
        // E584: a spec in project b names a source in project a through a
        // share; the host reads it before the call, one project at a time.
        let (h, dirs) = host_with("rshare", "render-tools b\n");
        let r = |m: &str, p: &str, who: &str, path: &str, body: &str| {
            h.handle(req(
                m,
                &format!("{p}.example-host"),
                Some((who, "pw")),
                path,
                body.as_bytes(),
            ))
        };
        let text = |w: Response| (w.status, String::from_utf8_lossy(&w.body).to_string());
        let spec = |from: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    theirs: {{from: file:share:{from}}}\n    ours: {{from: file:notes/ours.md}}\n    both: {{join: [theirs, ours]}}\n  artifact:\n    both: {{node: both, to: out/both.md}}\n"
            )
        };
        let put = |from: &str| {
            let mut l = h.projects["b"].live.lock().unwrap();
            l.apply(vec![
                live::Op::Put("notes/ours.md".into(), b"ours\n".to_vec()),
                live::Op::Put("render/n.yaml".into(), spec(from).into_bytes()),
            ])
            .unwrap();
        };
        let body = r#"{"spec":"render/n.yaml","graph":"render/n.graph"}"#;
        let render = |who: &str| text(r("POST", "b", who, "/api/tool/render", body));
        let issue = |q: &str| {
            let (st, t) = text(r("POST", "a", "a-owner", &format!("/shares/issue?{q}"), ""));
            assert_eq!(st, 200, "{t}");
        };
        let out = || h.projects["b"].live.lock().unwrap().stat("out").unwrap();
        // No share yet, then a read share: refused, nothing written.
        put("a/m/pub/one.md");
        let (st, t) = render("b-writer");
        assert!(
            st != 200 && t.contains("not readable through this project's shares"),
            "{st} {t}"
        );
        issue("name=r&to=b&scope=path:pub&right=read&expires=600");
        put("a/r/pub/one.md");
        let (st, t) = render("b-writer");
        assert!(st != 200 && t.contains("merge right"), "{st} {t}");
        assert!(out().is_none());
        // A merge share: drawn, the source's bytes stored in b.
        issue("name=m&to=b&scope=path:pub&right=merge&expires=600");
        put("a/m/pub/one.md");
        assert_eq!(render("b-reader").0, 403);
        let (st, t) = render("b-writer");
        assert_eq!(st, 200, "{t}");
        let got = r("GET", "b", "b-reader", "/dav/out/both.md", "");
        assert_eq!(got.body, b"alpha shared\nours\n");
        // Outside the share's scope, or through a share to another
        // project: refused.
        put("a/m/priv/secret.md");
        assert_ne!(render("b-writer").0, 200);
        issue("name=toc&to=c&scope=path:pub&right=merge&expires=600");
        put("a/toc/pub/one.md");
        assert_ne!(render("b-writer").0, 200);
        assert_eq!(
            r("GET", "b", "b-reader", "/dav/out/both.md", "").body,
            b"alpha shared\nours\n"
        );
        // Revoked: the spec is refused, the chain already drawn stays.
        put("a/m/pub/one.md");
        assert_eq!(
            text(r("POST", "a", "a-owner", "/shares/revoke?name=m", "")).0,
            200
        );
        assert_ne!(render("b-writer").0, 200);
        let (st, t) = text(r(
            "POST",
            "b",
            "b-writer",
            "/api/tool/render",
            r#"{"graph":"render/n.graph"}"#,
        ));
        assert_eq!(st, 200, "{t}");
        done(dirs);
    }

    #[test]
    fn render_reads_through_a_share_take_its_rate() {
        // E584 with E581: each source a render reads through a share takes
        // one of the source's requests for the receiver.
        let (h, dirs) = host_with("rshare-rate", "render-tools b\nshare-rate a 2/m\n");
        let spec = "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    one: {from: file:share:a/m/pub/one.md}\n    two: {from: file:share:a/m/pub/two.md}\n    both: {join: [one, two]}\n  artifact:\n    both: {node: both, to: out/both.md}\n";
        h.projects["b"]
            .live
            .lock()
            .unwrap()
            .apply(vec![live::Op::Put(
                "render/n.yaml".into(),
                spec.as_bytes().to_vec(),
            )])
            .unwrap();
        let post = |host: &str, who: &str, path: &str, body: &str| {
            h.handle(req("POST", host, Some((who, "pw")), path, body.as_bytes()))
        };
        let issue = "/shares/issue?name=m&to=b&scope=path:pub&right=merge&expires=600";
        assert_eq!(post("a.example-host", "a-owner", issue, "").status, 200);
        let body = r#"{"spec":"render/n.yaml","graph":"render/n.graph"}"#;
        let w = post("b.example-host", "b-writer", "/api/tool/render", body);
        assert_eq!(w.status, 200, "{}", String::from_utf8_lossy(&w.body));
        let w = post("b.example-host", "b-writer", "/api/tool/render", body);
        assert_eq!(w.status, 429);
        assert!(w.headers.iter().any(|(k, _)| k == "Retry-After"));
        done(dirs);
    }

    #[test]
    fn render_builds_from_a_section_or_fragments_share_only_what_it_grants() {
        // E586: a share source reads what a merge of the share would put
        // at its path: a section's granted ranges, or `fragments/<id>`.
        let (h, dirs) = host_with("rsec", "render-tools b\n");
        let r = |m: &str, p: &str, who: &str, path: &str, body: &str| {
            h.handle(req(
                m,
                &format!("{p}.example-host"),
                Some((who, "pw")),
                path,
                body.as_bytes(),
            ))
        };
        let issue = |q: &str| {
            let w = r("POST", "a", "a-owner", &format!("/shares/issue?{q}"), "");
            assert_eq!(w.status, 200, "{}", String::from_utf8_lossy(&w.body));
        };
        let draw = |from: &str| {
            let spec = format!(
                "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    theirs: {{from: file:share:{from}}}\n  artifact:\n    theirs: {{node: theirs, to: out/theirs.md}}\n"
            );
            {
                let mut l = h.projects["b"].live.lock().unwrap();
                l.apply(vec![live::Op::Put(
                    "render/n.yaml".into(),
                    spec.into_bytes(),
                )])
                .unwrap();
            }
            let w = r(
                "POST",
                "b",
                "b-writer",
                "/api/tool/render",
                r#"{"spec":"render/n.yaml","graph":"render/n.graph"}"#,
            );
            match w.status {
                200 => Some(r("GET", "b", "b-reader", "/dav/out/theirs.md", "").body),
                _ => None,
            }
        };
        // pub/one.md is "alpha shared\n": two granted ranges, joined in
        // order, as a merge of the share puts them.
        issue("name=sec&to=b&scope=section:pub/one.md@6-12,0-2&right=merge&expires=600");
        assert_eq!(draw("a/sec/pub/one.md"), Some(b"alshared".to_vec()));
        // Another file than the section's: refused. A read section: refused.
        assert_eq!(draw("a/sec/pub/two.md"), None);
        issue("name=rsec&to=b&scope=section:pub/one.md@0-5&right=read&expires=600");
        assert_eq!(draw("a/rsec/pub/one.md"), None);
        // A fragments share: `fragments/<id>` for an id in its scope only.
        let id = |path: &str| match h.projects["a"].live.lock().unwrap().stat(path).unwrap() {
            Some((Kind::File, id)) => id.to_hex(),
            other => panic!("{other:?}"),
        };
        let (two, secret) = (id("pub/two.md"), id("priv/secret.md"));
        issue(&format!(
            "name=fr&to=b&scope=fragments:{two}&right=merge&expires=600"
        ));
        assert_eq!(
            draw(&format!("a/fr/fragments/{two}")),
            Some(b"beta\n".to_vec())
        );
        assert_eq!(draw(&format!("a/fr/fragments/{secret}")), None);
        assert_eq!(draw("a/fr/pub/two.md"), None);
        // A merge of the section share still imports the same bytes.
        let w = r("POST", "b", "b-owner", "/from/a/sec/merge", "");
        assert_eq!(w.status, 200, "{}", String::from_utf8_lossy(&w.body));
        assert_eq!(
            r("GET", "b", "b-reader", "/dav/pub/one.md", "").body,
            b"alshared"
        );
        done(dirs);
    }

    #[test]
    fn render_tools_follow_roles_and_are_off_unless_configured() {
        let (h, dirs) = host_with("render", "render-tools a\n");
        let spec = "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    one: {from: file:pub/one.md}\n    two: {from: file:pub/two.md}\n    both: {join: [one, two]}\n  artifact:\n    both: {node: both, to: out/both.md}\n";
        for p in ["a", "b"] {
            let mut l = h.projects[p].live.lock().unwrap();
            l.apply(vec![
                live::Op::Put("pub/one.md".into(), b"alpha shared\n".to_vec()),
                live::Op::Put("pub/two.md".into(), b"beta\n".to_vec()),
                live::Op::Put("render/n.yaml".into(), spec.as_bytes().to_vec()),
            ])
            .unwrap();
        }
        let r = |m: &str, p: &str, who: &str, path: &str, body: &str| {
            h.handle(req(
                m,
                &format!("{p}.example-host"),
                Some((who, "pw")),
                path,
                body.as_bytes(),
            ))
        };
        let body = r#"{"spec":"render/n.yaml","graph":"render/n.graph"}"#;
        assert_eq!(
            r("POST", "a", "a-reader", "/api/tool/render", body).status,
            403
        );
        assert_eq!(
            r(
                "GET",
                "a",
                "a-writer",
                "/api/tool/render?graph=render/n.graph",
                ""
            )
            .status,
            405
        );
        let w = r("POST", "a", "a-writer", "/api/tool/render", body);
        assert_eq!(w.status, 200, "{}", String::from_utf8_lossy(&w.body));
        let got = r("GET", "a", "a-reader", "/dav/out/both.md", "");
        assert_eq!(got.body, b"alpha shared\nbeta\n");
        let nodes = r(
            "GET",
            "a",
            "a-reader",
            "/api/tool/render_nodes?graph=render/n.graph",
            "",
        );
        assert_eq!(nodes.status, 200);
        assert!(String::from_utf8_lossy(&nodes.body).contains("join/both"));
        let e = r(
            "POST",
            "a",
            "a-reader",
            "/api/tool/render_edit",
            r#"{"graph":"render/n.graph","node":"src/two","text":"gamma"}"#,
        );
        assert_eq!(e.status, 403);
        // Project b has them off: listed nowhere, refused when called.
        let off = r("POST", "b", "b-writer", "/api/tool/render", body);
        assert_eq!(off.status, 404);
        let listed = r("GET", "b", "b-reader", "/api/tools", "");
        assert!(!String::from_utf8_lossy(&listed.body).contains("render_edit"));
        let listed = r("GET", "a", "a-reader", "/api/tools", "");
        assert!(String::from_utf8_lossy(&listed.body).contains("render_edit"));
        assert!(
            h.projects["b"]
                .live
                .lock()
                .unwrap()
                .stat("out")
                .unwrap()
                .is_none()
        );
        done(dirs);
    }

    #[test]
    fn studio_follows_roles_and_is_off_unless_configured() {
        let (h, dirs) = host_with("studio", "studio a\n");
        for p in ["a", "b"] {
            let mut l = h.projects[p].live.lock().unwrap();
            let id = l.repo.put_content(b"alpha").unwrap().id;
            let node = ikam_kernel::Node {
                label: "a".into(),
                target: ikam_kernel::Target::Content(ikam_kernel::Arg::Whole(id)),
                edges: vec![],
            };
            let g = l.repo.put_graph(vec![node]).unwrap();
            l.apply_edits(
                vec![ikam_kernel::Edit::PutGraph {
                    path: "notes/g.graph".into(),
                    id: g,
                }],
                "a graph",
            )
            .unwrap();
        }
        let r = |m: &str, p: &str, who: &str, path: &str, body: &str| {
            h.handle(req(
                m,
                &format!("{p}.example-host"),
                Some((who, "pw")),
                path,
                body.as_bytes(),
            ))
        };
        let text = |r: &Response| String::from_utf8_lossy(&r.body).into_owned();
        // A reader gets the editor, told it may not write, and its views.
        let page = r("GET", "a", "a-reader", "/studio", "");
        assert_eq!(page.status, 200);
        assert!(text(&page).contains("\"write\":false"), "{}", text(&page));
        assert!(text(&r("GET", "a", "a-writer", "/studio", "")).contains("\"write\":true"));
        let g = r(
            "GET",
            "a",
            "a-reader",
            "/api/studio/graph?path=notes/g.graph",
            "",
        );
        assert_eq!(g.status, 200);
        assert!(text(&g).contains("alpha"));
        // A graph edit is a write.
        let add = r#"{"path":"notes/g.graph","node":"b","text":"beta"}"#;
        assert_eq!(
            r("POST", "a", "a-reader", "/api/studio/graph", add).status,
            403
        );
        let w = r("POST", "a", "a-writer", "/api/studio/graph", add);
        assert_eq!(
            (w.status, text(&w).as_str()),
            (200, "added b in notes/g.graph")
        );
        // Project b has it off: the page and its calls answer nothing.
        assert_eq!(r("GET", "b", "b-owner", "/studio", "").status, 404);
        assert_eq!(
            r("GET", "b", "b-owner", "/api/studio/project", "").status,
            404
        );
        assert_eq!(
            r("POST", "b", "b-owner", "/api/studio/graph", add).status,
            404
        );
        let gb = r(
            "GET",
            "b",
            "b-owner",
            "/api/tool/read?path=notes/g.graph",
            "",
        );
        assert!(!text(&gb).contains("beta"));
        done(dirs);
    }

    #[test]
    fn failed_sign_ins_pause_a_name_when_asked() {
        let (h, dirs) = host_with("fails", "auth-fails 3/m\nexplorer explorer.example\n");
        let get = |host: &str, who: (&str, &str)| h.handle(req("GET", host, Some(who), "/", b""));
        // Three wrong passwords for a-owner, on the project and the
        // explorer alike, then even the right one waits.
        assert_eq!(get("a.example-host", ("a-owner", "no")).status, 401);
        assert_eq!(get("explorer.example", ("a-owner", "no")).status, 401);
        assert_eq!(get("a.example-host", ("a-owner", "no")).status, 401);
        for host in ["a.example-host", "explorer.example"] {
            let r = get(host, ("a-owner", "pw"));
            assert_eq!(r.status, 429, "{host}");
            let wait: u64 = r
                .headers
                .iter()
                .find(|(k, _)| k == "Retry-After")
                .map(|(_, v)| v.parse().unwrap())
                .unwrap();
            assert!((1..=20).contains(&wait), "{wait}");
        }
        // Other names, and requests without a password, go on as before.
        assert_eq!(get("b.example-host", ("b-owner", "pw")).status, 200);
        assert_eq!(get("a.example-host", ("a-writer", "pw")).status, 200);
        assert_eq!(
            h.handle(req("GET", "a.example-host", None, "/", b""))
                .status,
            401
        );
        // A name no project has answers the same as one that exists.
        for _ in 0..3 {
            assert_eq!(get("a.example-host", ("nobody", "no")).status, 401);
        }
        assert_eq!(get("a.example-host", ("nobody", "pw")).status, 429);
        assert!(Config::parse("auth-fails often\n").is_err());
        done(dirs);

        // Past the wait, the right password works again.
        let (h, dirs) = host_with("fails-wait", "auth-fails 2/s\n");
        let get = |who: (&str, &str)| h.handle(req("GET", "a.example-host", Some(who), "/", b""));
        assert_eq!(get(("a-owner", "no")).status, 401);
        assert_eq!(get(("a-owner", "no")).status, 401);
        assert_eq!(get(("a-owner", "pw")).status, 429);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(get(("a-owner", "pw")).status, 200);
        done(dirs);

        // Without the line, guesses cost only a 401.
        let (h, dirs) = host("fails-off");
        for _ in 0..20 {
            let r = h.handle(req(
                "GET",
                "a.example-host",
                Some(("a-owner", "no")),
                "/",
                b"",
            ));
            assert_eq!(r.status, 401);
        }
        assert_eq!(
            h.handle(req("GET", "a.example-host", OA, "/", b"")).status,
            200
        );
        done(dirs);
    }

    #[test]
    fn failed_sign_ins_are_counted_by_name_within_a_bound() {
        let with = |auth: &str| Request {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: vec![("Authorization".into(), auth.into())],
            body: vec![],
        };
        assert_eq!(
            named(&with(&format!("Basic {}", b64("a-owner:x:y")))).as_deref(),
            Some("user a-owner")
        );
        assert_eq!(
            named(&with("bearer ikt_0123456789abcdef_secret")).as_deref(),
            Some("token ikt_0123456789abcdef")
        );
        let long = format!("Basic {}", b64(&format!("{}:x", "é".repeat(100))));
        assert_eq!(named(&with(&long)).unwrap().len(), "user ".len() + 64);
        assert_eq!(named(&with("Digest x")), None);
        assert_eq!(named(&with("Basic !!")), None);
        // Names failed once each push out one another, not a name being
        // guessed.
        // The bound on names counted at once is auth.rs's test
        // (`fails_keep_a_name_being_guessed_within_the_bound`).
    }

    #[test]
    fn a_caller_with_paths_writes_only_there() {
        let (line, token) = crate::tokens::make().unwrap();
        let extra = format!(
            "explorer explorer.example\n\
             user a write {} paths=pub/agent,out\n\
             user b write {} paths=out\n\
             token a write {line} paths=pub/agent\n",
            user("a-agent", "pw"),
            user("b-agent", "pw"),
        );
        let (h, dirs) = host_with("wpaths", &extra);
        let ag = Some(("a-agent", "pw"));
        let send = |m: &str, path: &str, to: Option<&str>, body: &[u8]| {
            let mut r = req(m, "a.example-host", ag, path, body);
            if let Some(to) = to {
                r.headers.push(("Destination".into(), to.into()));
            }
            h.handle(r)
        };
        let st = |m: &str, path: &str, to: Option<&str>| {
            let body: &[u8] = if m == "MKCOL" { b"" } else { b"x\n" };
            send(m, path, to, body).status
        };
        // Inside its paths: as any writer, the folders it names included.
        assert_eq!(st("MKCOL", "/dav/pub/agent", None), 201);
        assert_eq!(st("MKCOL", "/dav/out", None), 201);
        assert_eq!(st("PUT", "/dav/pub/agent/x.md", None), 201);
        assert_eq!(st("PUT", "/dav/out/y.md", None), 201);
        assert_eq!(st("MKCOL", "/dav/out/more", None), 201);
        // A copy reads from anywhere into its paths.
        assert_eq!(
            st("COPY", "/dav/pub/one.md", Some("/dav/pub/agent/one.md")),
            201
        );
        // Reads stay the whole project's.
        assert_eq!(st("GET", "/dav/priv/secret.md", None), 200);
        // Outside: 403, and nothing changes.
        for (m, path, to) in [
            ("PUT", "/dav/pub/one.md", None),
            ("PUT", "/dav/pub/agentx.md", None),
            ("DELETE", "/dav/pub/two.md", None),
            ("DELETE", "/dav/pub", None),
            ("MKCOL", "/dav/priv/new", None),
            ("LOCK", "/dav/pub/locked.md", None),
            ("MOVE", "/dav/pub/agent/x.md", Some("/dav/pub/x.md")),
            ("MOVE", "/dav/pub/one.md", Some("/dav/pub/agent/moved.md")),
            ("COPY", "/dav/pub/one.md", Some("/dav/priv/one.md")),
        ] {
            let body: &[u8] = if m == "MKCOL" { b"" } else { b"no\n" };
            let r = send(m, path, to, body);
            assert_eq!(r.status, 403, "{m} {path}");
            assert!(String::from_utf8_lossy(&r.body).contains(live::OUTSIDE));
        }
        assert_eq!(
            send("GET", "/dav/pub/one.md", None, b"").body,
            b"alpha shared\n"
        );
        assert_eq!(st("GET", "/dav/pub/two.md", None), 200);
        assert_eq!(st("GET", "/dav/pub/agent/x.md", None), 200);
        // The same through the explorer.
        let ex = |path: &str| {
            h.handle(req("PUT", "explorer.example", ag, path, b"e\n"))
                .status
        };
        assert_eq!(ex("/p/a/dav/pub/one.md"), 403);
        assert_eq!(ex("/p/a/dav/out/ex.md"), 201);
        // The tools: a change with any part outside is refused whole.
        let tool = |who, name: &str, body: &str| {
            let r = h.handle(req(
                "POST",
                "a.example-host",
                who,
                &format!("/api/tool/{name}"),
                body.as_bytes(),
            ));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        let (s1, t1) = tool(ag, "write", r#"{"path":"pub/one.md","content":"agent\n"}"#);
        assert!(s1 != 200 || t1.contains(live::OUTSIDE), "{s1} {t1}");
        assert!(t1.contains(live::OUTSIDE), "{t1}");
        let (s2, _) = tool(ag, "write", r#"{"path":"out/tool.md","content":"agent\n"}"#);
        assert_eq!(s2, 200);
        let (_, t3) = tool(ag, "move", r#"{"from":"out/tool.md","to":"pub/tool.md"}"#);
        assert!(t3.contains(live::OUTSIDE), "{t3}");
        // Drafts move the whole project (and with E580 are the owner's).
        let (s4, t4) = tool(ag, "draft_open", r#"{"name":"mine"}"#);
        assert!(s4 == 403 || t4.contains(live::OUTSIDE), "{t4}");
        assert_eq!(tool(ag, "commit", r#"{"message":"agent work"}"#).0, 200);
        assert_eq!(
            send("GET", "/dav/pub/one.md", None, b"").body,
            b"alpha shared\n"
        );
        // A writer without paths= writes anywhere, as before.
        let aw = Some(("a-writer", "pw"));
        assert_eq!(
            h.handle(req("PUT", "a.example-host", aw, "/dav/pub/one.md", b"w\n"))
                .status,
            204
        );
        assert_eq!(tool(aw, "commit", r#"{"message":"w"}"#).0, 200);
        // With E580, drafts are the owner's, who is never limited.
        let (st_open, t_open) = tool(OA, "draft_open", r#"{"name":"mine"}"#);
        assert_eq!(st_open, 200, "{t_open}");
        assert_eq!(tool(OA, "draft_discard", "{}").0, 200);
        // A token with paths=.
        let tk = |path: &str| {
            h.handle(bearer("PUT", "a.example-host", &token, path, b"t\n"))
                .status
        };
        assert_eq!(tk("/dav/pub/agent/t.md"), 201);
        assert_eq!(tk("/dav/out/t.md"), 403);
        // It may not propose to another project through a share.
        let issue = "/shares/issue?name=p&to=b&scope=path:pub&right=propose&expires=600";
        assert_eq!(
            h.handle(req("POST", "a.example-host", OA, issue, b""))
                .status,
            200
        );
        let propose = |who: &str| {
            h.handle(req(
                "POST",
                "b.example-host",
                Some((who, "pw")),
                "/from/a/p/propose",
                b"{}",
            ))
            .status
        };
        assert_eq!(propose("b-agent"), 403);
        assert_ne!(propose("b-writer"), 403);
        // The limit ends with the request, even one that panics.
        let caught = std::panic::catch_unwind(|| {
            live::writing_within(Some(vec!["x".into()]), || panic!("in a request"))
        });
        assert!(caught.is_err() && !live::write_limited());
        // Config: paths= is for write lines, inside the project.
        for bad in [
            format!("user a read {} paths=pub", user("r", "pw")),
            format!("user a owner {} paths=pub", user("o", "pw")),
            format!("user a write {} paths=../b", user("w", "pw")),
            format!("user a write {} paths=", user("w", "pw")),
            format!("user a write {} paths=pub extra", user("w", "pw")),
            format!("user a write {} limit=pub", user("w", "pw")),
            format!("token a read {line} paths=pub"),
        ] {
            let text = format!(
                "project a /tmp/x\nuser a owner {}\n{bad}\n",
                user("o2", "pw")
            );
            assert!(Config::parse(&text).is_err(), "{bad}");
        }
        done(dirs);
    }

    #[test]
    fn a_caller_with_paths_draws_only_there() {
        // E593 with E569: a drawn chain's artifacts and graph are writes too.
        let extra = format!(
            "render-tools a\nuser a write {} paths=agent\n",
            user("a-agent", "pw")
        );
        let (h, dirs) = host_with("wpaths-draw", &extra);
        let spec = |to: &str| {
            format!(
                "apiVersion: ikam/v1\nkind: Render\nmetadata:\n  name: n\nspec:\n  node:\n    one: {{from: file:pub/one.md}}\n  artifact:\n    one: {{node: one, to: {to}}}\n"
            )
        };
        h.projects["a"]
            .live
            .lock()
            .unwrap()
            .apply(vec![
                live::Op::Put("render/out.yaml".into(), spec("out/one.md").into_bytes()),
                live::Op::Put("render/in.yaml".into(), spec("agent/one.md").into_bytes()),
            ])
            .unwrap();
        let draw = |body: &str| {
            let r = h.handle(req(
                "POST",
                "a.example-host",
                Some(("a-agent", "pw")),
                "/api/tool/render",
                body.as_bytes(),
            ));
            (r.status, String::from_utf8_lossy(&r.body).into_owned())
        };
        let (_, t) = draw(r#"{"spec":"render/out.yaml","graph":"agent/out.graph"}"#);
        assert!(t.contains(live::OUTSIDE), "{t}");
        let (_, t) = draw(r#"{"spec":"render/in.yaml","graph":"render/in.graph"}"#);
        assert!(t.contains(live::OUTSIDE), "{t}");
        let (st, t) = draw(r#"{"spec":"render/in.yaml","graph":"agent/in.graph"}"#);
        assert_eq!(st, 200, "{t}");
        let mut l = h.projects["a"].live.lock().unwrap();
        assert!(l.stat("agent/one.md").unwrap().is_some());
        assert!(l.stat("out/one.md").unwrap().is_none());
        drop(l);
        done(dirs);
    }
}
