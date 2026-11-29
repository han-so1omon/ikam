# Binding other languages to ikam's I/O, and an MLIR path for pure subgraphs

The owner, Nov 28: "how languages might be able to bind to ikam version
of I/o, possibly using standard file or array operations and a middle
interface layer? Including maybe with mlir for some subgraphs (kind of
like Jax to xla)".

This note is E467's design. The prototypes and numbers are in
`docs/experiments/log.md` (E467); the code is `packages/ffi` (a C ABI
crate, with a C header, a C smoke test and a Python binding) and
`packages/kernel/experiments/mlir-subgraph` (the embedder chain compiled
through MLIR). Neither changes the kernel or is built by it.

## What ikam exposes today

| Surface | What a caller gets | Versions | Language reach |
|---|---|---|---|
| Kernel crate (`Repo<S>`) | put, get, `read_content`, `read_range`, trees (`edit_tree`), commits and refs, graphs (`put_graph`, `graph_range`, `graph_delta`), derivations and memo, WASM functions | every read names an id | Rust only |
| CLI (`ikam`) | put, cat, commit DIR, checkout, ls, grep, apply, ... | revisions by ref or id | anything that runs a process |
| WebDAV (`ikam serve`, `/dav/`) | a mountable folder | the working state | any program, as files |
| `db serve` (HTTP) | append, get, scan, views, search, vector search; `at=COMMIT` | read at a commit; append with `If-Head` (409 on a moved head) | any HTTP client |
| MCP server | list, read, search, write, edit, commit, history, diff, drafts | revisions incl. `work` | agents |
| WASM functions, E452 graph modules | pure functions over bytes; graph reads through three host imports | memo by `(func, args)` | anything that compiles to WASM |
| `ikam-compute` | f64 op graphs, pinned arithmetic, memo that refuses a different answer | graph and input ids | Rust only |
| `embed_graph` (E464) | embedders as graphs of stages; corpus vectors as graph derivations | graph ids, deltas | Rust only |

Missing before E467: any in-process way in from another language (no
`extern "C"` anywhere), and any array view: a tensor reaches a caller only
as bytes.

## The middle layer

Three kinds of operation, all at a version. A version is a commit id;
it never changes, so every read at it is repeatable and cacheable, and
two processes reading the same version see the same bytes without
coordinating.

1. **Files** (POSIX-like, but at a version): `resolve(rev)` to a commit,
   `lookup(version, path)` to an id and a kind (file, tree, graph),
   `list(version, path)`, `read(content, offset, len)` as pread. There is
   no open file handle: the content id is the handle, which is what makes
   it safe to share between threads, processes and languages.
2. **Writes** as a transaction on one ref: begin (remember the head),
   put and remove paths (bytes are stored at once, deduplicated as any
   ikam write), commit (a new commit over the remembered head), refused
   with a conflict when the ref moved. This is the file-system analogue
   of `db serve`'s `If-Head` and of git's compare-and-swap on refs.
3. **Arrays**: a typed, shaped view of a content, handed over as DLPack,
   so numpy, PyTorch, JAX, CuPy, TensorFlow and Julia take it without a
   copy. A view is named by `(content id, tensor name, row range)`; at a
   version it never changes, so a view id (BLAKE3 of those three) is a
   valid memo key for anything computed from it. Today the array source
   is a safetensors file (E411 cuts it at its tensors); the row-block
   fragment graphs of E466 are the second source, with row-block
   granularity (below).

Graphs are the fourth kind, planned rather than built here: nodes and
edges as records (label, target id, edges), `graph_delta` between two
versions as a list of changed nodes, and an array view over a graph of
row blocks. With them, "what changed" is a first-class answer at the
boundary: an array delta is the row blocks `graph_delta` reports.

Memo across the boundary follows the kernel's rule unchanged: a result
is keyed by `Derivation::key(func, args)` (or `graph_memo` for graph
arguments), with `args` the content or graph ids the caller read. A
binding never computes ids itself; it passes them through.

What the layer does not do: present the working state as mutable files
(WebDAV already does, and the owner's rule is not to replace a
filesystem), hide versions, or hand out pointers into the store (every
buffer is the caller's own; a store's bytes may be compressed or
derived).

## The C ABI (built: `packages/ffi`)

A separate crate (`crate-type = ["cdylib", "rlib"]`) over the kernel's
public API; `include/ikam.h` is the contract. Rules:

