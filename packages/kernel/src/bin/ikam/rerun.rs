//! E914: a run made again when the spec it was made from is edited.
//!
//! A Project spec's runs (E900) each keep the spec they were made from
//! (`runs.spec`), and the page marks a run whose spec at `runs.source`
//! now says something else ("spec changed since"). With `runs.rerun:
//! RUNNER` in the spec and a `runner PROJECT RUNNER DIR ARGV...` line in
//! the host's config, that mark is acted on: the host makes the run again
//! with the runner, from the spec as it is now, and writes the new run
//! over the old one as the project's next commit. A spec at `runs.source`
//! with no run yet is made the same way. Off unless both say so: the spec
//! (in the project's tree, editable like any other spec) chooses which of
//! the runners the host gives the project its runs use; only the host's
//! config says what a runner runs, so an edit to the tree cannot run a
//! command of its own.
//!
//! In the terms of the flow (E623), the drift is a `watch`: the run is
//! stale when the spec it reads comes out different. It is the drift the
//! page shows (kind, uses and keys, not layout, comments or metadata:
//! `explorer::spec_changes`). A run is made once for each version of its
//! spec: one that fails is not tried again until its spec changes again,
//! and one whose spec changes while it is made is thrown away and made
//! again from the newer spec.
//!
//! A job: the spec is written into a scratch folder of its own and the
//! runner's argv is run in DIR, with `{spec}` (that file), `{out}` (an
//! empty folder beside it), `{name}` (the run's folder name) and `{path}`
//! (the spec's path in the project) filled in, and with `IKAM_PROJECT`,
//! `IKAM_RUN`, `IKAM_PATH`, `IKAM_VERSION` (the spec's content id),
//! `IKAM_SPEC` and `IKAM_OUT` in its environment, for up to
//! `timeout=SECS` (default 600). It writes the run to `{out}/FROM/NAME/`
//! (FROM is `runs.from`); those files replace the run's folder in the
//! tree, committed on their own as `rerun NAME (from PATH)`. The scratch
//! folder is under `scratch=DIR` (default the system's temporary folder)
//! and is removed when the job ends. One job runs at a time per project.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ikam_kernel::{Id, Kind};

use crate::live::{self, Live, Op, is_junk};
use crate::projectspec::{self, Runs};

/// A job that runs longer than this, unless the runner line says, is
/// stopped and marked failed.
pub const TIMEOUT: Duration = Duration::from_secs(600);

/// At most this much of a run is taken into the tree.
const MAX_BYTES: u64 = 256 << 20;

/// At most this many files.
const MAX_FILES: usize = 10_000;

/// A `runner PROJECT NAME DIR [timeout=SECS] [scratch=DIR] ARGV...` line.
#[derive(Clone, Debug, PartialEq)]
pub struct Runner {
    pub name: String,
    pub dir: PathBuf,
    pub argv: Vec<String>,
    pub timeout: Duration,
    pub scratch: Option<PathBuf>,
}

/// A runner's or a run's name: lowercase letters, digits, `-` and `_`.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

impl Runner {
    /// The words after `runner PROJECT`.
    pub fn parse(words: &[&str]) -> Result<Runner, String> {
        let usage = "runner PROJECT NAME DIR [timeout=SECS] [scratch=DIR] ARGV...";
        let [name, dir, rest @ ..] = words else {
            return Err(usage.into());
        };
        if !valid_name(name) {
            return Err(format!(
                "{usage}: NAME is lowercase letters, digits, - and _"
            ));
        }
        let mut r = Runner {
            name: name.to_string(),
            dir: PathBuf::from(dir),
            argv: Vec::new(),
            timeout: TIMEOUT,
            scratch: None,
        };
        let mut i = 0;
        while let Some(w) = rest.get(i) {
            if let Some(s) = w.strip_prefix("timeout=") {
                r.timeout = match s.parse::<u64>() {
                    Ok(n) if n > 0 => Duration::from_secs(n),
                    _ => return Err(format!("{usage}: timeout=SECS, at least 1")),
                };
            } else if let Some(d) = w.strip_prefix("scratch=") {
                if d.is_empty() {
                    return Err(format!("{usage}: scratch=DIR names a folder"));
                }
                r.scratch = Some(PathBuf::from(d));
            } else {
                break;
            }
            i += 1;
        }
        r.argv = rest[i..].iter().map(|s| s.to_string()).collect();
        if r.argv.is_empty() {
            return Err(format!("{usage}: no command"));
        }
        Ok(r)
    }

