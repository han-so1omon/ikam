# Build specs (E510 to E516)

- `inventory.tsv` (E510): every compiled-in choice found on main 437aef6
  and in open PRs 80 to 149, with its class (PARAM, METHOD, DATA, OPS, KEEP),
  default and a sketch of its spec entry. The design is
  `docs/plans/2026-11-29-build-specs.md`.
- `src/spec.rs` and `tests/spec.rs` (E511): the spec format, lock and local
  resolution, library only.
- `examples/e512_chunk_dedup.rs` and `ckpt.py` (E512): chunk dedup in the
  style of Xet against ikam's stored bytes.
- `src/spec.rs` and `tests/spec.rs` (E513): sources ("load from here like
  this"): where an input is, the loader that reads it and that loader's keys.
- `src/spec.rs` and `tests/spec.rs` (E514): spec files as YAML, read as a
  safe subset; nested and dotted keys are one key, and the lock is YAML.
- `src/spec.rs` and `tests/spec.rs` (E515): specs laid out like Kubernetes
  resources, `apiVersion`, `kind`, `metadata` and `spec`, with each kind
  held to its use.
- `src/spec.rs` and `tests/spec.rs` (E516): a source links to a corpus,
  feature or behavior, the lock pins what the link resolved to, and
  lowering places the result in the tree and as a node of a graph.
- `load-sources.tsv` (E510): every place code loads data from a fixed path
  or location, with the source entry that replaces it.

E512's corpora, each a list of version folders:

- `cases`: the 28 folders under `tests/fixtures/cases` without their PNGs
  and without the `_*` tooling files (815 files, one version);
- `multiformat`: `packages/kernel/fixtures/multiformat` without its README;
- `kernel-versions`: `packages/kernel/src`, `packages/kernel/examples` and
  `docs/experiments` at seven commits (main 437aef6, trial/merge-order
  f5478c8, and the heads of exp/451, 464, 466, 467 and 500 as of Nov 29);
- `ckpt-partial`, `ckpt-finetune`: `python3 -I ckpt.py OUT`;
- `images`: 30 PNGs from the cases' `assets/images` (38 MB).

```
cargo run --release --example e512_chunk_dedup -- \
  cases=CASES multiformat=MF kernel-versions=V0,V1,V2,V3,V4,V5,V6 \
  ckpt-partial=OUT/ckpt-partial/v0,...,OUT/ckpt-partial/v3 ...
```
