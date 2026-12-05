# DuoDiscover and similar: cheap evaluators that stay honest

Date of review: 2026-12-05. The owner asked to "look into duodiscover and
similar". This note reads DuoDiscover (arXiv 2610.17184) and the systems
closest to it, asks which of their ideas fit ikam's own self-improvement
loop, measures the central one on ikam (E760), and plans the rest as config
options (E761 to E767).

It builds on two earlier notes and does not repeat them:
`docs/research/self-improvement.md` (PR 219: DGM, ShinkaEvolve, Cairn,
AlphaEvolve, AlgoTune, SICA and others; E700 to E722, with E711's config
kept in the graph) and the eval engines review on PR 215 (Harbor, Inspect,
verifiers, GEPA, OpenEvolve and others; E660 to E667).

## How this was read

openresearch (`orx`) is not installable from this cloud machine (its index
answers 403 through the proxy), so papers were found by web search and
GitHub lists and read at arXiv's own pages. Marks: **[read]** the paper's
text was read, including the numbers quoted; **[part]** some sections were
read and others only from the paper's own summary; **[inf]** an inference of
this note, not a claim of the source. Every number below is the paper's own,
on its own benchmark, and is *unverified for this kernel* until an
experiment here reproduces it. Lists checked:
webfuse-com/awesome-autoresearch, FrontisAI/Awesome-Self-Improving-Agents,
XMUDeepLIT/Awesome-Self-Evolving-Agents, lobehub/awesome-rsi.

## In short

- **DuoDiscover's idea is a cheap yardstick that must keep proving it ranks
  like the truth.** Each line of work gets a target (a code region) and a
  yardstick (a cheap scorer). The yardstick is trusted only while its
  ranking agrees with the true score (Kendall tau at least 0.5 on pairs the
  truth separates), it is re-tested after every true run, and every gain is
  confirmed by a true run before it counts. A yardstick with no fidelity
  test did worse than no yardstick at all in its own ablation. [part]
- **ikam's loop already has the hard half.** Its north score is
  deterministic bytes, `fixed.py` protects the scorer, and a keep needs the
  full north. What it lacks is the cheap half: every candidate pays a full
  build and a full north run (about two minutes here).
- **E760 measured the cheap half on ikam's own catalog.** Two of the three
  north corpora pass DuoDiscover's fidelity test on the catalog's 28 single
  changes (tau 0.66 and 0.71); the third fails (0.28) and would have
  promoted the worst change. But each candidate needs a 38 s rebuild, so a
  screen confirming its top five saves about a quarter of a round, and
  pays well only once the tunables are read from config at run time
  instead of compiled in.
- **The related work adds four things DuoDiscover does not have:** a
  learned, co-evolved evaluator with real runs it cannot veto (Janus); a
  pairwise judge that ranks without running (SIFT); budget allocation for
  the final pick (EvalAlloc); and honest comparisons on a seeds by
  iterations frontier, by time or tokens (two IBM papers).
- **Each idea fits ikam as a config object in the graph**, not as code:
  a `yardstick` kind beside E711's config kinds, with the loop's
  `loop.json` naming which yardstick (if any) screens and how many
  candidates the truth confirms. North and `fixed.py` stay locked.

## DuoDiscover

DuoDiscover (authors include Agarwal, Gupta, Cemri, Liu and Stoica; Google,
UC Berkeley, Stanford), arXiv 2610.17184v1, 12 Oct 2026, and the project
page duodiscover.github.io. [part: the method, tables 1 to 4 and the limits
read; appendix A summarized by the reader.] No code was released (none on
the page or in the text read).

**The problem.** A true evaluation can cost 85 minutes (vLLM serving) to
28 hours (a DPC4 simulation), so an agent gets only tens of true runs in a
day. Most loops either spend them all on proposals or trust a proxy that
drifts.

**The method.**
- A *duo* is a target `T` (a region of code) and a yardstick `g_T`, a
  script that scores a candidate cheaply and reports correctness. The agent
  also estimates `w_T`, the share of the true score the target can move
  (Amdahl's law).
- Inner loop: edit, run the yardstick, keep or revert. Outer loop: every
  gain is confirmed by the true evaluation before it is built on.
- Fidelity, by rank only: Kendall tau between yardstick and truth over
  pairs whose true scores differ beyond measured noise. A yardstick is
  validated once noise is measured, at least 6 states resolve, tau is at
  least 0.5 and a permutation test passes at 0.05; it is invalidated when
  tau falls below 0.5, and a significantly negative tau forces a switch.
  The test reruns after every true evaluation.
- Yardstick kinds: reduced inputs, a profiling harness, a filtered test
  subset, a static cost model.
- An orchestrator ("coordination rather than planning") ends stalled
  agents, spawns fresh ones, transfers the best confirmed state, combines
  several agents' confirmed changes (kept only if the truth confirms the
  combination), and allocates agents by progress.

