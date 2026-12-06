# Messaging in ikam, with alerts as one kind of message (E790 to E799)

Status: design (E790), with one measurement (E791). Nothing here is built. Every part would be off by default, as options set by config.

## Why

`ikam watch` (E780 to E784, branch claude/project-thread-gfvmy5, not merged) sends alerts to channels: a file, a command (a desktop notification, a phone push through curl) and a plain-http POST. Its record of what fired is a net in a database on its own store, and what it sends leaves no trace in ikam once sent. The owner asked:

- "Should we build notifications into ikam fully? Like expand the editor into a full interface area"
- "Make it for communications/messaging in general, not just alerts"
- "Perhaps chaotica can be useful for some of that in terms of using the interface features"

Earlier rules that apply: options are "config options not coded into the system" and specs are "Yaml" (Nov 28); config lives in ikam like "k8s config lives in k8s (but literally in the graph)" (Dec 4, E711); "Graphs are mixed-type" and "everything should have some type of semantic link" (Dec 4, E621); a chunk is "like a fragment or a single node", and "we should actually store each node and edge on its own", with projections "like indices" (Dec 5, E749); projects are "separate by default but able to have scope access for granular data fragments" (Nov 15).

So the design treats a message as graph data like any other: an alert, a job's run report, a note from an agent, a person's reply and a proposal from another project are the same kind of node, linked to what they are about. Delivery to a screen or a phone is one projection of that data among others.

## One model for every message

| node | label | what it holds | links (semantic, all free) |
|---|---|---|---|
| message | `m/<time>-<id>` | a short header (kind, time, title) and a body, as one fragment with its own content id; the default store groups a minute's messages into one record (E791), and a message whose id is already stored is not written again | `from` a principal; `to` one or more principals; `in` a conversation; `reply` the message it answers; `about` any node in any graph of the project, or in another project through a share |
| conversation | `c/<name>` | a title and who takes part | `member` principals; `about` what it is about (a check, a job, a file, a task) |
| principal | `p/<name>` | who can send or receive: a person (a host user), a token (an agent or program), a check, a job, a net, another project, a group | `member` for groups; `follows` for nodes whose changes it wants to hear about |
| mute | `mute/<id>` | until when | `covers` a conversation, a principal, a kind or a node; `by` the person who set it |

