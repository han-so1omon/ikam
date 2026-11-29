# Prior art for ikam build specs and a shared ikam host

Xet, git-lfs, DVC, lakeFS, Oxen, Lance, Dolt, IPFS, Nix and Bazel

Date of review: 2026-11-29. Read-only research from primary sources. Every claim below is tied to a URL in the source list at the end. Where a source was ambiguous or incomplete, this report says so. The review was written from a short description of ikam (BLAKE3 content ids, a planner that picks encodings, versioned trees and graphs with commits and refs, a ledger of derivations, scoped shares, search, db views), not from its code; E512 measures the size comparison on ikam's own corpora, and E510's plan (`docs/plans/2026-11-29-build-specs.md`) says what is taken from here.

---

## 0. TL;DR

- **Xet CDC is fully specified and can be reimplemented exactly.** It is a Gear rolling hash: `h = (h << 1) + TABLE[b]`, with 64-bit wrapping arithmetic and the `rust-gearhash` default table. A boundary falls where `(h & 0xFFFF000000000000) == 0`. Chunks have a minimum of 8 KiB, a target of 64 KiB and a forced maximum of 128 KiB. `h` resets to 0 at each boundary. The first mask test may be skipped ahead to `MIN - 64 - 1` bytes into a chunk. Chunk ids are `BLAKE3-keyed(DATA_KEY, bytes)`. Xorb and file ids come from a variable-fan-out aggregated tree: a mean of 4 children, between 2 and 9, with a cut wherever `u64_le(hash[24..32]) % 4 == 0` from the third child on. A file id is `BLAKE3-keyed(zero key, root)`. Details are in section 1.
- **Xet dedup is global across all users and repos.** The spec admits that it leaks whether a chunk exists. The HMAC-keyed shard responses stop enumeration, but not confirmation (draft-denis-xet §14.4.4). For a multi-project host, ikam should dedup per project by default. Cross-project physical sharing should happen only on the server side, with no signal visible to clients, or inside an explicitly shared pool. Tahoe-LAFS's convergence secret is the model for scoping dedup domains.
- **Build specs should copy the DVC and Nix split:** a human-authored spec (`dvc.yaml` / `flake.nix`) plus a machine-written lock (`dvc.lock` / `flake.lock`) that records resolved content ids and parameter values. A reference should carry both `original` (alias, path, ref) and `locked` (commit, content id, size), as flake.lock nodes and DVC import `rev` / `rev_lock` do.
- **Memoization should follow Bazel REAPI.** The key is a digest of the canonical action: function identity, the input-root Merkle digest, params, environment allow-list and a salt. Outputs go to a CAS. Cross-project reuse of memoized results is a trust decision, the same one behind Bazel's "only CI writes the remote cache".

---

## 1. Hugging Face Xet storage (xet-core)

Primary sources: the Xet protocol spec v1.1.0 at huggingface.co/docs/xet (index, chunking, hashing, xorb, shard, deduplication, file-reconstruction, api, auth, file-id); the IETF Internet-Draft draft-denis-xet (-03, -04, -05; F. Denis, independent, Informational, work in progress); the xet-core README and `chunking.rs` source on docs.rs; and HF blog posts.

### 1.1 Content-defined chunking: exact parameters

From docs/xet/chunking, confirmed by draft-denis-xet-04 §5.2 and xet-data 1.5.2 `src/deduplication/chunking.rs`:

