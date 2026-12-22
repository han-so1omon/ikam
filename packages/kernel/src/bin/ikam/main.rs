//! `ikam` CLI over a filesystem store.

/// `eprintln!` that never panics (E374): a server whose stderr went away
/// (the terminal closed, a pipe's reader quit) carries on instead of losing
/// the thread that logged, which was a request (500s with `--log-requests`)
/// or the stop watcher (SIGTERM no longer stopped it).
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

mod ask;
mod auth;
mod backupcmd;
mod configcmd;
mod connector;
mod corpus;
mod dav;
mod dbsearch;
mod dbserve;
mod dbviews;
mod decompose;
mod diskguard;
mod explorer;
mod flow;
mod graphed;
mod host;
mod http;
mod json;
mod linked;
mod live;
mod mcp;
mod mcpspec;
mod netcmd;
mod node;
mod projectspec;
mod render;
mod searchspec;
mod serve;
mod servespec;
mod specpatch;
mod studio;
mod studiospec;
mod text;
mod tokens;
mod ui;
mod viewspec;
mod watch;
mod watchfeed;
mod watchsub;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ikam_kernel::{Arg, FsStore, Id, Object, Repo, Store, snapshot};

use corpus::{err, lookup};

const USAGE: &str = "usage: ikam [--store DIR] [--disk-guard] [--short-records] [--slow-codec-max BYTES] [--group-size BYTES] [--group-cache BYTES] [--sizes read|recorded|kept] [--trees short|whole] [--needed-index] [--no-needed-index] [--read-memo] [--screen-trials] [--trial-threads N|all] [--trial-log FILE] <command>
  ingest DIR [-m MSG] [--ref REF]  commit DIR, repack, verify; print what it cost
  ls [REV[:PATH]] [-r]             list a directory of REV (default main)
  backup --to DEST [--keep N] [--verify new|all|fsck|none] [--repack] [--spec FILE]
                                   copy the store into DEST as a new snapshot of its
                                   refs, adding only objects DEST lacks (E579,
                                   backupcmd.rs); backup list --from DEST; backup
                                   restore --from DEST [--snapshot N] --to NEWDIR [--prune]
  config ls|get|put|off|rm|check|branch|merge|diff
                                   settings kept as nodes of the store's own config
                                   graph, on a branch (E711, configcmd.rs), over
                                   shipped defaults; with no --spec FILE, readers
                                   read KIND/default, or --config NAME[@BRANCH]
  grep TEXT [REV]                  files of REV containing TEXT, with lines
  stats [REV]                      objects and bytes the store holds
  db serve [--live] [--packs] [--plain-events] [--no-object-templates] [--concurrent-reads] [--edit-index] [--plain-writes] [--hnsw] [--hnsw-threads N] [--vector-codes BITS] [--vector-rescore N] [--bm25-pack BYTES] [--lean-ledger] [--keep-search] [--no-keep-search] [--shared-store] [--skip-unchanged] [--keep-counts N] [--defer-kv N] [--fold-flush N] [--fold-idle MS] [--seed-index-max N] [--views FILE] [--plain-view-writes] [--view-chunk BYTES] [--keep-views] [--search-spec NAME=FILE]... [--search-config NAME[@BRANCH]]... [--keep-on-hangup] [--auth-fails N/m] [--spec FILE | --config NAME] [PORT]
                                   the store's databases over HTTP, for programs
                                   (default port 8740, 127.0.0.1 only; dbserve.rs);
                                   --live turns on the options a live database
                                   wants (E356, E372, E385: with --defer-kv 20000,
                                   --keep-search and --seed-index-max 250000;
                                   --defer-kv 0, --no-keep-search or
                                   --seed-index-max 0 turns those off); --keep-on-hangup
                                   ignores SIGHUP (E374); --skip-unchanged drops
                                   upserts of a key's current value (E376, off);
                                   --hnsw-threads N links --hnsw's first build on
                                   N threads (E389, off); --vector-codes BITS keeps
                                   vectors as rotated codes of 1 to 8 bits a
                                   dimension and rescores the best
                                   --vector-rescore N (100) from the database
                                   (E462, off); --fold-flush N writes a
                                   deferred catch-up's view every N events (E392, off); --lean-ledger keeps
                                   record ids in memory, not derivations (E391, off);
                                   --search-spec NAME=FILE locks a search build spec
                                   (YAML, and the files it names) for search?spec=NAME
                                   (E501, searchspec.rs; none: search as before);
                                   --search-config NAME reads it from the store's
                                   config graph instead, which serves every search
                                   object on its config branch too (E711)
                                   --auth-fails N/m lets each user name fail its
                                   password N times, then once each minute/N; past
                                   that it waits (429), the right password included
                                   (E570, off; N/s and N/h too); --spec FILE sets it
                                   from a YAML build spec (auth.fails.per,
                                   auth.fails.every; servespec.rs); a flag wins
  db squash [--cold [--group]]     on a stopped pack store: drop each database's
                                   history before its head and what only that
                                   reached (earlier view versions), then clean
                                   the packs; reads stay the same (E414);
                                   --cold also runs the cold pass (E268); --fold-idle MS folds
                                   deferred appends once a database has had none
                                   for MS, so a read after a burst finds them
                                   folded (E413, off)
  net NETFILE [--ref REF] fire T TOKEN [OUTFILE] | history | marking | enabled | check
                                   run any Petri net from a net file on the store,
                                   one firing a call, history on REF (default
                                   net/NAME); human transitions are never fired
                                   (netcmd.rs, E401)
  watch SPEC [--once | status | history]
                                   health checks, alert rules and scheduled jobs
                                   from a Build spec, kept as firings of two Petri
                                   nets on the store; --once checks once and exits
                                   1 if any check fires (watch.rs, E781)
  host --config FILE [PORT]        several separate projects in one process, each
                                   its own store, users and limits, chosen by Host
                                   name; crossing only through scoped shares (host.rs);
                                   `explorer HOSTNAME` lists them at / with their
                                   `link` lines and serves each at /p/NAME/ (E440)
  serve [PORT]                     browse, read and search in a local web page
                                   (default port 8737, 127.0.0.1 only)
  REV, ID and PATH arguments take a ref, a hex id or unique prefix, or REV:PATH.
  put FILE                         store a file, print its content id
  cat ID                           write a file's bytes to stdout
  commit DIR [-m MSG] [--ref REF]  snapshot DIR and advance REF (default main)
  log [REV]                        first-parent history of REV (default main)
  checkout REV DEST                write REV's tree into new directory DEST
  show ID                          print a tree, commit or derivation record
  apply FUNC ARG...                run function FUNC (a stored WASM module id) on
                                   stored contents, print the output id (memoized)
  links ID                         outgoing graph edges of an object or content
  used-by ID                       incoming graph edges (objects that link to ID)
  fsck                             reconstruct and verify every stored object
  gc                               delete objects unreachable from any ref
  claim SUBJ PRED OBJ [--by ID]    record a semantic claim; its weight (bits the
                                   object saves on the subject) is measured
  claims ID                        claims about ID, with measured gains
  relate ID [K]                    the K stored contents most informative about ID
  promote CLAIM                    derive the claim's subject from its object, if smaller
  repack                           re-plan storage of all live content; applied
                                   only if smaller and fully verified
  live [PORT] [--watch DIR[:PREFIX]]... [--llm] [--commit-after MS]
       [--allow-host NAME]... [--log-requests] [--public]
       [--max-body BYTES] [--max-store BYTES] [--max-conns N] [--gc-every N]
       [--deferred-sync] [--no-object-templates] [--passage-index] [--keep-on-hangup]
       [--rank-files] [--file-vectors PREFIX] [--edit-journal] [--view-specs]
       [--render-tools] [--render-hand-edits MODE] [--studio] [--studio-spec PATH]
       [--spec-patches] [--auth-fails N/m] [--spec FILE]
                                   run REF (default main) as a live filesystem:
                                   WebDAV at http://127.0.0.1:PORT/dav/ (mount it
                                   in Finder: Go > Connect to Server), a web page
                                   at /, and each --watch folder mirrored into the
                                   tree as it changes. Edits commit after MS of
                                   quiet (default 1500). --llm lets questions be
                                   answered by Claude (needs ANTHROPIC_API_KEY).
                                   --deferred-sync makes edits durable when they
                                   commit, with one sync, not one per object;
                                   --no-object-templates plans trees only as
                                   slices of earlier versions (E227, E228).
                                   --allow-host also answers to NAME (such as the
                                   machine's Tailscale name behind Tailscale
                                   Serve); it still listens on 127.0.0.1 only. With
                                   IKAM_AUTH set (from passwd), every request needs
                                   that user and password. SIGTERM, Ctrl-C or
                                   SIGHUP (the terminal closed) commits pending
                                   edits, logs which signal, then exits;
                                   --keep-on-hangup ignores SIGHUP instead.
                                   --edit-journal syncs each edit to
                                   <store>/live-journal before answering it, so
                                   a kill (-9, power) loses none, and the next
                                   start commits them (E398; off; not with
                                   --deferred-sync).
                                   --log-requests prints one line per request
                                   (time, method, path, status, ms, client).
                                   For a copy open to anyone: --max-body refuses
                                   larger uploads (413), --max-store refuses new
                                   content once the store reaches BYTES (507),
                                   --max-conns serves N connections at once (503
                                   past that); BYTES takes K, M or G. --public
                                   (needs IKAM_AUTH) lets anyone without the
                                   password read (browse, search, download, mount
                                   read-only) but not write, edit, delete, run
                                   repack, fsck or commit, or ask Claude; it sets
                                   those limits to 25M, 1G and 32 unless given.
                                   --gc-every deletes what no commit needs (file
                                   versions and trees written between commits)
                                   after every N commits; POST /api/gc does it
                                   once. Each walks the whole store while edits
                                   wait, so it is off by default.
                                   --passage-index answers questions (the page's
                                   Ask, /api/ask, the passages tool) from an
                                   index of words kept as files change: same
                                   answers, more memory (E378, off).
                                   --view-specs draws files of kind View (charts
                                   and tables from data in the tree, styled by a
                                   Design, replayed by field or by commit) at
                                   /view?path=P, with a spec editor (E560, off).
                                   --render-tools serves the render tools at
                                   /api/tool/ (as `mcp --render-tools`; E569,
                                   off); --render-hand-edits as for mcp.
                                   --spec-patches takes edits to specs as JSON
                                   Patches (RFC 6902) at POST /api/patch and
                                   the spec_patch tool: checked against the keys
                                   of the spec's kind, refused with named issues,
                                   drawn, then written as the file's next
                                   version; the explorer's and studio's spec
                                   saves go through it (E911, off).
                                   --studio serves an editor for the project's
                                   pages, fragments and graphs at /studio: pages
                                   drawn live at device widths, words edited in
                                   place and traced to their source, colours and
                                   sizes as knobs, any graph as a diagram (E615,
                                   off; chain edits need --render-tools); its
                                   graph editor groups, searches and batch-edits
                                   graphs of any size (E616-E618), and its kinds
                                   of graph and lenses come from studio.yaml in
                                   the tree or --studio-spec PATH (E619).
                                   --auth-fails N/m (needs IKAM_AUTH) lets each
                                   user name fail its password N times, then once
                                   each minute/N; past that it waits (429), the
                                   right password included; guests are not
                                   counted (E570, off). --spec FILE sets it from a
                                   YAML build spec (auth.fails.per and
                                   auth.fails.every; servespec.rs); a flag wins.
  passwd USER                      read a password from stdin, print the
                                   IKAM_AUTH line for it
  token                            a new host token (E363): the config's
                                   ID:HASH and the Bearer token for a client
  write PATH [FILE|-]              store FILE (or stdin) at PATH in REF, commit
  rm PATH | mkdir PATH             remove a file or folder / make a folder in REF
  mv FROM TO | cp FROM TO          rename or copy a file or folder in REF
  mcp [--passage-index] [--rank-files] [--rank-paths] [--file-vectors PREFIX]
      [--skills [PATH]] [--write-frames[=seeds]] [--render-tools]
      [--render-hand-edits replace|keep|absorb] [--spec-patches] [--spec FILE]
                                   the store as tools for an AI agent: a Model
                                   Context Protocol server on stdin/stdout (list,
                                   read, search, write, edit, commit with a
                                   message, diff, history, drafts) (E359)
                                   --passage-index answers `passages` from an
                                   index of words kept as files change, not a
                                   scan of all text: same answers, more memory
                                   (E378, off)
                                   `rank` ranks whole files by BM25, with their
                                   best passages, fused with vectors when the
                                   call gives a query vector and the files have
                                   them; --rank-files builds its index at start
                                   (else on first use); --file-vectors PREFIX
                                   reads PREFIX.paths and PREFIX.f32 (E388, off)
                                   --skills serves the built-in ikam-store skill
                                   and, with PATH, each folder under PATH with a
                                   SKILL.md at REF's head (E407, off)
                                   --write-frames may store a written file as a
                                   zstd frame against a related stored file,
                                   found by a sketch index (=seeds: the seed
                                   index); smaller between repacks, slower
                                   writes (E460, E461, off)
                                   --rank-paths has `rank` read each file's path
                                   as words too (E553, off)
                                   --render-tools adds render, render_nodes,
                                   render_edit and render_decompose: Render
                                   chains drawn into REF's tree, edited node by
                                   node (E569, off)
                                   --render-hand-edits sets what a draw does
                                   with an artifact's file changed since its
                                   last draw: replace it (the default), keep
                                   it (the call is refused) or absorb it (a
                                   decomposed page's changes go back into its
                                   fragments) (E583)
                                   --spec FILE sets these from a build spec in
                                   YAML (mcp.index.passages, mcp.rank.files,
                                   mcp.rank.paths, mcp.write.frames,
                                   mcp.render.tools, mcp.render.hand_edits;
                                   E555)
  search TEXT                      files of REF whose text contains TEXT (also the
                                   text inside docx, xlsx, pdf and tar members)
  ask QUESTION [--llm]             the passages of REF that answer QUESTION best;
                                   with --llm, an answer from them by Claude";

