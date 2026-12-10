# Organizing projects for the ikam MCP

How the way a project is laid out changes what ikam stores and what an agent
finds through `ikam mcp`. Every number here was measured on public data: the
24 business cases in `tests/fixtures/cases` (4 sizes by 6 industries) and
8,585 PyPI READMEs, 596 of them with up to six releases each (E550 to E555 in
`docs/experiments/log.md`). Cloud runs, one each; every store was read back
exact and fsck clean.

## In short

1. **Draw a project line only where access must differ.** A project is its
   own store, and nothing is shared between stores. The 24 cases take
   385 KB as one project, 639 KB as one per industry and 1.29 MB as one per
   case (3.35 times); with their images, one per case costs 2.81 times.
   Keep a client's or an engagement's cases in one project, as folders.
2. **Fold for people, shares and search; the bytes barely notice.** Inside
   one project, foldering by case, by file type or not at all moves the
   store by 3% at most, nearly all of it in trees. A share's scope and a
   permission are paths, so put what you will share or restrict under one
   folder.
3. **Name files for what they hold, and let `rank` read the names.** An
   office file's text rarely says what the file is. Asked for a case file by
   what its name says ("accounts receivable 2026 09"), `rank` found it in its
   top 10 for 57% of names; with `mcp.rank.paths` on, 92%.
4. **One file per document; its versions are commits.** Six releases kept as
   commits or as `v1.md` to `v6.md` side by side cost the same bytes, but
   side-by-side copies fill a top 10 with 2.4 projects' old versions, and
   the first hit is rarely the newest. With commits, search answers as if
   only the newest existed, and `history` and `diff` reach the rest.
5. **Load with `ikam ingest`, edit through the MCP, repack after a burst.**
   Writing the cases' text through the MCP left 4.3 times what an ingest
   stores; `ikam repack` and `ikam gc` brought it to 1.07 times.
6. **Keep the server's settings in a spec next to the project.**
   `ikam mcp --spec FILE` reads them from YAML, refuses unknown keys and logs
   the settings' id.

## Project lines (E550)

| projects for the 24 cases | stores | stored bytes | x one |
| --- | --- | --- | --- |
| one for all | 1 | 385,045 | 1.00 |
| one per size | 4 | 538,839 | 1.40 |
| one per industry | 6 | 638,668 | 1.66 |
| one per case | 24 | 1,289,489 | 3.35 |
| one per file type | 9 | 386,177 | 1.00 |

These are the 813 documents (4.7 MB); the images are below. Hardly any
document is identical across cases, so what a split loses is not dedup but
near-duplicate compression: dictionaries, groups and slice bases a store
learns from its own files. Files of the same kind compress together wherever
their case is (nine stores by file type cost 0.3% more than one); a template
that recurs in every case is learned again by every store that holds it.

Separate projects stay the default for anything that must be isolated: a
store's groups and dictionaries serve every file in it (E126), so two
tenants in one store need their checks at the file layer, which is what
`ikam host` and shares give. Within that rule:

- One project per owner or engagement, with each case a folder, rather than
  one project per case or per topic.
- Assets used across projects (logos, diagrams, templates) belong in one
  project; other projects read them through a share (`path:` scope, read
  right) instead of holding copies. An import or a merge copies the scope's
  bytes into the receiving store, so merge only what that project will
  change.
- Exact duplicates are free inside a project: every copy after the first is
  a reference. With the images, the cases' diagrams that several cases
  share are what makes one store per case cost 2.81 times.

## Folders (E551)

| the same 813 documents in one project | stored bytes | of which trees |
| --- | --- | --- |
| by case (`case/...`) | 385,045 | 21,105 |
| by file type, then case (`xlsx/case/...`) | 391,110 | 28,864 |
| flat (`case__path`) | 375,139 | 12,893 |

The contents, groups and slices are the same within 0.5%; repack plans by
what files hold, not where they sit. So choose folders by who reads them and
what is shared: a share (`path:` scope) or a permission covers a folder, and
`ikam host`'s `share-rank` ranks a folder share as if it were a store of its
own (E416).

## Names (E553)