    /// The argv with the placeholders filled.
    fn command(&self, spec: &Path, out: &Path, name: &str, path: &str) -> Vec<String> {
        let (spec, out) = (spec.to_string_lossy(), out.to_string_lossy());
        self.argv
            .iter()
            .map(|a| {
                a.replace("{spec}", &spec)
                    .replace("{out}", &out)
                    .replace("{name}", name)
                    .replace("{path}", path)
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Queued,
    Running,
    /// Written as this commit (none: it came out as the tree already had
    /// it).
    Done(Option<String>),
    Failed(String),
}

/// A run being made, or the last time it was.
#[derive(Clone, Debug)]
pub struct Job {
    pub state: State,
    /// The path of the spec it is made from, and that spec's content id.
    pub path: String,
    pub version: Id,
    /// When it was queued, started or ended.
    pub at: SystemTime,
    pub took: Option<Duration>,
}

impl Job {
    /// A word for a badge.
    pub fn word(&self) -> &'static str {
        match self.state {
            State::Queued => "rerun queued",
            State::Running => "rerunning",
            State::Done(_) => "made again",
            State::Failed(_) => "rerun failed",
        }
    }
}

/// A project's runners and the runs they are making.
pub struct Reruns {
    pub runners: Vec<Runner>,
    jobs: Mutex<BTreeMap<String, Job>>,
    /// The tree last looked at; a worker running.
    seen: Mutex<(Option<Id>, bool)>,
    /// The process group of the job running, to stop with the host.
    child: Mutex<Option<u32>>,
}

/// What a project's runs need made: (run name, spec path, the spec's
/// content id), for each run whose spec at `runs.source` now differs from
/// the one it kept, and each spec there (by `{name}` in the path's last
/// part) with no run.
pub fn wanted(l: &mut Live, r: &Runs) -> Vec<(String, String, Id)> {
    let (Some(kept), Some(source)) = (&r.spec, &r.source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let runs = crate::explorer::run_names(l, r);
    for name in &runs {
        let path = projectspec::fill(source, name);
        let Some((now, id)) = text_at(l, &path) else {
            continue;
        };
        let stale = match text_at(l, &format!("{}/{name}/{kept}", r.from)) {
            Some((was, _)) => !crate::explorer::spec_changes(&was, &now).is_empty(),
            None => true,
        };
        if stale {
            out.push((name.clone(), path, id));
        }
    }
    // New specs: `{name}` in the last part of the source's path.
    let (dir, last) = match source.rsplit_once('/') {
        Some((d, f)) => (d.to_string(), f),
        None => (String::new(), source.as_str()),
    };
    if let Some((pre, post)) = last.split_once("{name}")
        && !dir.contains("{name}")
        && !post.contains("{name}")
        && let Ok(Some((Kind::Tree, tree))) = l.stat(&dir)
        && let Ok(entries) = l.entries(&tree)
    {
        for e in entries.iter().filter(|e| e.kind == Kind::File) {
            let Some(name) = e.name.strip_prefix(pre).and_then(|n| n.strip_suffix(post)) else {
                continue;
            };
            if !valid_name(name) || is_junk(&e.name) || runs.iter().any(|n| n == name) {
                continue;
            }
            let path = projectspec::fill(source, name);
            out.push((name.to_string(), path, e.id));
        }
    }
    out
}

fn text_at(l: &mut Live, path: &str) -> Option<(String, Id)> {
    match l.stat(&live::norm(path)) {
        Ok(Some((Kind::File, id))) => {
            let b = l.read(&id).ok()?;
            Some((String::from_utf8(b.to_vec()).ok()?, id))
        }
        _ => None,
    }
}

/// What a page shows of reruns for a project's spec.
pub enum Setting<'a> {
    /// The spec names no runner.
    Off,
    /// The spec names one the host does not give the project.
    Missing(&'a str),
    On(&'a Runner),
}

impl Reruns {
    pub fn new(runners: Vec<Runner>) -> Reruns {
        Reruns {
            runners,
            jobs: Mutex::new(BTreeMap::new()),
            seen: Mutex::new((None, false)),
            child: Mutex::new(None),
        }
    }

    pub fn setting<'a>(this: Option<&'a Reruns>, r: &'a Runs) -> Setting<'a> {
        match &r.rerun {
            None => Setting::Off,
            Some(n) => match this.and_then(|x| x.runners.iter().find(|x| &x.name == n)) {
                Some(runner) => Setting::On(runner),
                None => Setting::Missing(n),
            },
        }
    }

    /// The job for a run, if one was made since the host started.
    pub fn job(&self, name: &str) -> Option<Job> {
        self.jobs.lock().unwrap().get(name).cloned()
    }

    /// Every job, by run name.
    pub fn jobs(&self) -> BTreeMap<String, Job> {
        self.jobs.lock().unwrap().clone()
    }

    /// One look: when the tree changed since the last, queue the runs it
    /// wants made (a version made already is not made again), and start
    /// the project's worker when there is work and none runs. Passes over
    /// a project whose tree is busy; the next round looks again.
    pub fn round(self: &Arc<Self>, project: &str, live: &Arc<Mutex<Live>>, page: &str) {
        let Ok(mut l) = live.try_lock() else {
            return;
        };
        let root = match l.stat("") {
            Ok(Some((_, id))) => id,
            _ => return,
        };
        let mut seen = self.seen.lock().unwrap();
        if seen.0 == Some(root) {
            return;
        }
        seen.0 = Some(root);
        let Some(Ok(spec)) = text_at(&mut l, page).map(|(t, _)| projectspec::parse(&t)) else {
            return;
        };
        let Some(runs) = spec.runs else {
            return;
        };
        let Setting::On(runner) = Reruns::setting(Some(self), &runs) else {
            return;
        };
        let wanted = wanted(&mut l, &runs);
        drop(l);
        let mut jobs = self.jobs.lock().unwrap();
        let mut queued = false;
        for (name, path, version) in wanted {
            if jobs
                .get(&name)
                .is_some_and(|j| j.version == version && j.path == path)
            {
                continue;
            }
            jobs.insert(
                name,
                Job {
                    state: State::Queued,
                    path,
                    version,
                    at: SystemTime::now(),
                    took: None,
                },
            );
            queued = true;
        }
        let waiting = jobs.values().any(|j| j.state == State::Queued);
        drop(jobs);
        if (queued || waiting) && !seen.1 {
            seen.1 = true;
            let (me, live, runner) = (self.clone(), live.clone(), runner.clone());
            let project = project.to_string();
            std::thread::spawn(move || me.work(&project, &live, &runner, &runs));
        }
    }

    /// Make the queued runs one at a time until none is left.
    fn work(&self, project: &str, live: &Arc<Mutex<Live>>, runner: &Runner, runs: &Runs) {
        loop {
            let next = {
                // `seen` first, as `round` takes them, so a run queued as
                // this worker ends is not left waiting.
                let mut seen = self.seen.lock().unwrap();
                let mut jobs = self.jobs.lock().unwrap();
                match jobs.iter_mut().find(|(_, j)| j.state == State::Queued) {
                    Some((name, j)) => {
                        j.state = State::Running;
                        j.at = SystemTime::now();
                        (name.clone(), j.path.clone(), j.version)
                    }
                    None => {
                        seen.1 = false;
                        return;
                    }
                }
            };
            let (name, path, version) = next;
            let start = Instant::now();
            let t = live::stamp();
            say!("{t} {project}: rerun {name} from {path}");
            let state = match self.make(project, live, runner, runs, &name, &path, version) {
                Ok(Some(state)) => state,
                // The spec changed while the run was made: the newer one is
                // queued by the next look.
                Ok(None) => {
                    let mut jobs = self.jobs.lock().unwrap();
                    if jobs.get(&name).is_some_and(|j| j.version == version) {
                        jobs.remove(&name);
                    }
                    *self.seen.lock().unwrap() = (None, true);
                    continue;
                }
                Err(e) => State::Failed(e),
            };
            let t = live::stamp();
            match &state {
                State::Failed(e) => say!("{t} {project}: rerun {name} failed: {e}"),
                State::Done(Some(c)) => say!("{t} {project}: rerun {name} committed as {c}"),
                _ => say!("{t} {project}: rerun {name}: no change"),
            }
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(j) = jobs.get_mut(&name)
                && j.version == version
                && j.state == State::Running
            {
                j.state = state;
                j.at = SystemTime::now();
                j.took = Some(start.elapsed());
            }
        }
    }

    /// One job. `Ok(None)`: the spec changed before the run could be
    /// written.
    #[allow(clippy::too_many_arguments)]
    fn make(
        &self,
        project: &str,
        live: &Arc<Mutex<Live>>,
        runner: &Runner,
        runs: &Runs,
        name: &str,
        path: &str,
        version: Id,
    ) -> Result<Option<State>, String> {
        let text = {
            let mut l = live.lock().unwrap();
            match text_at(&mut l, path) {
                Some((t, id)) if id == version => t,
                _ => return Ok(None),
            }
        };
        let scratch = Scratch::new(runner.scratch.as_deref())?;
        let file = path.rsplit('/').next().unwrap_or(path);
        let spec = scratch.0.join("spec").join(file);
        let out = scratch.0.join("out");
        for d in [spec.parent().unwrap_or(&scratch.0), &out] {
            std::fs::create_dir_all(d).map_err(|e| format!("scratch folder: {e}"))?;
        }
        std::fs::write(&spec, &text).map_err(|e| format!("scratch folder: {e}"))?;
        let log = scratch.0.join("log");
        self.run(project, runner, &spec, &out, name, path, version, &log)?;
        let run_dir = out.join(&runs.from).join(name);
        let files = collect(&run_dir).map_err(|e| {
            format!(
                "the runner wrote no run at {{out}}/{}/{name}: {e}",
                runs.from
            )
        })?;
        let total: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
        let mut l = live.lock().unwrap();
        match text_at(&mut l, path) {
            Some((_, id)) if id == version => {}
            _ => return Ok(None),
        }
        if !l.has_room(total as usize) {
            return Err("the store is full (max-store)".into());
        }
        // Edits waiting for their commit go in one of their own first, so
        // the rerun's commit holds the run alone.
        l.flush(true)?;
        let dir = format!("{}/{name}", runs.from);
        let mut ops = Vec::new();
        if l.stat(&dir)?.is_some() {
            ops.push(Op::Remove(dir.clone()));
        }
        for (rel, bytes) in files {
            ops.push(Op::Put(format!("{dir}/{rel}"), bytes));
        }
        l.apply(ops)?;
        let message = format!("rerun {name} (from {path})");
        let commit = l.flush_with(true, Some(&message))?;
        Ok(Some(State::Done(
            commit.map(|c| c.to_hex()[..12].to_string()),
        )))
    }

    /// Run the runner's command for one job, stopping it at its timeout.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        project: &str,
        runner: &Runner,
        spec: &Path,
        out: &Path,
        name: &str,
        path: &str,
        version: Id,
        log: &Path,
    ) -> Result<(), String> {
        let argv = runner.command(spec, out, name, path);
        let logf = std::fs::File::create(log).map_err(|e| format!("log: {e}"))?;
        let errf = logf.try_clone().map_err(|e| format!("log: {e}"))?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&runner.dir)
            .env("IKAM_PROJECT", project)
            .env("IKAM_RUN", name)
            .env("IKAM_PATH", path)
            .env("IKAM_VERSION", version.to_hex())
            .env("IKAM_SPEC", spec)
            .env("IKAM_OUT", out)
            .stdin(Stdio::null())
            .stdout(logf)
            .stderr(errf);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("{} could not start: {e}", argv[0]))?;
        *self.child.lock().unwrap() = Some(child.id());
        let deadline = Instant::now() + runner.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Ok(s),
                Ok(None) if Instant::now() >= deadline => {
                    stop_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "stopped after {} s (timeout=)",
                        runner.timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => break Err(e.to_string()),
            }
        };
        *self.child.lock().unwrap() = None;
        // The page names the scratch files as the project knows them.
        let names = [(spec, path), (out, "{out}")];
        let status = status.map_err(|e| with_tail(e, log, &names))?;
        if !status.success() {
            let how = match status.code() {
                Some(c) => format!("exit {c}"),
                None => "stopped by a signal".into(),
            };
            return Err(with_tail(how, log, &names));
        }
        Ok(())
    }

