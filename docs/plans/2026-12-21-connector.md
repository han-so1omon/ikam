# A remote MCP front door for `ikam host`, with OAuth for Claude connectors (E983 to E987)

Status: E984 and E987 built off by default (Dec 22, on the owner's "Build it"), E985 and E986 planned. Nothing is installed on the node. The owner asked to "Plan the connector" after the feed endpoint (E964) worked behind Tailscale Funnel but no Claude session could hold its token. A first version of this plan built a connector for alerts only. On review he asked whether the server side is "defined in ikam itself", then chose to "Rewrite it" as a general capability: any hosted project can be reached from a Claude connector, with its tools declared in YAML, and alerts are the first project to use it. This plan follows `2026-12-19-subscriptions.md` (E960 to E964) and fits `2026-12-21-access-scopes.md` (E990 to E999, unmerged).

## Why

E964 put each watcher's notice feed behind a bearer token on the node, reachable from the internet through Funnel on port 443. Reaching it was the easy part. The hard part was the credential: a Claude session has no setting for an environment variable, and a token pasted into a chat or a memory note would be kept with that record. So the reader needs a sign-in where the credential stays with the client and never passes through a conversation.

A Claude custom connector does that. The owner adds a remote MCP server by URL in the app's connector settings. Claude signs in with OAuth and keeps the tokens itself, and every Claude surface on his account (the chat, its threads, the morning brief and check-ins) can then call the server's tools.

ikam already has most of the server. `ikam mcp` (E359) serves a project's tools to an agent over stdio, set by a spec (E555). `ikam host` (E313) serves many separate projects over HTTP, with users and passwords per project, tokens with roles and scopes (E363, E593, E599), rate and failed-sign-in limits, and the same tools at `/api/tools` and `/api/tool/NAME` (E360). What is missing is the MCP transport over HTTP, the OAuth sign-in Claude needs, and a way to declare tools as data. So the work goes into `ikam host`, not into a new program.

Earlier rules that apply:
- "notifications should be data rather than in code. The interface itself can be in code" (Dec 7);
- "These things should be config options not coded into the system" (Nov 28), specs in YAML, config living in the graph (Dec 4);
- "ikam should have to be rebuilt based on new features. Hosting a new project alone should not require rebuilding ikam itself" (Dec 20);
- projects separate by default, with scoped access when authorized (Nov 15);
- the repository is public, so the plan names no host, port or path of the owner's machines.

So the test for this plan: after the one build that adds the front door, exposing another project, adding a tool or changing who may call it is a YAML change with no rebuild.

## E983: how Claude can sign in to a server on the owner's node (analysis)

What Claude's connector documentation (claude.com/docs/connectors/building/authentication, read Dec 21) offers, and what each would need here:

| way | who holds the credential | works for this account | what ikam builds | verdict |
|---|---|---|---|---|
| OAuth 2.0, Claude registers itself (DCR, RFC 7591) | Claude, per connection | yes, supported by default for custom connectors | a small authorization server: metadata, `/register`, `/authorize`, `/token` | pick, with CIMD below |
| OAuth 2.0 with a Client ID Metadata Document (CIMD) | Claude; no registration call | yes, used when the server's metadata advertises it | the same, minus `/register`; fetch and check the client's document | build after DCR (E986) |
| static request header (an API key the Owner enters once) | Claude, as the organization's key | no: in beta for a limited set of organizations | nothing new (host tokens already work) | not available here |
| no authentication | nobody | yes | a public server | refused: the projects are private |
| a session on the Mac reads the feed and posts it somewhere readable | the Mac | yes | nothing in ikam | kept as a fallback; it needs a Mac session awake |

What Claude's OAuth client requires, from that page:
1. A `401` on an unauthenticated request, with `WWW-Authenticate: Bearer resource_metadata="..."` pointing at protected resource metadata (RFC 9728). Claude ignores `WWW-Authenticate` on a `200`.
2. That document's `resource` must equal the server URL as entered, path included. Claude reads only the first entry of `authorization_servers`.
3. Authorization server metadata at the issuer's `/.well-known/` paths, RFC 8414 or OpenID Connect Discovery, reachable from Anthropic's egress range.
4. PKCE with S256 on every request, advertised as `code_challenge_methods_supported: ["S256"]`.
5. The redirect URI `https://claude.ai/api/mcp/auth_callback` for the hosted apps; Claude Code uses a loopback redirect on any port (`http://localhost/callback`, `http://127.0.0.1/callback`, port ignored).
6. CIMD only when the metadata has `client_id_metadata_document_supported: true` and `none` in `token_endpoint_auth_methods_supported`; otherwise DCR.
7. `/token` takes `application/x-www-form-urlencoded`; `/register` takes JSON. Answers within 10 s (30 s for a refresh).
8. Refresh on a `401` and up to five minutes before expiry; a dead refresh token answers `invalid_grant`. Public clients get rotated refresh tokens.
9. `offline_access` is requested when listed in `scopes_supported`, to get a refresh token.

So `ikam host` becomes its own small authorization server as well as the resource server. No outside identity provider is needed: the people who sign in are the host's own users.

## E984: the MCP front door on `ikam host` (capability, planned)

### What a caller sees

One URL per front door, such as `https://example-host/ikam/mcp`. That one URL is what the owner enters in Claude, so one connector reaches every project the front door exposes and the signed-in user may read. A tool call names its project (`project` argument), and `tools/list` shows only what this caller's grant allows, per project. A project the caller may not read is never named, as elsewhere in `ikam host`.

Transport: MCP Streamable HTTP, stateless. `POST` with one JSON-RPC message gets one JSON answer; `GET` answers 405, as the transport allows, because no tool streams. No `Mcp-Session-Id` is kept. Each request carries `MCP-Protocol-Version`, checked against `mcp.rs`'s `VERSIONS` and `MODERN_VERSIONS`. The handlers are the existing `Session` ones from `mcp.rs`, run against the project's `Live` that `ikam host` already holds, so a tool answers exactly as it does on stdio or at `/api/tool/NAME`.

### The spec

The front door is one YAML spec. The host config names it with one line, `connector /path/to/door.yaml`, and nothing changes on a host without that line:

```yaml
apiVersion: ikam/v1
kind: Build
spec:
  connector:
    path: /mcp                         # where the host answers, after the proxy strips its prefix
    public_url: https://example-host/ikam/mcp   # the URL entered in Claude: the resource and the issuer
    hosts: [example-host]              # the host names the door answers on
    state: door.state                  # clients and grants (hashes only), mode 600
    signin:
      redirects: [https://claude.ai/api/mcp/auth_callback]   # exact; https only
      loopback: false                  # true adds Claude Code's loopback redirects, port ignored
      register: true                   # dynamic client registration
      clients_max: 8                   # the oldest client without a grant goes first
      unused_after: 3600               # seconds before a client with no grant is dropped
    tokens:
      access_ttl: 3600
      refresh_ttl: 2592000             # 30 days, rotated on each use
    limits:
      rate: "30/m"                     # signed-in calls, all callers together
      fails: "5/m"                     # wrong passwords per user name
    project:                           # nothing is reachable unless listed here
      alerts:
        role: read                     # the only role this build takes
        tools: [list, read, alerts_recent, alerts_open]
        tools_file: tools.yaml         # where the project's declared tools are (the default)
      ciencias-de-madera:
        tools: [list, read, search, passages, history]
```

Every key has a default but `public_url`, `hosts`, `state` and a project's `tools`. An unknown key, an http `public_url`, an http redirect, a write tool, any role but `read`, or a project the host does not serve stops the host at start with the reason.

Two levels, both data:
- The front door decides which projects are reachable through it, the highest role a token gets there, and which tool names it offers. A project not listed is not reachable, whatever its users.
- Each project decides what its own declared tools are (E987), in its own spec, so a project carries its tools with it and the host needs no change to offer a new one.

Writes stay off. `role: read` is the default, and a write tool named under a read role is a spec error. A write role through the connector is a later step that waits on the owner's word and on E993.

### The sign-in, step by step

1. Claude sends `POST /mcp` with no token. The host answers `401` with `WWW-Authenticate: Bearer resource_metadata="<public_url>/.well-known/oauth-protected-resource", scope="read"`. Nothing else under the front door answers a caller without a token, apart from the metadata, the registration and the sign-in page.
2. Claude reads that document: `resource` is `public_url` exactly, `authorization_servers` is the issuer built from `public_url`, and `scopes_supported` is `["read", "offline_access"]`.
3. Claude reads the issuer's metadata (where it lives behind a path is E985): `authorization_endpoint`, `token_endpoint`, `registration_endpoint`, `code_challenge_methods_supported: ["S256"]`, `token_endpoint_auth_methods_supported: ["none"]`, `grant_types_supported: ["authorization_code", "refresh_token"]` and `response_types_supported: ["code"]`.
4. Claude registers (DCR). The host keeps the client only if every redirect URI is in `signin.redirects`, or is loopback when `loopback` is on.
5. Claude opens the sign-in page in the owner's browser with `code_challenge`, `state` and `resource`. The page shows the client's name, the redirect URI's host in plain text, and what the grant gives in words ("read the projects alerts and ciencias-de-madera"). It asks for a host user name and password, checked as `ikam host` already checks them (BLAKE3 line from `ikam passwd`), with `fails` limiting guesses. It sends `Content-Security-Policy: frame-ancestors 'none'` and `Cache-Control: no-store`. On success it redirects with a one-time code that lasts 60 s.
6. Claude posts the code and the PKCE verifier to the token endpoint. The host checks the SHA-256 of the verifier against the challenge, and that the client and redirect match. It then issues an access token for one hour and a refresh token for 30 days.
7. The grant names the user who signed in and, for each listed project where that user name and password match a user line, the hash of that line. A password for one project still opens no other: a project where the user has no account, or another password, is not in the grant. Tokens are `ikc_ID_SECRET` (access) and `ikr_ID_SECRET` (refresh), checked by the front door, not by the host's token lines. Only `ID` and the BLAKE3 hash of each secret are kept.
8. Refresh rotates: the old refresh token dies in the same answer. A reused or expired one answers `invalid_grant` and ends that grant's whole chain (OAuth 2.1's reuse rule).
9. `ikam connector grants SPEC` lists the grants (id, user, client, projects, created, last used). `ikam connector revoke SPEC ID|all` ends them; a running host sees the state file change on the next call. A changed user line (a new password) ends that project's part of every grant made with the old line.

