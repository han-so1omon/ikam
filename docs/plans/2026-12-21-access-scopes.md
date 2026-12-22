# Access scopes: one way to say who may do what, for every tenant

The owner, Dec 21: "Let's think about security and scoping as well for
things like multi tenancy. Like file systems, apparmor, rbac, k8s, clouds,
key vaults, etc, scoping should be specific and easy to understand/grant",
"It may be useful to have some sort of semantic scoping too", and "Scoping
extends to users, other projects, viewers/editors, etc (not necessarily with
those distinctions, just thinking out loud)".

Earlier words this builds on: projects "separate by default but able to have
scope access for granular data fragments and mergable on specific scope when
authorized" (Nov 15, `2026-11-15-tenant-host.md`); config "lives in ikam
similar to how k8s config lives in k8s (but literally in the graph)" (E711);
"Semantics is essentially the compression mechanism" and everything has some
semantic link (Dec 4); hosting a project must not need a rebuild (Dec 20).

The survey behind it is `docs/research/access-scopes.md`. Built: the
library (`src/access.rs`, E991) and the semantic scope measurement (E992).
Nothing else reads it yet; E993 to E999 are planned.

## Where it starts

ikam already has five ways to limit access, each with its own words:

| Where | What it limits | How it is written |
|---|---|---|
| `ikam host` users (E313) | read, write, owner per project | `user NAME ROLE LINE` in the host's config file |
| host tokens (E363, E593, E599) | a role, write paths, a read scope, a rate, an expiry | `token NAME ROLE ID:HASH paths=.. scope=..` |
| shares (E315 to E318) | another project's read, propose or merge on a scope | a sealed record in the source project's `shares` log |
| section and fragment grants (E140, E155) | byte ranges, fragments | a keyed hash a caller holds |
| secrets (E950 to E956, unmerged) | who opens a secret | the key that opens it, held outside the store |

They agree on the important things: separate by default, a refusal answered
as if the thing did not exist, scopes at the grain of paths, sections,
fragments, records and graph nodes. They differ in where they are written
(a text file, a log, a key), and none of them can be read back as "who can
do what here" in one place.

## The model: one grant, written for a person

A grant is one sentence's worth of data:

```yaml
apiVersion: ikam/v1
kind: Access
spec:
  roles:
    reviewer: [propose]          # a named bundle of verbs
  groups:
    reviewers: [user:ana, group:interns]
    interns: [user:cy]
  scopes:
    lignin:                       # a semantic scope (below)
      graph: links
      from: [concept/lignin]
      follow: [~about]
      depth: 1
      mode: pinned
  grants:
    - name: review-notes
      allow: [group:reviewers]
      can: [reviewer]
      on: path:notes/
      until: 2027-01-31
      why: reviewers suggest edits to the notes
    - name: no-drafts
      deny: [user:cy]
      can: [read]
      on: path:notes/drafts/**
    - name: db-password
      allow: [workload:db]
      can: [open]
      on: secret:db-*
    - name: lignin-readers
      allow: [project:other]
      can: [viewer]
      on: semantic:lignin
```

and reads back as one:

> review-notes: group reviewers (ana, cy) may reviewer (propose, read, see)
> files under notes/, until 2027-01-31. Why: reviewers suggest edits to the
> notes

> no-drafts: user cy may not read (read, see) files under notes/drafts/.

- **Who** is a word, `kind:name`: `user:`, `group:`, `project:`, `token:`,
  `workload:` and any other kind a caller presents; `kind:*` and `*` for any.
  Only groups mean something to the policy (their members). So users, other
  projects, programs and the node's workloads are all subjects of the same
  grants, and "viewers and editors" are just roles, without the policy
  having to know those distinctions.
