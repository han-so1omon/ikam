# mcpfs and tools like it: MCP as files, files over MCP, filesystems for agents

Question (the owner, Dec 6: "Look into mcpfs and similar"): what do mcpfs and the tools near it do, how do they work, and what should `ikam mcp`, the I/O bindings (`docs/plans/2026-11-28-io-bindings.md`) and the fragment graph take from them? The design that uses this note is `docs/plans/2026-12-06-mcpfs.md`; results are E860 on in `docs/experiments/log.md`.

These are repositories, product pages and a few papers. Each line says what was read. Nothing here is verified for ikam until an experiment runs it. Read Dec 6, 2026.

## mcpfs (OpenAI)

Read: github.com/openai/mcpfs at commit 48b359f (Dec 1, 2026): the README in full; `vfs/src/mcp.rs` (discovery, reads, tool calls), `vfs/src/tree.rs` (names and the node limit), `vfs/src/catalog_budget.rs` (the byte budget). Not built or run (E863 waits on the owner's yes to build it).

- **What it is:** a Rust workspace (Apache-2.0) that mounts one or more MCP servers as a **read-only** filesystem, with Linux FUSE 3 (`mcpfs-fusefs`) or as a virtio-fs share served to a QEMU guest over vhost-user (`mcpfs-virtiofs`). Linux only. The README calls it "a developer demo, not production ready".
- **Layout** for a server with resource `foo://a/b/c`, skill `demo` and tool `do_stuff`: `search`, `resources/foo/a/b/c`, `skills/demo/SKILL.md` (plus its other files), `tools/do_stuff`. Several servers mount as `--server NAME URI`, each under its own directory, with merged `tools/`, `resources/` and `skills/`; a name both servers have gets a `server:` prefix.
- **Resources** are files. A path keeps the URI's scheme, authority and segments; a resource that is also a parent keeps its bytes at `~value`; overlong names become SHA-256 names; the original URI and metadata are xattrs (`user.mcp.uri`, `user.mcp.mime_type`, ...). Text is UTF-8, a blob is its decoded bytes, a multipart reply is a JSON array. An open fd keeps one snapshot across seeks. Before a file is opened its size is the listing's `size`, or 0.
- **Skills** follow the MCP Skills extension: paginated `skills/list` manifests, SHA-256 digest and size checked on open, dynamic skills listed through `resources/directory/read`.
- **Tools** are Bash scripts: reading one shows its name, description and schemas; running it takes `--name value` options or a JSON object (argument or stdin) and prints `structuredContent` if there is one, else a single text block verbatim, else the content array; an error exits non-zero with JSON on stderr. The script hands the arguments to the daemon through ioctls on the script's own inode (APPEND, RUN, NEXT; 4 KiB frames, 8 MiB of arguments).
- **Discovery is eager:** at mount time it follows every page of `resources/list`, `skills/list` and `tools/list` and stops the mount past **262,144 projected nodes** or a **64 MiB catalog budget** shared by all servers. A path reserves (components + 1) nodes, twice on a named mount. Remount to see new names. `resources/templates/list` is not read: a template instance is mounted only when named with `--resource URI`.
- **Cache:** per server 256 entries and 16 MiB, 30 s TTL unless a read's `ttlMs` is shorter (0 included). Any tool call clears that server's cached contents. With subscriptions it watches up to eight recently read URIs.
- **Timeouts and limits:** a resource read or tool call is cancelled after **5 s** ("a timed-out tool may already have changed remote state"); 16 MiB per Streamable HTTP response; virtio-fs admits 8 tool calls and 1,024 open files per connection.
- **Protocol:** it asks for 2026-07-28 first and falls back to 2025-11-25 (`vfs/src/mcp.rs`, rmcp 3.6.0). Prompts, sampling, elicitation and interactive OAuth have no file mapping.

## Other projects named mcpfs or mcp-fs

Read through their web pages (not cloned, not run):

- **airshelf/mcpfs** (Go, MIT; Show HN Mar 2026, "Plan 9 for the agent era"): FUSE over any stdio or HTTP MCP server, sorted by tool name and arguments: `list_*`/`get_all_*` with no required arguments become `*.json` files, `get_*` with an id become lookup directories, writes and searches are not mounted but run as `mcpfs tool SERVER TOOL --flag v`. An `auto` command mounts the servers a coding agent already has.
- **jeswin/mcpfs** (npm `mcpfs`, MIT): the official filesystem server ported to Streamable HTTP, with OAuth 2.1 (PKCE, audience checks, refresh rotation) and tool annotations. A file server over MCP, not a mount.
- **PyPI `mcp-fs`** (vaayne, MIT): an MCP server over Apache OpenDAL with named backends (local, S3, WebDAV, memory, FTP, HTTP) behind one tool set, copy across backends.
- **AnyEvent-MCP `bin/mcp-fs`** (Perl): file, grep, VCS read and write tools and `exec` in a bubblewrap sandbox, every operation checked against permission rules approved by dialog, rules kept per instance; read and write VCS tools are separate.
- A third GitHub repository named mcpfs reuses airshelf's description, but its README offers only a Windows executable download. Not read further; not a source for anything here.

## Files served over MCP

- **`@modelcontextprotocol/server-filesystem` 2.3.0** (README): 15 tools with annotations (read tools `readOnlyHint` and idempotent; `write_file` destructive; all `openWorldHint: false`); an allow-list of directories, Roots may narrow but never widen it (`--confine-roots`); `--read-only` does not register write tools at all; one resource template `file://{+path}`, an empty `resources/list`, reads with `ttlMs: 0`; dual protocol era.
- **mark3labs/mcp-filesystem-server** (Go): 14 tools, caps in the schemas (tree depth 3, 1,000 search results).
- **fs-mcp** (PyPI): `propose_and_review` and `commit_review` show a diff for a person to accept; a whole-file overwrite needs an explicit sentinel; jq/yq queries over structured files.
- **chuk-mcp-vfs / chuk-virtual-fs** (Apache-2.0): workspaces with session, user and shared scopes; checkpoints (create, restore, list); providers memory, SQLite, local, S3, git; named security profiles (readonly, untrusted, ...) and quotas; FUSE or WebDAV mounts.

## Filesystems and file views for agents

- **Turso AgentFS** (MIT; docs, README and `SPEC.md` v0.4): a whole agent filesystem in one SQLite file (inodes, dentries, 4 KiB data chunks, a key-value table) plus an insert-only **`tool_calls` log** (name, parameters, result or error, duration) read by `agentfs timeline`. Overlay mode keeps a base directory read-only and copies a file up on first write; `agentfs diff` shows changes, with no merge back. Served as an MCP server (`serve mcp --tools ...` as an allow-list), as NFS on localhost (its macOS path) and as FUSE on Linux. Hashing, dedup and snapshots are extension points, not in the spec.
- **SurrealDB agent memory, filesystem view** (docs page, marked planned and experimental): a read-only tree served through `resources/list` and `resources/read` under one URI scheme: `documents/`, `entities/NAME/` with one file per attribute and a `relations/` directory for graph edges, `sessions/ID/turns/`; scoped by the API key; writes go through the memory API. It names its own gaps: no pagination, slow listing of large stores. A companion post (Aug 2026) keeps paths as parent links so a rename is O(1), with BM25 and HNSW on content and no versions.
- **AGFS** (c4pt0r, Apache-2.0, "a Plan 9 tribute"): services as files: `queuefs` (`enqueue`, `dequeue`, `peek` files), `kvfs`, `sqlfs2` (write a query to a file, read the result from another), `heartbeatfs`. **drive9**, built on it, separates paths from contents so `cp` is a link and `mv` changes metadata only.
- **Airstore** (beam-cloud, AGPL-3.0, Go, FUSE): "source views": a saved query (structured or natural language) appears as a folder of its results; MCP tools appear as executables under `tools/`.
- **Vercel just-bash and bash-tool**: bash in-process over an in-memory, overlay or mounted filesystem. Vercel and Braintrust's test on GitHub issues (Jan 2026): an SQL agent 100% correct with 155k tokens; bash alone 52.7% with 1.06M; file tools alone 63% with 1.28M; bash plus SQL 100% at about twice SQL's tokens. Files alone lose on structured questions.
- **LangChain deepagents backends**: one file interface over state, a store, a folder or a shell, routed by path prefix; `write` refuses to overwrite and an edit needs a unique old string; one backend commits with a parent-commit check so a stale write fails.
- **mcp2cli** (MIT): a CLI generated at run time from a server's tool list, cached for an hour; the author reports 96 to 99% fewer schema tokens than loading every tool (author's numbers). Anthropic's "Code execution with MCP" (Nov 2025) makes the same move with tools as typed files an agent lists and imports, about 150k to 2k tokens on its example.