- Calls return a code (`IKAM_OK`, `IKAM_NOT_FOUND`, `IKAM_CONFLICT`,
  `IKAM_BAD_ARG`, `IKAM_ERR`); the message is thread-local
  (`ikam_last_error`). No panic crosses the boundary (each entry catches
  unwinding).
- Ids are 32 raw bytes. Strings are UTF-8, NUL-terminated.
- What the library hands out, the library frees: `ikam_buf_free`, or the
  DLPack tensor's deleter. The tensor's data is the buffer the kernel's
  read produced (no copy unless misaligned, counted).
- A repo handle is shareable across threads (a lock); a transaction
  belongs to one thread.
- `ikam_abi_version()` lets a binding refuse a library it does not speak.

Measured (E467): a 64-byte read costs the same through the ABI as the
kernel call itself (5.3 µs vs 5.4 µs on disk); through Python's ctypes
11-16 µs (a plain `os.pread` of a cached file is 0.4-0.5 µs). A commit
made from Python has the same id as `ikam commit` of the same files and
message. Zero-copy and the deleter are tested from Rust and from numpy.

Two kernel gaps the prototype hit:

1. **Length without rebuilding.** A range read maps through a concat
   plan, but learns the length of a whole piece by rebuilding it
   (`content_length`), so reading rows of tensor k of a safetensors file
   rebuilds tensors 0..k. Rows 0..64 of the last tensor of a 34 MB file
   fetch all 34 MB. A length in the plan fixes this (follow-up 1).
2. **Commit over an expected base.** `ikam_tx_commit` checks the ref
   against the transaction's base, then calls `Repo::commit`, whose own
   compare-and-swap is against the parent it reads. Within one process
   the lock makes this atomic; across processes a commit landing between
   the two steps would be built on by a tree made from the older base
   (follow-up 3).

## Languages on top

| Route | Cost | When |
|---|---|---|
| Python, ctypes (built: `python/ikam_ffi.py`) | no build step; about 10 µs a call | now: exploration, notebooks, bulk reads |
| Python, PyO3 or cffi module | a build per Python version; about 1 µs a call | if many small calls matter |
| Julia (`ccall`, `unsafe_wrap` over DLPack) | none | numeric work |
| R (`.Call` shim), Go (cgo), Node (N-API or koffi), Swift, Java (Panama FFM), .NET (P/Invoke) | a thin shim each over `ikam.h` | when a user asks |
| WASM component (WIT) | a second ABI | to run ikam I/O inside a sandbox |

Every binding is a thin layer over `ikam.h`; none goes into the kernel.
Tensors cross as DLPack, so a binding needs no array code of its own. A
table (records, columns) would cross as Arrow's C Data Interface, the
same idea for columns; not built.

## MLIR for pure subgraphs (prototyped: `experiments/mlir-subgraph`)

The analogy: JAX traces Python to a jaxpr, lowers it to StableHLO, and
XLA compiles and caches the program by its text and the device. For
ikam: a graph whose nodes are pure, of known kinds and static (or
symbolic) shapes is lowered to MLIR, compiled through LLVM, and the
compiled kernel is cached under an id.

Which subgraphs qualify: every node a kernel-known kind with no I/O and
no hidden state (lookup, pool, truncate, l2, `ikam-compute`'s ops), a
fixed evaluation order per node, and shapes known when compiling.
Tokenizing stays Rust (string work, not arithmetic). The first chain
was E464's `lookup -> pool(mean) -> truncate -> l2`, which E464 found
1.2-2.2x slower than a plain loop because it materializes `[n, len, 1024]`
states and truncates after the lookup.

The kernel (`kernel.mlir`): one fused loop nest per text: zero the row,
add each unmasked token's table row over the first `dims` columns only
(the truncation moves before the lookup, which mean pooling allows),
divide by the count, sum squares in column order, divide by the norm.
Written in `scf`/`memref`/`arith`/`math`, which is what `linalg` lowers
to; the production lowering would emit `linalg.generic` (gather with
`linalg.index` and `tensor.extract`, masked reduction, `tensor.extract_slice`,
`linalg.reduce`) and let MLIR fuse, which this experiment skips to
answer the two questions that decide the design first:

- **Bits.** Without fast-math the compiled kernel is bit-equal to the
  plain loop on 1,000 of 1,000 texts at 1,024, 256 and 64 dims, so its
  vectors have the plain loop's content id, in every build (llc only,
  opt -O3, host CPU). The graph's own stages (candle) agree with both on
  only 18-53% of texts (largest difference about 1e-7: candle's gemm and
  reductions add in another order). With `fastmath<fast>` the kernel
  matches neither.