- **Can** is verbs or roles, both data. Shipped defaults: `see` (know it
  exists), `read`, `propose` (edits land as a branch for the owner, as a
  share's propose right), `write`, `merge`, `share` (grant others part of
  what you hold), `own`; roles `viewer`, `editor`, `owner`. A policy replaces
  any of them by name, as a config layer replaces a shipped object (E711).
  `open` (a secret's value) and `run` (start a workload) are implied by no
  verb, owners included, so managing a project never silently means reading
  its secrets, the lesson of Key Vault's access policies.
- **On** is one selector, in the scope words shares already use (`path:`,
  `graph:PATH:PREFIX`, `records:A..B`, `fragments:ID,..`) plus `project`,
  `config:GLOB`, `secret:GLOB` and `semantic:NAME`. Globs are AppArmor's:
  `*` within one segment, `**` across, a trailing `/` everything under it.
- **Until** is a date (through that day, UTC) or seconds; **why** is free
  text kept with the grant, so a reader sees the reason beside the rule.

Deciding, as nearly every surveyed system does: nothing is allowed unless a
grant allows it, and a matching `deny` wins over any allow. There are no
intersecting layers (AWS boundaries and SCPs) and no most-specific-match
rule (Vault): one layer that adds and one that subtracts is what a person can
predict. A policy that names an unknown verb, role, scope or a grant twice is
refused whole; nothing is skipped (Cedar skips a policy that errors).

## How a person reads and grants it

- `explain`: each grant as the sentence above, groups expanded to people,
  roles to verbs, a semantic scope to what it walks and how many nodes it
  holds.
- `check`: may this subject do this verb here, and **which grant decided**
  (as `kubectl auth can-i` and Cedar's determining policies).
- `who_can`: everyone who may do a verb to a resource, each with the grant
  that allows it, those a deny reaches left out (Zanzibar's Expand).
- `what`: every grant that reaches a subject, directly or through a group.
- `within`: whether one grant only narrows another. A grant made by someone
  other than the owner must be within a grant of theirs that allows `share`:
  no verb, resource or time beyond it (UCAN, Biscuit, KMS grants).

A command (E996) puts these in front of the owner: `ikam access explain`,
`can`, `who`, `what`, and `diff`, which shows a proposed change as who gains
and who loses what before it applies (Access Analyzer's "does this grant new
access?", AppArmor's complain mode). A change that widens access goes through
the same human approval the semantic certify net uses (E419): sealed by the
owner's key, never fired by a scheduler or an agent.

## It lives in the graph

A policy is also a set of graph nodes (`Policy::to_nodes`):
`access/grant/<name>`, `access/group/<name>`, `access/role/<name>`,
`access/verb/<name>`, `access/scope/<name>` and `access/pin/<name>`, each
holding its own YAML, with `who`, `member` and `scope` edges to
`access/who/<subject>` and scope nodes. So:

- a grant is versioned, diffed, branched and merged like any other config
  object, and one added grant is one node (E991: about 620 bytes of new
  chunks on a policy of any size up to 1,000 grants, 782 at 10,000);
- who reaches a grant is a walk over the graph (a subject's incoming `who`
  and `member` edges), the way Zanzibar's tuples are a graph;
- changing access needs no restart and no rebuild: a host reads the policy
  from the project's config branch, as the node reads workloads (E949), and
  picks up a new commit at its next reload (E995).

Each project keeps its own policy in its own store. The host keeps only which
projects it serves; it never holds a project's grants. A grant to
`project:other` is how a share is written (below), so a tenant's access to
another tenant is recorded, listed and revoked in the source project, as
shares are today.

## Grants attach to fragments (E988)

The owner, Dec 21, on how permissions should work in ikam as a filesystem: file permissions and secrets "are two different things"; he picked grants attached to what they cover ("Attach to nodes") over one policy beside the content; "nodes comprise subgraphs and artifacts (e.g. files made of fragment/ node chains)"; and, on the words: "node is specific to graph theory while fragment is for this ikam concept" ("Yes, use fragment"). His earlier words: fragments "can represent something concrete or abstract" (Dec 5), artifacts are "decomposed into fragments that can be part of multiple render chains" (Nov 30).

**Terms.** In this plan and in ikam's docs and rules:

- A **fragment** is any piece something is made of, at any level. A concrete fragment carries bytes (a paragraph block, a byte range, a file). An abstract fragment carries none and is defined by what it links to or how it is computed (a concept, a theme across paragraphs, a pattern, a projection).
- Fragments are **made of** fragments. A subgraph is a fragment made of fragments; an artifact is a fragment a render chain draws from fragments; a project is the outermost fragment. One fragment can be part of many.
- **Node** and **edge** are graph-theory words for structure only: how a fragment's parts are stored and linked, and how a graph is cut into chunks. Today's `fragment.rs` pieces (paragraph blocks of a file) are concrete fragments; graph nodes that stand for content, a range or another object, and nodes with no content, are fragments too.

**Permissions and secrets are separate.** As in POSIX, where a file's owner and mode are metadata the kernel checks on every open and disk encryption is another layer: grants decide who may read, write or open a fragment, checked on every read; sealing (E952, PR 230) decides who can decrypt a value, with the key outside the store. A secret needs both (`open` on `secret:NAME` and the identity). An owner-only fragment is safe from other subjects in ikam, not from a copy of the store; a sealed one is safe in copies, backups and history.

**Where a grant attaches.** A grant's `on` resolves to fragments, and the grant is linked to each fragment it covers (a `grant` edge from the grant node to the fragment's node), so:

- looking at a fragment shows the grants that reach it, as `stat` shows a file's mode: who may read, propose, write, share, open;
- the selector words stay (`path:`, `graph:`, `records:`, `fragments:`, `secret:`, `semantic:`) as the way a person writes which fragments; the links are what the selector resolved to, kept with the grant and redone when the selector is re-resolved (pinned scopes keep theirs, as now);
- no owner or mode bits go into tree entries or content: content is shared by id across paths and projects, so a mode on the bytes would be wrong for every other place they appear, and the store format stays as it is.

**What a grant covers.** A grant on a fragment covers the fragment and everything it is made of, down "made of" links (a file's fragments, an artifact's render inputs, a subgraph's members), as a folder's permissions cover what is in it. Which links count as "made of" is data (`made_of: [contains, part, render]` by default); semantic links (`about`, `cites`) are not followed by coverage, only by semantic scopes, which say their walk.

**Shared fragments.** A fragment that is part of A and of B is read through one of them, or by itself:

- through A: allowed when a grant reaches A (or the fragment) for the reader and no deny reaches A, anything between A and the fragment, or the fragment;
- by itself (by id or by name): allowed when some path from a granted fragment down to it holds no deny; a deny on the fragment itself wins everywhere.

So a deny on A hides A: its other parts, its structure and that the fragment is in A. It does not hide bytes that B shows the reader anyway, which a content-addressed store could not hide without hiding B. To hide those bytes everywhere, deny the fragment itself. This is the rule E991's semantic scopes already use ("a fragment shared by two documents is covered when either is").

**Derived fragments.** A fragment computed from others (a summary, an embedding, an index entry, a projection) is not made of them, so a grant on it does not reach its sources. It may carry what they say, so by default it carries the deny of each source a reader is denied: it reads as absent to them until the owner grants the derived fragment on its own, a recorded and approved step like widening a grant (E996). Which links count as "derived from" is data too.

**What the repo needs** (E988):

1. Every fragment addressable as a fragment: `fragment.rs` pieces get an id a grant can name (they have one: their content id), and graph nodes with no content can be the parts of an artifact through a `part` link.
2. `Policy::to_nodes` gains the `grant` links from each grant to what it resolved to, and a reverse lookup (fragment to grants) kept per commit, so `stat` and every check read it without walking the whole policy.
3. The check walks up "made of" links from the fragment read to the nearest fragments with grants, stopping at the first deny; a visited set handles cycles and sharing.
4. `ikam access stat FRAGMENT` (with E996's commands), the explorer's fragment pages and mcpfs's listing show who may do what to a fragment, from the same lookup. mcpfs shows the reader's own rights as the read and write bits it presents.

## Semantic scopes

A path says where bytes sit; it does not say what they are about. A project's
graph already holds what things are about: semantic links (E419's `names`
and `of` edges), mechanisms, concepts, citations. A semantic scope is a walk
over those links:

- `graph`: the graph it walks; `from`: start labels or globs (a concept, a
  dataset, a mechanism); `follow`: edge labels, `~label` walking an edge
  backwards (documents `about` a concept are reached from the concept);
  `depth`; `max`.
- It covers the nodes it reaches and the content those nodes name, so a
  fragment shared by two documents is covered when either is.
- `mode: pinned` (the default) keeps the set it was first resolved to. A
  later resolution reports what changed (`Drift`: added, removed) but does
  not widen the grant; widening is a new grant, seen and approved.
  `mode: follow` takes each new resolution and covers nothing once it passes
  `max`, so a scope cannot grow without bound unnoticed.
- An unresolved scope covers nothing.

Why links and not similarity: E992 scoped this repository's own experiment
records by topic three ways. A path scope cannot say "about search" at all
(the log is one file: it covers all 591 entries or none). A BM25 scope sized
to the answer leaked 150 of 411 entries across eight topics and missed as
many; every BM25 hit leaked 64% of what it covered. The link scope covered
exactly the tagged entries, because the links are the classification, which
is what Ranger tags, BigQuery policy tags and the ontology papers separate
from authorization. Walking one more step along citations more than doubled
the scopes (975 entries for 411), so depth is a choice a person makes, shown
in the sentence. Similarity is still useful, as a proposer: it suggests nodes
for a person to add to a pinned scope (E998), never a scope by itself.

And why pinned by default: over the registry's 51 first-parent versions from
Nov 30 to Dec 9, eight topic scopes in follow mode gained 84 experiments
(one went from 20 to 53) with no grant made. That is right for "everything
about search, as it grows" and wrong for "what I agreed to show". The
grant's sentence says which.

## Multi-tenancy

- **A tenant is a project**: its own store, objects, refs, graph and policy;
  nothing deduplicated across projects (E313's rule stays).
- **Crossing projects is a grant to `project:X`**, with the share's
  machinery underneath: pinned to a commit, sealed with the source's key,
  logged in the source's `shares` database, read only through file, record,
  fragment and node layers, never storage objects (E126). The share's rights
  map to verbs: read to `read`, propose to `propose`, merge to `merge` (E994).
  A semantic scope gives a share the grain the owner asked for: "granular
  data fragments".
- **People in several projects** are subjects in each project's policy. A
  host can keep groups that many projects use (a team) as its own config,
  read under each project's policy as a layer, the shipped defaults under
  both.
- **Programs**: tokens stay bearer secrets (the config keeps `ID:HASH`); a
  token is a subject, `token:ID`, whose grants are its scope. A delegated
  token (an agent's) is a grant `within` its maker's.
- **Workloads** on the node (PR 229) are `workload:NAME` subjects: reading a
  project's `config/workload/` is a grant from that project (E945), and
  opening a secret is `open` on `secret:NAME` (E997), with the audit line
  naming the grant.
- **A refusal looks like absence**, to people, projects and programs alike.

## Experiments

| Id | Question | Measure | State |
|---|---|---|---|
| E988 | Grants attached to the fragments they cover, coverage down "made of" links, shared and derived fragments | the same answers as the policy form on E991's cases; check cost up chains of depth 1 to 64 with sharing; bytes per grant link; a shared fragment under an allowed and a denied artifact; a derived fragment of a denied source reads as absent until granted | planned |
| E990 | How do filesystems, MAC, RBAC, Kubernetes, clouds, vaults, Zanzibar, policy languages, tokens and label systems write and grant scopes? | survey, `docs/research/access-scopes.md` | done |
| E991 | What do grants as data cost to decide, read back and change, kept as graph nodes? | ns per check and who-can at 10 to 10,000 grants; parse; graph bytes; bytes per added grant; read-back time; same decisions from the graph form | measured |
| E992 | Does a semantic scope cover what was meant, against a path scope and a keyword scope, and does a follow scope drift? | leak and miss per scope on this repository's experiment records; follow against pinned over the registry's history | measured |
| E993 | Can `ikam host`'s users, roles, write paths and token scopes be compiled into grants with the same answers? | the host's existing tests on both; p50 and p99 per request | planned |
| E994 | Can a share be a grant to a project, keeping its seal, log, pin and refusals? | E315 to E318's refusals on both; a semantic share | planned |
| E995 | Policy as config objects (`grant`, `group`, `role`, `scope` kinds) changed at runtime | `ikam config apply` of a policy; reload without restart; history and diff per grant; the config schema hash change counted | planned |
| E996 | Can the owner read and approve access in one place? | `ikam access explain/can/who/what/diff`; a widening change held for a sealed approval; time to answer "who can read X" on a real project | planned |
| E997 | Workloads and secrets as subjects and selectors | the node's workloads read a project's config through a grant; `open` on secrets with audit lines naming the grant (needs PR 229 and PR 230) | planned |
| E998 | Similarity as a proposer for pinned scopes | review items per accepted node against E992's leaks; BM25 and vector proposals | planned |
| E999 | Conditions and freshness | time windows (built), listener and network conditions; a check at the commit the content was read from, so a removed member does not read newer content (Zanzibar's new enemy) | planned |

Gates as for every experiment: refusals answer as absence; the same answers
from the document and the graph form; byte-exact reads and clean fsck where
a store is involved.

## Trade-offs

- **One layer, deny wins** is easy to predict and cannot express a ceiling
  that holds over every grant (an AWS boundary). A project that needs one
  writes a deny with `*` as the subject. Kept simple until a case needs more.
- **Verbs as data** means a policy can define verbs the server never asks
  about; such a grant does nothing. `explain` shows it, E996 flags it.
- **Pinned semantic scopes** never widen by surprise, and so also never
  include the new paper about lignin until someone re-grants. Follow scopes
  are the opposite; the sentence says which, and `max` bounds follow.
- **Check cost grows with the grants that name a subject** (E991: 3.4 µs at
  10,000 grants, most of it scanning a group's grants); an index by path
  prefix is the next step if a real policy needs it.
- **`who_can` is a report**, not a hot path: 2.6 ms at 10,000 grants.
- **A grant is not a capability**: it is checked by the project that holds
  it, so revoking is immediate there. Tokens and shares that travel stay
  sealed bearer values with an expiry, as today.

## For the owner

1. Pinned or follow as the default for semantic scopes (proposed: pinned).
2. Whether `propose` (edits as a branch for the owner) belongs in `viewer`
   (proposed: no, `reviewer` is its own role, as in the example).
3. Whether host-wide groups (a team used by many projects) are wanted now or
   only per project (proposed: per project first).
4. Settled Dec 21: grants attach to the fragments they cover (E988), and "fragment" is the design's term, "node" only for graph structure.
5. Which of E988 and E993 to E999 to build first (proposed: E995 and E996 together, so
   a policy lives in the graph and can be read and approved, then E993).