| Parameter | Value | Source note |
|---|---|---|
| Algorithm | Gearhash CDC ("Step-by-step Algorithm (Gearhash-based CDC)") | spec |
| `TARGET_CHUNK_SIZE` | 65536 (64 KiB, 2^16) | spec, draft §5.2 |
| `MIN_CHUNK_SIZE` | 8192 (8 KiB = TARGET / 8) | code: `target / MINIMUM_CHUNK_DIVISOR` |
| `MAX_CHUNK_SIZE` | 131072 (128 KiB = TARGET × 2) | code: `target * MAXIMUM_CHUNK_MULTIPLIER` |
| `MASK` | `0xFFFF000000000000` (16 high one-bits, so p = 2^-16 per byte) | code: `mask = (target-1) as u64; mask <<= mask.leading_zeros()` |
| Hash update | `h = (h << 1) + TABLE[b]`, 64-bit wrapping | spec |
| Table | 256 × u64 constants from `srijs/rust-gearhash` `src/table.rs` at commit `adad44e7141cfd29d898cf6e0858f50b995db286` (the `gearhash` crate's default table). The draft also gives it in Appendix B, which my fetch did not include. | spec, draft |
| Effective window | 64 bytes, because shift-by-1 on a u64 makes `h` depend only on the last 64 bytes | spec, code `HASH_WINDOW_SIZE = 64` |
| Reset | `h = 0` only when a boundary is emitted | spec |

**Algorithm, as given in the spec's pseudocode:**

```text
if len(data) < MIN_CHUNK_SIZE: emit [0, len); done
h = 0; start = 0
for i in 0..len:
  h = (h << 1) wrapping_add TABLE[data[i]]
  size = i + 1 - start
  if size < MIN_CHUNK_SIZE: continue
  if size >= MAX_CHUNK_SIZE or (h & MASK) == 0:
     emit [start, i+1); start = i+1; h = 0
if start < len: emit [start, len)
```

- **Skip-ahead optimization (does not change boundaries).** After a reset, advance up to `MIN_CHUNK_SIZE - 64 - 1` bytes before hashing. The code is `if previous_len + 64 < min { skip = min(min - previous_len - 64 - 1, n_bytes) }`. The hash at the first testable offset is the same as with no skip.
- **Determinism.** The result is independent of endianness and of SIMD. Reference test vectors live in the HF dataset `xet-team/xet-spec-reference-files`: `Electric_Vehicle_Population_Data_20250917.csv` and its `.chunks` file, plus a sample `.xorb`.
- **A trap for reimplementers.** The dedup page calls the target "64KB (configurable)", but interoperable ids require exactly the constants above.

### 1.2 Hash construction

From docs/xet/hashing, with tree grouping from draft-denis-xet-04 §6.2.2. All hashes are 32 bytes. I converted the published decimal keys to hex:

- **Chunk hash.** `BLAKE3_keyed(DATA_KEY, chunk_bytes)`, with `DATA_KEY = 6697f5775b9550de3135cbaca597181c9de421109beb2b58b4d0b04b93adf229`.
- **Internal tree node.**
  - Serialize each child as the line `"{hash_to_string(h)} : {size}\n"`, concatenated in order.
  - Hash the UTF-8 result with `BLAKE3_keyed(INTERNAL_NODE_KEY, ...)`, where `INTERNAL_NODE_KEY = 017ec5c7a5472996fd946666b48a02e65ddd536f37c76dd2f86352e64a53713f`.
  - The node's size is the sum of its children's sizes.
- **Tree grouping (aggregated hash, variable fan-out).** The constants are `MEAN_BRANCHING_FACTOR = 4`, `MIN_CHILDREN = 2` and `MAX_CHILDREN = 9`. The cut rule is `next_merge_cut`:
  - If `n <= 2`, take all.
  - Otherwise, for `i` in `2..min(9, n)`: if `u64_le(hash[24..32]) % 4 == 0`, return `i + 1`.
  - If no index qualifies, return `min(9, n)`.
  - Repeat passes until one entry remains. An empty input gives `ZERO_HASH`.
  - The HF hashing page itself does not state the grouping rule. It defers to `aggregated_hashes.rs`, and its Python sample is illustrative only (it has no return statement). The draft gives the full pseudocode.
- **Xorb hash.** The tree root over the xorb's `(chunk_hash, chunk_len)` pairs. Compression framing is excluded.
- **File hash.** `BLAKE3_keyed(32 zero bytes, root over all of the file's (chunk_hash, len) pairs)`. An empty file gets `ZERO_HASH`.
- **Term verification hash.** `BLAKE3_keyed(VERIFICATION_KEY, concat(raw 32-byte chunk hashes of the term's range))`, with `VERIFICATION_KEY = 7f1857d6ce56ed66127ff913e7a5c3f3a4cd26d5b5db49e64124987f28fb94c3`.
- **Hash string format.** This is not plain hex. Each 8-byte group is reversed, as if it were a little-endian u64 printed as 16 hex digits (docs/xet/api, "Converting hashes to strings"). The draft says the internal-node lines use this `hash_to_string` (§6.5). The hashing page says "lowercase hex". Validate against the reference files before trusting either.
- **Reference values.** The sample CSV has file hash `118a5332…aaf97` and xorb `eea25d6e…7632`, both in the string format above.

**What this means for ikam.** Xet ids depend on the chunking parameters: a file id is a tree over CDC chunks. Changing the CDC constants changes every file id. Xet therefore keeps a SHA-256 of the whole file alongside (shard `FileMetadataExt`, required for git repos) for compatibility with LFS pointers.

### 1.3 Xorbs, shards and reconstruction

**Xorb** (docs/xet/xorb):
- At most 8192 chunks, and it SHOULD hold no more than 64 MiB of uncompressed chunk data. A typical xorb has about 1024 chunks.
- No header or footer. It is a plain sequence of `[8-byte chunk header][compressed chunk]`.
- The chunk header is: version u8 = 0, compressed size u24 LE, compression type u8, uncompressed size u24 LE.
- Compression types: 0 = none, 1 = LZ4 frame, 2 = BG4 then LZ4. BG4 groups the bytes by position mod 4.
- xet-core predicts BG4 from the KL divergence of per-group popcount distributions, and falls back to storing uncompressed.
- Chunks from several files are packed into one xorb.
- Every chunk is independently decodable. This is what makes range reads cheap.

**Shard** (docs/xet/shard), the metadata file:
- Header: 32-byte tag, version 2 and footer size.
- **File info section.** Per file: a `FileDataSequenceHeader` (file hash, flags, n_entries), then n × `FileDataSequenceEntry` (xorb hash, unpacked bytes, chunk_index_start, chunk_index_end — end exclusive). These are optionally followed by `FileVerificationEntry` records (required on upload) and a `FileMetadataExt` holding the SHA-256.
- **CAS info section.** Per xorb: a `CASChunkSequenceHeader` (xorb hash, n_chunks, raw bytes, on-disk bytes), then per chunk: chunk hash, `chunk_byte_range_start` and unpacked bytes.
- **Footer.** 200 bytes: offsets, `chunk_hash_hmac_key`, creation timestamp, key expiry. The footer is omitted when uploading.
- All entries are 48 bytes. Sections end with a "bookend" entry: 32 × 0xFF followed by 16 × 0x00.

**File reconstruction** (docs/xet/file-reconstruction):
- A file is an ordered list of terms. Each term is a xorb hash plus a chunk range `[start, end)`. Ranges may repeat or interleave across xorbs.
- xet-core targets an average of about 8 chunks per term.
- The dedup page asks implementations to keep long contiguous runs: for example, reference a dedup match only if it covers at least 8 chunks, or aim for an average contiguous run of at least 1 MB. This limits fragmentation.

**Partial reads:**
- `GET /v2/reconstructions/{file_id}` accepts `Range: bytes=a-b`.
- The response includes `offset_into_first_range`, `terms` and `xorbs` (v1 used `fetch_info`).
- Clients fetch xorb byte ranges from pre-signed URLs with HTTP Range requests, trim the first and last terms, and coalesce adjacent ranges. `chunk_byte_range_start` lets them seek inside a xorb without decompressing earlier chunks.
- A range starting past the end of the file returns 416.

### 1.4 Dedup tiers and scope

docs/xet/deduplication defines three tiers:
1. **Session dedup:** an in-memory table for the current upload.
2. **Cached shard dedup:** a local shard cache, persistent across sessions. `HF_XET_SHARD_CACHE_SIZE_LIMIT` defaults to 16 GB, which covers roughly 1000× that much deduplicated data.
3. **Global dedup API:** `GET /v1/chunks/default-merkledb/{hash}`.
   - Only "key" chunks are eligible: the first chunk of every file, plus any chunk whose `u64_le(hash[24..32]) % 1024 == 0` (about 0.1% of chunks, per the chunks-to-blocks blog). The spec recommends at most one query per ~4 MB of data.
   - The response is a shard covering the xorbs near that chunk. Its chunk hashes are replaced by `BLAKE3_keyed(hmac_key, chunk_hash)`, with the key and an expiry in the footer.
   - The client keys its own chunk hashes and searches for matches.
   - Raw hashes are never sent to clients, so a client can match only chunks it already holds. Uploads that reference xorbs from an expired shard may be rejected.

The scope is the entire Xet system: "across all users and repositories". The `from-chunks-to-blocks` and `migrating-the-hub-to-xet` posts confirm global dedup across the Hub. The Hub charges storage by logical size, not deduplicated size. The stated reasons: since dedup is global, there is "no transparent way to assign ownership of shared content". Enterprise plans get dedup-based billing (docs/hub/storage-buckets).

### 1.5 Does global dedup leak information? Yes, and the draft says so

draft-denis-xet-03 §14:

- **§14.3, Global Deduplication Privacy.** Keyed hashes "prevent enumeration attacks". Raw hashes are never revealed. Keys rotate, and shard expiry limits how long a match stays useful.
- **§14.4.1, Repository-level access control.** Access is enforced per repo or file, not per xorb or chunk. The reconstruction API "MUST verify that the requesting user has access to the file before returning pre-signed URLs".
- **§14.4.3, Cross-repository dedup.** An upload to a public repo may dedup against gated content. The draft calls this "a storage optimization, not an access bypass": download ACLs still apply.
- **§14.4.4, Privacy implications.** Dedup queries reveal **whether a chunk exists** (200 vs 404), though not which repository holds it. Key rotation limits correlation over time. Operators may exclude highly sensitive content from the global index.

Background literature, which the Xet docs do not cite:

- **Confirmation-of-a-file and learn-the-remaining-information attacks on convergent dedup.** Discovered by Drew Perttula and Brian Warner in March 2008 (tahoe-lafs.org). An attacker who knows most of a file can brute-force the unknown fields and confirm each guess through dedup. With Xet's eligibility rule, the first chunk of every file is always queryable, so a known-prefix template with a low-entropy secret inside the first 64 KiB is exactly this shape. The mitigation is the Tahoe "convergence secret": key the dedup or id derivation with a secret, so only holders of the secret converge. A per-user secret keeps dedup within that user's own uploads.
- **Harnik, Pinkas and Shulman-Peleg (IEEE S&P 2010).** Client-side dedup is a side channel: file confirmation, learning contents, and a covert channel. I cite this through the RARE paper (Pooranian et al., 2018), which summarizes it and gives the randomized-threshold countermeasure.
- **Halevi et al., "Proofs of Ownership" (ePrint 2011/207, CCS 2011).** If a short hash stands in for a file, "an attacker who knows the hash signature of a file can convince the storage service that it owns that file". Xet's design (raw hashes never revealed, keyed match, verification entries) is a lightweight answer to this. It holds only while chunk hashes stay secret. Anyone with read access can obtain them, for example from `/v2/file-chunk-hashes/{file_id}` or from published `.chunks` files.
- **CDC chunk lengths are a fingerprint.** "Breaking and Fixing Content-Defined Chunking" (Truong, Merz, Scarlata, Günther, Paterson; ePrint 2025/558) recovers the keys of the keyed-CDC schemes in Borg, Bupstash, Duplicacy, Restic and Tarsnap. It concludes they "fail to protect against fingerprinting attacks" that "exploit chunk length patterns". A companion paper is Alexeev, Percival and Zhang, ePrint 2025/532. Xet's CDC is unkeyed, so its boundaries are a public function of the content.

### 1.6 Git integration

- **Pointer files.** The repo keeps standard Git LFS pointers (`version` / `oid sha256:` / `size`). The Xet hash appears only in the web UI (docs/hub/xet/legacy-git-lfs).
- **Upload from non-Xet clients.** Legacy clients upload through LFS, and a background job migrates the files to Xet. LFS and Xet files can coexist in one repo.
- **Download for non-Xet clients.** The "Git LFS Bridge" reconstructs the file server-side and returns one pre-signed URL (migrating-the-hub-to-xet).
- **git-xet.** Described in the spec index as "a git LFS custom transfer agent". Install with `git xet install`, then use plain `git add`, `git commit`, `git push` (using-xet-storage). I could not read the git_xet README: github.com refused the fetch under robots rules.
- **File id lookup.** The Xet file id comes from the `X-Xet-Hash` header on the `resolve` URL. The client must not follow the 302 redirect (docs/xet/file-id).
- **Tokens.** Tokens are scoped to repo, ref and read or write: `GET /api/{type}s/{repo}/xet-{read|write}-token/{rev}`. They are time-limited and should be refreshed 30 s before `exp` (docs/xet/auth).
- **Storage Buckets.** These are non-versioned, mutable and Xet-backed. A server-side `hf buckets cp` from a repo or bucket into a bucket moves only content hashes. It needs read access on the source and write access on the destination, both in the same region (docs/hub/storage-buckets).

### 1.7 Published numbers

| Workload | Result | Source |
|---|---|---|
| CORD-19, 50 incremental updates | 3.52 GB on Xet vs 8.9 GB on LFS | from-files-to-chunks, Nov 2024 |
| Fine-tunes and checkpoints | 30–85% dedup | from-files-to-chunks, Nov 2024 |
| gpt2 safetensors, 2 versions | 645 MB vs 1.2 GB; the post says 53%, the table works out to about 46% | from-files-to-chunks, Nov 2024 |
| bartowski/gemma-2-9b-it-GGUF, 29 quantizations | 191 GB stored as 1,515 blocks, about 97 GB | from-chunks-to-blocks, Feb 2025 |
| Parquet with `use_content_defined_chunking=True` | Upload transfer for inserted rows fell from 89.8 MB to 6.00 MB, and for deleted rows from 78.2 MB to 7.57 MB. Snappy-compressed dedup ratio went from about 92–95% to about 52–55% (deduped size / total size). | parquet-cdc, Jul 2025 |
| Migration scale | 500k repos and 20 PB within about 6 months | migrating-the-hub-to-xet, Jul 2025 |

No overall Hub-wide dedup ratio is published.

---

## 2. Other systems

### 2.1 git-lfs

- **Chunking and dedup.** None. The unit is the whole file, addressed by SHA-256.
- **Versioning.** Git itself. A pointer file stands in for the content.
- **Pointer spec.**
  - UTF-8, `key value\n` lines, under 1024 bytes.
  - `version` comes first and the other keys follow in alphabetical order. Parsers must preserve unknown keys.
  - The oid is `sha256:<lowercase hex>`.
  - Local cache path: `.git/lfs/objects/OID[0:2]/OID[2:4]/OID`.

  ```
  version https://git-lfs.github.com/spec/v1
  oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393
  size 12345
  ```

- **Batch API.**
  - `POST <lfs-url>/objects/batch` with `{operation: upload|download, transfers: [...], ref: {name}, objects: [{oid, size}], hash_algo}`.
  - The response lists per-object `actions` (`upload`, `download` or `verify`, each with `href`, `header`, `expires_in`).
  - An object the server already has gets no `actions`.
  - Per-object errors are 404, 409, 410 and 422.
  - Custom transfer adapters are negotiated through `transfers`. git-xet uses this mechanism.
- **Partial reads.** Not in the protocol, beyond what HTTP offers on the `href`.
- **Access control.** Per repo, through the git host. The optional `ref` lets a server apply refspec-based write rules. The spec's example: a contributor may write only to `refs/heads/contrib`.

### 2.2 DVC (the closest match for build specs)

- **Chunking and dedup.** Whole-file MD5. The cache lives at `.dvc/cache/files/md5/ab/cdef…`. A directory becomes a `.dir` JSON manifest of `[{md5, relpath}]`. There is no sub-file dedup.
- **Versioning.** Git versions the small metadata files: `.dvc`, `dvc.yaml`, `dvc.lock`. Remotes such as S3 or GCS hold the content-addressed blobs.
- **Spec (`dvc.yaml`).** Stages have the following fields:
  - `cmd` (required)
  - `deps`
  - `params` (keys from `params.yaml`, `file.yaml: [keys]`, or a whole file with `file.json:`)
  - `outs`, with sub-fields `cache`, `persist`, `remote`, `push`
  - `metrics`, `plots`
  - `wdir`, `frozen`, `always_changed`, `desc`, `meta`

  Templating:
  - `vars` imports files or inline values. Values loaded through `vars` are *not* tracked as params.
  - `${param.key}` interpolation.
  - `foreach`/`do` and `matrix` generate stages, named with `@` suffixes.

  ```yaml
  stages:
    transpose:
      cmd: ./trans.r rows.txt > columns.txt
      deps: [rows.txt]
      outs: [columns.txt]
  ```

- **Lock (`dvc.lock`).** Machine-generated. It carries `schema: '2.0'` and, per stage, the resolved `cmd`, `deps` with `md5` (and size), `params` with their **values** grouped by file, and `outs` with hashes. Templated values appear resolved, and `foreach`/`matrix` stages are expanded.

  ```yaml
  schema: '2.0'
  stages:
    features:
      cmd: jupyter nbconvert --execute featurize.ipynb
      deps:
        - path: data/clean
          md5: d8b874c5fa18c32b2d67f73606a1be60
  ```

- **Memoization.** `dvc repro` reruns only stages whose locked hashes changed. The **run-cache** (`.dvc/cache/runs`) is keyed by a hash of dependency contents, param values and the literal command. It stores a copy of the resulting lock entry and assumes the command is deterministic.
- **Cross-repo references (`dvc import`).** The `.dvc` file records the source and the pinned commit:

  ```yaml
  deps:
  - path: use-cases/cats-dogs
    repo:
      url: git@github.com:treeverse/dataset-registry.git
      rev: cats-dogs-v1        # what the user asked for (branch/tag/commit), optional
      rev_lock: 0547f5883fb18e523e35578e2f0d19648c8f2d5c   # what it resolved to
  ```

  - `dvc update` moves `rev_lock` when `rev` is a branch or tag. It is a no-op when `rev` is a commit.
  - `--no-exec` and `--no-download` record the reference without fetching the data.
  - `dvc repro` never updates imports.
- **Access control.** None in DVC itself. Access is whatever the git host and the cloud remote's credentials allow. Imports need every repo in the chain, and each one's default remote, to be reachable. `--remote-config` can be stored in the `.dvc` file, and `--config` keeps secrets in a git-ignored file.

### 2.3 lakeFS

- **Chunking and dedup.** None. Objects are immutable files in the user's own object store under generated `data/` paths. Unchanged objects are shared across versions because their physical addresses are reused. There is no content-based dedup across different objects.
- **Versioning.**
  - A commit is a set of contiguous, non-overlapping SSTables ("ranges") plus a "meta-range" listing them: a two-level Merkle tree.
  - A commit reuses every range except the ones holding changed keys.
  - The commit id is a digest of the commit's contents.
  - A branch is a pointer plus staged changes, so creating one is zero-copy.
  - Merge is three-way and works **on whole files**. The `source-wins` / `dest-wins` strategy applies to the whole merge.
- **Partial reads.** Delegated to the object store.
- **Access control (RBAC; lakeFS Cloud and Enterprise only).**
  - IAM-like JSON policies of the form `{statement: [{action, effect: allow|deny, resource, condition}]}`. Deny wins.
  - ARNs: `arn:lakefs:fs:::repository/{repo}`, `…/branch/{branch}`, `…/object/{key}`, `…/tag/…`.
  - Wildcards `*` and `?`, plus a `${user}` substitution.
  - Conditions: `IpAddress` and `StringLike`.

### 2.4 Oxen (oxen.ai, Rust, Apache-2.0)

- **Chunking and dedup.**
  - "File chunk deduplication" with chunks of about 16 KB, stored by content hash in `.oxen/versions`, with a per-file index from chunk index to chunk hash.
  - The docs do not say whether boundaries are fixed or content-defined, and they do not name the hash.
  - The merkle-tree page calls file chunks "not yet implemented, but scoped out", so the two docs pages disagree.
- **Versioning.**
  - A Merkle tree of Commit → Dir → VNode → File nodes.
  - A directory's files are bucketed into VNodes by a hash of the file path. The default is about 10,000 entries per VNode, which the docs call "a good compromise".
  - Adding a file copies only one VNode plus its ancestors, so "storage grows logarithmically with the number of files".
  - Nodes are global to the repo and shared between commits.
- **Partial reads.** Not documented. Oxen can index and query CSV, Parquet and JSONL directly.
- **Access control.** Through OxenHub or a self-hosted `oxen-server`. The docs I read give no details.

### 2.5 Lance and LanceDB

- **Chunking and dedup.** None. Lance is a columnar format, not a CAS.
- **Versioning.**
  - A dataset is `data/*.lance` + `_versions/*.manifest` + `_deletions/` + `_indices/` + `_transactions/`.
  - Each version has an immutable manifest: schema, fragment list, version number, reader and writer feature flags, `base_paths`, branch name, and transaction file.
  - A fragment is a horizontal partition: several data files, one per column group, plus at most one deletion file per version. Deletion files are an Arrow array for sparse deletes or a Roaring bitmap for dense ones.
  - Commits are MVCC with put-if-not-exists, and conflicting transactions are rejected. On S3, which lacks put-if-not-exists, an external lock can be configured.
  - **Multi-base `base_paths`** let a manifest point at files in other locations. This is the mechanism behind shallow clones and imported files without copying.
  - Branches are writable forks, and tags pin versions against cleanup.
  - Readers and writers must refuse to operate on manifests with **unknown feature flags**.
- **Partial reads.** The best of these systems. The format aims for at most two reads to reach any value. A page table records position and length per column and batch, and row ids are `(fragment_id u32, local_row u32)`.
- **Access control.** Not part of the format.

### 2.6 Dolt

- **Chunking and dedup.**
  - Prolly trees: probabilistic B-trees whose node boundaries depend on content.
  - Nodes are about 4 KB on average and stored in a content-addressed block store.
  - The newer chunker hashes **only the key** and makes the boundary probability depend on the current chunk size: `(CDF(end) - CDF(start)) / (1 - CDF(start))`. This keeps sizes roughly normal around the target and avoids the huge chunks that rolling hashes produce on sorted or low-entropy input.
  - The documents I read do not name the hash function.
- **Versioning.**
  - A commit stores the whole database value (table name → schema and row prolly tree) and its parents.
  - Prolly trees are history-independent: the same set of keys gives the same tree in any insert order.
  - Structural sharing means the smallest edit costs about 4 KB × tree depth.
  - Diff cost scales with the size of the change, not the data.
  - Merges are **cell-wise**. Changes to different tables or columns do not conflict, and a merge has at most two parents.
- **Partial reads.** Native: SQL over the tree.
- **Access control.**
  - MySQL-style users and grants, plus `dolt_branch_control (database, branch, user, host, permissions ∈ {admin, write, merge, read})` with LIKE patterns. The longest match wins.
  - `dolt_branch_namespace_control` controls who may create which branch names.
  - These checks apply only through `dolt sql-server`; the local CLI bypasses them. By default everyone can write.
  - A separate `merge` permission, distinct from `write`, is a useful idea.

### 2.7 IPFS

- **Chunking and dedup.**
  - UnixFS splits files into blocks of "typically 256KiB-1MiB".
  - In boxo, `DefaultBlockSize = 262144` (fixed size), and the chunker string can be `size-N`, `rabin-min-avg-max` or `buzhash`. `ChunkSizeLimit` is 2,096,896.
  - Dedup is per block and network-wide.
- **Versioning.** None natively. Content is an immutable Merkle DAG, and IPNS adds mutable names.
- **References.** A CID = multibase + version + multicodec + multihash (default sha2-256). CIDv0 is base58 and starts with `Qm…`; CIDv1 defaults to base32 (`bafy…`).
  - **The same file can have different CIDs.** The CID depends on chunk size, DAG layout (balanced or trickle), codec, CID version and hash function. The multihash is the hash of the root block, not of the file bytes. Only single-block raw leaves equal a direct content hash.
- **Partial reads.** A balanced DAG allows random access into large files.
- **Access control.** None. "All traffic on IPFS is public … unless they're encrypted." Anyone holding a CID can fetch the content. DHT announcements reveal which node provides which CID. The mitigations are encrypting the content or running a private network.

### 2.8 Nix: derivations and flake.lock

- **A derivation** is "a specification for running an executable on precisely defined input". Its fields are name, `inputs` (all must be declared explicitly), outputs, system, builder, args, env and optional structured attributes. It is identified by its own store path (`.drv`). A deriving path is either a constant store path or `drvPath^output`.
- **Output addressing.** Outputs are either input-addressed (paths come from the inputs, so the build must be pure) or content-addressed. A content-addressed output is fixed (hash declared in advance; the only way impure fetches are allowed) or floating.
- **`flake.lock`.** UTF-8 JSON with `{version: 7, root, nodes}`.
  - Each non-root node has `inputs`, `original` (as written in flake.nix), `locked` (`type`, `owner`, `repo`, `rev`, `lastModified`, `narHash` in SRI form) and `flake: bool`.
  - `follows` makes inputs share a dependency.
  - If the lock is up to date, Nix does not read dependencies' own lock files.
  - Reference URL forms: `github:owner/repo/ref`, `git+https://…?ref=…&rev=…`, `path:./dir`, `tarball+https://…`, plus an optional `narHash` attribute.

### 2.9 Bazel

- **Remote cache.** Two stores: an **action cache** (action hash → action-result metadata) and a **CAS** of outputs keyed by SHA-256 (over HTTP: `/ac/` and `/cas/`).
- **What feeds the action.** Inputs, output names, command line and env. Only env variables allow-listed with `--action_env` enter the action definition.
- **REAPI fields.** `Action` carries `command_digest`, `input_root_digest` (a Merkle tree of `Directory` messages), `timeout`, `do_not_cache`, **`salt`** and `platform`. Requests carry an `instance_name`. I could confirm the field names from the pkg.go.dev index, but not their doc comments.
- **Hermeticity.** Identical outputs come from isolating the build from the host. Bazel does not track tools outside the workspace, so two machines with different compilers can share a wrong cache hit.
- **Trust.** "You may want only your CI system to be able to write to the remote cache." Ordinary users can be made read-only. A poisoned cache has to be cleared.
- **CDC in REAPI.** REAPI recently added `SplitBlob` / `SpliceBlob` for content-defined chunking of large blobs. BuildBuddy (blog, May 2026) chunks blobs larger than 2 MiB and reports about 40% less upload and 20–40% overall savings. The blog does not state the algorithm parameters.

---

## 3. Comparison matrix

| System | Chunking (method / sizes) | Dedup unit / scope | Versioning model | Partial reads | References / specs / locks | Cross-repo access and sharing |
|---|---|---|---|---|---|---|
| **Xet** | Gear CDC; min 8 KiB, target 64 KiB, max 128 KiB | 64 KiB chunk; **global**, all users and repos | Delegated to git (LFS pointers) or none (Buckets) | Yes: byte-Range reconstruction, per-chunk offsets | LFS pointer (sha256) in git; Xet file id via `X-Xet-Hash` | Per repo and ref tokens; ACL checked per file, not per xorb; hash-only server-side copy needs read on source + write on destination |
| **git-lfs** | none | whole file, per server | git | Only via HTTP on the href | Pointer file `version` / `oid` / `size` | Per repo; optional ref-based write rules |
| **DVC** | none | whole file (MD5), per remote | git for metadata | no | `dvc.yaml` + `params.yaml` → `dvc.lock`; import `rev` / `rev_lock` | Whatever git and remote credentials allow |
| **lakeFS** | none | whole object, per repo (address reuse) | SSTable ranges + meta-range, commit = digest, zero-copy branches | Via the object store | Commit ids, refs, `~N` expressions | IAM-style RBAC on repo, branch and object ARNs (Enterprise) |
| **Oxen** | ~16 KB chunks (CDC not stated) | chunk, per repo | Merkle tree with VNodes (~10k entries) | not stated | Commit hashes | OxenHub or self-hosted server |
| **Lance** | none (columnar pages) | none | Manifest per version; fragments; deletion files; branches and tags; multi-base | **Excellent** (≤2 reads) | Version number, tag, branch; `base_paths` | Not in the format |
| **Dolt** | Prolly tree, ~4 KB nodes, key-hash with size-aware CDF | node, per database | Commit = DB value; history-independent; cell-wise merge | Native (SQL) | Commits, branches | SQL grants + branch_control (admin / write / merge) |
| **IPFS** | fixed 256 KiB default; Rabin or buzhash optional | block, network-wide | none (IPNS for names) | Yes (balanced DAG) | CID (multihash + codec); layout-dependent | None; public unless encrypted |
| **Nix** | n/a | store path | Lock graph | n/a | flake.nix + flake.lock (`original` / `locked`, narHash) | Binary-cache trust (not reviewed) |
| **Bazel** | n/a (REAPI CDC for large blobs, newer) | CAS blob | n/a | n/a | Action digest (command + input-root Merkle + salt) | `instance_name`; only CI writes the cache |

### Against ikam (as described)

- **Identity.** ikam ids are BLAKE3 of content, and the planner chooses an encoding per object afterwards. The id is presumably independent of the encoding, which makes it stronger than IPFS CIDs (which depend on layout) or Xet file ids (which depend on CDC parameters). Keep it that way.
- **Sub-file dedup.** ikam's near-duplicate deltas, slices/templates and zip/PDF expansion target redundancy that Xet's 64 KiB CDC misses: small or shifted edits inside compressed containers, and shared spans. Xet's 64 KiB chunks miss redundancy below that size. ikam's 64 KiB solid groups compress better but make random access worse than Xet's independently decodable chunks or Lance's page table.
- **Versioning.** ikam already has commits, refs, trees and graphs: closer to Dolt or Oxen than to Xet or DVC, which defer versioning to git. Dolt's prolly trees and Oxen's VNodes are the relevant techniques for keeping large trees and record sets cheap to version and diff.
- **Derivations.** ikam's ledger (function + inputs → output, memoized, with provenance) corresponds to DVC's run-cache, Nix derivations and Bazel's action cache. What ikam lacks is a declared spec/lock layer on top. That is the build-spec feature.
- **Sharing.** ikam's scopes (path, section, fragments, records, graph) are finer than anything reviewed. lakeFS stops at object prefixes, Dolt at branches, and Xet at repo/ref. Dolt cell-wise merge is the closest analogue to fragment- or record-level merge.

---

## 4. Answers to the specific questions

### Q1. Should a spec have a separate lock? Yes.

DVC (`dvc.yaml` → `dvc.lock`) and Nix (`flake.nix` → `flake.lock`) both separate *intent* from *resolution*. Both say the lock is machine-written ("Avoid editing these files"). The split gives you:

- **Reproducibility without freezing intent.** A spec says `corpus: tickets@main`. The lock says `commit X`, `content id Y`, `size Z`. `ikam spec update` advances the lock (DVC `update` / `nix flake update`). `ikam build` without update reuses it.
- **Cheap staleness checks.** Compare the locked content ids to the current resolution without reading the data. This is DVC's `repro` model. Nix does not even read dependency lock files when the root lock is up to date.
- **A clean memoization key.** The ledger key should be computed from the *lock*: resolved ids and param values, as in dvc.lock and the run-cache. It should not come from the spec text.
- **Templates resolve into the lock.** A template is a spec with unbound `vars` or params. DVC writes templated values resolved and `foreach`/`matrix` stages expanded into the lock.

**Recommendation.** Store the spec and its lock as two ikam artifacts. The lock references the spec by content id, and the commit pairs them, so a commit always contains a consistent (spec, lock) pair. Record param *values* in the lock, not only their hash (DVC does this), so that diffs are readable.

### Q2. How should a reference name its source?

Copy flake.lock's `original` / `locked` pair, which DVC's `rev` / `rev_lock` also implies. A reference is written in the spec with whatever indirection the author wants, and the lock always resolves it to immutable coordinates:

```toml
# spec (author-facing)
[inputs.tickets]
from = "ikam://corpora/support-tickets/data/2026/*.jsonl"   # remote alias / project / path
ref  = "main"                                              # branch, tag, or commit (optional)
scope = "records"                                          # which share scope is requested

[inputs.weights]
id = "blake3:7f1c…"      # fixed input: a content id alone (Nix fixed-output analogue)

# lock (machine-written)
[inputs.tickets]
original = { remote = "corpora", project = "support-tickets", path = "data/2026/*.jsonl", ref = "main" }
locked   = { host = "<host-id>", project_id = "<stable project id>", commit = "blake3:…",
             tree = "blake3:…", content = "blake3:…", size = 123456789, grant = "<share id>" }
```

- **Always lock a content id.** This is the only coordinate that survives a project rename, a moved alias or a changed host. `commit` and `path` are kept as provenance, and so that update knows where to look.
- **Allow pure content-id references** (`id = blake3:…`). Use them for fixed inputs where the source location does not matter, such as model weights. This is the analogue of Nix fixed-output and DVC deps locked by md5.
- **Remote aliases are local configuration.** In a git remote or a Nix registry, aliases resolve differently per machine. The lock therefore records a stable host id and project id, not just the alias.
- **Record the grant or share id under which access was obtained.** A later rebuild can then re-check authorization, and provenance says *why* the builder could read the data.
- **Use an internal-path grammar like Nix flake references:** `github:owner/repo/ref` maps naturally to `ikam:<alias>/<project>/<path>?ref=…&rev=…`. Do not invent a pointer file in the LFS style: an LFS pointer carries only a sha256 and a size, and no provenance.

### Q3. Does Xet's global chunk dedup leak information across users? Yes, and the spec says so

Xet's spec states that dedup queries reveal whether a chunk exists (draft §14.4.4). The HMAC scheme only prevents enumeration of other users' hashes (§14.3). The first chunk of every file is always queryable, which is the classic confirmation-of-a-file and learn-the-remaining-information setup (Tahoe-LAFS, 2008; Harnik et al., 2010). Separately, unkeyed CDC makes chunk-length patterns a fingerprint of content (ePrint 2025/558). Xet's mitigations are key rotation, rate limits, and operators optionally excluding sensitive content from the global index. HF also bills by logical size, so quotas do not reveal sharing.

**How ikam should scope dedup on a multi-project host:**

1. **The project is the default dedup domain.** No API, timing, quota or "skip upload" response should tell a client whether bytes exist outside the projects it can read. Client-side "do you already have X?" checks (git-lfs batch "no actions", Xet `/v1/chunks`) should answer only within the caller's readable scope.
2. **Physical sharing across projects is allowed only where the client cannot observe it.** The host may store identical bytes once across tenants if every upload is accepted, and accounted, as if it were new, and if no client-visible response changes. HF does exactly this with logical-size billing. Encodings that depend on other tenants' data are a subtler leak: trained zstd dictionaries and near-duplicate deltas against another tenant's object. Compressed sizes or decode timing could reveal a near-match. Train dictionaries per dedup domain, and take delta bases only from the same domain.
3. **Opt-in shared pools.** For public corpora and models, define a "pool" dedup domain that projects explicitly join. This is Tahoe's convergence-secret idea: the dedup domain key is `derive_key("ikam dedup v1", domain_secret)`, and projects that share the secret converge. Cross-domain convergence is impossible by construction.
4. **Authorize reads by reachability, never by id.** Xet checks access per file before handing out xorb URLs (§14.4.1). Knowing a content id or chunk hash must never be enough to read it (the proof-of-ownership problem, ePrint 2011/207). A read by id succeeds only if the id is reachable from a ref inside a scope the caller is granted.
5. **Importing or merging a share is a hash-only copy plus provenance,** as with HF `hf buckets cp`, which needs read on the source and write on the destination. The imported objects enter the destination's dedup domain only by the explicit act of importing.

### Q4. Exact Xet CDC parameters for reimplementation

See §1.1 and §1.2. In short:

- **Chunking:** Gear table from `rust-gearhash` (default table); `h = (h<<1) + T[b]` with wrapping; `MASK = 0xFFFF000000000000`; min 8192, max 131072 (forced), target 65536; reset `h = 0` at each boundary; a file shorter than 8192 bytes is one chunk.
- **Hashes:** chunk id `BLAKE3_keyed(6697f577…f229, bytes)`; node `BLAKE3_keyed(017ec5c7…713f, lines "hex : size\n")`; fan-out cut where `u64_le(h[24..32]) % 4 == 0` from the 3rd child, capped at 9; file id `BLAKE3_keyed(zero key, root)`.
- **Validation:** check against the `.chunks` reference file in `xet-team/xet-spec-reference-files`.
- **For dedup measurement:** also implement the global-eligibility rule (first chunk, or `u64_le(h[24..32]) % 1024 == 0`) and the fragmentation heuristics (minimum dedup run of 8 chunks, or ≥1 MB average contiguous run). Otherwise ikam-vs-Xet numbers will overstate what Xet achieves in practice.

**Proposed experiment** (E512 ran a first version of arms A and C, with this note's chunk sizes, a different gear table, per-chunk zstd 3 in place of LZ4, and ideal dedup; B and D are not run):

- *Hypothesis:* on ikam's corpora, ikam's planner (dict-zstd + solid groups + deltas + slices) stores fewer bytes than Xet-style CDC + LZ4/BG4. Xet-style CDC may still win on cross-version dedup of large binaries such as safetensors and GGUF.
- *Arms:*
  - A. Xet exact: CDC + LZ4/BG4 per chunk, with ideal global dedup.
  - B. Xet realistic: A plus eligibility sampling and the min-run-8 rule.
  - C. ikam planner as is.
  - D. ikam planner with CDC pre-splitting of objects over N MiB.
- *Metrics:* stored bytes, upload bytes per new version, random-read latency for 4 KiB at a random offset, and decode CPU.
- *Controls:* report per dedup domain, both per-project and pooled, to quantify what the isolation in Q3 costs.

---

## 5. Recommendations for ikam

Ranked. Each item names what to borrow and the source.

1. **Split spec from lock.** Store both, versioned in ikam. The lock records resolved content ids, sizes, commits and param values. Updates are explicit; builds are reproducible from the lock. *Sources: DVC dvc.yaml/dvc.lock; Nix flake.lock.*
2. **References as an `original` + `locked` pair.** `original` is alias/project/path@ref plus scope. `locked` is host id, project id, commit, tree, content id, size and grant id. Also allow bare `blake3:` id references for fixed inputs. Updates follow branch and tag refs; commit pins stay put. *Sources: flake.lock nodes; DVC import `rev` / `rev_lock` and `dvc update`; Nix fixed-output derivations.*
3. **A Bazel-style memo key for the ledger.**
   - key = BLAKE3(function identity, as the content id of its code/build, version and platform + canonical Merkle digest of all resolved inputs + resolved param values + allow-listed env + salt).
   - Only declared inputs are visible to the function: hermeticity, as in Nix's "all inputs explicitly collected".
   - A `salt` or namespace lets you invalidate poisoned results wholesale.
   - *Sources: REAPI `Action` (command_digest, input_root_digest, salt); bazel.build remote caching and hermeticity; Nix derivations; DVC run-cache.*
4. **Track params at key granularity.** A stage declares which parameter keys it depends on (`train.lr`), so changing an unrelated key does not invalidate it. Template variables (`vars`) are distinct from tracked params. Templates are specs with unbound vars plus `foreach`/`matrix` expansion, and the lock stores everything fully expanded. *Source: DVC params, vars, foreach/matrix and lock expansion.*
5. **Per-project dedup by default; opt-in pools; no existence oracle.**
   - Dedup and encoding contexts (zstd dictionaries, delta bases, slice/template spans) stay within a dedup domain derived from a domain secret.
   - Cross-domain physical sharing happens only server-side, with logical-size accounting.
   - *Sources: draft-denis-xet §14.3–14.4; Tahoe-LAFS convergence secret; Harnik et al. / RARE; HF logical-size billing (migrating-the-hub-to-xet).*
6. **Authorize by reachability, never by possession of an id. Make share import a hash-only copy with provenance.**
   - Every read is checked against a granted scope at a ref, the way Xet checks the file before issuing xorb URLs.
   - Importing a share requires read on the source scope and write on the destination. It copies ids and records (source project, commit, scope, grant) in the ledger.
   - *Sources: draft §14.4.1; HF Storage Buckets server-side copy; proofs of ownership (ePrint 2011/207).*
7. **Fine-grained, pattern-based grants with a separate `merge` right.**
   - Model grants as `(project, ref-pattern, scope-pattern, principal) → {read, write, merge, admin}`.
   - When patterns overlap, the longest match wins; deny overrides allow.
   - Enforce grants on every path, including local tools when they talk to the host. Dolt's CLI bypasses its own checks, and ikam should not repeat that.
   - *Sources: Dolt branch_control; lakeFS RBAC ARNs; git-lfs ref-scoped writes.*
8. **Keep ids independent of encoding and chunking. Domain-separate hash kinds. Version the format with feature flags.**
   - Never let planner choices (dictionary, grouping, delta base, CDC parameters) change an object's id. IPFS CIDs change with chunker and layout; Xet file ids change with CDC parameters.
   - Use BLAKE3 `derive_key` contexts per object kind: blob, tree, commit, spec, lock, ledger entry. Xet uses distinct keys for chunk, internal node, file and verification hashes.
   - Specs, locks and manifests should carry required reader/writer feature flags, and tools should refuse unknown ones.
   - *Sources: IPFS content-addressing docs; Xet hashing; Lance manifest feature flags.*

Also worth borrowing:

- **Random-access index over solid groups and deltas.** Xet keeps every chunk independently decodable, with a `chunk_byte_range_start` per chunk. Lance needs at most two reads per value, using a page table. Fragmentation guards (a minimum run of 8 chunks or ≥1 MB, about 8 chunks per term) suggest capping delta chain depth and preferring contiguous runs. *Sources: Xet xorb, shard and reconstruction docs; Lance format.*
- **History-independent, structurally shared trees** for large record sets, graph indexes and db views: Dolt-style prolly trees with key-hash boundaries and a size-aware cut probability, or Oxen VNode bucketing for huge directories. These make diff cost O(changes) and give the same id for the same content regardless of insert order. *Sources: Dolt prolly-tree posts; Oxen merkle tree docs.*
- **Interop exports.** Optionally compute a SHA-256 for LFS and HF compatibility, as Xet does with `FileMetadataExt`. An "LFS bridge"-style endpoint can serve plain HTTP downloads of reconstructed objects to non-ikam clients. *Sources: Xet shard format; migrating-the-hub-to-xet.*

### Things not to borrow

- **Global, cross-tenant dedup with a client-queryable existence API** (Xet's `/v1/chunks`). It leaks chunk existence by design, and the keyed-shard scheme only stops enumeration.
- **Layout-dependent ids** (IPFS CIDs, Xet file ids). They break locks and memo keys whenever an encoding is retuned.
- **Whole-file dedup only** (git-lfs, DVC, lakeFS). Any edit stores a full new copy. ikam already does better.
- **Pointer files committed into a git tree as the reference format** (LFS). A pointer has only an oid and size, with no source, commit or grant. Use the `original` / `locked` lock entries instead.
- **Merging whole objects with a single strategy for the entire merge** (lakeFS). ikam's fragment and record scopes allow Dolt-style per-cell or per-record merges.
- **Unkeyed CDC exposed across tenants,** if ikam ever adopts CDC. Chunk lengths fingerprint content, and the keyed-CDC schemes in Borg, Restic and Tarsnap were broken (ePrint 2025/558). Keep CDC an internal, per-domain detail.
- **Xet's sampling machinery** (key chunks at 1/1024, ~4 MB query spacing). It exists to make a global index at the 45 PB / 690-billion-chunk scale workable. A per-project or per-pool index on an ikam host can be exact.

---

## 6. Gaps and caveats

- **Merkle node hex format.** The HF hashing page says "lowercase hex". The API page and draft §6.5 define the 8-byte-group-reversed string. Verify with the reference files.
- **Lance ownership and versions.** The Lance table spec page I read is served from an individual's GitHub Pages site, which shows the `lance.org` canonical link and the "© Lance Format" footer. The `lance.readthedocs.io` page describes an older layout. The LanceDB branching blog body was not in the fetched content.
- **Oxen chunking status.** The two Oxen docs pages disagree on whether file chunking is implemented. Neither names the hash function or says whether chunking is content-defined.
- **Dolt hash function.** Not stated in the Dolt pages I read.
- **REAPI field semantics** (`salt`, `instance_name`). Confirmed by name only, from the pkg.go.dev symbol index. I could not read the proto doc comments.
- **Harnik et al. 2010.** Cited through a secondary academic paper (RARE, 2018). I did not read the original.

---

## Source list (URLs actually read)

**Xet / Hugging Face**
- https://huggingface.co/docs/xet/index
- https://huggingface.co/docs/xet/chunking
- https://huggingface.co/docs/xet/hashing
- https://huggingface.co/docs/xet/xorb
- https://huggingface.co/docs/xet/shard
- https://huggingface.co/docs/xet/deduplication
- https://huggingface.co/docs/xet/file-reconstruction
- https://huggingface.co/docs/xet/api
- https://huggingface.co/docs/xet/auth
- https://huggingface.co/docs/xet/file-id
- https://www.ietf.org/ietf-ftp/internet-drafts/draft-denis-xet-05.html
- https://datatracker.ietf.org/doc/html/draft-denis-xet-04
- https://www.ietf.org/archive/id/draft-denis-xet-03.txt (Security Considerations §14)
- https://docs.rs/crate/xet-data/1.5.2/source/src/deduplication/chunking.rs
- https://github.com/huggingface/xet-core
- https://huggingface.co/docs/hub/xet/deduplication
- https://huggingface.co/docs/hub/xet/legacy-git-lfs
- https://huggingface.co/docs/hub/xet/using-xet-storage
- https://huggingface.co/docs/hub/en/storage-buckets
- https://huggingface.co/blog/from-files-to-chunks
- https://huggingface.co/blog/from-chunks-to-blocks
- https://huggingface.co/blog/migrating-the-hub-to-xet
- https://huggingface.co/blog/parquet-cdc

**git-lfs**
- https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md
- https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md

**DVC**
- https://doc.dvc.org/user-guide/project-structure/dvcyaml-files
- https://doc.dvc.org/command-reference/import
- https://doc.dvc.org/user-guide/project-structure/internal-files

**lakeFS**
- https://docs.lakefs.io/concepts/internals/
- https://community.lakefs.io/v1.80/security/rbac

**Oxen**
- https://oxen-ai.github.io/domains/merkle_trees.html
- https://oxen-ai.github.io/optimizations/file_chunk_deduplication.html
- https://github.com/Oxen-AI/Oxen

**Lance / LanceDB**
- https://lance.readthedocs.io/en/latest/format.html
- https://jackye1995.github.io/lance/format/table/
- https://lancedb.github.io/lance/format
- https://docs.lancedb.com/lance
- https://docs.lancedb.com/tables/branching

**Dolt**
- https://dolthub.com/blog/2024-03-03-prolly-trees
- https://dolthub.com/blog/2022-06-27-prolly-chunker
- https://dolthub.com/blog/2020-05-13-dolt-commit-graph-and-structural-sharing/
- https://dolthub.com/docs/concepts/dolt/git/merge
- https://dolthub.com/docs/sql-reference/server/branch-permissions

**IPFS**
- https://docs.ipfs.tech/concepts/content-addressing/
- https://pkg.go.dev/github.com/ipfs/boxo/chunker
- https://docs.ipfs.tech/concepts/privacy-and-encryption

**Nix**
- https://nix.dev/manual/nix/2.30/store/derivation/
- https://nix.dev/manual/nix/2.28/store/derivation/outputs/
- https://nix.dev/manual/nix/2.30/command-ref/new-cli/nix3-flake

**Bazel / REAPI**
- https://bazel.build/remote/caching
- https://bazel.build/basics/hermeticity
- https://pkg.go.dev/github.com/bazelbuild/remote-apis/build/bazel/remote/execution/v2
- https://buildbuddy.io/blog/content-defined-chunking

**Dedup security**
- https://tahoe-lafs.org/hacktahoelafs/drew_perttula.html
- https://eprint.iacr.org/2011/207
- https://eprint.iacr.org/2025/558
- https://eprint.iacr.org/2025/532
- https://www.math.unipd.it/~zahra/PDF/1570421479.pdf (RARE, 2018; secondary source for Harnik et al. 2010)

**Tried and not used**
- https://github.com/huggingface/xet-core/tree/main/git_xet — refused by GitHub (robots rules); not retried by another route.
- https://www.lancedb.com/blog/branching-and-shallow-clone — article body not in the fetched content.
- dvc.org and docs.dolthub.com redirected to other hosts. I did not follow the redirects; for DVC I used doc.dvc.org URLs from search results instead.
