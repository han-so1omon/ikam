# A Claude connector for ikam alerts: remote MCP with OAuth (E983 to E986)

Status: planned (Dec 21). Nothing built. The owner asked to "Plan the connector" after the feed endpoint (E964) worked behind Tailscale Funnel but no Claude session could hold its token. This plan follows `2026-12-19-subscriptions.md` (E960 to E964) and fits the access model of `2026-12-21-access-scopes.md` (E990 to E999, unmerged).

## Why

E964 put each watcher's notice feed behind a bearer token on the node, reachable from the internet through Funnel on port 443. Reaching it was the easy part. The hard part was the credential: a Claude session has no setting for an environment variable, and a token pasted into a chat or a memory note would be kept with that record. So the reader needs a way to sign in where the credential stays with the client and never passes through a conversation.

A Claude custom connector does exactly that. The owner adds a remote MCP server by URL in the app's connector settings. Claude signs in with OAuth and keeps the tokens itself, and every Claude surface on his account (the chat, its threads, the morning brief and check-ins) can then call the server's tools. The tokens never appear in a conversation.

Earlier rules that apply:
- "notifications should be data rather than in code. The interface itself can be in code" (Dec 7);
- behaviour as config options, specs in YAML, config in the graph (Nov 28, Dec 4);
- "ikam should have to be rebuilt based on new features. Hosting a new project alone should not require rebuilding ikam itself" (Dec 20);
- the repository is public, so the plan names no host, port or path of the owner's machines.

## E983: how Claude can sign in to a server on the owner's node (analysis)

What Claude's connector documentation (claude.com/docs/connectors/building/authentication, read Dec 21) offers, and what each would need here:

| way | who holds the credential | works for this account | what ikam builds | verdict |
|---|---|---|---|---|
| OAuth 2.0, Claude registers itself (DCR, RFC 7591) | Claude, per connection | yes, supported by default for custom connectors | a small authorization server: metadata, `/register`, `/authorize`, `/token` | pick, with CIMD below |
| OAuth 2.0 with a Client ID Metadata Document (CIMD) | Claude; no registration call | yes, used when the server's metadata advertises it | the same, minus `/register`; fetch and check the client's metadata document | build both; Claude uses CIMD when both are offered |
| static request header (an API key the Owner enters once) | Claude, as the organization's key | no: in beta for a limited set of organizations | nothing new (E964 already checks a bearer token) | not available; would reuse E964 if it opens |
| no authentication | nobody | yes | a public read-only server | refused: alerts name the owner's services and their failures |
| a session on the Mac reads the feed and posts it somewhere readable (E982 note) | the Mac | yes | nothing in ikam | kept as a fallback; it needs a Mac session awake |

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

So ikam has to be its own small OAuth authorization server and resource server. No outside identity provider is needed, because there is one user: the node's owner.

## E984: `ikam connector` (capability, planned)

One new command, `ikam connector serve NAME`, runs as a node workload and serves MCP over Streamable HTTP on one local address. Funnel publishes it under one path on port 443. It holds no store lock and no watcher state: it reads each watcher's E964 feed over the loopback interface with the feed token, which stays in the node's secrets. Everything it decides comes from one spec.

### The spec

```yaml
apiVersion: ikam/v1
kind: Connector
metadata:
  name: alerts
spec:
  listen: "127.0.0.1:PORT"          # quoted: a bare host:port is not YAML text
  public_url: https://example-host/ikam   # the URL the owner enters in Claude; `resource` and the issuer
  owner:
    password_env: IKAM_CONNECTOR_OWNER   # `user:salt:hash` from `ikam passwd`, in the workload's env file
  clients:
    redirects:                       # exact URLs; nothing else is accepted
      - https://claude.ai/api/mcp/auth_callback
    loopback: false                  # true adds Claude Code's port-agnostic localhost and 127.0.0.1 redirects
    register: true                   # DCR
    cimd: true                       # client ID metadata documents, from https hosts in cimd_hosts
    cimd_hosts: [claude.ai]
    max: 8                           # registered clients kept; the oldest unused goes first
    unused_after: 3600               # a client with no grant is dropped after this many seconds
  tokens:
    access_ttl: 3600
    refresh_ttl: 2592000             # 30 days, rotated on each use
    store: connector-alerts          # where hashes of live tokens are kept (records in the node's store)
  limits:
    rate: 30/m                       # signed-in calls, as tokens.rs rates
    fails: 5/m                       # wrong owner passwords and bad tokens, as auth::Fails
    connections: 8
    head_timeout: 2                  # seconds, as E964
  sources:                           # what the tools read
    mercante:
      feed: http://127.0.0.1:PORT/feed
      token_env: IKAM_FEED_TOKEN
    chaotica:
      feed: http://127.0.0.1:PORT/feed
      token_env: IKAM_FEED_TOKEN
  tools: [alerts_list, alerts_open, alerts_sources]   # read only; a name not built in is a spec error
```

