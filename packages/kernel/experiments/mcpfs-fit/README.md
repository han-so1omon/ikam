# mcpfs catalog fit (E861)

`fit.py` estimates how many of a tree's files OpenAI's mcpfs could mount if `ikam mcp` listed each file at a commit as a resource (`ikam://REV/PATH`, E862). mcpfs lists every resource when it mounts and stops past 262,144 projected nodes or a 64 MiB catalog budget; the script reimplements those charges from mcpfs's source (commit 48b359f: `vfs/src/tree.rs`, `vfs/src/catalog_budget.rs`). The node count follows mcpfs's own rule ((components + 1) per path, twice on a named mount), which its unit test `reservations_cover_prefix_files_collisions_and_all_named_links` states for two paths; the byte count is an estimate, with two guesses for the Rust struct sizes the source does not give as numbers.

Standard library only; it does not run mcpfs or ikam.

```
git ls-tree -r --name-only HEAD > /tmp/repo.txt
(cd tests/fixtures/cases && find . -type f ! -name '*.png' ! -path './_*' | sed 's|^\./||' | sort) > /tmp/cases.txt
python3 -I packages/kernel/experiments/mcpfs-fit/fit.py repo /tmp/repo.txt cases /tmp/cases.txt
python3 -I packages/kernel/experiments/mcpfs-fit/fit.py --min repo /tmp/repo.txt cases /tmp/cases.txt
```

One JSON line per tree: files, mean path depth, and for each guess (`low`, `high`) the nodes and bytes reserved, their share of mcpfs's limits, bytes per file, the most files one mount holds with the same path shape, and which limit binds. `--min` lists only `uri` and `name` (no `mimeType` or `size`).