**Results** (8 hours, 4 agents, Claude Code as each agent; table 1) [read]:
- SWE-fficiency speedup 15.02x against Claude Code alone 12.81x (experts
  6.90x); SOL-Exec 79.74% of speed-of-light against 67.31%; FormulaCode
  2.156 against 1.778; JAXBench 4.62 against 3.82. OpenEvolve was lowest
  on every suite.
- Case studies: vLLM 1.92x (Claude Code 1.07x) with 7 true runs against 12;
  SQLite 1.38x with 17 against 45; zstd 1.16x (1.05x) with 7 against 21.
- To match Claude Code's final SOL-Exec score took 2.8 hours, 13 true runs
  against 76, and $79.60 against $309. Yardsticks ran in 40 s against
  15 minutes on repositories (22x) and 16 s against 14 minutes on kernels
  (53x).

**Ablation** (table 4, SWE-fficiency / SOL-Exec) [read]: Claude Code
12.85 / 69.12; with targets 12.71 / 69.68; with yardsticks but **no
fidelity test 10.33 / 66.91, worse than nothing**; with fidelity 13.25 /
72.57; with co-discovery 13.76 / 74.43; with the orchestrator 14.93 / 80.80.
One task-wide evaluator in place of per-target yardsticks: 12.98 / 71.36
[part]. Without combining agents' changes, SOL-Exec fell to 76.38.

**How often a yardstick held** (table 3) [read]: 5.3 of 9.2 repository
targets and 11 of 15 kernel targets got a validated yardstick, median tau
0.66 and 0.76; drift later invalidated 41% and 45% of them.

**Limits it states.** With no faithful yardstick it falls back to plain
search on the true objective; the warm-up (noise, fidelity states) costs
too much on very short budgets.

**For ikam** [inf]: north is bytes, so its noise is zero and a pair
separates whenever its bytes differ; the self-loop's catalog changes are
the "states"; and the keep rule already confirms on the full north. The
missing pieces are a yardstick, its fidelity test, and a step in
`loop.json` that screens with it.

## Comparable systems

### Cheap or learned evaluators

- **Janus** (arXiv 2608.08189, SJTU, Baidu and others) [part; no code]:
  evaluators are LLM-written programs whose parameters are fitted on the
  archive of real outcomes, co-evolved as a population. The meta-objective
  mixes top-k regret, NDCG and rank correlation; each region of the search
  space (by code-embedding distance) gets its own portfolio, credited
  online after each real outcome. An acquisition rule picks which
  candidates get real runs, and some unranked offspring go straight to a
  real run so the proxy cannot suppress them. It reached 99% of the
  baseline's final gain with 59.1% fewer real evaluations over five domains
  (battery, network queueing in ns-3, FDTD, a reactor, inventory). One
  evaluator, or a global Spearman objective, was much worse on FDTD (243.9
  and 252.0 against 316.3).
- **SIFT** (arXiv 2609.19526, MIT and Sakana) [part; no code]: on the DGM
  harness, a pairwise LLM judge compares a child's whole files with up to
  10 archive incumbents without seeing tasks or outcomes; ranks become a
  regularized Bradley-Terry score. Whole files beat diffs (Spearman 0.68
  against 0.40). A child passes a 4-task gate, then Polyglot-50 as the
  search signal, then the full 225 tasks held out; full runs are queued by
  judge rank and accuracy rank, and a waiting child inherits its parent's
  accuracy. Polyglot-225 with Qwen3-Coder-30B: DGM 27.1, HGM 30.5, SIFT
  32.0; with o3-mini, SIFT without the judge 29.8 and with it 35.1, at
  about a tenth of DGM's CPU hours.
- **LEVI** (arXiv 2605.09764, github.com/ttanv/levi) [read]: CVT-MAP-Elites
  with diverse bootstrap seeds (the largest single effect: 68.3 against
  62.8 without), about 90% of edits by a small model and a large one for
  "paradigm shifts" from distant cells, and a **proxy benchmark chosen as a
  greedy subset that keeps candidate ranking** (weights: rank faithfulness
  0.5, separation 0.5, redundancy 0.15). Best on 6 of 7 ADRS problems at
  $4.50 against $15 to $30.
