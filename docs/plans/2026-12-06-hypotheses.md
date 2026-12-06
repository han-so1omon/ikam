# Hypotheses from the graph: propose, infer, judge (E810 and up)

Status: E810 built and measured on claude/project-thread-68gxne (results in `docs/experiments/log.md`) (`ikam_compute::hypo`, the example `e810_hypotheses`, specs in `packages/compute/examples/e810/`). Everything marked planned is not built. Reading: `docs/research/hypotheses.md`.

## Why

The owner asked:

- "the hypotheses should be self-improving as well and probably constructed based on the data in the ikam graphs themselves. they could be equations, systems, etc integrated with the collectors and other semantically broken down documents weave into the overall system"
- "maybe they are straightforward to express, or maybe they are abstract like a neural network or connectionist system"
- "It's basically like an inference engine, right?", then "And self improvement", then "And better at inferring and judging"
- Earlier, for every mechanism of this kind: "These things should be config options not coded into the system", specs in YAML, and "Those self improvement mechanisms should be configurable options using ikam self-configuration".

## The shape: propose, infer, judge

An inference engine runs fixed knowledge forward to conclusions. Three classic kinds:

| kind | knowledge | inference | example |
|---|---|---|---|
| rules | if-then rules over facts | forward or backward chaining (Rete) | expert systems |
| probabilistic | a Bayesian network or factor graph | belief propagation, sampling | diagnosis, filtering |
| neural | a trained network | a forward pass | prediction, embedding |

Here the knowledge is not fixed. ikam proposes it from the data in its graphs, runs it forward, and judges it against data it did not use, then keeps or drops it. So the inference engine is the middle step of a loop:

