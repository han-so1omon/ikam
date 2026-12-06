# Hypotheses from the graph: propose, infer, judge (E810 and up)

Status: E810 built and measured on claude/project-thread-68gxne, then improved in rounds against bars set beforehand (E815, E820 to E827; results in `docs/experiments/log.md`, where the bars stand at the end of E824) (`ikam_compute::hypo`, the example `e810_hypotheses`, specs in `packages/compute/examples/e810/`). Then reframed around decisions (E828 to E833): a hypothesis is judged by the outcome or decision it supports, fitted on the data the graph holds, stored with its decision as one graph. E835 keeps fitted models in the graph and uses one, read back from the store, as a hypothesis's form. Everything marked planned is not built. Reading: `docs/research/hypotheses.md`.

## Why

The owner asked:

- "the hypotheses should be self-improving as well and probably constructed based on the data in the ikam graphs themselves. they could be equations, systems, etc integrated with the collectors and other semantically broken down documents weave into the overall system"
- "maybe they are straightforward to express, or maybe they are abstract like a neural network or connectionist system"
- "It's basically like an inference engine, right?", then "And self improvement", then "And better at inferring and judging"
- Earlier, for every mechanism of this kind: "These things should be config options not coded into the system", specs in YAML, and "Those self improvement mechanisms should be configurable options using ikam self-configuration".
- Then, after E827: "May need to refactor how you're thinking about hypotheses". "It would be how well it suits an outcome or decision, which could be fit to a data set we have sensors or historical data over". "And it would be graph-native". "Like how a neural network is essentially a hypothesis over some predicted data". "Keep in mind that ikam can be read and manipulated by an ai system, so that interaction is perhaps more complex".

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

## Decisions and outcomes (E828)

A hypothesis is for something. Until E828 every hypothesis was judged by its squared error, which is right only when the prediction itself is what is used. Usually a prediction sets a level (stock, reserve, capacity, a headroom) or decides whether to act (an alarm, a check, a call), and what matters is the cost of what is done with it. So each hypothesis now serves a decision, and every judge scores the decision's cost on outcomes the graph holds (sensor readings, history):