- **Scientific discovery as meta-optimization** (arXiv 2606.26728, UCSD,
  github.com/yuanhangzhang98/LLM_meta_optimization) [read]: LLM-written
  objectives are evolved, and a consensus ranks designs by weighted Borda,
  each objective weighted by its median Kendall tau against the others
  (floored at 0) and decayed 0.9 per generation; designs are promoted
  through sizes 640, 1280 and 2560 by consensus rank. 414 designs, 42
  objectives, more than 38x fewer steps at the largest size. Its warnings:
  redundant proxies become an echo chamber, and early runs cheated by
  editing the evaluation scripts.
- **ExecCritic** (arXiv 2609.09133, github.com/MSR-Orchard/execcritic)
  [part]: not a learned ranker but a learned test writer. A separate agent
  writes repository tests, a fail-closed harness admits only tests that
  fail on the buggy repository, and the repair agent can neither see nor
  change them. SWE-bench Verified 61.2 to 72.6. The lesson for ikam [inf]:
  keep the author of an instrument apart from the author of candidates,
  and admit an instrument only when it fails on what it should catch.

### Budgets, final selection and fair comparisons

- **EvalAlloc** (arXiv 2610.37276) [part]: a warm-up of 10 fully evaluated
  candidates, a shared core of 54 of 60 items with an item-response model
  during search, and successive halving (30, 60, 120, 300 items) for the
  final pick. ShinkaEvolve: test 0.7084 at 43.8% of the cost against
  0.6973 at 84.4%; AdaEvolve 0.7226 at 46.4% against 0.7091 at 99.2%. Its
  finding: "search improvements are concentrated in early iterations,
  whereas final selection remains sensitive to uncertainty among top
  candidates".
- **Evolution or Illusion** (arXiv 2609.19799, IBM) [read]: replays logs
  to draw a seeds by iterations frontier; rankings invert along it
  (on Cloudcast, EvoX is third at 1 seed and first at 40), and one
  40-seed win was an evaluator exploit (a schedule that ran 3 of 300
  transactions). Report the frontier, run several seeds, audit winners.
- **Compare by tokens** (arXiv 2610.23977, IBM) [read]: an evolutionary
  proposal costs 16k to 39k tokens against 4k to 6k for an independent
  sample; at equal tokens, evolution beat sampling by 1.07x, within 5% on
  12 of 15 pairs, and an audit cut one claimed 5.06x to 1.02x. "Check
  whether a task rewards search before choosing a searcher."
- **OptiArena** (arXiv 2609.32227, github.com/WJ-Peng/OptiArena) [read]:
  fixed resources per move (1 CPU, 2 GB, a time limit), over budget counts
  as failure; selection on a dev split only, then held-out and stress
  splits; weak starting programs improve more reliably than strong ones
  (47 of 60 runs kept the strong starter).

### Search control

- **AdaEvolve** (arXiv 2602.20133, skydiscover-ai/skydiscover) [part]: per
  island, a moving average of squared normalized improvement sets the
  exploration probability (0.1 to 0.7); a UCB bandit picks islands; a new
  island starts when all stall. Frontier-CS mean 61.33 against OpenEvolve
  50.75.
- **EvoX** (arXiv 2602.23413, same repository) [part]: evolves the search
  strategy itself (parent rule, operator, inspiration set) every 10% of the
  budget, scored by progress per window.
- **AVO** (arXiv 2603.24517, NVIDIA) [read; no code]: the variation operator
  is a whole agent loop with lineage, a knowledge base and the scorer
  inside; a commit needs correctness and at least the best score; a
  supervisor restarts on stalls. Seven days, 40 commits, attention kernels
  up to 3.5% over cuDNN and 10.5% over FlashAttention-4.
- **HGM** (arXiv 2510.21614, metauto-ai/HGM) [read README]: expands by the
  estimated promise of a whole subtree (clade metaproductivity), on DGM.

### Loop hygiene from the lists

karpathy/autoresearch and the loops after it (awesome-autoresearch) fix a
time budget per run and lock the scorer file. **goal-md** names three
ruler modes: *Locked* (nothing about the score may change), *Split* (the
agent may improve the instrument but not the definition of good; two
scores kept) and *Open*. autocontext stages validation and distils to
cheaper runtimes; autoevolve ranks head to head with Elo or Bradley-Terry;
steer fixes task, scorer and evidence. [read READMEs]