- **Speed** (ms per 1,000 texts, host CPU build): 23.7 / 4.9 / 1.2 at
  1,024 / 256 / 64 dims, against the plain loop's 26.2 / 7.1 / 1.8 and
  the graph's 56.5 / 60.6 / 53.3. Compiling a kernel takes 0.17-0.19 s with opt -O3. LLVM's
  opt needs the target triple: without it its cost model sees no vector
  registers and vectorizes nothing (the first run was 1.5-5x slower).

How a compiled kernel keeps ikam's ids and memo:

- A func has a **reference order**: the exact sequence of f32 operations
  that defines its output. Any implementation that is bit-equal to the
  reference order (shown by a check, then by a tested build recipe) may
  answer the same memo key, because its outputs are the same content.
- An implementation that is not bit-equal (candle's gemm today, or
  fast-math) is a **different func**: its id includes the implementation
  (for MLIR, BLAKE3 of the kernel text, the pass pipeline, tool versions,
  triple and CPU), and a stated bound (E442's `Within` style) records how
  far it may be from the reference. Never mixing the two under one id is
  what keeps E464's "incremental root equals from-scratch root".
- The compiled kernel itself is content: its object file stored under
  that id, so a second process loads it instead of compiling.

What the graph representation needs for this: each node's kind and
parameters (there), its input and output dtypes and shapes (implicit
today in the stage code; to be recorded), and its reference order (a
named, versioned rule per kind, so "pool mean = sequential sum over
tokens" is part of the kind, not an accident of the backend).

MLIR stays a runtime tool (found through `MLIR_BIN` or `PATH`, as E311),
not a build dependency of the kernel or of any crate the kernel needs.

## Follow-up experiments

Each its own branch, opt-in, with its pass bar.

1. **Lengths in concat plans** (kernel). Keep each piece's length in the
   plan so a range read skips earlier pieces without rebuilding them.
   Pass: rows of the last tensor of the E467 file fetch at most that
   tensor's stored bytes plus the header (+5%); byte-exact gates and the
   fixed bench hold (cost within 2%, north within 0.5%).
2. **Array views over row blocks** (with E466). `ikam_tensor` reads a
   tensor stored as row-block fragments and fetches only the blocks a
   row range overlaps. Pass: 64 rows of a 32,000 x 256 table read in
   under 5 ms from Python (120 ms today, the whole tensor) and fetch at
   most two blocks; a whole-tensor read at most 10% slower than today.
3. **Commit over an expected base** (kernel: `commit_if(name, base,
   tree, message)`). Pass: two processes committing from the same base
   1,000 times: exactly one wins each round, and no commit is built on
   a tree from a superseded base.
4. **Graph records and deltas through the ABI**: nodes and edges as
   records, `graph_delta` as changed nodes, an array delta as changed
   row blocks. Pass: an update of 1% of a table's rows reports exactly
   the changed blocks; an old version's view stays bit-identical.
5. **Compiled embed chain as an option** (`embed` feature, MLIR at run
   time): compile the chain from a graph spec, cache the object by its
   id, use it only for funcs whose reference order it matches. Pass:
   bit-equal to the reference on 10,000 documents at three widths; at
   least 2x the graph stages at 1,024 dims and 5x at 64; a cached kernel
   loads in under 10 ms; nothing changes for builds without the option.
6. **`ikam-compute` ops through MLIR** (f64, no contraction, as its
   pinned arithmetic): Pass: bit-equal to the interpreter on E430-E433's
   graphs, and the speed against it.
7. **A Python package** (wheel with the library, DLPack 1.0's read-only
   flag, numpy and torch tests). Pass: installs and passes on macOS arm64
   and Linux x86-64.

## Owner choices

1. The embed chain's reference order: the plain loop's sequential sums
   (which the MLIR kernel matches bit for bit, and any backend can
   reproduce) or candle's order (today's graph). This decides whether a
   compiled kernel may answer the graph's memo.
2. Python route: keep ctypes (no build) or add a PyO3 module (about ten
   times cheaper calls, a build per Python version).
3. Whether `packages/ffi` becomes a supported surface (a stable header
   and version policy) or stays an experiment until the follow-ups land.
4. The order of the two kernel follow-ups (1 and 3), which change kernel
   code and so run the fixed bench.