fn main() -> ExitCode {
    quiet_on_closed_stdout();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let store_dir = take_flag(&mut args, "--store").unwrap_or_else(|| ".ikam".into());
    if args.first().map(String::as_str) == Some("passwd") {
        return match passwd(args.get(1).map(String::as_str)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("token") {
        // E363: a host token; the config gets its hash, the client the token.
        return match tokens::make() {
            Ok((config, token)) => {
                println!("CONFIG={config}");
                println!("TOKEN={token}");
                ExitCode::SUCCESS
            }
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("connector") {
        // E984: list or end the grants a connector front door gave.
        return match connector::connector_cmd(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("host") {
        return match host::host_cmd(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("watch") {
        return match watch::watch_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("net") {
        return match netcmd::net_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("config") {
        return match configcmd::config_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("node") {
        return match node::node_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("backup") {
        return match backupcmd::backup_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("db") {
        return match db_cmd(&store_dir, &args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                say!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    // E404: off unless asked.
    let disk_guard = match args.iter().position(|a| a == "--disk-guard") {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    };
    // Only the commands the guard checks write the store this way; any
    // other command that fails for a full disk is left as it is.
    let guarded = disk_guard && args.first().is_some_and(|c| diskguard::guarded(c));
    let refs = |dir: &str| {
        use ikam_kernel::Store;
        FsStore::open(dir).ok().and_then(|s| s.refs().ok())
    };
    let refs_before = if guarded { refs(&store_dir) } else { None };
    match run(&store_dir, &mut args, disk_guard) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) if guarded && diskguard::out_of_space(&msg) => {
            // The command stopped part way. An ingest can fill the disk in
            // its repack, after its commit moved the ref, so say which.
            let moved = match (&refs_before, refs(&store_dir)) {
                (Some(a), Some(b)) => Some(*a != b),
                _ => None,
            };
            let what = match moved {
                Some(false) => "nothing was committed and every ref is as it was",
                Some(true) => {
                    "a ref moved before it filled: the commit was made, a later step was not"
                }
                None => "the refs could not be read to say whether a commit was made",
            };
            // Only objects no ref reaches are removed: free them now rather
            // than leave the disk full.
            let freed = FsStore::open(&store_dir)
                .map_err(err)
                .and_then(|s| Repo::new(s).gc().map_err(err));
            match freed {
                Ok(n) => say!(
                    "{msg}\nthe store's disk filled up; {what}; removed {n} objects no ref reaches (gc)"
                ),
                Err(e) => say!(
                    "{msg}\nthe store's disk filled up; {what}; gc failed too ({e}), run ikam gc once there is room"
                ),
            }
            ExitCode::FAILURE
        }
        Err(msg) => {
            say!("{msg}");
            ExitCode::FAILURE
        }
    }
}

/// `ikam db serve [--live] [--packs] [--plain-events] [--no-object-templates]
/// [--concurrent-reads] [--edit-index] [--seed-index-max N] [--plain-writes] [--hnsw] [--hnsw-threads N] [--vector-codes BITS] [--vector-rescore N] [--lean-ledger] [--bm25-pack BYTES] [--keep-search] [--no-keep-search] [--shared-store] [--skip-unchanged] [--keep-counts N] [--defer-kv N]
/// [--views FILE] [--plain-view-writes] [--view-chunk BYTES] [--keep-views] [--search-spec NAME=FILE]...
/// [--allow-host NAME]...
/// [--log-requests] [--keep-on-hangup] [PORT]`:
/// the store's databases over HTTP (`dbserve.rs`), on 127.0.0.1:PORT (default
/// 8740). With `--packs` the store is a pack store (E122), which keeps many
/// small events in a few files; a store keeps the backend it was made with.
/// `--plain-events` stores row events without a plan search and
/// `--no-object-templates` plans view chunks as slices only (E229: both
/// together make a bulk load about five times faster; both off by default).
/// `--concurrent-reads` (E232, off by default) gives reads their own `Repo`
/// on a shared store, so they wait neither for an append nor for each other;
/// `--edit-index` (E232, off) plans each write against the chunks it read
/// instead of an index of the whole store, which a restarted server builds
/// on its first write. `--seed-index-max N` (E383, off; 250000 under
/// `--live`, E385) drops that index
/// once it holds N seed entries, so a long load keeps a bounded index; a
/// later write may then store a chunk it could have sliced.
/// `--plain-writes` (E357, off) stores the view chunks
/// an append rewrites compressed as they are, without the plan search
/// (`Repo::plain_hot_writes`, E261): appends to a table with keys spread
/// over it (a secondary index) are 3 to 5 times faster, and the store grows
/// faster, since a rewritten chunk is no longer a slice of the one before.
/// `--keep-counts N` (E233, off) keeps the number of
/// keys under each prefix of up to N segments, edited by every append, so
/// `count?prefix=` and `span` read one node per prefix. `--defer-kv N`
/// (E368, off; 20000 under `--live`) logs each append at once but folds appends into the kv view
/// only once N events wait, or before a read of the head, so a view chunk
/// that many batches touch is rewritten once (`Repo::db_append_deferred`).
///
/// `search` and `vsearch` (E358) rank rows by BM25, by a vector the client
/// sends, or both fused; their indexes are built on a prefix's first query
/// and kept in memory. Vectors are scored exactly unless `--hnsw` (off)
/// searches them with a graph (E332: about 0.93 of the exact top 10);
/// `--hnsw-threads N` (E389, off) links the graph's first build on N
/// threads, a slightly different graph (E332's `with_threads`).
/// `--vector-codes BITS` (E462, off) keeps each vector only as a rotated
/// code of BITS bits a dimension (`rotq`), scans the codes and rescores the
/// best `--vector-rescore N` (100) rows exactly, read from the database.
/// `--fold-flush N` (E392, off; not under `--live`) writes the kv view every
/// N events of a deferred catch-up, not once at its end, so the catch-up
/// holds at most N events' changes; the view's root is the same, and the
/// early writes leave chunks that `gc` removes.
/// `--lean-ledger` (E391, off; not under `--live`) keeps only the record ids
/// of each content's derivations in memory and reads the records from the
/// store when a content is rebuilt, so a long-running server grows less
/// per row at the cost of a read and decode per rebuild.
/// `--bm25-pack BYTES` (E408, off) packs a BM25 view's postings into
/// contents of up to BYTES when it is built (`Repo::bm25_pack`): the same
/// ranking from far fewer, smaller stored objects.
/// `--keep-search` (E369, off; on under `--live`) keeps each BM25 view on a ref, so a
/// restarted server reads it back instead of building it on the first
/// query (E358: 8.6 s for 64 MB of text); the ref keeps the view's data
/// through `gc`.
///
/// `--views FILE` (E361) keeps the groups and indexes FILE defines for
/// every database (`dbviews.rs`), read with `view?name=V`. They are built on
/// a database's first view request after each start (E379: 3 s for an index
/// of 200k rows); `--keep-views` (E380, off) keeps them on a ref, as
/// `--keep-search` keeps search views, so a restarted server reads them back
/// and brings them to the head from the changes since.
/// `--plain-view-writes` (E381, off) stores the views' chunks as they
/// are, not planned as slices of the chunks they replace: a view request
/// after a change rewrites its chunks about twice as fast, for a larger
/// store. `--view-chunk BYTES` (E399, off) cuts the views' graphs into
/// chunks of at most BYTES (default 32K, none ending before an eighth of
/// it), so a change rewrites fewer bytes, for more chunks to store and read.
///
/// `--shared-store` (E370, off) is for a store other processes write too
/// (another server, `ikam mcp`, a script): each handle lists the store
/// again when it misses an object another process stored
/// (`Repo::refresh_ledger`, E298), and an append commits only over the
/// head it read, applying its events again over a newer head, so neither
/// process's reads fail nor its events get lost. A read of content that
/// really is missing pays a listing of the store. Not for a pack store
/// (`--packs`, `--live`), which one process opens.
///
/// `--skip-unchanged` (E376, off) drops from each batch the upserts that
/// would write a key's current value again, so importing the same rows
/// again logs nothing (E376: re-sending 200k unchanged rows under `--live`
/// grew the store 161 to 348 MB). A dropped event's idempotency key is not
/// recorded. Keys written by deferred appends not yet folded are not
/// checked, nor any key after a subtree or range removal in a batch, and
/// nothing is skipped with `--shared-store`.
///
/// `--live` (E356) is the options a database kept by a running program
/// wants, together: `--packs --plain-events --no-object-templates
/// --concurrent-reads --edit-index`, and since E372 `--defer-kv 20000
/// --keep-search` (E371: a 200k-row load 78.6 to 28.3 s, store 276 to
/// 161 MB, a restart's first search 8.8 s to 4 ms; reads wait for a fold,
/// p50 6.6 to 17.6 ms). Without `--edit-index` a restarted server's first
/// write builds the whole store's index (E354: 0.22 s at 10k rows, 5.06 s at
/// 200k; 0.11-0.13 s with it). It is still an option, as every trade-off is:
/// `--defer-kv N` sets another N (0 folds every append at once) and
/// `--no-keep-search` keeps search views in memory only. It implies
/// `--packs`, so use it on a new store or a pack store.
///
/// `--auth-fails N/m` (E570, off) pauses a user name after N failed
/// sign-ins, as `ikam host`'s `auth-fails` line does (E592); `--spec FILE`
/// sets it from a YAML build spec instead (`servespec.rs`).
///
/// SIGTERM, SIGINT and SIGHUP stop the server with a line naming the signal
/// (E374: a SIGHUP, sent when the terminal that started it closes, used to
/// end it with no line logged). `--keep-on-hangup` (off) ignores SIGHUP, as
/// `nohup` would. Every answered append is committed, so a stop, or a kill,
/// loses none (E374).
fn db_cmd(store_dir: &str, args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    if args.first().map(String::as_str) == Some("squash") {
        return db_squash(store_dir, &args[1..]);
    }
    if args.first().map(String::as_str) != Some("serve") {
        return Err("usage: ikam [--store DIR] db squash [--cold [--group]] | db serve [--live] [--packs] [--plain-events] [--no-object-templates] [--concurrent-reads] [--edit-index] [--plain-writes] [--hnsw] [--hnsw-threads N] [--vector-codes BITS] [--vector-rescore N] [--bm25-pack BYTES] [--lean-ledger] [--keep-search] [--no-keep-search] [--shared-store] [--skip-unchanged] [--keep-counts N] [--defer-kv N] [--fold-flush N] [--fold-idle MS] [--seed-index-max N] [--views FILE] [--plain-view-writes] [--view-chunk BYTES] [--keep-views] [--search-spec NAME=FILE]... [--search-config NAME[@BRANCH]]... [--allow-host NAME]... [--log-requests] [--keep-on-hangup] [--auth-fails N/m] [--spec FILE | --config NAME] [PORT]".into());
    }
    args.remove(0);
    let keep_on_hangup = take_switch(&mut args, "--keep-on-hangup");
    let mut allowed = Vec::new();
    while let Some(h) = take_flag(&mut args, "--allow-host") {
        allowed.push(h);
    }
    let keep_counts: u32 = match take_flag(&mut args, "--keep-counts") {
        Some(n) => n.parse().map_err(err)?,
        None => 0,
    };
    let defer_kv: Option<u64> = match take_flag(&mut args, "--defer-kv") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let keep_views = {
        let before = args.len();
        args.retain(|a| a != "--keep-views");
        args.len() != before
    };
    let plain_views = {
        let before = args.len();
        args.retain(|a| a != "--plain-view-writes");
        args.len() != before
    };
    let view_chunk = match take_flag(&mut args, "--view-chunk") {
        Some(v) => match parse_bytes(&v) {
            Some(n) if (1024..=(1 << 20)).contains(&n) => Some(n as usize),
            _ => return Err("--view-chunk BYTES, 1K to 1M (such as 8K)".into()),
        },
        None => None,
    };
    let mut specs = Vec::new();
    while let Some(arg) = take_flag(&mut args, "--search-spec") {
        specs.push(searchspec::read(&arg)?);
    }
    // E711: a search spec kept in the store's own config graph, and with
    // no flag every search object on its `config` branch; a flag of the
    // same name wins.
    while let Some(arg) = take_flag(&mut args, "--search-config") {
        let lock = configcmd::read(store_dir, "search", Some(&arg))?
            .ok_or("--search-config: no such object")?
            .text;
        let name = arg.split_once('@').map_or(arg.as_str(), |(n, _)| n);
        specs.push(searchspec::from_config(name, &lock)?);
    }
    for (name, lock) in configcmd::searches(store_dir)? {
        if !specs.iter().any(|s| s.name == name) {
            specs.push(searchspec::from_config(&name, &lock)?);
        }
    }
    let views = match take_flag(&mut args, "--views") {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(err)?;
            Some((dbviews::parse(&text)?, keep_views, plain_views, view_chunk))
        }
        None if keep_views => return Err("--keep-views needs --views FILE".into()),
        None if plain_views => return Err("--plain-view-writes needs --views FILE".into()),
        None if view_chunk.is_some() => return Err("--view-chunk needs --views FILE".into()),
        None => None,
    };
    let fold_idle: u64 = match take_flag(&mut args, "--fold-idle") {
        Some(n) => n.parse().map_err(err)?,
        None => 0,
    };
    let seed_index_max: Option<usize> = match take_flag(&mut args, "--seed-index-max") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let hnsw_threads: Option<usize> = match take_flag(&mut args, "--hnsw-threads") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let vector_codes: Option<u32> = match take_flag(&mut args, "--vector-codes") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let vector_rescore: Option<usize> = match take_flag(&mut args, "--vector-rescore") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let fold_flush: Option<u64> = match take_flag(&mut args, "--fold-flush") {
        Some(n) => Some(n.parse().map_err(err)?),
        None => None,
    };
    let (packs, log_requests, mut serve_opts) =
        db_flags(&mut args, keep_counts, defer_kv, seed_index_max);
    serve_opts.auth_fails = servespec::take(&mut args, store_dir)?.auth_fails;
    if let Some(n) = fold_flush {
        if serve_opts.defer_kv == 0 {
            return Err("--fold-flush needs --defer-kv N (or --live)".into());
        }
        serve_opts.fold_flush = n;
    }
    if fold_idle > 0 && serve_opts.defer_kv == 0 {
        return Err("--fold-idle folds deferred appends: it needs --defer-kv N or --live".into());
    }
    serve_opts.fold_idle = fold_idle;
    if let Some(n) = hnsw_threads {
        if !serve_opts.hnsw {
            return Err("--hnsw-threads needs --hnsw".into());
        }
        serve_opts.hnsw_threads = n.max(1);
    }
    if let Some(b) = vector_codes {
        if !(1..=8).contains(&b) {
            return Err("--vector-codes takes 1 to 8 (bits a dimension)".into());
        }
        if serve_opts.hnsw {
            return Err("--vector-codes and --hnsw are two indexes: give one".into());
        }
        serve_opts.vector_codes = b;
    }
    if let Some(n) = vector_rescore {
        if serve_opts.vector_codes == 0 {
            return Err("--vector-rescore needs --vector-codes".into());
        }
        serve_opts.vector_rescore = n.max(1);
    }
    if let Some(n) = take_flag(&mut args, "--bm25-pack") {
        serve_opts.bm25_pack = n.parse().map_err(err)?;
    }
    if serve_opts.seed_index_max > 0 && !serve_opts.edit_index {
        return Err("--seed-index-max needs --edit-index (or --live)".into());
    }
    if !packs && serve_opts.ref_log {
        return Err("--ref-log is for a pack store: give --packs or --live".into());
    }
    if !packs && serve_opts.later_log {
        return Err("--later-log is for a pack store: give --packs or --live".into());
    }
    if packs && serve_opts.shared_store {
        return Err(
            "--shared-store is for a store on disk (FsStore), not --packs or --live".into(),
        );
    }
    let port: u16 = args.first().map_or(Ok(8740), |p| p.parse()).map_err(err)?;
    auth::catch_stop_signals(keep_on_hangup);
    std::thread::spawn(|| {
        // Every answered append is committed already, so a stop has
        // nothing to flush.
        loop {
            std::thread::sleep(Duration::from_millis(250));
            if auth::stopping() {
                say!("{} stopped ({})", live::stamp(), auth::stop_signal());
                std::process::exit(0);
            }
        }
    });
    if packs {
        let opts = ikam_kernel::backends::PackOptions {
            lazy_checkpoint: true,
            ref_log: serve_opts.ref_log,
            filters: true,
            later_log: serve_opts.later_log,
        };
        let store = ikam_kernel::backends::PackStore::open_with(store_dir, opts).map_err(err)?;
        if store.ref_log() != serve_opts.ref_log {
            say!("{store_dir} logs its refs (E676): --no-ref-log does not move them back to files");
        } else if !store.ref_log() && store.later_log() != serve_opts.later_log {
            say!(
                "{store_dir} logs its later refs (E678): --no-later-log does not move them back to files"
            );
        }
        serve_db(
            store,
            serve_opts,
            (views, specs),
            port,
            allowed,
            log_requests,
        )
    } else {
        if is_pack_store(store_dir) {
            return Err(format!(
                "{store_dir} is a pack store (made by `db serve --packs` or `--live`): serve it with `--packs` or `--live`"
            ));
        }
        let store = FsStore::open(store_dir).map_err(err)?;
        serve_db(
            store,
            serve_opts,
            (views, specs),
            port,
            allowed,
            log_requests,
        )
    }
}

/// Takes `db serve`'s switches out of `args`: whether the store is a pack
/// store, whether to log requests, and the serving options. `--live` turns
/// on `--packs`, `--plain-events`, `--no-object-templates`,
/// `--concurrent-reads` and `--edit-index` (E356), and `--keep-search` and
/// `--defer-kv` [`LIVE_DEFER_KV`] (E372), and `--seed-index-max`
/// [`LIVE_SEED_INDEX_MAX`] (E385), and `--ref-log` (E676); naming any of
/// them as well changes nothing. `defer_kv` and `seed_index_max` are the
/// `--defer-kv` and `--seed-index-max` values, if given: each wins over the
/// preset's, so `--defer-kv 0` turns deferring off and `--seed-index-max 0`
/// leaves the seed index unbounded, `--no-keep-search` turns kept search
/// views off, and `--no-ref-log` keeps a store's refs as files (a store that
/// logs its refs already keeps logging them). A pack store keeps its later
/// refs (the step cache's) as records in its packs (E678) unless
/// `--no-later-log` is given; with the ref log that is so already.
fn db_flags(
    args: &mut Vec<String>,
    keep_counts: u32,
    defer_kv: Option<u64>,
    seed_index_max: Option<usize>,
) -> (bool, bool, DbServeOpts) {
    let mut take = |name: &str| {
        let before = args.len();
        args.retain(|a| a != name);
        args.len() != before
    };
    let live = take("--live");
    let packs = take("--packs") || live;
    let log_requests = take("--log-requests");
    let plain_events = take("--plain-events") || live;
    let object_templates = !(take("--no-object-templates") || live);
    let concurrent_reads = take("--concurrent-reads") || live;
    let edit_index = take("--edit-index") || live;
    let plain_writes = take("--plain-writes");
    let hnsw = take("--hnsw");
    let keep_search = take("--keep-search") || live;
    let keep_search = !take("--no-keep-search") && keep_search;
    let ref_log = take("--ref-log") || live;
    let ref_log = !take("--no-ref-log") && ref_log;
    let later_log = take("--later-log") || packs;
    let later_log = !take("--no-later-log") && later_log;
    let defer_kv = defer_kv.unwrap_or(if live { LIVE_DEFER_KV } else { 0 });
    let seed_index_max = seed_index_max.unwrap_or(if live { LIVE_SEED_INDEX_MAX } else { 0 });
    let shared_store = take("--shared-store");
    let skip_unchanged = take("--skip-unchanged");
    let lean_ledger = take("--lean-ledger");
    let opts = DbServeOpts {
        concurrent_reads,
        edit_index,
        plain_writes,
        plain_events,
        object_templates,
        keep_counts,
        defer_kv,
        hnsw,
        keep_search,
        shared_store,
        skip_unchanged,
        seed_index_max,
        hnsw_threads: 1,
        vector_codes: 0,
        vector_rescore: VECTOR_RESCORE,
        fold_flush: 0,
        lean_ledger,
        bm25_pack: 0,
        fold_idle: 0,
        auth_fails: None,
        ref_log,
        later_log,
    };
    (packs, log_requests, opts)
}

/// `--defer-kv` under `--live` (E372): the N measured in E371.
const LIVE_DEFER_KV: u64 = 20_000;

/// `--seed-index-max` under `--live` (E385): the N measured in E383.
const LIVE_SEED_INDEX_MAX: usize = 250_000;

/// `--vector-rescore` unless given (E462).
const VECTOR_RESCORE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq)]
struct DbServeOpts {
    concurrent_reads: bool,
    edit_index: bool,
    plain_writes: bool,
    plain_events: bool,
    object_templates: bool,
    keep_counts: u32,
    /// E368: fold appends into the kv view once this many events wait.
    defer_kv: u64,
    hnsw: bool,
    keep_search: bool,
    shared_store: bool,
    /// E376: drop upserts of a key's current value.
    skip_unchanged: bool,
    /// E383: drop the seed index past this many entries (0: never).
    seed_index_max: usize,
    /// E389: threads linking a graph's first build (1: one at a time).
    hnsw_threads: usize,
    /// E462: keep vectors as rotated codes of this many bits (0: off).
    vector_codes: u32,
    /// E462: rows rescored exactly from the database a query.
    vector_rescore: usize,
    /// E392: a deferred catch-up writes the kv view every N events (0: once).
    fold_flush: u64,
    /// E391: the ledger keeps record ids, not decoded derivations.
    lean_ledger: bool,
    /// E408: pack BM25 postings into contents of up to this many bytes
    /// (0: one content per term).
    bm25_pack: usize,
    /// E413: fold deferred appends after this many ms without one (0: off).
    fold_idle: u64,
    /// E570: failed sign-ins each name may make (`--auth-fails`, a spec's
    /// `auth.fails`); none: not counted.
    auth_fails: Option<tokens::Rate>,
    /// E676: a pack store's refs are records in its packs (E172), one sync
    /// a commit; on in `--live`.
    ref_log: bool,
    /// E678: with ref files, a pack store's later refs (the step cache's)
    /// are records in its packs; on with `--packs` and `--live`.
    later_log: bool,
}

/// `db serve` on `store`; with `concurrent_reads` the store is shared, so
/// reads get `Repo`s of their own (E232).
fn search(o: DbServeOpts) -> dbsearch::SearchOpts {
    let index = match (o.hnsw, o.vector_codes) {
        (true, _) => dbsearch::VectorIndex::Hnsw,
        (false, 0) => dbsearch::VectorIndex::Exact,
        (false, bits) => dbsearch::VectorIndex::Codes {
            bits,
            rescore: o.vector_rescore,
        },
    };
    dbsearch::SearchOpts {
        index,
        keep: o.keep_search,
        threads: o.hnsw_threads,
    }
}

/// `--views FILE`'s rules, `--keep-views`, `--plain-view-writes` and
/// `--view-chunk`.
type ViewsOpts = (Vec<dbviews::Rule>, bool, bool, Option<usize>);

fn serve_db<S: ikam_kernel::Store + Send + Sync + 'static>(
    store: S,
    o: DbServeOpts,
    (views, specs): (Option<ViewsOpts>, Vec<searchspec::Source>),
    port: u16,
    allowed: Vec<String>,
    log_requests: bool,
) -> Result<(), String> {
    let views = views
        .map(|(rules, keep, plain, chunk)| {
            dbviews::Served::new(rules).map(|v| v.keep(keep).plain_writes(plain).chunk(chunk))
        })
        .transpose()?;
    fn tune<T: ikam_kernel::Store>(mut r: Repo<T>, o: DbServeOpts) -> Repo<T> {
        r.plain_db_events = o.plain_events;
        r.object_templates = o.object_templates;
        r.plain_hot_writes = o.plain_writes;
        r.seed_index_max = o.seed_index_max;
        r.bm25_pack = o.bm25_pack;
        r.refresh_ledger = o.shared_store;
        r.catch_up_flush = o.fold_flush;
        r.lean_ledger = o.lean_ledger;
        if o.edit_index {
            // E232: plan against what each edit reads (E133's scope and
            // hints), not an index of every stored object built on the
            // first write.
            r.set_seed_scope(Some(Vec::new()));
            r.replace_hints = true;
        }
        r
    }
    // E501: each spec and its data stored before serving, so a bad one
    // stops the server here.
    fn specs_in<T: ikam_kernel::Store>(
        r: &mut Repo<T>,
        specs: &[searchspec::Source],
    ) -> Result<Vec<searchspec::Loaded>, String> {
        let mut out = Vec::new();
        for s in specs {
            let l = searchspec::put(r, s)?;
            say!("search spec {} {}", l.name, l.id.to_hex());
            out.push(l);
        }
        Ok(out)
    }
    if o.concurrent_reads {
        let shared = ikam_kernel::SharedStore::new(store);
        let make: dbserve::ReaderFactory<_> = Box::new(|w: &Repo<_>| w.sibling());
        let mut repo = tune(Repo::new(shared), o);
        let specs = specs_in(&mut repo, &specs)?;
        dbserve::serve(
            repo,
            Some(make),
            (o.keep_counts, o.defer_kv, o.skip_unchanged, o.fold_idle),
            (search(o), views, specs),
            port,
            (allowed, o.auth_fails),
            log_requests,
        )
    } else {
        let mut repo = tune(Repo::new(store), o);
        let specs = specs_in(&mut repo, &specs)?;
        dbserve::serve(
            repo,
            None,
            (o.keep_counts, o.defer_kv, o.skip_unchanged, o.fold_idle),
            (search(o), views, specs),
            port,
            (allowed, o.auth_fails),
            log_requests,
        )
    }
}

/// Print `IKAM_AUTH=...` for USER and the password on stdin's first line.
/// Needs no store, so it opens none.
fn passwd(user: Option<&str>) -> Result<(), String> {
    let user = user.ok_or("usage: ikam passwd USER (password on stdin)")?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(err)?;
    let password = line.trim_end_matches(['\n', '\r']);
    if password.is_empty() {
        return Err("empty password".into());
    }
    println!("IKAM_AUTH={}", auth::Auth::line(user, password)?);
    Ok(())
}

/// `ikam ls -r | head` ends with stdout closed: exit quietly, as other
/// command-line tools do, instead of printing a panic.
fn quiet_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or("");
        if msg.starts_with("failed printing to stdout") && msg.contains("Broken pipe") {
            std::process::exit(141);
        }
        default(info)
    }));
}

/// E537: fail loudly if a copy dropped with the needed index on is named
/// by an encoding the store holds (only another writer can cause that).
fn check_drops(repo: &Repo<FsStore>) -> Result<(), String> {
    let lost = repo.lost_drops().map_err(err)?;
    if lost.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} dropped copies are still named by stored encodings: something else wrote this store during the run. Run `ikam fsck`, and use --no-needed-index while other writers are open (first: {})",
        lost.len(),
        lost[0]
    ))
}

fn run(store_dir: &str, args: &mut Vec<String>, disk_guard: bool) -> Result<(), String> {
    if is_pack_store(store_dir) {
        // E414: opened as a store on disk, a pack store shows no objects,
        // so `repack`, `gc` or `ls` did nothing and said nothing.
        return Err(format!(
            "{store_dir} is a pack store (made by `db serve --packs` or `--live`); this command reads a store on disk. On a pack store: `ikam --store {store_dir} db serve --live` or, stopped, `db squash`"
        ));
    }
    let mut repo = Repo::new(FsStore::open(store_dir).map_err(err)?);
    if let Some(i) = args.iter().position(|a| a == "--short-records") {
        args.remove(i);
        repo.short_records = true;
    }
    if let Some(i) = args.iter().position(|a| a == "--needed-index") {
        args.remove(i);
        repo.needed_index = true;
    }
    // E537: a one-off `ingest` or `commit` is the store's only writer while
    // it runs, so it keeps the needed index by default (E390: enwik9's load
    // went from 6.6 h to 15 min). `--no-needed-index` reads the whole store
    // per dropped copy instead, as before; either way the run checks at the
    // end that no copy it dropped is named by a stored encoding.
    let no_needed = args.iter().position(|a| a == "--no-needed-index");
    if let Some(i) = no_needed {
        args.remove(i);
        repo.needed_index = false;
    } else if matches!(args.first().map(String::as_str), Some("ingest" | "commit")) {
        repo.needed_index = true;
    }
    if let Some(i) = args.iter().position(|a| a == "--read-memo") {
        args.remove(i);
        repo.read_memo = true;
    }
    if let Some(i) = args.iter().position(|a| a == "--screen-trials") {
        args.remove(i);
        repo.screen_trials = true;
    }
    if let Some(n) = take_flag(args, "--trial-threads") {
        repo.trial_threads = match n.as_str() {
            "all" => std::thread::available_parallelism().map_or(1, |n| n.get()),
            n => n.parse().map_err(|_| "--trial-threads N|all".to_string())?,
        };
    }
    if let Some(path) = take_flag(args, "--trial-log") {
        repo.trial_log = Some(path.into());
    }
    if let Some(n) = take_flag(args, "--slow-codec-max") {
        repo.slow_codec_max = n
            .parse()
            .map_err(|_| "--slow-codec-max BYTES".to_string())?;
    }
    if let Some(n) = take_flag(args, "--group-size") {
        repo.group_size = n
            .parse()
            .ok()
            .filter(|&n: &usize| n > 0)
            .ok_or_else(|| "--group-size BYTES".to_string())?;
    }
    // E717: how much of the store's decoded groups a command keeps, E719:
    // how ls and stats learn lengths, and E722: how repack stores trees,
    // from `read/default` on its config branch, else the shipped default;
    // a flag wins.
    let (cache, sizes, trees) = configcmd::read_options(store_dir)?;
    repo.group_cache = match take_flag(args, "--group-cache") {
        Some(n) => n.parse().map_err(|_| "--group-cache BYTES".to_string())?,
        None => cache,
    };
    let sizes = take_flag(args, "--sizes").unwrap_or(sizes);
    if !configcmd::SIZES.contains(&sizes.as_str()) {
        return Err("--sizes read|recorded|kept".into());
    }
    repo.recorded_sizes = sizes != "read";
    let trees = take_flag(args, "--trees").unwrap_or(trees);
    if !configcmd::TREES.contains(&trees.as_str()) {
        return Err("--trees short|whole".into());
    }
    repo.short_trees = trees == "short";
    let sizes = || match sizes.as_str() {
        "kept" => corpus::Sizes::kept(store_dir),
        _ => corpus::Sizes::default(),
    };
    let message = take_flag(args, "-m").unwrap_or_default();
    let refname = take_flag(args, "--ref").unwrap_or_else(|| "main".into());
    let by = take_flag(args, "--by");
    if disk_guard
        && let Some(cmd) = args.first()
        && let Some((need, what)) =
            diskguard::estimate(cmd, args.get(1).map(String::as_str), Path::new(store_dir))
    {
        diskguard::check(Path::new(store_dir), need, &what)?;
    }
    let arg = |i: usize| args.get(i).cloned().ok_or_else(|| USAGE.to_string());
    match args.first().map(String::as_str) {
        Some("put") => {
            let input = std::fs::read(arg(1)?).map_err(err)?;
            let put = repo.put_content(&input).map_err(err)?;
            println!("{}", put.id);
            say!(
                "form={:?} input_bytes={} new_bytes={}",
                put.form,
                input.len(),
                repo.bytes_written
            );
        }
        Some("cat") => {
            let bytes = repo
                .read_content(&lookup(&repo, &arg(1)?).map_err(err)?)
                .map_err(err)?;
            std::io::stdout().write_all(&bytes).map_err(err)?;
        }
        Some("commit") => {
            // E720: each file's length is kept as it is stored.
            let mut kept = sizes();
            let tree = snapshot::snapshot_with(
                &mut repo,
                Path::new(&arg(1)?),
                Path::new(store_dir),
                &mut |id, n| kept.note(id, n),
            )
            .map_err(err)?;
            let id = repo.commit(&refname, tree, &message).map_err(err)?;
            println!("{id}");
            say!("new_bytes={}", repo.bytes_written);
            check_drops(&repo)?;
        }
        Some("log") => {
            let start = repo
                .resolve(args.get(1).map_or("main", String::as_str))
                .map_err(err)?;
            for (id, c) in repo.log(start).map_err(err)? {
                println!("{} tree={} {}", id, &c.tree.to_hex()[..12], c.message);
            }
        }
        Some("checkout") => {
            let tree =
                snapshot::tree_of(&repo, &lookup(&repo, &arg(1)?).map_err(err)?).map_err(err)?;
            snapshot::checkout(&repo, &tree, Path::new(&arg(2)?)).map_err(err)?;
        }
        Some("show") => match repo
            .get(&lookup(&repo, &arg(1)?).map_err(err)?)
            .map_err(err)?
        {
            Object::Tree(entries) => entries
                .iter()
                .for_each(|e| println!("{:?} {} {}", e.kind, e.id, e.name)),
            Object::Commit(c) => {
                println!("tree {}\nparents {:?}\n\n{}", c.tree, c.parents, c.message)
            }
            Object::Derivation(d) => {
                println!("output {}\nfunc {}\nargs {:?}", d.output, d.func, d.args)
            }
            _ => unreachable!(),
        },
        Some("apply") => {
            let func = lookup(&repo, &arg(1)?).map_err(err)?;
            let args = args[2..]
                .iter()
                .map(|a| a.parse::<Id>().map(Arg::Whole))
                .collect::<Result<_, _>>()
                .map_err(err)?;
            println!("{}", repo.apply(func, args).map_err(err)?);
        }
        Some("links") => {
            for (label, id) in repo
                .links(&lookup(&repo, &arg(1)?).map_err(err)?)
                .map_err(err)?
            {
                println!("{id} {label}");
            }
        }
        Some("used-by") => {
            for (id, label) in repo
                .used_by(&lookup(&repo, &arg(1)?).map_err(err)?)
                .map_err(err)?
            {
                println!("{id} {label}");
            }
        }
        Some("fsck") => {
            let failures = repo.fsck_deep().map_err(err)?;
            for (id, e) in &failures {
                println!("{id} {e}");
            }
            if !failures.is_empty() {
                return Err(format!("{} objects failed verification", failures.len()));
            }
            println!("ok");
        }
        Some("repack") => {
            let r = repo.repack().map_err(err)?;
            println!(
                "before={} after={} applied={}",
                r.before, r.after, r.applied
            );
        }
        Some("claim") => {
            let by = by.map(|b| lookup(&repo, &b)).transpose().map_err(err)?;
            let (s, o) = (
                lookup(&repo, &arg(1)?).map_err(err)?,
                lookup(&repo, &arg(3)?).map_err(err)?,
            );
            let id = repo
                .claim(Arg::Whole(s), &arg(2)?, Arg::Whole(o), by)
                .map_err(err)?;
            println!("{id}");
        }
        Some("claims") => {
            for (id, c) in repo
                .claims(&lookup(&repo, &arg(1)?).map_err(err)?)
                .map_err(err)?
            {
                println!(
                    "{id} {} {} {} gain_bits={}",
                    c.subject.id(),
                    c.predicate,
                    c.object.id(),
                    c.gain_bits
                );
            }
        }
        Some("relate") => {
            let k = args.get(2).map_or(Ok(5), |k| k.parse()).map_err(err)?;
            for (id, gain) in repo
                .relate(&lookup(&repo, &arg(1)?).map_err(err)?, k)
                .map_err(err)?
            {
                println!("{id} gain_bits={gain}");
            }
        }
        Some("promote") => match repo
            .promote(&lookup(&repo, &arg(1)?).map_err(err)?)
            .map_err(err)?
        {
            Some(put) => println!("{} now derived", put.id),
            None => println!("no smaller derivation found"),
        },
        Some("ingest") => {
            ingest(
                &mut repo,
                store_dir,
                &arg(1)?,
                &refname,
                &message,
                &mut sizes(),
            )?;
            check_drops(&repo)?;
        }
        Some("ls") => {
            let recursive = args.iter().any(|a| a == "-r");
            let spec = args
                .get(1)
                .filter(|a| *a != "-r")
                .map_or("main", String::as_str);
            list(&repo, spec, recursive, &mut sizes())?;
        }
        Some("grep") => {
            let root = corpus::tree(
                &repo,
                &lookup(&repo, args.get(2).map_or("main", String::as_str))?,
            )?;
            for hit in corpus::grep(&repo, &root, &arg(1)?).map_err(err)? {
                println!("{}", hit.path);
                for (n, line) in hit.lines {
                    println!("  {n}: {line}");
                }
            }
        }
        Some("stats") => {
            let rev = lookup(&repo, args.get(1).map_or("main", String::as_str)).ok();
            let s = corpus::stats(&repo, rev.as_ref(), &mut sizes()).map_err(err)?;
            println!(
                "files={} input_bytes={} stored_bytes={}",
                s.files, s.input, s.stored
            );
            for (k, (n, b)) in s.kinds {
                println!("{k:<22} {n:>8} objects {b:>12} bytes");
            }
        }
        Some("serve") => {
            let port = args.get(1).map_or(Ok(8737), |p| p.parse()).map_err(err)?;
            serve::serve(&repo, port)?;
        }
        Some("gc") => println!("deleted {} objects", repo.gc().map_err(err)?),
        Some("mcp") => {
            drop(repo);
            let stdin = std::io::stdin();
            let mut rest = args.to_vec();
            // E555: settings from a spec; a flag turns its setting on too.
            let spec = mcpspec::take(&mut rest, store_dir)?.unwrap_or_default();
            let passage_index = spec.passages || rest.iter().any(|a| a == "--passage-index");
            let mut rank = mcp::RankFlags::take(&mut rest)?;
            rank.rank_files |= spec.rank_files;
            rank.rank_paths |= spec.rank_paths;
            let skills = mcp::take_skills(&mut rest);
            let frames = mcp::take_write_frames(&mut rest)?.or(spec.frames);
            let render_tools = spec.render_tools || rest.iter().any(|a| a == "--render-tools");
            let spec_patches = spec.spec_patches || rest.iter().any(|a| a == "--spec-patches");
            let hand_edits = render::HandEdits::take(&mut rest)?.unwrap_or(spec.hand_edits);
            if !spec.id.is_empty() {
                say!("mcp spec {}", spec.id);
            }
            mcp::run(
                store_dir,
                &refname,
                passage_index,
                &rank,
                skills,
                frames,
                render_tools,
                spec_patches,
                hand_edits,
                stdin.lock(),
                std::io::stdout().lock(),
            )?;
        }
        Some("live") => {
            let needed_index = repo.needed_index;
            drop(repo);
            live_cmd(store_dir, &refname, &args[1..], needed_index)?;
        }
        Some(cmd @ ("write" | "rm" | "mkdir" | "mv" | "cp")) => {
            let op = match cmd {
                "write" => {
                    let mut bytes = Vec::new();
                    match args.get(2).map(String::as_str) {
                        None | Some("-") => {
                            std::io::stdin().read_to_end(&mut bytes).map_err(err)?;
                        }
                        Some(f) => bytes = std::fs::read(f).map_err(err)?,
                    }
                    live::Op::Put(arg(1)?, bytes)
                }
                "rm" => live::Op::Remove(arg(1)?),
                "mkdir" => live::Op::Mkdir(arg(1)?),
                "mv" => live::Op::Rename(arg(1)?, arg(2)?),
                _ => live::Op::Copy(arg(1)?, arg(2)?),
            };
            drop(repo);
            let mut l = live::Live::open(store_dir, &refname)?;
            if cmd == "rm" && l.stat(&live::norm(&arg(1)?))?.is_none() {
                return Err(format!("{}: no such file or folder", arg(1)?));
            }
            let t = Instant::now();
            let cost = l.apply(vec![op])?;
            let commit = l.flush(true)?;
            match commit {
                Some(c) => println!("{c}"),
                None => println!("no change"),
            }
            say!(
                "new_bytes={} store_ms={:.1} tree_ms={:.1} total_ms={:.1}",
                cost.new_bytes,
                cost.store_ms,
                cost.tree_ms,
                t.elapsed().as_secs_f64() * 1e3
            );
        }
        Some("search") => {
            let q = arg(1)?;
            drop(repo);
            let mut l = live::Live::open(store_dir, &refname)?;
            l.index_all(false)?;
            let t = Instant::now();
            let (hits, total) = text::search(&l.docs, &q, usize::MAX);
            for h in hits {
                if h.part.is_empty() {
                    println!("{}", h.path);
                } else {
                    println!("{} ({})", h.path, h.part);
                }
                for (n, line) in h.lines {
                    println!("  {n}: {line}");
                }
            }
            say!("{total} file(s), {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        }
        Some("ask") => {
            let llm = args.iter().any(|a| a == "--llm");
            let q = args[1..]
                .iter()
                .filter(|a| *a != "--llm")
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if q.is_empty() {
                return Err(USAGE.into());
            }
            drop(repo);
            let mut l = live::Live::open(store_dir, &refname)?;
            l.index_all(false)?;
            let passages = l.retrieve(&q, 8);
            if llm {
                println!("{}\n", ask::answer(&q, &passages)?);
            }
            for (i, p) in passages.iter().enumerate() {
                println!("{}", ask::source_label(i + 1, p));
                if !llm {
                    for line in p.text.lines().take(6) {
                        println!("    {line}");
                    }
                }
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

/// `ikam live`: serve the ref as a filesystem until stopped.
fn live_cmd(
    store_dir: &str,
    refname: &str,
    args: &[String],
    needed_index: bool,
) -> Result<(), String> {
    let mut args = args.to_vec();
    let mut watches = Vec::new();
    while let Some(w) = take_flag(&mut args, "--watch") {
        let (dir, prefix) = match w.rsplit_once(':') {
            Some((d, p)) if !d.is_empty() && Path::new(d).is_dir() => {
                (d.to_string(), live::norm(p))
            }
            _ => (w.clone(), String::new()),
        };
        if !Path::new(&dir).is_dir() {
            return Err(format!("--watch {dir}: not a folder"));
        }
        watches.push((PathBuf::from(dir), prefix));
    }
    let commit_after = take_flag(&mut args, "--commit-after")
        .map(|m| {
            m.parse::<u64>()
                .map_err(|_| "--commit-after MS".to_string())
        })
        .transpose()?;
    let mut allowed = Vec::new();
    while let Some(name) = take_flag(&mut args, "--allow-host") {
        if name.is_empty() || name.contains(['/', ' ']) {
            return Err(format!("--allow-host {name:?}: expected a host name"));
        }
        allowed.push(name);
    }
    let log_requests = take_switch(&mut args, "--log-requests");
    let keep_on_hangup = take_switch(&mut args, "--keep-on-hangup");
    let byte_flag = |args: &mut Vec<String>, flag: &str| {
        take_flag(args, flag)
            .map(|v| parse_bytes(&v).ok_or_else(|| format!("{flag} BYTES (such as 25M)")))
            .transpose()
    };
    let max_body = byte_flag(&mut args, "--max-body")?;
    let max_store = byte_flag(&mut args, "--max-store")?;
    let max_conns = take_flag(&mut args, "--max-conns")
        .map(|n| match n.parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err("--max-conns N (at least 1)".to_string()),
        })
        .transpose()?;
    let gc_every = take_flag(&mut args, "--gc-every")
        .map(|n| match n.parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err("--gc-every N (at least 1)".to_string()),
        })
        .transpose()?;
    let before = args.len();
    args.retain(|a| a != "--deferred-sync");
    let deferred_sync = args.len() != before;
    let edit_journal = take_switch(&mut args, "--edit-journal");
    if edit_journal && deferred_sync {
        return Err("--edit-journal names content by id, so it needs every object synced when it is written: drop --deferred-sync".into());
    }
    let before = args.len();
    args.retain(|a| a != "--no-object-templates");
    let object_templates = args.len() == before;
    let before = args.len();
    args.retain(|a| a != "--passage-index");
    let passage_index = args.len() != before;
    let before = args.len();
    args.retain(|a| a != "--view-specs");
    let view_specs = args.len() != before;
    let before = args.len();
    args.retain(|a| a != "--render-tools");
    let render_tools = args.len() != before;
    let hand_edits = render::HandEdits::take(&mut args)?.unwrap_or_default();
    let before = args.len();
    args.retain(|a| a != "--spec-patches");
    let spec_patches = args.len() != before;
    let before = args.len();
    args.retain(|a| a != "--studio");
    let studio = args.len() != before;
    let studio_spec = take_flag(&mut args, "--studio-spec");
    let rank = mcp::RankFlags::take(&mut args)?;
    let before = args.len();
    args.retain(|a| a != "--public");
    let public = args.len() != before;
    let auth = auth::Auth::from_env()?;
    let fails_rate = servespec::take(&mut args, store_dir)?.auth_fails;
    if fails_rate.is_some() && auth.is_none() {
        return Err(servespec::NEEDS_AUTH.into());
    }
    let fails = fails_rate.map(auth::Fails::new);
    let llm = match args.iter().position(|a| a == "--llm") {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    };
    if public && auth.is_none() {
        return Err("--public lets guests read; writes need IKAM_AUTH, which is not set".into());
    }
    let limits = http::Limits {
        max_body: max_body
            .or(public.then_some(PUBLIC_MAX_BODY))
            .map(|n| n as usize),
        body_limit: None,
        max_conns: max_conns.or(public.then_some(PUBLIC_MAX_CONNS)),
        conn_key: None,
        idle: if public {
            Duration::from_secs(30)
        } else {
            http::Limits::default().idle
        },
    };
    let port: u16 = args.first().map_or(Ok(8737), |p| p.parse()).map_err(err)?;
    let mut l = live::Live::open_with(store_dir, refname, deferred_sync)?;
    l.repo.needed_index = needed_index;
    l.repo.object_templates = object_templates;
    l.max_store = max_store.or(public.then_some(PUBLIC_MAX_STORE));
    l.gc_every = gc_every;
    if let Some(ms) = commit_after {
        l.commit_after = Duration::from_millis(ms);
    }
    if edit_journal {
        let n = l.open_journal()?;
        if n > 0 {
            say!(
                "{} edit journal: {n} edit(s) a stopped process answered were committed",
                live::stamp()
            );
        }
    }
    l.llm = llm;
    l.view_specs = view_specs;
    l.render_tools = render_tools;
    l.render_hand_edits = hand_edits;
    l.spec_patches = spec_patches;
    l.studio = studio;
    if let Some(p) = studio_spec {
        l.studio_spec = p;
    }
    if llm && !ask::key_available() {
        say!("--llm: ANTHROPIC_API_KEY is not set; questions will show sources only");
    }
    auth::catch_stop_signals(keep_on_hangup);
    l.index_all(true)?;
    if passage_index {
        l.index_passages();
    }
    rank.apply(&mut l)?;
    let live = Arc::new(Mutex::new(l));
    {
        let live = live.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                if auth::stopping() {
                    // Holding the lock, so no edit or repack is half done;
                    // commit what is pending and leave.
                    let mut l = live.lock().unwrap();
                    let code = match l.flush(true) {
                        Ok(_) => 0,
                        Err(e) => {
                            say!("{} commit on stop failed: {e}", live::stamp());
                            1
                        }
                    };
                    say!("{} stopped ({})", live::stamp(), auth::stop_signal());
                    std::process::exit(code);
                }
                if let Err(e) = live.lock().unwrap().flush(false) {
                    say!("{} commit failed: {e}", live::stamp());
                }
            }
        });
    }
    for (dir, prefix) in watches {
        say!(
            "{} watching {} into /{prefix}",
            live::stamp(),
            dir.display()
        );
        let live = live.clone();
        std::thread::spawn(move || live::watch(live, dir, prefix, Duration::from_millis(500)));
    }
    let hosts = auth::Hosts::new(port, allowed.clone());
    let password = auth.is_some();
    let route = move |req: &mut http::Request| {
        // A page on another site can point a name it controls at
        // 127.0.0.1 (DNS rebinding); its requests carry that name.
        if !req.header("host").is_some_and(|h| hosts.ok(h)) {
            return http::Response::text(403, "unknown Host");
        }
        if req.path == "/robots.txt" && matches!(req.method.as_str(), "GET" | "HEAD") {
            return robots(public);
        }
        if let Some(refusal) = live_gate(auth.as_ref(), fails.as_ref(), public, req) {
            return refusal;
        }
        if req.path == dav::PREFIX || req.path.starts_with("/dav/") {
            dav::handle(&mut live.lock().unwrap(), req)
        } else {
            ui::handle(&live, req)
        }
    };
    let handler = Arc::new(move |req: http::Request| {
        let started = Instant::now();
        let line = log_requests.then(|| request_line(&req));
        let mut req = req;
        let resp = route(&mut req);
        if let Some(line) = line {
            say!(
                "{} {line} -> {} {:.0}ms",
                live::stamp(),
                resp.status,
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        resp
    });
    let t = live::stamp();
    say!(
        "{t} live on http://127.0.0.1:{port}/ (WebDAV: http://127.0.0.1:{port}/dav/), ref {refname}"
    );
    for name in &allowed {
        say!("{t} also answering to {name}");
    }
    if password {
        say!("{t} password required (IKAM_AUTH)");
    }
    if log_requests {
        say!("{t} logging each request");
    }
    if public {
        say!("{t} public: guests may read; writes, admin and Claude answers need the password");
    }
    if let Some(r) = fails_rate {
        say!("{t} {}", servespec::fails_line(r));
    }
    let show = |n: Option<u64>| n.map_or("no limit".to_string(), |n| format!("{n} bytes"));
    if limits.max_body.is_some() || limits.max_conns.is_some() || max_store.is_some() || public {
        say!(
            "{t} limits: uploads {}, store {}, connections {}",
            show(limits.max_body.map(|n| n as u64)),
            show(max_store.or(public.then_some(PUBLIC_MAX_STORE))),
            limits
                .max_conns
                .map_or("no limit".to_string(), |n| n.to_string())
        );
    }
    http::serve(port, handler, limits)
}

/// The answer that refuses `req` before `ikam live` serves it, if any. With
/// `--public` a guest (no password sent) may read, and Claude answers are
/// dropped from what it asks. With `fails` (E570, `--auth-fails`) a name
/// past its failed sign-ins gets 429 whatever it sends, and each request
/// that names someone and is refused counts one.
fn live_gate(
    auth: Option<&auth::Auth>,
    fails: Option<&auth::Fails>,
    public: bool,
    req: &mut http::Request,
) -> Option<http::Response> {
    let a = auth?;
    let name = fails.and_then(|_| auth::named(req));
    if let (Some(f), Some(n)) = (fails, &name)
        && let Some(r) = f.paused(n)
    {
        return Some(r);
    }
    let refusal = a.check(req)?;
    let guest = public && req.header("authorization").is_none() && !writes(req);
    if !guest {
        if let (Some(f), Some(n)) = (fails, &name) {
            f.failed(n);
        }
        return Some(refusal);
    }
    req.query = without_param(&req.query, "llm");
    None
}

/// `/robots.txt`, answered before the password check: crawlers and web
/// readers that honour it may read a `--public` copy, and are asked to keep
/// out of any other (which needs the password anyway). Many treat a missing
/// or refused robots.txt as "keep out".
fn robots(public: bool) -> http::Response {
    let rules = if public { "Allow: /" } else { "Disallow: /" };
    http::Response::text(200, format!("User-agent: *\n{rules}\n"))
}

/// Whether a request can change anything: every WebDAV method but the
/// reading ones, and anything but GET or HEAD elsewhere (the API's POSTs).
fn writes(req: &http::Request) -> bool {
    !matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS")
        && !(req.method == "PROPFIND" && (req.path == dav::PREFIX || req.path.starts_with("/dav/")))
}

/// `query` without `key` (and its value).
fn without_param(query: &str, key: &str) -> String {
    query
        .split('&')
        .filter(|kv| kv.split_once('=').map_or(*kv, |(k, _)| k) != key)
        .collect::<Vec<_>>()
        .join("&")
}

/// `--public` limits unless given: 25 MB per upload, 1 GB stored, 32
/// connections.
const PUBLIC_MAX_BODY: u64 = 25 << 20;
const PUBLIC_MAX_STORE: u64 = 1 << 30;
const PUBLIC_MAX_CONNS: usize = 32;

/// `25M`, `1G`, `512K` or plain bytes (powers of 1024).
fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, shift) = match s.char_indices().last()? {
        (i, 'K' | 'k') => (&s[..i], 10),
        (i, 'M' | 'm') => (&s[..i], 20),
        (i, 'G' | 'g') => (&s[..i], 30),
        _ => (s, 0),
    };
    let n: u64 = num.parse().ok()?;
    n.checked_mul(1u64 << shift)
}

/// What `--log-requests` shows of a request: method, path (no query, which
/// may hold a search), the Host it named, the client's first User-Agent word,
/// and whether it carried a password (never the password).
fn request_line(req: &http::Request) -> String {
    let client = req
        .header("user-agent")
        .and_then(|u| u.split_whitespace().next())
        .unwrap_or("-");
    format!(
        "{} {} host={} [{client}{}]",
        req.method,
        req.path,
        req.header("host").unwrap_or("-"),
        req.header("authorization").map_or(", no password", |_| "")
    )
}

/// Whether `dir` holds a pack store (E122): a `packs` folder with a pack
/// in it. A store on disk (`FsStore`) has none.
pub(crate) fn is_pack_store(dir: &str) -> bool {
    std::fs::read_dir(Path::new(dir).join("packs"))
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// `ikam [--store DIR] db squash [--cold [--group]]` (E414): on a stopped
/// pack store (`db serve --packs` or `--live`), points every database
/// (`db/` ref) at a commit of its current tree with no parent, deletes
/// what only earlier commits reached and cleans the packs. Every append
/// commits its database with the one before as parent, so a store keeps
/// every version of every view chunk an append rewrote: a quarter of a
/// collector's store after three days (E412). Each database reads the
/// same after (its keys are counted before and after); its history before
/// the head is given up. `--cold` then runs the incremental cold pass
/// (E268; `--group` groups small contents): smaller, slower to read. A
/// store a server holds is locked, and refused.
fn db_squash(store_dir: &str, args: &[String]) -> Result<(), String> {
    use ikam_kernel::backends::{PackOptions, PackStore};
    let mut args = args.to_vec();
    let cold = take_switch(&mut args, "--cold");
    let group = take_switch(&mut args, "--group");
    if !args.is_empty() || (group && !cold) {
        return Err("usage: ikam [--store DIR] db squash [--cold [--group]]".into());
    }
    if !is_pack_store(store_dir) {
        return Err(format!(
            "{store_dir} is not a pack store: db squash is for a store `db serve --packs` or `--live` made"
        ));
    }
    let opts = PackOptions {
        lazy_checkpoint: true,
        ref_log: false,
        filters: true,
        later_log: false,
    };
    let store = PackStore::open_with(store_dir, opts).map_err(|e| match e {
        ikam_kernel::Error::RefConflict(_) => {
            format!("{store_dir} is in use (a server holds its LOCK): stop it first")
        }
        e => e.to_string(),
    })?;
    let t = Instant::now();
    let bytes_before = dir_bytes(Path::new(store_dir));
    let mut repo = Repo::new(store);
    let objects_before = repo.store().ids().map_err(err)?.len();
    let mut counts = Vec::new();
    for (name, head) in repo.store().refs().map_err(err)? {
        if name.starts_with("db/") {
            let db = repo.db_at(&head).map_err(err)?;
            counts.push((name, repo.db_count(&db, "", None).map_err(err)?));
        }
    }
    let moved = repo.squash_refs("db/").map_err(err)?;
    let deleted = repo.gc().map_err(err)?;
    let mut store = repo.into_store();
    store.sync().map_err(err)?;
    store.compact().map_err(err)?;
    if cold {
        let mut repo = Repo::new(store);
        repo.repack_incremental_with(ikam_kernel::ColdPassOpts { group })
            .map_err(err)?;
        store = repo.into_store();
        store.sync().map_err(err)?;
        store.compact().map_err(err)?;
    }
    let mut repo = Repo::new(store);
    for (name, n) in &counts {
        let head = repo
            .store()
            .get_ref(name)
            .map_err(err)?
            .ok_or_else(|| format!("{name} is gone"))?;
        let db = repo.db_at(&head).map_err(err)?;
        let after = repo.db_count(&db, "", None).map_err(err)?;
        if after != *n {
            return Err(format!("{name}: {n} keys before, {after} after"));
        }
    }
    let objects_after = repo.store().ids().map_err(err)?.len();
    drop(repo);
    println!(
        "databases={} squashed={} deleted={deleted} objects={objects_before}->{objects_after} bytes={bytes_before}->{} cold={cold} seconds={:.1}",
        counts.len(),
        moved.len(),
        dir_bytes(Path::new(store_dir)),
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Take a switch (a flag with no value) out of `args`: whether it was there.
fn take_switch(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != flag);
    args.len() != before
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    let value = args.get(i + 1).cloned();
    args.drain(i..(i + 2).min(args.len()));
    value
}

/// Commit `dir`, repack, check every object and that each file reads back
/// exactly, and print what it took.
fn ingest(
    repo: &mut Repo<FsStore>,
    store_dir: &str,
    dir: &str,
    refname: &str,
    message: &str,
    sizes: &mut corpus::Sizes,
) -> Result<(), String> {
    let t = Instant::now();
    // E720: each file's length is kept as it is stored, and the stats below
    // take it from there.
    let tree = snapshot::snapshot_with(repo, Path::new(dir), Path::new(store_dir), &mut |id, n| {
        sizes.note(id, n)
    })
    .map_err(err)?;
    let message = if message.is_empty() { dir } else { message };
    let commit = repo.commit(refname, tree, message).map_err(err)?;
    let ingest_ms = t.elapsed().as_millis();
    let t = Instant::now();
    let r = repo.repack().map_err(err)?;
    let repack_ms = t.elapsed().as_millis();
    let t = Instant::now();
    let failures = repo.fsck_deep().map_err(err)?;
    let mut mismatched = 0;
    for f in corpus::files(repo, &tree).map_err(err)? {
        let on_disk = std::fs::read(Path::new(dir).join(&f.path)).map_err(err)?;
        if repo.read_content(&f.id).map_err(err)? != on_disk {
            mismatched += 1;
        }
    }
    let verify_ms = t.elapsed().as_millis();
    let s = corpus::stats(repo, Some(&commit), sizes).map_err(err)?;
    println!("{commit}");
    println!(
        "files={} input_bytes={} stored_bytes={} ratio={:.4} repack_applied={} ingest_ms={ingest_ms} repack_ms={repack_ms} verify_ms={verify_ms} fsck_failures={} mismatched={mismatched}",
        s.files,
        s.input,
        s.stored,
        s.stored as f64 / s.input.max(1) as f64,
        r.applied,
        failures.len()
    );
    if failures.is_empty() && mismatched == 0 {
        Ok(())
    } else {
        Err("verification failed".into())
    }
}

fn list(
    repo: &Repo<FsStore>,
    spec: &str,
    recursive: bool,
    sizes: &mut corpus::Sizes,
) -> Result<(), String> {
    let mut id = lookup(repo, spec)?;
    if let Ok(Object::Commit(c)) = repo.get(&id) {
        id = c.tree;
    }
    if recursive {
        for f in corpus::files(repo, &id).map_err(err)? {
            let len = sizes.len(repo, &f.id).map_err(err)?;
            println!("{len:>10} {}", f.path);
        }
        return Ok(());
    }
    let Object::Tree(entries) = repo.get(&id).map_err(err)? else {
        return Err(format!("{spec}: not a directory"));
    };
    for e in entries {
        match e.kind {
            ikam_kernel::Kind::File => {
                let len = sizes.len(repo, &e.id).map_err(err)?;
                println!("{len:>10} {}", e.name);
            }
            _ => println!("{:>10} {}/", "-", e.name),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_switch_is_taken_out_of_the_arguments() {
        let mut a: Vec<String> = ["--keep-on-hangup", "--live", "8740"]
            .map(String::from)
            .to_vec();
        assert!(take_switch(&mut a, "--keep-on-hangup"));
        assert!(!take_switch(&mut a, "--keep-on-hangup"));
        assert_eq!(a, ["--live", "8740"]);
    }

    #[test]
    fn db_squash_keeps_reads_and_other_commands_refuse_a_pack_store() {
        use ikam_kernel::Event;
        use ikam_kernel::backends::{PackOptions, PackStore};
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().to_str().unwrap().to_string();
        let opts = PackOptions {
            lazy_checkpoint: true,
            ref_log: false,
            filters: true,
            later_log: false,
        };
        let mut repo = Repo::new(PackStore::open_with(&s, opts).unwrap());
        let mut db = repo.db_empty().unwrap();
        for i in 0..20 {
            let events: Vec<Event> = (0..50)
                .map(|k| {
                    Event::upsert(
                        &format!("t/{k:03}"),
                        format!("{i}").as_bytes(),
                        &format!("{i}-{k}"),
                    )
                })
                .collect();
            db = repo.db_append(&db, &events).unwrap();
            repo.db_commit("db/t", &db, "append").unwrap();
        }
        let before = repo.db_scan(&db).unwrap();
        drop(repo);
        assert!(is_pack_store(&s));
        let refused = run(&s, &mut vec!["gc".to_string()], false).unwrap_err();
        assert!(refused.contains("is a pack store"), "{refused}");
        // `db serve` without `--packs` and a project's `Live` refuse it too.
        let serve = db_cmd(&s, &["serve".to_string()]).unwrap_err();
        assert!(serve.contains("is a pack store"), "{serve}");
        let live = live::Live::open(&s, "main").err().unwrap();
        assert!(live.contains("is a pack store"), "{live}");
        assert!(!dir.path().join("objects").exists());
        // A store a server holds is refused.
        let held = PackStore::open_with(&s, opts).unwrap();
        assert!(db_squash(&s, &[]).unwrap_err().contains("in use"));
        drop(held);
        let bytes = dir_bytes(dir.path());
        db_squash(&s, &[]).unwrap();
        assert!(dir_bytes(dir.path()) < bytes);
        let mut repo = Repo::new(PackStore::open_with(&s, opts).unwrap());
        let head = repo.store().get_ref("db/t").unwrap().unwrap();
        let db = repo.db_at(&head).unwrap();
        assert_eq!(repo.db_scan(&db).unwrap(), before);
        drop(repo);
        let usage = db_squash(&s, &["--group".to_string()]).unwrap_err();
        assert!(usage.starts_with("usage"), "{usage}");
        let empty = tempfile::tempdir().unwrap();
        let not = db_squash(empty.path().to_str().unwrap(), &[]).unwrap_err();
        assert!(not.contains("not a pack store"), "{not}");
        assert!(!is_pack_store(empty.path().to_str().unwrap()));
    }

    #[test]
    fn db_live_turns_on_the_live_options() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = DbServeOpts {
            concurrent_reads: true,
            edit_index: true,
            plain_writes: false,
            plain_events: true,
            object_templates: false,
            keep_counts: 0,
            defer_kv: LIVE_DEFER_KV,
            hnsw: false,
            keep_search: true,
            shared_store: false,
            skip_unchanged: false,
            seed_index_max: LIVE_SEED_INDEX_MAX,
            hnsw_threads: 1,
            vector_codes: 0,
            vector_rescore: VECTOR_RESCORE,
            fold_flush: 0,
            lean_ledger: false,
            bm25_pack: 0,
            fold_idle: 0,
            auth_fails: None,
            ref_log: true,
            later_log: true,
        };
        let mut a = v(&["--live", "8752"]);
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, all));
        assert_eq!(a, v(&["8752"]));
        let mut a = v(&[
            "--packs",
            "--plain-events",
            "--no-object-templates",
            "--concurrent-reads",
            "--edit-index",
            "--keep-search",
            "--ref-log",
        ]);
        assert_eq!(
            db_flags(&mut a, 0, Some(LIVE_DEFER_KV), Some(LIVE_SEED_INDEX_MAX)),
            (true, false, all)
        );
        let mut a = v(&["--live", "--edit-index", "--log-requests"]);
        let counted = DbServeOpts {
            keep_counts: 3,
            ..all
        };
        assert_eq!(db_flags(&mut a, 3, None, None), (true, true, counted));
        // E391: --lean-ledger is its own switch, not part of --live.
        let mut a = v(&["--live", "--lean-ledger"]);
        let lean = DbServeOpts {
            lean_ledger: true,
            ..all
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, lean));
        assert!(a.is_empty());
        assert!(a.is_empty());
        let mut a = v(&["8740"]);
        let off = DbServeOpts {
            concurrent_reads: false,
            edit_index: false,
            plain_writes: false,
            plain_events: false,
            object_templates: true,
            keep_counts: 0,
            defer_kv: 0,
            hnsw: false,
            keep_search: false,
            shared_store: false,
            skip_unchanged: false,
            seed_index_max: 0,
            hnsw_threads: 1,
            vector_codes: 0,
            vector_rescore: VECTOR_RESCORE,
            fold_flush: 0,
            lean_ledger: false,
            bm25_pack: 0,
            fold_idle: 0,
            auth_fails: None,
            ref_log: false,
            later_log: false,
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (false, false, off));
        // E357: `--plain-writes` is its own option, not part of `--live`.
        let mut a = v(&["--live", "--plain-writes"]);
        let plain = DbServeOpts {
            plain_writes: true,
            ..all
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, plain));
        assert!(a.is_empty());
        // E358: `--hnsw` is its own option too.
        let mut a = v(&["--live", "--hnsw"]);
        let graph = DbServeOpts { hnsw: true, ..all };
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, graph));
        assert!(a.is_empty());
        // E372: `--live` keeps search views and defers kv folds; each can
        // be turned off or set on its own.
        let mut a = v(&["--live", "--keep-search"]);
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, all));
        assert!(a.is_empty());
        let mut a = v(&["--live", "--no-keep-search"]);
        let unkept = DbServeOpts {
            keep_search: false,
            ..all
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, unkept));
        assert!(a.is_empty());
        // E676: `--live` logs refs in the packs; `--no-ref-log` keeps files,
        // and `--ref-log` turns the log on for `--packs`.
        let mut a = v(&["--live", "--no-ref-log"]);
        let files = DbServeOpts {
            ref_log: false,
            ..all
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (true, false, files));
        assert!(a.is_empty());
        let mut a = v(&["--packs", "--ref-log"]);
        let (packs, _, o) = db_flags(&mut a, 0, None, None);
        assert!(packs && o.ref_log && a.is_empty());
        let mut a = v(&["--packs"]);
        assert!(!db_flags(&mut a, 0, None, None).2.ref_log);
        // E678: `--packs` keeps later refs in the packs; `--no-later-log`
        // keeps them as files.
        let mut a = v(&["--packs"]);
        assert!(db_flags(&mut a, 0, None, None).2.later_log);
        let mut a = v(&["--packs", "--no-later-log"]);
        let (packs, _, o) = db_flags(&mut a, 0, None, None);
        assert!(packs && !o.later_log && a.is_empty());
        let mut a = v(&["--later-log"]);
        let (packs, _, o) = db_flags(&mut a, 0, None, None);
        assert!(!packs && o.later_log && a.is_empty());
        let mut a = v(&["--live"]);
        let folded = DbServeOpts { defer_kv: 0, ..all };
        assert_eq!(db_flags(&mut a, 0, Some(0), None), (true, false, folded));
        let mut a = v(&["--live"]);
        let more = DbServeOpts {
            defer_kv: 100_000,
            ..all
        };
        assert_eq!(
            db_flags(&mut a, 0, Some(100_000), None),
            (true, false, more)
        );
        // Without `--live` neither is on.
        let mut a = v(&["--keep-search"]);
        let keep = DbServeOpts {
            keep_search: true,
            ..off
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (false, false, keep));
        let mut a = v(&[]);
        let deferred = DbServeOpts {
            defer_kv: 500,
            ..off
        };
        assert_eq!(
            db_flags(&mut a, 0, Some(500), None),
            (false, false, deferred)
        );
        // E370: `--shared-store` too.
        let mut a = v(&["--shared-store"]);
        let shared = DbServeOpts {
            shared_store: true,
            skip_unchanged: false,
            ..off
        };
        assert_eq!(db_flags(&mut a, 0, None, None), (false, false, shared));
        // E385: `--live` bounds the seed index; `--seed-index-max 0` leaves
        // it unbounded there, another N sets it, and without `--live` it
        // stays off unless given.
        let mut a = v(&["--live"]);
        let unbounded = DbServeOpts {
            seed_index_max: 0,
            ..all
        };
        assert_eq!(db_flags(&mut a, 0, None, Some(0)), (true, false, unbounded));
        let mut a = v(&["--live"]);
        let tighter = DbServeOpts {
            seed_index_max: 50_000,
            ..all
        };
        assert_eq!(
            db_flags(&mut a, 0, None, Some(50_000)),
            (true, false, tighter)
        );
        let mut a = v(&["--edit-index"]);
        let bounded = DbServeOpts {
            edit_index: true,
            seed_index_max: 1_000,
            ..off
        };
        assert_eq!(
            db_flags(&mut a, 0, None, Some(1_000)),
            (false, false, bounded)
        );
    }
    use super::*;

    #[test]
    fn robots_rules() {
        assert_eq!(robots(true).body, b"User-agent: *\nAllow: /\n");
        assert_eq!(robots(false).body, b"User-agent: *\nDisallow: /\n");
        assert_eq!(robots(true).status, 200);
    }

    #[test]
    fn guest_requests() {
        let req = |method: &str, path: &str| http::Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        for (m, p) in [
            ("GET", "/dav/a.txt"),
            ("HEAD", "/dav/a.txt"),
            ("PROPFIND", "/dav/"),
            ("OPTIONS", "/dav/"),
            ("GET", "/api/search"),
            ("GET", "/ask"),
        ] {
            assert!(!writes(&req(m, p)), "{m} {p}");
        }
        for (m, p) in [
            ("PUT", "/dav/a.txt"),
            ("DELETE", "/dav/a.txt"),
            ("MKCOL", "/dav/d"),
            ("MOVE", "/dav/a.txt"),
            ("COPY", "/dav/a.txt"),
            ("LOCK", "/dav/a.txt"),
            ("UNLOCK", "/dav/a.txt"),
            ("PROPPATCH", "/dav/a.txt"),
            ("POST", "/api/repack"),
            ("POST", "/api/commit"),
            ("POST", "/api/fsck"),
            ("PROPFIND", "/api/status"),
        ] {
            assert!(writes(&req(m, p)), "{m} {p}");
        }
        assert_eq!(without_param("q=x&llm=1", "llm"), "q=x");
        assert_eq!(without_param("llm&q=x", "llm"), "q=x");
        assert_eq!(without_param("q=llm", "llm"), "q=llm");
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_bytes("25M"), Some(25 << 20));
        assert_eq!(parse_bytes("1G"), Some(1 << 30));
        assert_eq!(parse_bytes("512k"), Some(512 << 10));
        assert_eq!(parse_bytes("1000"), Some(1000));
        assert_eq!(parse_bytes("M"), None);
        assert_eq!(parse_bytes("-1M"), None);
        assert_eq!(parse_bytes("99999999999G"), None);
    }

    #[test]
    fn live_counts_failed_sign_ins_when_asked() {
        use crate::auth::tests::basic;
        let owner = auth::Auth::parse(&auth::Auth::line("owner", "right").unwrap()).unwrap();
        let req = |method: &str, who: Option<(&str, &str)>| http::Request {
            method: method.into(),
            path: "/api/search".into(),
            query: "q=x&llm=1".into(),
            headers: who
                .map(|(u, p)| vec![("Authorization".to_string(), basic(u, p))])
                .unwrap_or_default(),
            body: Vec::new(),
        };
        let gate = |fails: Option<&auth::Fails>, method: &str, who: Option<(&str, &str)>| {
            live_gate(Some(&owner), fails, true, &mut req(method, who)).map(|r| r.status)
        };
        // Without --auth-fails, a wrong password costs a 401 however often.
        for _ in 0..50 {
            assert_eq!(gate(None, "GET", Some(("owner", "wrong"))), Some(401));
        }
        assert_eq!(gate(None, "GET", Some(("owner", "right"))), None);

        let fails = auth::Fails::new(tokens::Rate::parse("3/m").unwrap());
        let f = Some(&fails);
        // A guest reads and is refused writes as before, and neither counts.
        for _ in 0..5 {
            assert_eq!(gate(f, "GET", None), None);
            assert_eq!(gate(f, "PUT", None), Some(401));
        }
        let mut guest = req("GET", None);
        assert!(live_gate(Some(&owner), f, true, &mut guest).is_none());
        assert_eq!(guest.query, "q=x");
        // Three wrong passwords, then the right one waits too.
        for _ in 0..3 {
            assert_eq!(gate(f, "GET", Some(("owner", "wrong"))), Some(401));
        }
        let paused = live_gate(
            Some(&owner),
            f,
            true,
            &mut req("PUT", Some(("owner", "right"))),
        )
        .unwrap();
        assert_eq!(paused.status, 429);
        assert!(paused.headers.iter().any(|(k, _)| k == "Retry-After"));
        assert_eq!(gate(f, "GET", Some(("owner", "right"))), Some(429));
        // A name that does not exist is paused the same way; guests and
        // other names are not.
        for _ in 0..3 {
            assert_eq!(gate(f, "GET", Some(("nobody", "x"))), Some(401));
        }
        assert_eq!(gate(f, "GET", Some(("nobody", "x"))), Some(429));
        assert_eq!(gate(f, "GET", None), None);
        assert_eq!(gate(f, "GET", Some(("other", "x"))), Some(401));
        // No password configured: nothing to check, nothing counted.
        assert!(live_gate(None, f, false, &mut req("PUT", Some(("owner", "wrong")))).is_none());

        // Past the wait, the right password works again.
        let fast = auth::Fails::new(tokens::Rate::parse("2/s").unwrap());
        for _ in 0..2 {
            assert_eq!(
                gate(Some(&fast), "GET", Some(("owner", "wrong"))),
                Some(401)
            );
        }
        assert_eq!(
            gate(Some(&fast), "GET", Some(("owner", "right"))),
            Some(429)
        );
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(gate(Some(&fast), "GET", Some(("owner", "right"))), None);
    }

    #[test]
    fn request_lines_never_show_the_password() {
        let req = |auth: Option<&str>| http::Request {
            method: "PROPFIND".into(),
            path: "/dav/a%20b".into(),
            query: "q=secret+search".into(),
            headers: [
                Some(("Host".to_string(), "mac.ts.net".to_string())),
                Some((
                    "User-Agent".to_string(),
                    "WebDAVFS/3.0.0 (03008000) Darwin/25.0.0".to_string(),
                )),
                auth.map(|a| ("Authorization".to_string(), a.to_string())),
            ]
            .into_iter()
            .flatten()
            .collect(),
            body: Vec::new(),
        };
        assert_eq!(
            request_line(&req(Some("Basic ZXJpYzpodW50ZXIy"))),
            "PROPFIND /dav/a%20b host=mac.ts.net [WebDAVFS/3.0.0]"
        );
        assert_eq!(
            request_line(&req(None)),
            "PROPFIND /dav/a%20b host=mac.ts.net [WebDAVFS/3.0.0, no password]"
        );
    }

    /// E720: `commit` and `ingest` keep each file's length as they store it
    /// with `read.sizes: kept`, the shipped default, a line per content,
    /// and none with `read`.
    #[test]
    fn commit_and_ingest_keep_each_files_length() {
        let store = tempfile::tempdir().unwrap();
        let s = store.path().to_str().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let t = tree.path().to_str().unwrap();
        std::fs::create_dir(tree.path().join("d")).unwrap();
        std::fs::write(tree.path().join("a.txt"), "twelve bytes").unwrap();
        std::fs::write(tree.path().join("d/b.txt"), "").unwrap();
        std::fs::write(tree.path().join("d/c.txt"), "twelve bytes").unwrap();
        let args = |a: &[&str]| a.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let kept = || std::fs::read_to_string(store.path().join("cache/sizes"));
        let lines = || -> Vec<(Id, u64)> {
            let kept = kept().unwrap();
            let mut l: Vec<_> = kept
                .lines()
                .map(|l| {
                    let (id, n) = l.split_once(' ').unwrap();
                    (id.parse().unwrap(), n.parse().unwrap())
                })
                .collect();
            l.sort();
            l
        };
        run(s, &mut args(&["--sizes", "read", "commit", t]), false).unwrap();
        assert!(kept().is_err());
        run(s, &mut args(&["commit", t]), false).unwrap();
        let repo = Repo::new(FsStore::open(s).unwrap());
        let first = lines();
        assert_eq!(first.len(), 2);
        for (id, n) in &first {
            assert_eq!(repo.read_content(id).unwrap().len() as u64, *n);
        }
        std::fs::write(tree.path().join("d/e.txt"), "a new file\n").unwrap();
        run(s, &mut args(&["ingest", t]), false).unwrap();
        let second = lines();
        assert_eq!(second.len(), 3);
        assert!(first.iter().all(|l| second.contains(l)));
        let mut other = Repo::new(ikam_kernel::MemStore::default());
        let new = other.put_content(b"a new file\n").unwrap().id;
        assert!(second.contains(&(new, 11)));
    }

    #[test]
    fn trees_keep_whole_ids_unless_asked() {
        let store = tempfile::tempdir().unwrap();
        let s = store.path().to_str().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let t = tree.path().to_str().unwrap();
        std::fs::create_dir(tree.path().join("d")).unwrap();
        std::fs::write(tree.path().join("a.txt"), "one file").unwrap();
        std::fs::write(tree.path().join("d/b.txt"), "another file").unwrap();
        let args = |a: &[&str]| a.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // Trees whose ids are short: tag `t`, ABBREVIATED (0x80) in the mode.
        let short = || {
            let fs = FsStore::open(s).unwrap();
            let ids = fs.ids().unwrap();
            ids.iter()
                .filter(|id| matches!(fs.read(id).unwrap()[..], [b't', m, ..] if m & 0x80 != 0))
                .count()
        };
        // Every tree, read back, and nothing fsck finds wrong.
        let ls = || {
            let repo = Repo::new(FsStore::open(s).unwrap());
            assert!(repo.fsck().unwrap().is_empty());
            let ids = repo.store().ids().unwrap();
            ids.iter()
                .filter(|id| matches!(repo.store().read(id).unwrap()[0], b't' | b'T'))
                .map(|id| (*id, repo.get(id).unwrap()))
                .collect::<Vec<_>>()
        };
        // Whole by default (E723).
        run(s, &mut args(&["ingest", t]), false).unwrap();
        assert_eq!(short(), 0);
        let want = ls();
        run(s, &mut args(&["--trees", "short", "repack"]), false).unwrap();
        assert!(short() > 0);
        assert_eq!(ls(), want);
        // The store's config sets it too; the flag wins.
        let file = store.path().join("read.yaml");
        std::fs::write(
            &file,
            "apiVersion: ikam/v1\nkind: Build\nspec:\n  read.trees: short\n",
        )
        .unwrap();
        configcmd::config_cmd(
            s,
            &args(&["put", "read", "default", file.to_str().unwrap()]),
        )
        .unwrap();
        run(s, &mut args(&["--trees", "whole", "repack"]), false).unwrap();
        assert_eq!(short(), 0);
        run(s, &mut args(&["repack"]), false).unwrap();
        assert!(short() > 0);
        let got = ls();
        assert!(want.iter().all(|t| got.contains(t)));
        assert!(run(s, &mut args(&["--trees", "long", "ls"]), false).is_err());
    }
}