## What ikam has

- `packages/kernel/experiments/self-loop`: a candidate is one catalog line
  (`catalog.tsv`, 16 constants, 28 single changes); `fixed.py` holds the
  protected north and cost scorers and the keep rule (north better by more
  than 0.5%, cost within 2%); `loop.json` names the loop's steps
  (candidates, parents, novelty, rank) and budget; `history.jsonl` keeps 51
  finished candidates. The loop runs as a net (`self.net`, `ikam net`).
- North is the geometric mean over three corpora of the kernel's bytes over
  zstd with a dictionary. It is deterministic, so a pair of candidates
  either ties exactly or separates.
- E711 (PR 219, unmerged) keeps config objects as `config/<kind>/<name>`
  nodes in the graph, checked by kind, with shipped defaults and a
  `config` branch over them; E701 is to put the self-loop's settings there.
- The eval engine plan (PR 215, E661 to E667) keeps eval specs and results
  as facts in the graph.

## E760: does one corpus rank like the whole north?

DuoDiscover's test, run on the self-loop's own catalog
(`packages/kernel/experiments/yardstick`, E760 in the log): each of the 28
single changes in `catalog.tsv` built from main 8bee982 and run once on the
full north (the truth), with each corpus alone, and each pair of corpora,
as a candidate yardstick. One 4-core cloud machine.

- **Two corpora pass, one fails.** Over the 323 pairs the truth separates
  (11 of the 28 changes leave every byte as it was): `north/cases` tau 0.66
  and `north/multiformat` 0.71, both with permutation p below 0.001, valid
  by DuoDiscover's bar; `north/tables` 0.28 (p 0.023), invalid. The best
  pair, cases with tables, reaches 0.85.
- **The failing yardstick shows why the test matters.** `north/tables`
  alone ranks the catalog's worst change, a group size of 128 KiB (north
  6.9% worse, cases 19% worse), as an improvement (tables 0.65% better). A
  loop screening with it would have promoted the worst candidate.
- **There was nothing to find.** No change beats main by the keep rule's
  0.5%; the best, `seed` 24, is 0.26% better. Main is already tuned on this
  catalog, as earlier rounds left it.
- **A rebuild costs most of a run.** Each catalog constant is compiled in,
  so every candidate pays a rebuild (median 38 s) before any score; the
  north takes 51 s and the corpora alone 25, 18 and 9 s. Screening all 28
  with `multiformat` takes 26 minutes against 42 for the full north on all,
  and confirming its top five brings that to about 30. Truth alone, in the
  catalog's own order, reached the best change first (15 minutes against
  30), because the catalog lists it tenth.
- **Without rebuilds a screen pays.** Had the constants been read at run
  time, the same screen would take 8.5 minutes for all 28 against 24 for the
  full north on all, and about 13 with its top five confirmed. So the
  screen's value here depends on the catalog's tunables moving out of code
  into config, which E510 already decided for the bench
  (`experiments/bench.yaml`) and E711's kinds would keep in the graph. [inf
  for the no-rebuild times: the run's own sums with the build removed, not
  measured separately]

## What fits ikam, as config in the graph

Each idea is a config object read by the loop, off unless named; none
changes `fixed.py`, the north corpora or the keep rule. Kinds would sit
beside E711's, in the build-spec YAML format:

```yaml
apiVersion: ikam/v1
kind: Yardstick
metadata: {name: north-tables}
spec:
  stands_for: north            # the truth it ranks for; never replaced
  run: bench --json north/tables
  score: kernel / baseline     # lower is better
  targets: [catalog/*]         # which candidates it may screen
  fidelity:                    # DuoDiscover's test, every value an option
    test: kendall
    min_tau: 0.5
    min_states: 6
    alpha: 0.05
    noise: 0                   # north is deterministic bytes
    retest: after-every-true-run
    invalidate_below: 0.5
---
apiVersion: ikam/v1
kind: Loop
metadata: {name: self}
spec:
  screen: {yardstick: north-tables, confirm_top: 5}   # absent: no screen
  ruler: locked                # locked | split; open is not offered
```

