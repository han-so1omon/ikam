# Access scopes: how other systems write and grant them, and what ikam should take

Question (the owner, Dec 21: "Let's think about security and scoping as well for things like multi tenancy. Like file systems, apparmor, rbac, k8s, clouds, key vaults, etc, scoping should be specific and easy to understand/grant", then "It may be useful to have some sort of semantic scoping too", and "Scoping extends to users, other projects, viewers/editors, etc (not necessarily with those distinctions, just thinking out loud)"): how existing systems write a scope, make a grant, let a person read who can do what, order allows and denies, and delegate, and which of their designs fits ikam, where config is nodes of the graph it configures (E711) and projects are separate stores shared by scope (E313 to E318). The design is `docs/plans/2026-12-21-access-scopes.md`; results are E990 to E999 in `docs/experiments/log.md`.

Read Dec 21, 2026. Each entry names the page read; anything marked *unverified* was not confirmed on a page. Nothing here is verified for ikam until an experiment ran it.

## Operating systems and filesystems

- **POSIX ACLs** (man7.org, acl(5)). Entries for owner, named users, owning group, named groups, a mask and other, each `rwx`; first match in that order, the mask capping named users and groups; a directory's default ACL is inherited by new files. No system-wide "who can" query: you read each object.
- **Plan 9 namespaces** (Pike et al., "The Use of Name Spaces in Plan 9", doc.cat-v.org). The scope is what a process can name: each process builds its own view with `bind` and `mount`, and a child gets a copy or a share of it. Nothing outside the namespace can be named, so there is nothing to deny.
- **Capsicum** (Watson et al., USENIX Security 2010). A capability is a file descriptor with a rights mask; in capability mode a process loses the global namespaces, and rights can only shrink when passed on.
- **Landlock** (docs.kernel.org, Landlock). A process restricts itself: a ruleset names the rights it handles (denied by default) and rules add exceptions on file hierarchies; each layer must allow an access, so a new layer only narrows.
- **AppArmor** (apparmor.net, profiles quick reference). Rules read `/path/** rw,`: `*` within one directory level, `**` across levels, a trailing `/` a directory, permission letters `r w a x m k l` and exec transitions. Deny rules are evaluated before allow rules and cannot be overridden by an allow. Complain mode logs what enforce mode would refuse, which is how profiles are written.

## Roles

- **NIST RBAC** (Sandhu, Ferraiolo and Kuhn, "The NIST Model for Role-Based Access Control", abstract only): flat, hierarchical, constrained (separation of duty, *unverified*) and symmetric (permission-role review, *unverified*) levels.
- **Kubernetes RBAC** (the RBAC reference page through a mirror, the official RBAC good-practices page, `kubectl auth can-i` manual). A Role lists apiGroups, resources, verbs and optional resourceNames within a namespace (a ClusterRole is cluster-wide); a RoleBinding names subjects (users, groups, service accounts) and one role, and its role cannot change after creation. "Permissions are purely additive (there are no 'deny' rules)." `kubectl auth can-i VERB RESOURCE`, `--list` and `--as` answer who can do what. You cannot grant what you do not hold except through `escalate` and `bind`. The good-practices page warns that wildcards cover resources created later, that creating a workload gives access to the namespace's secrets, and that `list` and `watch` reveal secret contents.

## Clouds

- **AWS IAM** (evaluation logic, policy simulator guide, Access Analyzer, tag-based access pages). A statement is Effect, Action, Resource and Condition. Identity and resource policies add up; permission boundaries, SCPs and RCPs intersect ("an action must be allowed by all three"); an explicit deny overrides any allow; nothing is allowed by default. The simulator tests requests without running them but its results "can differ from your live AWS environment"; Access Analyzer reports access from outside a zone of trust, validates policies and can check whether a change grants new access.
- **Google Cloud IAM** (overview, conditions, deny policies). Role bindings on a resource, inherited down the organization, folder and project tree; conditions are CEL expressions (`resource.name.startsWith(...)`, `request.time < ...`); deny policies are checked before allow policies, and a deny condition that cannot be evaluated applies. Basic roles "shouldn't be used in production".
- **Azure RBAC** (overview, deny assignments). A role definition is actions minus not-actions, split into management and data actions; a role assignment ties a role to a principal at a scope (management group, subscription, resource group, resource); access is the sum of assignments, and a deny assignment, checked first, blocks.