    /// Stop the job running, with the host.
    pub fn stop(&self) {
        if let Some(pid) = self.child.lock().unwrap().take() {
            stop_group(pid);
        }
    }
}

/// Stop a job's whole process group (a build tool's children too).
fn stop_group(pid: u32) {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    // SAFETY: a signal to the process group the job was started in.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    let _ = pid;
}

/// `what`, then the last lines the job wrote, its scratch files called by
/// `names` (the spec by its path in the project) so no host folder shows.
fn with_tail(what: String, log: &Path, names: &[(&Path, &str)]) -> String {
    let tail = tail(log, 16 * 1024);
    let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    // Indented lines (a stack's frames, the detail under a message) are
    // left out when there are others, so the message itself is kept.
    let flush: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.starts_with(char::is_whitespace))
        .collect();
    let pick = if flush.is_empty() { &lines } else { &flush };
    let last = &pick[pick.len().saturating_sub(4)..];
    let mut said = if last.is_empty() {
        what
    } else {
        format!("{what}: {}", last.join(" / "))
    };
    for (file, name) in names {
        said = said.replace(&*file.to_string_lossy(), name);
    }
    said
}

fn tail(path: &Path, n: u64) -> String {
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(n)));
    let mut b = Vec::new();
    let _ = f.read_to_end(&mut b);
    String::from_utf8_lossy(&b).into_owned()
}