## Papers

- Zhong et al., "Don't Let AI Agents YOLO Your Files" (arXiv 2604.13536, full text): 290 public reports of agents damaging files; YoloFS holds every change until the person commits, snapshots intermediate states and widens permissions step by step. On 11 tasks with hidden side effects agents corrected themselves in 8; on 112 routine tasks the success rate matched the baseline with less interaction. The closest design to `ikam mcp`'s working tree, explicit `commit` and drafts.
- Shi et al., LSFS, "From Commands to Prompts: LLM-based Semantic File System for AIOS" (arXiv 2410.11843, full text): file calls backed by a vector index (semantic retrieve, group, join), rollback by time or version count, links. Retrieval accuracy at 120 files 35.2% to 92.9% (Gemini 1.5 Flash) and 63.8% to 92.9% (GPT-4o-mini) against the plain file system.
- Wu et al., Git Context Controller (arXiv 2508.00031): COMMIT, BRANCH, MERGE and CONTEXT over files of agent memory; SWE-Bench Verified 0.740 to 0.802 with Claude 4 Sonnet.
- Zhou et al., "Filesystem-Based Memory for LLM Agents" (arXiv 2607.26637, read on the paper's summary page): organising a file memory about halves retrieval cost but does not reliably improve answers; organisation erodes as the store grows; changing the tool harness reshapes the store about as much as changing the model.
- Xu et al., "Everything is Context: Agentic File System Abstraction" (arXiv 2512.05470, abstract only): mounts, metadata and access control as the way to build context under a token limit; demos, no numbers.
- Mei et al., AIOS (arXiv 2403.16971): a storage manager with rollback (20 versions by default) and confirmation for irreversible actions.

## How the ideas map onto ikam

| Idea (source) | ikam today | What to take, as a spec option |
|---|---|---|
| Resources as files at stable URIs (mcpfs, server-filesystem, SurrealDB) | files are reachable only through the `read` tool, at most 64 K characters a call, paged by line or character; `resources/*` serves skills only | `mcp.resources.tree`: list one commit's files as `ikam://COMMIT/PATH`, read any `ikam://REV/PATH`. A commit never changes, so its reads carry a long `ttlMs`; `work` and ref names carry 0. Any MCP client, mcpfs included, then reads ikam files with plain Unix tools, at a version (E862) |
| Eager catalog with hard limits (mcpfs) | nothing listed | a listing must fit about 26,000 to 33,000 files a mount (E861), so list one project's head, or a prefix the spec names, and leave other versions to the template |
| Tools as executables, catalog search (mcpfs, airshelf, mcp2cli, code execution) | the `ikam` CLI already exists; the MCP tools have no annotations and no output schema | tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`) so hosts and mounts can sort reads from writes; `structuredContent` for list, status, history and diff so a mounted tool prints JSON (E864, E867) |
| Read-only by not registering (server-filesystem, AgentFS `--tools`) | every tool is always listed | `mcp.tools.allow`: the tools a session lists, and so the bytes every session pays at start (E864) |
| A log of every tool call (AgentFS `tool_calls`, YoloFS, AIOS) | commits record changes with messages; reads and refused calls leave nothing | `mcp.log.calls`: each call as a small record committed under its own ref, linked to the commit it made, read back with `history` (E865) |
| Staged writes, conflict on a stale base (YoloFS, deepagents, fs-mcp) | already: edits wait in the working tree for `commit`, `expect` on writes (E588), drafts (E266) | nothing new; the cross-process `commit_if` of the I/O bindings' follow-up 3 is the remaining gap |
| Graph and query as directories (SurrealDB entities/relations, Airstore source views, AGFS query files) | View specs (Nov 30) and graph tools in the editor; no file view of a graph | `mcp.resources.graphs`: a graph's nodes as `ikam://COMMIT/graph/G/nodes/...` with edges under each node, and a View spec's result as a directory: projections over fragments shown as folders (E866) |
| virtio-fs into a VM (mcpfs) | WebDAV is the mount, writable, macOS-native | no ikam code: once E862 exists, mcpfs serves a commit read-only into a Linux VM or sandbox. The Mac keeps WebDAV (mcpfs has no macOS support, and the filesystem itself is not replaced) (E868) |

## Hypotheses

- H1: an ikam project at one commit fits mcpfs's eager catalog with room to spare; whole stores with many versions do not. Source: mcpfs's limits read from its source. Status: **supported by E861** (estimate); checked against a real mount in E863.
- H2: `ikam mcp` works under mcpfs today as tools only (`tools/read`, `tools/search`, ...), and its skills appear under `skills/`, because it already speaks both protocol eras and `resources/directory/read`. Source: mcpfs's discovery code and `mcp.rs`. Status: open (E863).
- H3: commit-pinned resources let a mount cache every read for its life and still never show stale bytes, while `work` reads stay fresh. Source: mcpfs's TTL and `ttlMs` rule; content ids. Status: open (E862, E863).
- H4: some of ikam's calls pass mcpfs's 5 s limit on business-case stores (a first `rank`, `commit` of many files, render). Source: mcpfs's timeout; earlier MCP timings. Status: open (E863).
- H5: a tool allow-list and annotations cut the bytes a session pays for `tools/list` in proportion to the tools dropped. Source: server-filesystem, mcp2cli. Status: open (E864).
- H6: a call log in the store costs little next to the commits it explains, because records dedup and compress like any content. Source: AgentFS. Status: open (E865).

## Unknowns

- Whether mcpfs builds and mounts in this cloud environment (FUSE 3 and `/dev/fuse` are present; `fusermount3` is not installed). Not tried: building and running a downloaded program waits on the owner's yes.
- mcpfs's actual memory per entry; E861 guesses two Rust struct sizes it cannot see without building.
- Claims from airshelf, AgentFS, Airstore, mcp2cli and the Vercel test are their authors'; none was run here.