## Key vaults

- **HashiCorp Vault and OpenBao** (policy concepts pages). `path "secret/foo" { capabilities = ["read"] }`, with `*` only as a final prefix match and `+` for one segment; `deny` beats every other capability; when patterns differ, only the most specific match counts. Tokens get their policies at login.
- **Azure Key Vault** (RBAC against access policies). Under legacy access policies anyone with Contributor on the vault "can grant themselves data plane access"; RBAC is the recommended model and separates who manages a vault from who reads its secrets.
- **AWS KMS** (key policies, grants). Every key has a key policy, and IAM allows have no effect unless it permits them. A grant gives one grantee some operations on one key, can only allow, and a grantee can only delegate what it was granted.

## Relationships

- **Zanzibar** (Pang et al., USENIX ATC 2019). Relation tuples `object#relation@user`, where a user may be a set (`group:eng#member`); per-namespace rewrites compute one relation from another (editors are viewers) or from a parent (a folder's viewers see its documents). Check answers yes or no, Expand returns the tree of who has a relation. The "new enemy" problem: a removed user sees new content when a stale ACL is used; zookies make a check at least as fresh as the content it guards.
- **OpenFGA and SpiceDB** (their schema language pages). Schemas with relations and computed permissions (`permission view = reader + writer - banned + parent->view`); relationships are written only to relations, so permissions can be refactored.

## Policy languages and tokens

- **Cedar** (docs.cedarpolicy.com authorization; Cutler et al., arXiv 2403.04651). `permit` and `forbid` over principal, action and resource with `when` and `unless`; default deny; any satisfied `forbid` wins; the answer names the policies that decided; policies are typed against a schema and analysable (proofs in Lean). A policy that errors is skipped.
- **OPA / Rego** (openpolicyagent.org docs). Decision apart from enforcement; deny by default is written out (`default allow := false`).
- **Macaroons** (Birgisson et al., NDSS 2014). A chained HMAC: any holder can add a caveat offline and none can remove one; only the minting service verifies.
- **Biscuit** (eclipse-biscuit, the specification summary). Public-key signed, so anyone with the key verifies; attenuation appends a Datalog block that cannot be removed; every check must pass, then ordered allow and deny policies.
- **UCAN** (ucan-wg/spec). A capability is subject, command and policy; each delegation "MUST have equal or narrower capabilities"; the chain is a provenance log; revocation is "a last resort".

## Attributes, labels and meaning

- **ABAC** (NIST SP 800-162). Decisions from subject, object and environment attributes; the document warns that such a system "may not lend itself well to conducting these audits efficiently" and that trust rests on whoever issues attributes.
- **Classification apart from authorization.** Microsoft Purview sensitivity labels (one label per item, kept in its metadata, ordered by priority; lowering one needs a reason), BigQuery policy tags (a taxonomy of up to five levels, one tag per column, the fine-grained reader role granted on the tag, a parent tag covering its children) and Apache Ranger tag-based policies (tags synced from Atlas, tag policies checked before resource policies, a deny from any tag wins; the stated benefit is "separation of resource-classification from access-authorization"). In each, access is only as right as the labels: Purview notes that editing a label does not relabel content and that forced labelling without training gives wrong labels.
- **Ontology-based access** (Naumenko, WEBIST 2007; Masoumzadeh and Joshi, OSNAC, PASSAT 2010). Authorizations between classes rather than individuals, decided over the class order; prohibitions precede privileges; under OWL's open world a denial needs its own predicate.
- **Postgres row-level security** (PostgreSQL docs). `CREATE POLICY ... USING (...) WITH CHECK (...)`; no policy means deny; permissive policies OR together, restrictive ones AND; owners bypass unless forced.

## What recurs, and what ikam takes

| Pattern | Seen in | ikam |
|---|---|---|
| Nothing allowed unless granted | Vault, Cedar, RLS, AWS, KMS, Landlock, OPA | yes: `check` allows only through a grant |
| An explicit deny wins, checked first | AppArmor, AWS, GCP, Azure, Vault, Cedar, Ranger, the ontology papers (not Kubernetes) | yes: a `deny:` grant beats every allow |
| Who, verb, what, condition | Kubernetes, AWS, Cedar, UCAN | the grant: `allow:`/`deny:`, `can:`, `on:`, `until:` and `why:` |
| Roles as named bundles, apart from bindings | Kubernetes, Azure, GCP, SpiceDB | roles and verb implications are data, shipped as defaults a policy replaces by name |
| Path globs, kept narrow | AppArmor, Vault, GCP conditions | AppArmor's `*`, `**` and trailing `/`, on paths, config labels and secret names |
| Management apart from data | Azure Key Vault, AWS KMS, Kubernetes secrets warning | `open` (a secret's value) and `run` (a workload) are implied by no verb, owners included |
| Delegation only narrows | Capsicum, Landlock, macaroons, Biscuit, UCAN, KMS | `within`: a delegated grant's verbs, resource and time inside the grant that allows `share` |
| A "can X do Y" query and an expand view | `kubectl auth can-i`, AWS simulator, Zanzibar Check and Expand, Cedar | `check` names the deciding grant; `who_can`, `what`, `explain` |
| A dry run before enforcing | AppArmor complain mode, AWS simulator and Access Analyzer | planned (E996): a change shown as who gains and loses access before it applies |
| Classification apart from authorization | Ranger, BigQuery, Purview, ontology papers | semantic scopes: the graph's links classify, a grant names the scope |
| Freshness against revocation | Zanzibar zookies | planned (E999): a check at the commit the content was read from |

Pitfalls the design avoids on purpose: Kubernetes wildcards that grow over resources made later (a `follow` semantic scope has a size cap and a `pinned` one never grows); Key Vault's self-grant (holding a selector does not let you grant on it: delegation needs `share` and only narrows); AWS layering that people cannot predict (one layer: allows add, denies subtract, nothing intersects); Cedar's skipped erroring policy (a policy that does not parse or names an unknown verb, role or scope is refused whole, not skipped); label drift (E992 measures it for a `follow` scope).

## Hypotheses

- **H1** (Kubernetes, Cedar, Zanzibar): grants kept as data in the project's own graph decide fast enough to sit in front of every request, and a change is a small graph change. *Confirmed by E991* for the decision (0.3 µs at 10 grants to 3.4 µs at 10,000) and the change (about 620 bytes per added grant); not yet measured inside a server (E993).
- **H2** (Ranger, BigQuery policy tags, the ontology papers): a scope defined over the graph's own reviewed links covers what was meant, where a path scope or a keyword match leaks. *Confirmed by E992* on this repository's records: a path scope over the log leaks 88 to 93% of what it covers, a BM25 top-k scope at the right size leaks 36% of entries and misses as many, and the link scope leaks none (by construction it is the classification, which is the point).
- **H3** (Zanzibar's new enemy, Kubernetes wildcards, Purview drift): a scope that follows the graph grows without anyone granting the growth. *Confirmed by E992*: over the registry's 51 first-parent versions (Nov 30 to Dec 9), the eight follow scopes gained 84 experiments without a new grant; pinned scopes held.
- **H4** (Access Analyzer, AppArmor complain mode): showing a change as who gains and loses access catches a widening before it applies. *Open (E996).*

## Unknowns

- Whether one person's projects need intersections (AWS-style boundaries) at all; the design leaves them out until a case needs one (inference).
- How much of a semantic scope a person can review: E992's scopes are 41 to 69 entries; E998 measures review effort.
- Condition language (time is built; network, listener and request attributes are not): CEL or Cedar-style conditions add power and analysis cost (inference).