1. **Propose** a hypothesis: an expression, a system of equations, a net, from the series a graph holds and from earlier hypotheses.
2. **Infer**: fit its parameters and run it forward over the graph's data. Every form is an ikam-compute op graph, so this is the same evaluator, gradient and Newton-CG solver ikam already has. A process hypothesis (planned) is a Petri net run by the net engine (E269).
3. **Judge** it: how much it adds over what is already known (the target's own past), on data the proposer did not see, corrected for how many hypotheses were tried.

ikam's own pieces map onto this: the compute graph is the inference engine for numeric forms; Petri nets are the inference engine for processes and already describe ikam's own improvement loop (E269, `docs/plans/2026-11-24-self-loop.md`); the graph stores hypotheses as artifacts like any file; specs and, once merged, config objects hold the settings.

## What a hypothesis is

One target series, a form, and columns built from series in the graph:

- a column is `series@lag`, through a transform (`id`, `tanh`, `square`, `cube`), optionally times another lagged series (a product);
- **expr**: the target as a linear function of its columns;
- **system**: the target's change as a linear function of its own state's powers and the columns (a discrete SINDy library), so the hypothesis is a dynamical system run forward from the last value;
- **net**: a one-layer tanh net over the columns, its width editable.

Stored as a graph object: `hypothesis` (its description in text), `model` (the op graph), `theta`, `score`, one `series/<name>` node per series it reads (that series' content, so the same bytes are shared with the data and with every other hypothesis that reads them), `parent` (the hypothesis it was edited from). Kept champions are commits on `hypotheses/<data>/<target>/<seed>`, one lineage per search: versions with history and lineage, like Petri nets and files.

## Where the series come from

E810 reads series from a node per column of a loaded CSV (`series-csv`, a loader in the spec). The rest of ikam's data reaches the loop by the same door, a graph node whose content is a numeric vector (planned, E814):

- **collectors**: events per source per day or hour, error counts, latencies, as series views over the collector's graph;
- **decomposed documents**: numbers in tables and claims with dates, as series over their fragments;
- **other hypotheses**: a kept hypothesis's prediction or residual is itself a series, so hypotheses can build on each other.

Domain hypotheses for Mercante stay in Mercante's repository; ikam holds the mechanism only.

## The loop and its settings

Every setting is a key in the spec (`packages/compute/examples/e810/*.yaml`), checked and locked like a build spec. Defaults:

| key | default | what |
|---|---|---|
| `hypotheses.targets` | `[]` | series to explain |
| `hypotheses.forms` | `[expr, system, net]` | forms started; one champion per form |
| `hypotheses.lags`, `own`, `own_powers` | 6, 2, 3 | lags tried; the target's own lags; a system's powers of its state |
| `hypotheses.screen`, `explore` | 8, 0.2 | lagged series kept by the residual screen; chance an edit ignores it |
| `hypotheses.transforms`, `products`, `max_terms` | `[id, tanh, square]`, true, 4 | the edit grammar |
| `hypotheses.rounds`, `per_round` | 8, 6 | budget: edits tried |
| `hypotheses.keep` | `ladder` | `best` (any lower validation loss) or `ladder` (lower by more than a paired standard error) |
| `hypotheses.propose` | `fixed` | `fixed` (edit kinds uniform) or `adapt` (in proportion to how often each was kept) |
| `split.train`, `split.val` | 0.6, 0.2 | time-ordered windows; the rest is the sealed test |
| `hypotheses.seed`, `hypotheses.repeats` | 1, 1 | the loop's seed; searches per target, seeds counting up |
| `judge.surrogates`, `judge.alpha` | 19, 0.05 | whole searches rerun on shifted drivers; level for a discovery |
| `judge.wrap` | `test` | where a shifted series wraps: `anywhere` in 10 to 90% of rows, or inside the sealed rows, which surrogate searches never read |
| `planted.*` | off | generate data with known answers instead of loading |

The baseline is the target's own lags. A hypothesis's skill is 1 minus its squared error over the baseline's.

## Three judges

1. **The loop's own score**: validation skill. Reused every round, so the search biases it upward; it decides what the loop keeps and nothing else.
2. **Search-corrected p**: the whole search rerun `judge.surrogates` times on data where every other series is shifted by a random offset (each keeps its own autocorrelation and periodicity, loses its alignment with the target). p = (1 + searches as good as the real one) / (1 + surrogates).
3. **The sealed check**: a test window the loop never reads, scored once with the Diebold-Mariano test (HLN correction, Newey-West variance); and on planted data, the true drivers.

A discovery needs 2 and 3. 1 alone is what E810 calls naive.

## Improving all three steps

The owner's ask is that the loop improves at proposing, inferring and judging. Each improvement is an option in the spec, off unless set.

- **Proposing.** Built: `propose: adapt`, a count bandit over edit kinds that learns from the judge's verdicts. Planned: a screen of products (E820), priors from hypotheses kept on other data (which series and transforms tend to matter), a complexity-aware pick (PySR's score), a KAN-like form that prunes to an expression (E815, E816).
- **Inferring.** Built: every form runs through ikam-compute's evaluator and solver. Planned: warm starts from the parent's parameters, fewer solver steps where the parent was close, compiled forward runs for long series (E812), and process hypotheses as Petri nets (E817).
- **Judging.** Built: the three judges above, `keep: ladder`, and `judge.wrap` (where a shifted series jumps; E810 found it must be outside the rows the search reads on trending data). Planned: a seasonal baseline (E821), phase-randomized surrogates beside shifts (E811), a sequential surrogate count that stops early when p is clearly above alpha (E818), a false discovery rate across many targets (E813).

### What stays fixed, and why

A loop that can change its own judge learns to please it. So the judge improves only under a check it cannot edit:

- **the sealed test window** (its rows and contents) and the planted truth: the outer check every judge is scored against;
- **the scorer**: the loss, the baseline, the skill formula;
- **the split and the budget** for a run: changing them mid-run would let the loop pick the window or the effort that flatters it.

The loop may change how it proposes, how it fits, and which checks it runs and how many surrogates, and each such change is itself kept only when it does better against the fixed outer check (for the judge: its false-positive rate on planted nulls and its power on planted drivers, as measured in E810). A change to a fixed key is a new run, not a step of the loop.

## Self-configuration

Today the settings are a YAML spec read from a file and locked (the build specs of E510). When E711 (config kept in the graph) and E701 (`kind: Improve` objects) land, the same keys become a config object `config/improve/<name>` in the store's config branch: `target` (here `hypotheses/<data>/<target>/<seed>`), `space` (the edit grammar), `score`, `split`, `method` (`keep`, `propose`), `budget`, with `score`, `split` and the sealed window declared `fixed` and enforced by the config kind's check; the loop writes status nodes and its kept results as new versions on a draft branch (E819, planned). Nothing in `hypo` reads a file or a hardcoded default: the caller passes a `Config` built from whichever source.

## Experiments

| id | what | status |
|---|---|---|
| E810 | the loop, three forms, three judges; planted calibration (20 datasets, three loop settings) and ETTh1 hourly and daily | measured |
| E811 | phase-randomized multivariate surrogates (Prichard and Theiler) beside circular shifts: false positives and power, with a shared seasonal cycle planted | planned |
| E812 | warm starts from the parent's parameters: time per trial at equal results | planned |
| E813 | many targets at once: Benjamini-Hochberg over targets' corrected p | planned |
| E814 | series views over collector graphs and decomposed documents | planned; the collectors' data is on the owner's Mac (his yes) |
| E815 | complexity-aware champion pick and a pruned net form | planned |
| E816 | proposer priors from hypotheses kept on other data | planned |
| E817 | process hypotheses as Petri nets fitted to event logs, judged on held-out traces | planned |
| E818 | the judge improves: a sequential surrogate count, scored by E810's calibration | planned |
| E819 | the loop's keys as a `kind: Improve` config object | planned; needs E711, E701 merged |
| E820 | a screen over products of two lagged series, so pure interactions are proposed (E810 found a planted product in 0 to 3 of 20 searches) | planned; reading on interaction screening first |
| E821 | a baseline with time-of-day and day-of-week columns, so drivers are judged beyond shared daily cycles (E810's hourly OT) | planned |
