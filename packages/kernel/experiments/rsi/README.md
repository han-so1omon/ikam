# Recursive self-improvement experiments (E700 to E722)

Background and references: `docs/research/self-improvement.md`. Results and
plans: `docs/experiments/log.md`, E700 to E710.

- `e700_invent.py` (E700): a search over the decomposition rules of E622 (a
  project's `studio.yaml`), random against an archive of the Pareto front,
  on three graphs (a mixed graph, the documents of the business cases in
  `tests/fixtures/cases`, a corpus of paragraphs), and the front found on
  one graph scored on the others. It needs a running `ikam live --studio`
  built from E622's branch and uses only its `PUT /dav/studio.yaml` and
  `GET /api/studio/decompose` routes:

  ```sh
  python3 -I e700_invent.py 8820 build
  python3 -I e700_invent.py 8820 run 120 1,2,3 3 > e700.json
  python3 -I e700_invent.py summary e700.json
  ```

  The search space and method can come from a spec instead of the command
  line: `run --spec e700.yaml` reads `e700.yaml`, a `kind: Improve` object
  (the sketch in the research note, E701) with E700's own values; it needs
  PyYAML. In the plan the object is a node of the graph (E711); until ikam
  reads config from the graph, the harness reads this file. The scorer is PR 218's, so a spec that asks for other objectives,
  another keep rule or keys the harness does not know is refused.

  ```sh
  python3 -I e700_invent.py 8820 run --spec e700.yaml > e700.json
  ```

- `e715_whole.py` (E715): main against PR 219 (E711 to E714) as a whole, on
  one corpus, each case a whole process: commit, ingest, reads, mcp's start,
  db serve's start, and what a config change costs. Its docstring says how to
  build the binaries and the corpus.

  ```sh
  python3 -I e715_whole.py DIR > e715.json
  ```

- `e716_reads.py` (E716): where `ls`, `ls -r`, `stats`, `grep` and `fsck`
  spend their time on ingested stores of several sizes: wall, user and system
  time, and how many bytes reading every group member decodes.

  ```sh
  python3 -I e716_reads.py DIR corpus-s corpus corpus-l
  ```

- `e717_groups.py` (E717): the same commands on the same stores with the
  group cache off and on (`--group-cache 0` and 64 MiB): time, peak memory,
  and that every output with it on is one the command gave with it off;
  then single `cat` reads of 40 files each way.

  ```sh
  python3 -I e717_groups.py DIR corpus-s corpus corpus-l > e717.json
  ```

- `e718_grep.py` (E718): `grep` with the build before and after on the
  same stores, five patterns: distinct outputs over 8 runs, listed lines
  that are not the file's own, listed files without the pattern, and time.

  ```sh
  python3 -I e718_grep.py DIR corpus-s corpus corpus-l > e718.json
  ```

- `e719_sizes.py` (E719): `ls -r` and `stats` with each `--sizes` mode
  (`read`, `recorded`, `kept` with its file removed first, `kept`) on the
  same stores: time, peak memory, whether every output equals `read`'s,
  and the size of the kept file.

  ```sh
  python3 -I e719_sizes.py DIR corpus-s corpus corpus-l > e719.json
  ```

- `e719_stale.py` (E719): on a copy of one store, whether kept lengths
  stay right as the graph's shape changes: the same files ingested into a
  new store with other settings and the first store's kept file copied in,
  files changed and committed, then repack and gc. At each step `ls -r`
  and `stats` with `recorded` and `kept` against `read`, the objects by
  kind, and the kept file's lines.

  ```sh
  python3 -I e719_stale.py DIR corpus WORK > e719_stale.json
  ```

- `e720_ingest.py` (E720): with the build before and after, `ingest` and
  `commit` into new stores, then the first `ls -r` and `stats`: time,
  whether each first output equals `--sizes read`'s, and the kept file's
  lines after ingest and after commit.

  ```sh
  python3 -I e720_ingest.py DIR ROUNDS corpus-s corpus corpus-l > e720.json
  ```

- `e721_short.py` (E721): with the build before and after, `ls -r`, `ls` and
  `stats` on an ingested store (whose trees keep short ids) and `ls -r` on a
  committed one: time, whether the outputs match, and the calls that open a
  file or read a folder; with a probe build, the same store with trees that
  keep whole ids.

  ```sh
  python3 -I e721_short.py DIR ROUNDS corpus-s corpus corpus-l > e721.json
  ```

- `e722_trees.py` (E722): `ingest` into new stores with `--trees short` and
  `--trees whole`, then `ls -r`, `ls` and `stats` on each: time, whether the
  outputs match, stored and tree bytes, and the calls that open a file or
  read a folder; then a short store moved to whole trees by repack and back.
  Whole ids are the default since E723; the script names the form either way.

  ```sh
  python3 -I e722_trees.py DIR ROUNDS corpus-s corpus corpus-l > e722.json
  ```

Every name and number in the generated graphs is made up; the business
cases are the repository's own fixtures.