| known-item search | names | `rank` paths | `rank` recall@10 | `passages` recall@10 |
| --- | --- | --- | --- | --- |
| a case file by its name's words (368 names) | the cases' | off | 0.572 | 0.771 |
| the same | the cases' | on | 0.924 | 0.771 |
| a README by its project's summary (3,000) | the project's | off | 0.930 | 0.933 |
| the same | the project's | on | 0.930 | 0.933 |
| the same | a hash | off | 0.930 | 0.926 |

- `rank` reads only a file's text unless `mcp.rank.paths` (`--rank-paths`)
  is on; `passages` always weighs a passage up for each query word in its
  path.
- A sheet, a deck or a generated report seldom states its own subject, so
  its name and folders are the best words it has. Without path ranking, the
  notes and generator scripts that mention a file outrank the file itself.
- Documents that name their subject in their own text (a README, a memo
  with a title) are found the same either way, so the setting costs them
  nothing.
- Say what a file is in its name and folders (`invoices/2026-09-receivable.xlsx`,
  not `export (3).xlsx`); dates and versions in names are words too.

## Versions (E552)

| 596 projects, up to six releases | stored | `rank` recall@1 / @10 | projects in a top 10 |
| --- | --- | --- | --- |
| six commits over one path each | 1,784,346 | 0.914 / 0.972 | 10.0 |
| copies side by side, one commit | 1,757,757 | 0.923 / 0.945 | 2.4 |
| newest only | 1,220,137 | 0.914 / 0.972 | 10.0 |

Keep a document at one path and commit its versions (the MCP's `commit`
after `write` or `edit`); `history`, `diff` and `checkout` read the earlier
ones. Keep copies side by side only when they are different documents, such
as a template and the copies filled in from it.

## Loading and editing (E554)

| the cases' 531 text files (1.8 MB) | before repack | after `repack` and `gc` |
| --- | --- | --- |
| `ikam ingest` (repacks itself) | | 187,597 |
| MCP `write`, one `commit` per case | 806,263 | 200,878 |
| the same with `--write-frames` | 733,322 | 200,878 |

- Load a project that already exists on disk with `ikam ingest`, then let
  the agent edit it through the MCP.
- The MCP plans each write alone and never repacks. After a burst (a new
  project filled file by file, a large reorganization), run `ikam repack`
  and `ikam gc` while no session is writing.
- `--write-frames` trims 7 to 9% between repacks and nothing after one
  (E461 found the same under an agent's day of edits).

## Settings for an agent's project (E555)

```yaml
# `ikam mcp --spec cases.yaml` for a project of business cases (E550 to E555).
# Every key is off by default; these three are what the measurements point to.
apiVersion: ikam/v1
kind: Build
metadata:
  name: cases
spec:
  mcp:
    index:
      passages: true   # passages from an index kept as files change (E378)
    rank:
      files: true      # the rank index built at start (E388)
      paths: true      # rank reads each file's path too: case files found by name, recall@10 0.57 to 0.92 (E553)
    write:
      frames: off      # smaller only between repacks; repack and gc after a burst instead (E554)
```

`ikam --store STORE mcp --spec cases.yaml` serves the project with these
settings; every key is off by default, an unknown key or a wrong type stops
the server before it starts, and the log names the settings' id
(`mcp spec <id>`). A flag given as well turns its setting on.

| key | flag | default | what it does |
| --- | --- | --- | --- |
| `mcp.index.passages` | `--passage-index` | false | `passages` reads an index kept as files change (E378) |
| `mcp.rank.files` | `--rank-files` | false | the `rank` index is built at start, not at the first `rank` (E388) |
| `mcp.rank.paths` | `--rank-paths` | false | `rank` reads each file's path as words too (E553) |
| `mcp.write.frames` | `--write-frames[=seeds]` | off | a written file may be stored as a frame against a related stored file (E460, E461) |
| `mcp.render.tools` | `--render-tools` | false | the render tools: Render chains drawn into the project and edited node by node (E569) |
| `mcp.spec.patches` | `--spec-patches` | false | `spec_patch`: edits to specs as JSON Patches, checked against their kind's keys and drawn before they are written (E911) |

## Not measured yet

- Vectors: how folders and names change ranking fused with file vectors
  (`--file-vectors`, E388), and whether near-copies crowd vector results
  as they crowd BM25.
- Passage size and how a long document is split for `passages`.
- Projects on the Mac, and stores larger than the ones here.
- Spec keys for `ikam host` projects (`share-rank`, `file-vectors`), which are
  host config lines today.