What the kernel gains, all inside `ikam host` and shared by every project (built in `connector.rs`):
- an OAuth module for metadata, register, the sign-in page, token and revoke, with clients and grants in the state file and codes and access tokens in memory (a restart costs the client one refresh);
- SHA-256 for PKCE, in-tree and checked against the FIPS 180-4 vectors and RFC 7636's example, so no new crate;
- Streamable HTTP for the existing `mcp.rs` handlers;
- no TLS client until E986 (CIMD), because DCR needs no outbound call.

### How it fits the access scopes design (PR 232)

Until PR 232 is in, the front door's `role` per project and the user's own role decide, through the host's current role checks. Once `src/access.rs` is in, a connector grant is one more `token:` subject, and each listed project's line becomes an Access grant written as data:

```yaml
kind: Access
spec:
  grants:
    - name: claude-reads-alerts
      to: [token:connector/claude/*]     # every token this front door issues
      can: [read]
      on: [project:alerts]
    - name: claude-reads-wood-notes
      to: [token:connector/claude/*]
      can: [read]
      on: [path:notes]                   # a narrower scope inside a project
```

The OAuth scope is then only the name a client asks for, and what a token reaches is whatever the Access grants give its subject. Deny wins, and `open` and `run` are never implied. E993 moves host tokens onto that check, and connector tokens move with them, so "who can read what" comes back from one query.