/// The files under `dir` (links and junk left out), by path from it.
fn collect(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a folder".into());
    }
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, rel)) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&d)
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Ok(n) = e.file_name().into_string() else {
                continue;
            };
            if is_junk(&n) {
                continue;
            }
            let p = if rel.is_empty() {
                n.clone()
            } else {
                format!("{rel}/{n}")
            };
            let t = e.file_type().map_err(|e| e.to_string())?;
            if t.is_dir() {
                stack.push((e.path(), p));
            } else if t.is_file() {
                total += e.metadata().map_or(0, |m| m.len());
                if total > MAX_BYTES || out.len() >= MAX_FILES {
                    return Err(format!(
                        "more than {} MiB or {MAX_FILES} files",
                        MAX_BYTES >> 20
                    ));
                }
                out.push((p, std::fs::read(e.path()).map_err(|e| e.to_string())?));
            }
        }
    }
    if out.is_empty() {
        return Err("the folder is empty".into());
    }
    Ok(out)
}

/// A job's own folder, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(under: Option<&Path>) -> Result<Scratch, String> {
        static N: AtomicU64 = AtomicU64::new(0);
        let base = under.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = base.join(format!("ikam-rerun-{}-{n}", std::process::id()));
        std::fs::create_dir(&d).map_err(|e| format!("scratch folder {}: {e}", d.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Scratch(d))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_line_names_its_folder_options_and_command() {
        let r = Runner::parse(&[
            "bends",
            "/path/to/repo",
            "timeout=90",
            "scratch=/path/to/scratch",
            "cargo",
            "run",
            "--",
            "--out",
            "{out}",
            "{spec}",
        ])
        .unwrap();
        assert_eq!(r.name, "bends");
        assert_eq!(r.dir, PathBuf::from("/path/to/repo"));
        assert_eq!(r.timeout, Duration::from_secs(90));
        assert_eq!(r.scratch, Some(PathBuf::from("/path/to/scratch")));
        assert_eq!(r.argv, ["cargo", "run", "--", "--out", "{out}", "{spec}"]);
        let filled = r.command(
            Path::new("/s/a.yaml"),
            Path::new("/s/out"),
            "a",
            "specs/a.yaml",
        );
        assert_eq!(filled[4], "/s/out");
        assert_eq!(filled[5], "/s/a.yaml");
        // Defaults, and what is refused.
        let r = Runner::parse(&["b", "dir", "sh", "make.sh"]).unwrap();
        assert_eq!((r.timeout, r.scratch), (TIMEOUT, None));
        for bad in [
            &["b", "dir"][..],
            &["b"],
            &["B", "dir", "sh"],
            &["b", "dir", "timeout=0", "sh"],
            &["b", "dir", "timeout=x", "sh"],
            &["b", "dir", "scratch=", "sh"],
            &["b", "dir", "timeout=5"],
        ] {
            assert!(Runner::parse(bad).is_err(), "{bad:?}");
        }
    }
}