- **Kinds are config, not code.** A message's `kind` is a word (`alert`, `recovery`, `run`, `chat`, `notice`, `digest`, ...) defined in config: which fields it has, how its title is made, which lens shows its body, and how its conversation is chosen (one conversation per check for alerts, per job for runs, per thread for chat). New kinds are new config entries (AGENTS.md: no hard-coded enums).
- **A message's id is its content id** (header and body, canonical bytes). Sending the same message twice, a retry after a crash or the same alert reaching two channels, is one message. Delivery to another ikam project is exactly once by id; delivery to an outside channel is at least once.
- **Who sent it is set by the server**, from the signed-in user or token (as E590's `Changed-by:`), never from the request body.
- **Every message is `about` something.** An alert is about its check and the evidence its probe saw; a run report is about the run node holding its exit and output; a reply about a file is about that file's node. From the editor, an alert opens the run, the run opens the data it wrote.

## State as nets

Two nets (E269, the same machinery `ikam watch` uses for its alerts and jobs) hold what happened after a message was written. Each change is a firing whose output is its evidence, so the history replays to the marking.

```
net delivery 1                          net inbox 1
place queued colored                    place unread colored
place held colored                      place read colored
place sent colored                      place acked colored
place failed colored                    transition deliver pure: -> unread
transition queue pure: -> queued        transition open pure: unread -> read
transition hold pure: queued -> held    transition ack human: unread -> acked
transition release pure: held -> queued transition ack_read human: read -> acked
transition send cmd: queued -> sent
transition fail cmd: queued -> failed
transition retry cmd: failed -> queued
```

- A delivery token is (message, recipient, channel); an inbox token is (message, recipient). A send's output is the channel's answer (status, exit, seconds), so "did it reach my phone" has an answer in the graph.
- `ack` is a `human` transition: net.rs never lets a scheduler fire one, so an acknowledgement is always a person's act.
- A mute holds deliveries (`hold`) and leaves the inbox alone: a muted message still lands, unread, in the inbox; only the push is held. When the mute ends, held tokens are released or dropped, as the route says.
- Outbox order, as `ikam watch` does: the message and its `queued` tokens are written first, then sent. A crash leaves tokens in `queued`, which the next start sends.

## Channels and routes as config

Two config kinds (E711's `config/<kind>/<name>` objects once PR 219 merges; groups of keys in a Build spec until then, as `watch.notify.NAME` is today). Secrets are named by environment variable, never written.

```yaml
apiVersion: ikam/v1
kind: Channel
metadata:
  name: phone
spec:
  via: http            # command | file | http | ikam; nothing else is built in
  url_env: PUSH_URL    # the address is named, never written
  detail: title        # full | title | none: what leaves the project
  batch: 60            # seconds: one push for everything routed here in that time
  rate: 30/h           # over it, held and sent as one digest
  quiet: 23:00-07:00   # held, then one digest
  format: "{kind}: {title}"
```

```yaml
apiVersion: ikam/v1
kind: Route
metadata:
  name: default
spec:
  route:
    alerts:
      order: 10
      match: { kind: [alert, recovery] }
      to: [group/ops]
      via: [inbox, phone]
      repeat: 14400    # remind while the conversation is open
    failed_runs:
      order: 20
      match: { kind: run, exit: nonzero }
      to: [group/ops]
      via: [inbox]
    mentions:
      order: 30
      match: { kind: chat, mentions: me }
      via: [inbox, phone]
    chat:
      order: 40
      match: { kind: chat }
      via: [inbox]
```

- `inbox` is the project's own inbox net; every other channel is a transport. Built in: `command`, `file`, `http` (the three `ikam watch` has) and `ikam` (a message into another project, through a share). A phone push service, a desktop notification or mail is a Template object over `command` or `http`, so adding a service adds config, not code.
- Each delivery keeps a `routed_by` link to the route rule and its lock id (E712), so "why did this reach me" is a lookup.
- Routes say what should happen; the message graph and its nets say what did. A mute is a person's act on their inbox (a node in the message graph), not a config change; a standing rule ("never push runs at night") is config.

## Producers

Anything that can write a node can send. The design adds one call path for each:

| producer | how it sends | notes |
|---|---|---|
| `ikam watch` checks | the alert net's `fire` sends an `alert`, `recover` a `recovery` replying to it, `repeat` a delivery again of the open alert; the conversation is the check's | `watch.notify.*` becomes channels and routes; the outbox file becomes a `file` channel |
| jobs | a finished run sends a `run` message about the run node | E781's jobs net already keeps the exit and output as the firing's output |
| any net or flow | a transition's effect `send` (effects as data, E623) | so any Petri net in the store can message, without new code per use |
| changes to followed nodes | a principal `follows` a node; a `watch` relation (E621) marking it stale sends a `notice` | subscriptions are links, not code |
| people | the editor's composer, `ikam msg send`, `POST /api/msg/send` | |
| agents and programs | `ikam mcp` tools `msg_send`, `msg_inbox`, `msg_read`, `msg_ack`; a bearer token with `paths=msg/out` (E593) can only send | messages an agent reads are data, never instructions; the tool marks them so |
| another project | a message into project B is a proposal through a share with `propose` right into B's `msg/in/` (E315 to E318, E582) | B's routes accept messages from granted sources, or hold them for B's owner like `/shares/proposals` |

## Where messages are stored (E791)

Messages are written all day and read mostly as lists: one person's unread, one conversation, everything about one node, the open alerts. E749 found that on ikam's graphs fragments should keep their own ids while records group them, that grouping by time shares best for append-mostly data, and that an index kept as a projection answers lookups hundreds of times faster than chunks read from the store. E782 found that `ikam watch`'s record, a database appended once per change, grows about 5 MB a day before squashing. E791 measures five ways to keep a week of mixed traffic (2,969 messages, 9,175 deliveries, reads and acks, one tick a minute), against the same four lists:

- `jsonl`: one line per message and per state change, a file; lists scan it (what `ikam watch`'s outbox does).
- `db`: a kernel database, one append and one commit a tick, with index keys for each list (how `ikam watch` keeps its record).
- `graph`: one ikam graph, edited and committed each tick, with message nodes linked to sender, recipients, conversation and subject, and index labels so that each list is a label prefix.
- `log`: each tick's messages and state changes as one content record, a commit a tick; a message keeps its content id inside the record; the lists are projections in memory, stored whole as a checkpoint every 6 hours; a start reads the checkpoint and replays the records after it.
- `log+index`: the same records, with the lists kept as a graph index (each entry pointing to a message's place in a record) edited once an hour from pending edits; a start opens the index and replays at most an hour.

Every layout gave back every message byte for byte and the same four lists as the workload itself, after a reopen and again after cleanup.

| a week | on disk | after cleanup | write a tick, median (first day, last day) | start | newest 50 unread | a conversation (543) | about a file (111) | open alerts |
|---|---|---|---|---|---|---|---|---|
| jsonl | 2.2 MB | | 0.001 ms | 13 ms | 13 ms | 13 ms | 13 ms | 13 ms |
| db | 78.2 MB | 10.9 MB (repack failed; squashed) | 7.3 ms (5.3, 9.1) | 468 ms | 7.4 ms | 80 ms | 18 ms | 0.25 ms |
| graph | 33.8 MB | 18.9 MB (repack) | 5.2 ms (3.7, 6.3) | 239 ms | 4.9 ms | 22 ms | 10.5 ms | 0.34 ms |
| log | 2.65 MB | 2.32 MB (repack) | 1.4 ms (1.4, 1.4) | 9 ms | 0.21 ms | 2.4 ms | 0.45 ms | 0.002 ms |
| log+index | 6.2 MB | 6.6 MB (repack failed; compacted) | 1.4 ms (1.3, 1.4) | 21 ms | 0.50 ms | 2.8 ms | 0.66 ms | 0.14 ms |

So the default is `msg.store: log`: messages as fragments with their own ids, grouped into one record a tick, and every list a projection. It is the smallest kernel layout (1.2 times the jsonl file, 2.3 times the message bytes), its writes stay flat as history grows, and it answers each list 9 to 170 times faster than the graph and database layouts. A message is still a graph node with links: the projection holds its `from`, `to`, `in` and `about` edges, so the editor and the host read messages as graph data without each message being a stored node (E749's "store each node and edge on its own", with "projections like indices"). Keeping each message as a stored graph node, or the record in a database as `ikam watch` does now, costs 5 to 30 times the bytes, writes 3.7 to 5 times slower, and slows by 70% within the week. Over four weeks the log's bytes per day grow 6% and its start grows to 50 ms, because its checkpoint is the whole projection; a checkpoint that stores only what changed is part of E792.

`log+index` is the setting for lists that another process reads from the store without replay. It costs 2.3 times the log's bytes, and over four weeks its start grew to 156 ms, so it is not the faster start it was meant to be.

Two things E791 found beyond the choice. Repack failed on the kernel's nesting guard on the database layout and on `log+index` after a week of minute commits (a day of 657 commits repacked); `ikam watch`'s minute-by-minute record is the same shape, so it must keep squashing (as `watch.squash_every` does) until repack handles long chains. And where repack worked it made list reads 2 to 13 times slower, because messages are then read from compressed records with no cache: a messages store should keep its newest records unpacked, or read through a cache. The store layout and its checkpoint and flush intervals are settings, so a project can pick another.

## The interface: the editor's messages area, served by the host

chaotica is a deployment of `ikam host`: one process serving many projects, each its own store, with an explorer listing the projects a caller opens and a page per project (`/p/NAME/`), roles (read, write, owner), tokens limited to a scope (E599) or to write paths (E593), shares and proposals between projects, attribution of edits (E590), rates and failed sign-in limits, and the studio and graph editor per project (E615 to E623). This note found no separate chaotica codebase: its interface features are the host's, so the messages area is built into the host and the studio and switched on per project in its host config, as `studio NAME` is.

What it reuses, and what it adds:

| host feature | used for |
|---|---|
| explorer project list (E440) | an unread count per project; one inbox across the projects the caller opens, each project asked on its own (no store reads another) |
| project page `/p/NAME/` and the studio (E615) | a Messages area beside Pages and Graph: conversations, a message pane, a composer |
| studio YAML (E619) | the area's views (`inbox.view.NAME`: match, group, sort, columns) and message lenses; Alerts is one view (grouped by check, the alert net's state shown, ack and mute buttons), Runs, Mentions and Chat are others |
| graph editor (E616 to E623) | an `about` link opens the node; a message kind in `studio.yaml` (`m/`, `c/`, `p/` roles, `from`, `to`, `in`, `reply`, `about` relations) shows the message graph like any other |
| roles, tokens, write paths | who reads which inbox, who sends, who acks; an agent's token may send and read its own inbox only |
| shares and proposals (E315 to E318, E582) | messages between projects; held ones listed for the owner |
| attribution (E590) | the `from` of a message sent through the page or a token |
| rates, failed sign-ins, framing (E363, E592, E610) | limits on sending; the inbox shown inside other pages |

Live updates come from the projections: the page asks for what changed since the head it last saw (long poll), which is a lookup in memory, not a read of the store.

## Which pieces go where

| piece | where |
|---|---|
| message, conversation and principal nodes; the delivery and inbox nets; projections; routing; the `command`, `file`, `http` and `ikam` transports | the kernel library, a `msg` module, library only and opt-in like `net` |
| `ikam msg send / ls / read / ack / mute`, `/api/msg/*`, the `ikam mcp` tools | the `ikam` binary |
| the Messages area, views, lenses, explorer counts | the binary's studio and host (what chaotica serves); views and lenses in `studio.yaml` |
| message kinds, channels, routes, templates for push services | config: shipped defaults with no channel on, a project's own objects over them |
| which projects, users, channels and addresses; who gets which alerts | each deployment's host config and each project's config, outside this repository |
| a project's own checks, jobs, thresholds and routes | that project's repository |

## Choices that are the owner's

1. Storage: `log` as the default, as E791 suggests, or `log+index` where other processes read the lists from the store without replay.
2. Whether a message's body may leave a project in full on an outside channel, or only its title (`detail: title` as the shipped default).
3. Whether agents get an inbox of their own (a principal per token) or read a person's.
4. Whether messages from another project land unread, or wait for the owner like proposals.
5. Retention: keep every message (squash the history, as `watch.squash_every` does) or drop messages after N days per kind.
6. Inbound replies from outside channels (a reply to a push or a mail becoming a message): later, or not at all.

## Experiments

| id | what | needs |
|---|---|---|
| E790 | this design | |
| E791 | message-store: five layouts for a week of mixed traffic: bytes, write time, list queries, start time; `log` is the default | nothing (measured) |
| E792 | msg-core: the `msg` module on the `log` store: send, conversations, projections checkpointed as changes rather than whole, a read cache for packed records, the inbox net, `ikam msg`; byte-exact read-back and projections equal to a rebuild | nothing |
| E793 | channels-routes: Channel and Route config, the delivery net with retries and holds; a channel that fails half its sends: delivery delay, duplicates, nothing lost | E792 |
| E794 | watch-messages: `ikam watch` alerts and runs as messages, with a per-run failure count option (`fail_after` counts checks today, so one failed run that a check sees twice fires); E784's phases replayed | E792, E793, the watch branch merged |
| E795 | messages-area: the studio's Messages area and explorer counts in `ikam host`; views from YAML; page timings on 100,000 messages | E792 |
| E796 | mcp-messages: agents send and read through `ikam mcp`, their reads marked as data | E792 |
| E797 | cross-project: messages through shares into another project's inbox, held or accepted by route | E792, E793 |
| E798 | follows: `follows` links and `watch` relations sending notices when a followed node changes (E621, E623) | E792 |
| E799 | inbound: replies from outside channels as messages | later; the owner's word |