Under `ikam config apply` the spec sits in `deploy/connector/alerts.yaml` and lives in the graph like the node's other kinds. Adding a source or changing a limit is a config change with no rebuild. Only the first build of the command itself is a new feature.

### The tools (alerts first, read only)

| tool | arguments | answer |
|---|---|---|
| `alerts_sources` | none | each source's name, its feed head, whether its feed answered, and how many checks are open |
| `alerts_list` | `source` (optional, all by default), `since` (a sequence number per source, from an earlier answer), `limit` (at most the spec's cap) | notices in order, each with source, seq, time, check, state, title and text, as E964's `watch-feed/1` items; the next `since` for each source; a gap flag if the feed's oldest kept item is past `since` |
| `alerts_open` | `source` (optional) | the checks failing now, with when each started failing |

Every tool is marked `readOnlyHint: true`. None writes to a watcher, acknowledges a notice or changes a check. Claude keeps its own cursor by passing `since` back, so the connector stores no reader state. Writing tools (acknowledge, silence a check, rerun) are a later step that waits on the owner's word and on E993 below.

The answer text is data from the node. The tool descriptions say so, as `mcp.rs` already does for file contents.

### The sign-in, step by step

1. Claude sends `POST /ikam/mcp` with no token. ikam answers `401` with `WWW-Authenticate: Bearer resource_metadata="https://HOST/ikam/.well-known/oauth-protected-resource", scope="alerts:read"`. No other path under `/ikam` says more than this to a caller without a token.
2. Claude reads that document: `resource` is `public_url` exactly, `authorization_servers` is `[public_url]`, `scopes_supported` is `["alerts:read", "offline_access"]`.
3. Claude reads the issuer's metadata (where it lives behind a path is E985): `authorization_endpoint`, `token_endpoint`, `registration_endpoint`, `code_challenge_methods_supported: ["S256"]`, `token_endpoint_auth_methods_supported: ["none"]`, `client_id_metadata_document_supported: true`, `grant_types_supported: ["authorization_code", "refresh_token"]`, `response_types_supported: ["code"]`.
4. Claude registers (DCR) or names its metadata document (CIMD). ikam keeps the client only if every redirect URI is in `clients.redirects` (or is loopback when `loopback` is on). A CIMD URL must be https on a host in `cimd_hosts`, and is fetched with a 5 s limit and a 64 KB cap.
5. Claude opens `/ikam/authorize` in the owner's browser with `code_challenge`, `state` and `resource`. ikam shows one page: the client's name, the redirect URI's host in plain text, the scope in words ("read your ikam alerts"), and a password box. The password is the owner's connector password, checked against the hash from `ikam passwd`, with `fails` limiting guesses. The page sends `Content-Security-Policy: frame-ancestors 'none'` and `Cache-Control: no-store`. On the right password it redirects with a one-time code that lasts 60 s.
6. Claude posts the code and the PKCE verifier to `/ikam/token`. ikam checks the SHA-256 of the verifier against the challenge, and that the client and redirect match, then issues an access token (`ikc_ID_SECRET`, one hour) and a refresh token (30 days). The store keeps only `ID` and the BLAKE3 hash of each secret, as `tokens.rs` does.
7. Refresh rotates: the old refresh token dies in the same answer. A reused or expired one answers `invalid_grant` and kills that grant's whole chain, which is OAuth 2.1's reuse rule.
8. `ikam connector grants NAME` lists live grants (client name, created, last used). `ikam connector revoke NAME ID|all` ends them. Changing the owner password ends every grant.

What ikam adds to the kernel:
- an OAuth module (about the size of `watchfeed.rs`) for metadata, register, CIMD fetch, authorize, token and revoke, with the token store as records;
- SHA-256 for PKCE: the `sha2` crate (pure Rust, pinned like the other crates) or an in-tree SHA-256 with the FIPS 180-4 test vectors; pick at build time by the review check's dependency rule;
- an outbound HTTPS fetch only if CIMD is on. CIMD can be off in the spec, leaving DCR, which needs no outbound call. The first build ships DCR only and E986 adds CIMD, so the kernel gains no TLS client yet;
- Streamable HTTP for `mcp.rs`: `POST` with one JSON-RPC message in and one JSON answer out (no server-sent events, since no tool streams), `MCP-Protocol-Version` header checks, and `Mcp-Session-Id` not used (stateless). `GET` answers 405, as the transport allows.

### How it fits the access scopes design (PR 232)

The connector starts with one scope, `alerts:read`, checked in its own code, so it does not wait on PR 232. Once `src/access.rs` is in, the connector's check becomes one access query, and the scope becomes a grant written as data:

```yaml
kind: Access
spec:
  grants:
    - name: claude-reads-alerts
      to: [token:connector/alerts/*]      # every token this connector issues
      can: [read]
      on: [records:watch/feed]            # the feeds' records, nothing else
```

The OAuth scope is then only the name a client asks for. What a token may reach is whatever the Access grants give its subject. Deny wins, and `open` and `run` are never implied. E993 is the step that moves `ikam host` tokens onto the same check. Connector tokens join it as one more `token:` subject, so "who can read the alerts" comes back from one query.

### What is public

Funnel makes the `/ikam` path reachable from the whole internet, as the feed paths are today. Anyone who finds the host (Funnel names appear in certificate transparency logs) can:
- get the `401` and the two metadata documents: the public URL, endpoint paths, the scope name and supported methods, with nothing about the owner or the node;
- register a client, but only with an allowed redirect URI, so a code can only travel to claude.ai or, if loopback is on, to the caller's own machine. At most `max` clients are kept, and unused ones are dropped after `unused_after`;
- load the sign-in page and try passwords at the `fails` rate.

Nobody gets a notice, a source name, a check name or the feed tokens without the owner's password. The feed paths that E964 opened (`/mercante`, `/chaotica`) can be turned off once the connector works, leaving one public path.

What a stolen access token reaches: the three read tools for at most an hour. A stolen refresh token is found out on its next use by either party, because rotation kills the chain.

## E985: discovery behind a Funnel path (measurement, planned)

The issuer is `https://HOST/ikam`, an issuer with a path. RFC 8414 puts its metadata at `https://HOST/.well-known/oauth-authorization-server/ikam`, which is under the root path. The owner's root path already serves another program. Clients differ in which places they try:
- the RFC 8414 path-suffixed URL;
- `https://HOST/.well-known/openid-configuration/ikam`;
- `https://HOST/ikam/.well-known/openid-configuration` (OpenID Connect's issuer-relative form).

The plan serves all three answers from the connector, and the last is under `/ikam` already. E985 measures which ones Claude asks for, from the connector's log during a first sign-in. If Claude needs a root path, add exactly those two Funnel paths (`/.well-known/oauth-authorization-server/ikam` and `/.well-known/openid-configuration/ikam`) pointing at the connector. They are narrower than `/` and leave the root program alone. Funnel's `--set-path` strips the prefix (checked on the node Dec 21), so the connector matches paths after the strip and builds every URL it hands out from `public_url`.

## E986: client ID metadata documents (capability, planned)

Add CIMD so Claude stops registering a new client on each fresh connection. It needs an outbound HTTPS fetch with a host allowlist. Measure: connections made, clients kept, time to first tool call.

## Steps

1. Write `ikam connector` with DCR, the three read tools, the token store and the limits; tests for every refusal (bad redirect, wrong verifier, reused refresh, expired code, wrong password with fail limits, slow caller), and an end-to-end test that runs the whole flow against a local watcher (E984).
2. Push to a branch, CI green (privacy scan, best-practices check), review. Merge waits on the owner's yes.
3. On the node, only on the owner's word: build and install the new binary with the usual backup, set the owner password (`ikam passwd`) into the workload's env file, apply the `Connector` spec, start the workload, add the Funnel path `/ikam`.
4. The owner adds the connector in the app: Settings > Plugins (or Connections), Add custom connector, URL `public_url`, no client ID or secret. He signs in once on the ikam page.
5. Measure E985 from the log. Add the two root metadata paths only if Claude asked for them.
6. Check from a cloud session that `alerts_sources`, `alerts_list` and `alerts_open` answer, and that a notice sent by a test check shows up in order.
7. On his word, turn off the two E964 feed paths on Funnel, keeping the feeds on loopback for the connector.

The rebuild: one, for the new command (steps 1 to 3). After that, sources, limits, redirects and tools are spec changes.

## Not in this plan

Writing tools, other projects' data through the same connector, more than one user, an outside identity provider, and a directory listing. Each would extend `tools`, `sources` or the Access grants, not the sign-in.