### What is public

Funnel makes the front door's path reachable from the whole internet, as the feed paths are today. Anyone who finds the host (Funnel names appear in certificate transparency logs) can:
- get the `401` and the two metadata documents: the public URL, endpoint paths, scope names and supported methods. Nothing names a project, a user or the node;
- register a client, but only with an allowed redirect URI, so a code can travel only to claude.ai or, with loopback on, to the caller's own machine. At most `clients_max` clients are kept, and unused ones are dropped after `unused_after`;
- load the sign-in page and try passwords at the `fails` rate.

Without a host user's password nobody gets a project's name, a tool list or any content. A stolen access token reaches the listed projects' read tools for at most an hour, within the grant. A stolen refresh token is found out on its next use by either party, because rotation ends the chain. The host's other routes (the explorer, `/p/NAME/`) stay as they are, with their own users and Funnel settings.

## E985: discovery behind a Funnel path (measurement, planned)

The issuer has a path (`public_url` without `/mcp`), and the owner's root path already serves another program. RFC 8414 puts the metadata at `https://HOST/.well-known/oauth-authorization-server/PATH`, which is under the root. Clients differ in which places they try:
- the RFC 8414 path-suffixed URL;
- `https://HOST/.well-known/openid-configuration/PATH`;
- the issuer-relative `ISSUER/.well-known/openid-configuration`.