| `decision.kind` | action | cost per row | best action |
|---|---|---|---|
| `error` (default) | the prediction | squared error | the mean (E810's judge, unchanged) |
| `quantile` | a level | `under` per unit short, `over` per unit above | the outcome's `under / (under + over)` quantile (the newsvendor; Gneiting 2011) |
| `alarm` | act or not | `act` to act; `miss` for an event met without acting | act when the event's chance is above `act / miss` (the cost-loss model) |

An alarm's event is its outcome above `decision.level`, a quantile of the outcome's train rows; with `decision.event: rise` the outcome is the target's rise from its last value, so the event keeps its meaning on a series whose level drifts (E829).

How a hypothesis is fitted for its decision is a key too, `decision.fit`:

- `error`: least squares, then κ set on the train rows: a level's offset is the residuals' quantile, an alarm's cutoff the one with the least train cost (predict, then optimize);
- `decision`: the decision's own loss, smoothed where it has a kink so the Newton-CG solver can use it: the pinball loss for a level (started from least squares), and for an alarm the event's log loss weighted by the costs, whose minimum acts exactly when the event's chance is above `act / miss` (decision-focused learning: Donti, Amos and Kolter 2017; Elmachtoub and Grigas). Under this fit the residual screen ranks candidates against the loss's gradient at the baseline instead of its residual (a score test), and the refine finish uses the same loss with a BIC for it.

And what the loop keeps by, `decision.loop`: `decision` (validation cost, the default) or `error` (squared error, as before E828; the champion's κ is then set on train afterwards). Value is reported as Richardson's relative value against the best constant action on train: 1 for perfect foresight, 0 for no better than the constant, below 0 for worse.

A series whose distribution drifts (ETTh1's oil temperature averages 17.3 °C over the train rows and about 7 °C after them) leaves a κ and a constant set on the train rows wrong by the sealed rows. `decision.calibrate: val` sets both on the validation rows, the latest before the sealed ones, for the sealed report only; the loop, its searches and the corrected p are unchanged (E830). `decision.halflife` instead weights every fit, and κ set on train, toward the latest train rows (exponential forgetting: a row k rows before the last counts 2^(-k/H)); the refine finish's BIC counts the effective rows. With κ set on train each run also reports the sealed costs with κ set again on the validation rows, unweighted (`val_cal`), so one run answers both (E833).

**Graph-native.** The model, its action and the action's cost are one op graph (`hypo::decision_graph`: inputs `x`, `theta`, `kappa`, outcome `y`, `base`; outputs prediction, action, cost), run by the same evaluator as every other ikam graph. A stored hypothesis (`hypo::put_with`) adds to E810's nodes: `decision` (that graph), `rule` (the decision as text), `kappa`, `by` (who wrote it) and an `outcome` edge to the target's series node, pinned by content id. `hypo::rejudge` recomputes its costs from those nodes alone, so anyone, or any agent, can check a stored verdict, and a later write to a series cannot change the outcomes an existing hypothesis was judged on.

**A learned model is a hypothesis.** The net form is one: a network over columns, an op graph fitted to the decision's loss, judged by the same three judges, stored with its decision and judged again from the graph alone; on hourly ETTh2 every winning level is one (E833), and `hypotheses.net.layers` stacks tanh layers (Newton-CG fits nets of over a thousand parameters; two layers cut ETTh2's champion cost 3%, E835). A fitted model can also be kept in the graph and used again (E835): `models.fit` fits a model on a dataset's rows before its sealed ones and stores it under `models/<name>` (`hypo::Learned`: its model graph, parameters, the hypothesis that made it and the fit it came from), in the raw series' units; `Learned::in_units` bakes the affine maps between two standardizations into the graph, so the model reads another dataset's columns exactly. A claim `stored.<name>.<use>` reads it back from the store as its form: `frozen` fits a gain and offset on its output, `head` adds a linear term over the claim's columns, `tune` refits the model's parameters too, each penalized toward the stored model (L2-SP), with the penalty picked on the validation rows (`claims.l2`). The stored model is then the hypothesis's prior: on 149 planted rows it reached the true model's skill where the same net fitted from scratch got half of it; by 895 rows the advantage was gone; a stored model of the wrong target was rejected by the sealed check; on ETTh2 the net tuned from ETTh1's model was the best claim. A model brought in from outside (candle weights, an embedder) needs a loader into the op graph (E838, planned).

**Hypotheses written by people and agents.** `hypotheses.claims` states hypotheses in a spec, `author: target: form: column + column` (for example `analyst: h1: expr: h1@1 + x5@1 + x6@1`). Each is fitted and judged exactly as the loop's champion is, on the same rows, stored with its author in `by` under `claims/<data>/<target>/<seed>/<i>`, and compared with the champion by Diebold-Mariano both ways. An agent that reads ikam (MCP, the mounted filesystem of E860 and up) writes the same text. What it cannot write is the outcome a stored hypothesis is judged on, or the sealed rows. Two things stay open (`docs/research/hypotheses.md`): an agent that acts on its own hypothesis can change the data it is later judged on (performative prediction), and which series an agent may write at all is a permission question, not a statistical one.

**Candidates from the graph's links.** `hypotheses.candidates: linked` restricts the series the loop screens to those the target links to in the graph (loader key `links`, pairs `a b`); `all` (the default) screens every series.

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
| `hypotheses.pairs`, `pair_keep`, `pair_pre` | `none`, 4, 8 | products of two lagged series screened too: `none`, `all` (every pair), `square` (pairs among columns whose square tracks the squared residual); products kept; columns kept before pairing (E820) |
| `hypotheses.screen_past` | 0 | own earlier values each candidate is conditioned on before screening (E822) |
| `hypotheses.seasonal`, `periods`, `harmonics` | `[]`, `[]`, 2 | further own lags of the target, and calendar columns (sine and cosine of each period's harmonics, known ahead, never shifted), in the baseline and every hypothesis (E821) |
| `hypotheses.finish` | `none` | `refine`: the champion's lags, partners' lags and transforms set by train loss, then columns dropped while train BIC falls; kept only if validation is no worse by a paired standard error (E823) |
| `hypotheses.choose` | `best` | `simplest`: fewest parameters among champions within a standard error of the best (E815) |
| `hypotheses.transforms`, `products`, `max_terms` | `[id, tanh, square]`, true, 4 | the edit grammar |
| `hypotheses.rounds`, `per_round` | 8, 6 | budget: edits tried |
| `hypotheses.keep` | `ladder` | `best` (any lower validation loss) or `ladder` (lower by more than a paired standard error) |
| `hypotheses.propose` | `fixed` | `fixed` (edit kinds uniform) or `adapt` (in proportion to how often each was kept) |
| `split.train`, `split.val` | 0.6, 0.2 | time-ordered windows; the rest is the sealed test |
| `split.skip` | 0 | rows before the first scored row, so settings with different reach score the same windows |
| `hypotheses.seed`, `hypotheses.repeats` | 1, 1 | the loop's seed; searches per target, seeds counting up |
| `judge.surrogates`, `judge.alpha` | 19, 0.05 | whole searches rerun on shifted drivers; level for a discovery |
| `judge.wrap` | `test` | where a shifted series wraps: `anywhere` in 10 to 90% of rows, or inside the sealed rows, which surrogate searches never read |
| `judge.statistic`, `judge.folds` | `val`, 5 | what the corrected p compares: validation skill, or blocked cross-validated skill over train and validation rows (both are reported; E825) |
| `judge.reference_lags` | 0 | two references on the sealed rows: ridge on every series at lags 1..N, and on the target's own lags 1..N (E824) |
| `planted.*` | off | generate data with known answers instead of loading; `planted.effect` scales every effect, `planted.season` plants a cycle shared by a target and an unlinked series, `planted.spread` plants h1, whose mean follows x5 and whose spread follows x6 (E828) |
| `decision.kind` | `error` | what a prediction is for: itself, a `quantile` level (`decision.over`, `decision.under`, 1 and 1), or an `alarm` (`decision.act`, `decision.miss`, 1 and 5; `decision.level` 0.9, a quantile of the outcome's train rows; `decision.event`, `level` or `rise`) (E828, E829) |
| `decision.fit`, `decision.smooth` | `error`, 0.05 | least squares then κ on train, or the decision's own loss smoothed over a kink of this width, in the target's train spreads (E828; keep it well below the one-step residual, E831) |
| `decision.loop` | `decision` | what the loop keeps by: decision cost, or squared error with κ set after (E828) |
| `decision.calibrate` | `train` | the rows on which the sealed report sets κ and the best constant action: `train`, or `val`, the latest before the sealed rows (E830) |
| `decision.halflife` | `[0]` | a half-life in rows weighting every fit, and κ set on train, toward the latest train rows (0: every row alike); with more than one, the validation rows pick the one whose baseline costs least there (E833) |
| `hypotheses.claims` | `[]` | stated hypotheses, `author: target: form: column + column`, judged beside the champion (E828); a form `stored.<model>.<frozen\|head\|tune>` uses a stored model (E835) |
| `claims.l2` | `[]` | penalties each claim is fitted at; the one whose fit costs least on the validation rows is kept (empty: `hypotheses.l2`) (E835) |
| `models.fit` | `[]` | models fitted and stored before any search, `name <- dataset: target: form: column + column`, the dataset a loaded one or `planted-N` (E835) |
| `models.train`, `models.iters` | 0, 100 | the share of the dataset's rows a model is fitted on (0: `split.train` plus `split.val`, never the sealed rows); Newton-CG iterations (E835) |
| `hypotheses.net.layers` | 1 | tanh layers in the loop's nets (E835) |
| `hypotheses.candidates` | `all` | `linked`: only series the target links to in the graph (E828) |

Settings that measured best on planted data (E825): `pairs: all`, `finish: refine`, `statistic: val`, 19 surrogates. On hourly data add the day's calendar columns and the same hour a day earlier to the baseline (E821, E824). For a decision, fit to it (`decision.fit: decision`, E828), with `decision.smooth` a small fraction of the target's one-step residual (E831); on a series that drifts set κ on the latest rows (`decision.calibrate: val`, E830); weighting the fit toward recent rows (`decision.halflife`) does part of the same work and adds nothing to it (E833).

The baseline is the target's own lags. A hypothesis's skill is 1 minus its squared error over the baseline's.

## Three judges

1. **The loop's own score**: validation skill. Reused every round, so the search biases it upward; it decides what the loop keeps and nothing else.
2. **Search-corrected p**: the whole search rerun `judge.surrogates` times on data where every other series is shifted by a random offset (each keeps its own autocorrelation and periodicity, loses its alignment with the target). p = (1 + searches as good as the real one) / (1 + surrogates).
3. **The sealed check**: a test window the loop never reads, scored once with the Diebold-Mariano test (HLN correction, Newey-West variance); and on planted data, the true drivers.

A discovery needs 2 and 3. 1 alone is what E810 calls naive.

On planted data the outer measures are the true model itself: fitted on train and judged on the sealed rows (the oracle, the most any search could confirm), and refined the same way as a champion (the ceiling, the share of datasets in which the train rows single out the truth).

## Improving all three steps

The owner's ask is that the loop improves at proposing, inferring and judging. Each improvement is an option in the spec, off unless set.

- **Proposing.** Built: `propose: adapt`, a count bandit over edit kinds that learns from the judge's verdicts; a screen of products (E820); a refine finish (E823). Measured and not adopted: conditioning candidates on their own past (E822), the simplest champion (E815). Planned: priors from hypotheses kept on other data (which series and transforms tend to matter), a complexity-aware pick (PySR's score), a KAN-like form that prunes to an expression (E815, E816).
- **Inferring.** Built: every form runs through ikam-compute's evaluator and solver. Planned: warm starts from the parent's parameters, fewer solver steps where the parent was close, compiled forward runs for long series (E812), and process hypotheses as Petri nets (E817).
- **Judging.** Built: the three judges above, `keep: ladder`, `judge.wrap` (where a shifted series jumps; E810 found it must be outside the rows the search reads on trending data), calendar columns (E821), references on real data (E824). Measured and not adopted: a cross-validated statistic (E825), 39 surrogates (E826). Planned: phase-randomized surrogates beside shifts (E811), a sequential surrogate count that stops early when p is clearly above alpha (E818), a false discovery rate across many targets (E813, Benjamini-Yekutieli, since targets share data and surrogates).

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
| E813 | many targets at once: Benjamini-Yekutieli over targets' corrected p (Benjamini-Hochberg can fail under this dependence) | planned |
| E814 | series views over collector graphs and decomposed documents | planned; the collectors' data is on the owner's Mac (his yes) |
| E815 | the simplest champion within a standard error of the best (a pruned net form not built) | measured: fewer columns, fewer confirmations; not adopted |
| E816 | proposer priors from hypotheses kept on other data | planned |
| E817 | process hypotheses as Petri nets fitted to event logs, judged on held-out traces | planned |
| E818 | the judge improves: a sequential surrogate count, scored by E810's calibration | planned |
| E819 | the loop's keys as a `kind: Improve` config object | planned; needs E711, E701 merged |
| E820 | a screen over products of two lagged series, so pure interactions are proposed | measured: the planted product found in 15 of 20 (from 0) |
| E821 | calendar columns, and a planted cycle shared by a target and an unlinked series | measured: no false discovery with or without; calendar keeps the cycle out of champions |
| E822 | candidates conditioned on their own past before screening (PCMCI-like) | measured: not adopted |
| E823 | the refine finish | measured: c1 exact structure 4 to 15 of 20 |
| E824 | hourly ETTh1 against two ridge references; the final settings once on ETTh2 | measured: champions beat a ridge on every series with a tenth of the columns; no load confirmed beyond OT's daily pattern; on ETTh2 a net on OT's own history beats both references |
| E825 | the corrected p on cross-validated skill | measured: no gain, more null passes; not adopted |
| E826 | 39 surrogate searches | measured: one more confirmation at twice the time; not adopted |
| E827 | planted effects twice as large | measured: a1 and b1 confirmed in 20 of 20, as many as the true model |
| E828 | hypotheses judged by the decision they support (a level, an alarm), fitted to it, stored with it as one graph; stated claims judged beside the loop's | measured: fitted to a level, the loop found the spread driver in 20 of 20 datasets and confirmed it in 15 (true model 18), squared error in 0; keeping by cost alone added nothing; right claim confirmed 18 of 20, wrong claim at most 1; 360 of 360 stored verdicts re-judged from the graph alone |
| E829 | E828's decisions on hourly ETTh1 (a level for OT; an alarm on a rise, since OT drifts about 10 °C) | measured: the decision loop confirmed loads in 2 of 3 seeds, but over a weaker baseline of its own; no alarm beat never acting |
| E830 | κ and the best constant set on the validation rows (`decision.calibrate: val`) | measured: E829's load confirmations vanish (a drift correction); alarms closer to never acting, not past it |
| E831 | a decision fit's kink smoothed over 0.005 of the target's spread | measured: the smoothing was the gap to least squares; loads then pass both checks in 3 of 3 seeds with κ set on train and in none with κ set on recent rows: on ETTh1 no load adds confirmed value for the level |
| E832 | `decision.smooth` in units of the least-squares fit's residual spread | planned |
| E833 | every fit and κ weighted toward the latest train rows (`decision.halflife`), the half-life picked on the validation rows | measured: on ETTh1 it does 26 to 55% of recalibration's work and adds nothing to it; the corrected p no longer confirms loads under the decision fit; ETTh2 picks no weighting, and there fitting to the level cuts its cost 19 to 23% |
| E834 | claims written by an agent through MCP or the mounted filesystem, with the write permissions they need | planned (PR 223, the mounted filesystem, is merged) |
| E835 | a model kept in the graph, read back as a hypothesis's form (frozen, with a head, tuned toward it); nets deeper than one layer | measured: on 149 planted rows a stored model reached the true model's skill (0.198 against 0.192), a net from scratch half (0.090); gone by 895 rows; wrong models rejected; ETTh2 tuned from ETTh1's model 0.0819 against 0.0889; two layers cut ETTh2's champion cost 3% |
| E836 | a planted series that the alarm's action changes (performative prediction) | planned |
| E837 | refit and recalibrate as rows arrive (rolling origin), with κ and the half-life chosen on the month before | planned |
| E838 | a model's weights loaded by a spec (safetensors from candle, an embedder) into the op graph, stored and claimed as E835's are | planned; needs a weights loader |
| E839 | the loop proposes stored models as forms beside its own, so the corrected p covers choosing one | planned |