- **E761 yardstick screen** (DuoDiscover; goal-md's ruler modes): the two
  kinds above, a fidelity check that marks a yardstick valid or invalid in
  the graph after every true run, and a `screen` step in the loop that
  ranks candidates by a valid yardstick and sends only the top k to the
  full north. `ruler: split` lets the loop add or replace yardsticks but
  never north or `fixed.py`.
- **E762 rank-faithful subsets and per-target yardsticks** (LEVI's proxy
  subset; DuoDiscover's per-target ablation): choose a subset of north's
  fixture files greedily to keep E760's ranking, test it on held-out
  candidates, and compare one loop-wide yardstick with one per catalog
  region (dictionary levels, templates, grouping).
- **E763 halving for the cost score** (EvalAlloc): north needs one run, but
  the cost score is time and noisy (2% tolerance), and the loop reruns the
  full bench twice for every north improver; spend those repeats by
  successive halving over the improvers instead.
- **E764 frontier and audit** (Evolution or Illusion; Compare by tokens;
  OptiArena): replay `history.jsonl` and new rounds as a seeds by seconds
  frontier, charge every candidate its build and run time, and audit each
  keep by rerunning it alone from main.
- **E765 adaptive search control** (AdaEvolve, EvoX, AVO, LEVI): an
  explore probability from recent improvement, a stall restart, and diverse
  seed parents, each a value of the loop's `rank` and `parents` steps.
  Compared at equal seconds with E401's fixed policy, since E700 found an
  archive no better than random at equal budget.
- **E766 learned evaluators** (Janus, SIFT): a portfolio of cost models fit
  on `history.jsonl` and credited after each true run, with some candidates
  always sent unranked to the truth; and a pairwise judge as a further
  screen. Both need a model, so both wait on the owner's yes before any key
  is used.
- **E767 combine confirmed changes** (DuoDiscover's orchestrator, HGM):
  merge kept changes from separate lineages and keep the merge only if the
  full north confirms it, as `loop.json`'s `parents` step already stacks one
  lineage.

## Hypotheses

- H1 (DuoDiscover): a single north corpus is a valid yardstick for the
  catalog (tau at least 0.5, p below 0.05). Confirmed by E760 for
  `north/cases` and `north/multiformat`, refuted for `north/tables`.
- H2 (DuoDiscover, LEVI): screening with a valid yardstick and confirming
  the top k finds the same keeps as the full loop in less time. Not
  testable on E760's catalog, which has no keeps from main; E760's times
  say a screen confirming its top five saves about a quarter of a round
  with a rebuild per candidate and about half without. Open for E761.
- H3 (DuoDiscover ablation): per-target yardsticks rank better than one
  loop-wide yardstick. Open, E762.
- H4 (EvalAlloc): halving the cost reruns keeps the same keeps at lower
  time. Open, E763.
- H5 (Janus, SIFT): a learned evaluator saves true runs only where the
  search space is larger than the catalog's 28 lines. Open, E766 [inf].

## Unknowns

- Whether E760's fidelity holds from another starting point or for a
  larger catalog: tau was measured on one base, 28 one-line changes and
  one machine.
- How the loop should treat a yardstick that becomes invalid mid-round:
  DuoDiscover switches; whether ikam should fall back to the full north for
  the rest of the round is a choice for E761.
- The DuoDiscover appendix's exact fidelity procedure was read only in the
  reader's summary.

## Sources

- DuoDiscover: https://arxiv.org/abs/2610.17184, https://duodiscover.github.io
- Janus: https://arxiv.org/abs/2608.08189
- SIFT: https://arxiv.org/abs/2609.19526
- LEVI: https://arxiv.org/abs/2605.09764, https://github.com/ttanv/levi
- Meta-optimization: https://arxiv.org/abs/2606.26728, https://github.com/yuanhangzhang98/LLM_meta_optimization
- ExecCritic: https://arxiv.org/abs/2609.09133, https://github.com/MSR-Orchard/execcritic
- EvalAlloc: https://arxiv.org/abs/2610.37276
- Evolution or Illusion: https://arxiv.org/abs/2609.19799
- Compare by tokens: https://arxiv.org/abs/2610.23977
- OptiArena: https://arxiv.org/abs/2609.32227, https://github.com/WJ-Peng/OptiArena
- AdaEvolve: https://arxiv.org/abs/2602.20133; EvoX: https://arxiv.org/abs/2602.23413; both https://github.com/skydiscover-ai/skydiscover
- AVO: https://arxiv.org/abs/2603.24517
- HGM: https://arxiv.org/abs/2510.21614, https://github.com/metauto-ai/HGM
- Lists: https://github.com/webfuse-com/awesome-autoresearch, https://github.com/jmilinovich/goal-md, https://github.com/karpathy/autoresearch, https://github.com/greyhaven-ai/autocontext, https://github.com/MrTsepa/autoevolve, https://github.com/xieyulai/steer
