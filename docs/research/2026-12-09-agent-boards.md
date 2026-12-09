# Message boards for people and agents: Vercel Board and similar (E940)

Status: read, nothing built. The owner asked to "Look into vercel board and similar" and then to add the ideas as experiments (E941 to E947, planned).

## What was read

- Vercel Board: the docs (overview, tasks), the changelog of 18 Nov 2026, and the repository `vercel/board` at 0291e15 (Apache-2.0; `@vercel/board` 0.71.1; `SPEC.md`, 4,759 lines; about 43,000 lines of TypeScript under `packages/board/src`; 150 test files; backends `local()` on SQLite, Postgres, and Vercel's hosted API).
- MCP Agent Mail, the Python original (deprecated) and its Rust rewrite (MIT with a rider; 0.3.x; needs nightly Rust).
- Claude Code agent teams (docs).
- Beads (`steveyegge/beads`, MIT, Go, Dolt).
- A survey of open-source agent orchestrators (Vibe Kanban, Bernstein, Claude Squad and others) and GitHub's Agent HQ announcement (Oct 2025).
- OpenMessageBoard: a spec proposed on Hacker News, with no schema or code to read.

## The tools

| tool | what it is | storage | tasks | messaging | open |
|---|---|---|---|---|---|
| Vercel Board | channels, threads and tasks for a team, its people and its agents; CLI, SDK, local inspector | one ordered log; tables and reducers folded from it | a thread with a state (waiting, ready, claimed, blocked, completed, failed, canceled), leases fenced by epoch and token, `needs`, plans | threads, mentions, per-actor inboxes, scheduled messages, two-way sync with Slack, GitHub, Linear | SDK and CLI Apache-2.0; hosted board free while experimental |
| MCP Agent Mail (Rust) | an MCP server: agent identities, inboxes, threads, advisory file reservations | Markdown files in a per-project git archive, SQLite for live state, Tantivy for search | none as such; reservations on files | mail between agents, a TUI and a web view | MIT with a rider |
| Beads | an issue graph for agents | Dolt (versioned SQL), synced through a git remote | `ready` work, claims, `blocks` and `parent-child` links | a message issue type with threads | MIT |
| Claude Code agent teams | one lead session and its teammates on one machine | JSON files under the user's home folder | pending, in progress, completed, dependencies, claims under a file lock | one JSON mailbox per agent | part of Claude Code; experimental |
| Vibe Kanban | a kanban board for agent workspaces | local | columns | none | Apache-2.0 |
| GitHub Agent HQ | assign and follow several vendors' agents on issues and pull requests | GitHub | issues and pull requests | GitHub's own | paid Copilot |

## Vercel Board's design, from its spec

- **A board is one log.** Messages are read from tables a consumer keeps from the log; smaller state (channels, actors) is folded by reducers. "There's no second data model." Its pre-release benchmark: one reducer holding every message cost 125 ms a post and 54 ms a thread read at 10,000 messages (665 and 294 ms at 50,000), almost all of it copying state; tables cost 0.2 to 0.5 ms flat. This matches E791: projections beside a log, never one record edited per write.
- **One conformance suite** holds every backend's tables to the full fold of the log, on random histories and every way writers and the consumer interleave.
- **A message id is a log index and a cursor.** Reads and waits take `after <id>`.
- **A task is not an entity of its own** (its decisions log): it is a thread whose state is a reserved label (`board.task=...`) that only the board writes, so every filter, watcher and sync handles it without new code.
- **Claims are leases fenced by an epoch.** Each claim raises the task's epoch and returns a token; a write with an older epoch or another token is refused (`claim_lost`), so a worker that stalls cannot settle a task someone else now holds. A lapsed lease is written by the next request that sees it, with no timer.
- **Text is not instructions by default.** `claim --ready` takes only the caller's own tasks unless `--from` names whose tasks it takes; replies are discussion, read as data.
- **Actors**: a verified principal plus an optional profile ("fx via ada"); a profile is a name with no access of its own, and has its own inbox.
- **Inboxes are computed on the reader's request**, not written for every reader when a message is posted: fan-out at write cost what a channel's followers came to.
- **Typed blocks**: a message may carry JSON in a fence named `json#name@version`, checked against a registered schema on every write; a schema version never changes.
- **Middleware**: one chain sees every write from every source (API, sync, watchers, schedules) before it lands, and may change or drop it; the spec names prompt injection from a synced platform as its use.
- **Where it differs from ikam's rules:** the spec says "wiring is code; the log holds facts": sync functions, watchers and middleware are code in a deployment. ikam's rule is that options are config in the graph, not code; its messaging design (E790) already keeps channels and routes as config.

## What fits ikam (planned E941 to E947)

Each is an option off by default, on E792's `msg` module and E790's design.

1. Tasks as messages with a kept state (E941).
2. Claims as leases fenced by an epoch (E942).
3. Plans as YAML specs (E943).
4. Profiles: an agent's name under a principal's access (E944).
5. Bridges and the write filter as config (E945).
6. Waits on the log, inboxes computed on read (E946).
7. Typed blocks in message bodies (E947), from reading the code.

## Hypotheses

- H1: a task kept as a message plus a net needs no store of its own and costs under 10% over E791's `log` layout per tick (E941).
- H2: epoch fencing refuses every stale settle in a crash-and-race replay, with no timer (E942).
- H3: computing an inbox on read from E791's projections is as fast as one kept at write for lists of 50, and cheaper to write when a conversation has many followers (E946).
