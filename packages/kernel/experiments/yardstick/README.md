# Yardstick fidelity (E760)

Can a cheap scorer stand in for the north score when the self-loop ranks
candidates? DuoDiscover (arXiv 2610.17184) trusts a cheap "yardstick" only
while its ranking agrees with the true score (Kendall tau at least 0.5 over
pairs the truth separates, permutation p below 0.05), and confirms every
gain with the truth. `fidelity.py` asks the same of ikam's own loop.

- **Candidates:** every single change in `../self-loop/catalog.tsv` (28).
- **Truth:** the full north (`bench --json north/cases north/multiformat
  north/tables`), deterministic bytes, so the noise floor is 0.
- **Yardsticks:** each north corpus alone, read from the same run; its cost
  is timed separately on the base commit.
- **Replay:** at a budget of B true runs, "rank all by the yardstick, confirm
  the top B" against "truth in catalog order", the loop's fixed ranking.

Run it on a worktree of the commit under test, with its own target folder so
no binary from another worktree is reused:

```
git worktree add --detach /path/to/wt HEAD
python3 fidelity.py run /path/to/wt /path/to/target /path/to/e760.jsonl
python3 fidelity.py analyse /path/to/e760.jsonl
```

`run` edits one catalog line at a time in the worktree, rebuilds the bench,
runs the north, restores the line, and appends one JSON line per candidate
(it resumes where it stopped). It changes no protected file in this checkout.
`results.jsonl` is the run recorded in the log.