The host serves all three. E985 reads the host's log during the first sign-in to see which ones Claude asks for. If Claude needs a root path, the node adds exactly that path on Funnel, pointing at the host, and leaves the root program alone. Funnel's `--set-path` strips the prefix (checked on the node Dec 21), so the host matches paths after the strip and builds every URL it hands out from `public_url`.

## E986: client ID metadata documents (capability, planned)

Add CIMD so Claude stops registering a new client on each fresh connection. This needs an outbound HTTPS fetch with a host allowlist, a 5 s limit and a 64 KB cap. Measure the connections made, clients kept and time to the first tool call, with and without it.

## E987: tools declared as data (capability, planned)

A project names extra read tools in a file in its own tree (`tools.yaml` unless the front door's `tools_file` says otherwise), built from a fixed set of kinds that the kernel provides. The file is read at each call, so a new tool is live without a restart. The kinds are code: the interface. The tools are data: their name, description, arguments and what they read.

```yaml
# tools.yaml in the project's own tree, read at each call: a change is live at once
apiVersion: ikam/v1
kind: Build
spec:
  tools:
    alerts_recent:
      kind: feed                       # read watch feeds (E964) on this machine, the caller keeping its cursor
      description: The node's alert notices.
      limit: 200
      sources:
        mercante:
          url: http://127.0.0.1:PORT/feed
          token_env: IKAM_FEED_TOKEN
        chaotica:
          url: http://127.0.0.1:PORT/feed
          token_env: IKAM_FEED_TOKEN
    alerts_open:
      kind: feed
      answer: open                     # only the checks failing now
      sources:
        mercante:
          url: http://127.0.0.1:PORT/feed
          token_env: IKAM_FEED_TOKEN
    wood_search:
      kind: search                     # the project's search, its count held to the limit
      limit: 20
```

Kinds built:
- `feed`, a watch feed on this machine (http to 127.0.0.1 only), read with `since` and `limit` per source, answering `connector-feed/1`: each source's notices, `next_since`, a gap flag, and the open checks;
- `search` and `passages`, the existing reads with their count held to the tool's `limit`.

Planned kinds: `rank` with fixed index settings, and `records`, a range of a project's records under a share's scope syntax.

Every declared tool is read only and marked `readOnlyHint: true`. Its answer is the project's data, and its description says so, as `mcp.rs` does for file contents. An unknown kind or key is a spec error. A new kind is a new ikam feature and a rebuild. A new tool of an existing kind, a new source or a new project is not.

Alerts reach Claude as the project `alerts`: an ikam project whose `tools.yaml` declares the two `feed` tools, so the watchers stay as they are. When E962 lands (notices kept as messages in a project's records), `alerts_recent` becomes a `records` tool over that project and the loopback feed is no longer needed. Nothing changes on the Claude side.

## Steps

1. Done (Dec 22): the front door in `ikam host` (E984) and the `feed`, `search` and `passages` kinds (E987), with tests for each refusal and `experiments/watch/e984_e2e.py`, which signs in, lists tools and reads a real watcher's feed across a host restart.
2. Done: pushed to PR 231. Merging waits on the owner's yes.
3. On the node, only on the owner's word: build and install the new binary with the usual backup. Add the `alerts` project with its `tools.yaml`, add the `connector` line and spec to the host that already runs on the node, give that host's environment the feed token, and add the Funnel path for the front door.
4. The owner adds the connector in the app: Settings > Plugins (or Connections), Add custom connector, with the URL `public_url` and no client ID or secret. He signs in once with his host user.
5. Measure E985 from the log, and add a root metadata path only if Claude asked for it.
6. Check from a cloud session that the tools answer, and that a notice sent by a test check shows up in order.
7. On his word, turn off the two E964 feed paths on Funnel, keeping the feeds on loopback for the declared tools.

The rebuild: one, for the front door and the first tool kinds (steps 1 to 3). After that, projects, tools, roles, limits and redirects are spec changes.

## Not in this plan

Write tools through the connector, an outside identity provider, a directory listing, and streaming answers. Each would extend the front door's spec, the tool kinds or the Access grants, not the sign-in.
