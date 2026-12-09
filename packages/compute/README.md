# ikam-compute

A graph computation engine on ikam (E430 to E433, opt-in, outside the
kernel): tensors as content, op graphs as ikam graph objects, reverse-mode
gradients and Hessian-vector products as graph transforms, pinned float
ops, stored evaluation in a database, Newton-CG with adjoint
sensitivities, planned programs for fixed-period loops, and runs committed
as streams. E439 adds, opt-in: prescribed values with reactions
(`path::Linear`, `Minimizer::minimize_constrained`), arc-length
continuation through limit points (`path::Continuation`) and explicit time
stepping (`dynamics`). See `docs/plans/2026-11-26-math-engine.md`.

Optional bounds on nondeterminism (E442): an `Op::Within` node in a graph
declares how far a value may move between runs with other float
arithmetic; `memo::check_bounded` reports each bound as same, within or
outside, and `bounds::predict` predicts bounds from rounding. A graph
without them is checked exactly, as before.

Incremental evaluation (E457): `incr::optimize` prunes, merges and folds a
graph with the same output bits; `incr::Incremental` and
`Plan::incremental` re-run only the nodes that depend on an input that
changed and that the asked-for outputs need; `Minimizer::optimized`,
`Options::{incremental, fused}`, `Minimizer::plan_with(.., PlanMode)` and
`Continuation::{incremental, optimized}` use them in the solvers, with the
same steps and bits. Since the owner's choice after E457 they are the
solver default: `Minimizer::new` optimizes, `Options::default()` is fused,
`Minimizer::plan` is `PlanMode::Fused`, and `Continuation::new` is
optimized and incremental. `Minimizer::plain`,
`Options { fused: false, .. }`, `PlanMode::Full` and `Continuation::plain`
keep the plain path (the comparison baseline; host-arithmetic comparisons
should use `Minimizer::plain`).

Optional traced evaluation (E458): `trace::eval_traced` stores one trace
per run (the graph, its inputs' ids and the kept values' ids) under the
exact key and as the graph's latest trace; a rerun after an input changes
computes only the nodes that input reaches, reading the latest trace's
values for the rest. `Keep::Cut` keeps only the outputs and the values on
a cut between input dependence sets. With `check`, everything is computed
again and compared with the exact trace.

Records on kernel steps (E670; the default since E671): `steps::eval_steps`
keeps a stored evaluation's provenance as the kernel's recorded steps
(E428, E441) instead of the memo's database: one step an op, its function the op's
encoding and its arguments the inputs' ids, under the step cache's ref
for the key (platform and salt included); a `Within` node's step names a
`within-f64` check step, so `Repo::rerun` gives the kernel's own verdict
and `Repo::lineage` walks a value back to the inputs.
`steps::eval_graph_steps` records a whole graph as one step, and
`steps::check_steps_bounded` is `memo::check_bounded` on steps.
`steps::Records` picks steps (the default) or the memo, from code or from
a build spec's `compute.records` (`steps` or `memo`),
`compute.steps.platform`, `compute.steps.salt`, `compute.steps.batch`,
`compute.steps.plain_writes`, `compute.steps.sync_later`, `compute.steps.check_threads`,
`compute.steps.check_min_work`, `compute.steps.check_parts`,
`compute.steps.check_parts_percent`, `compute.steps.check_parts_price`,
`compute.steps.check_parts_raw`, `compute.steps.raw_values`,
`compute.steps.op_prices` and `compute.steps.known_bytes` keys. A run's step refs and objects are
written with one round of syncs (E671, E674), step values skip the
content planner's search (E672), a repo handle keeps its step lookups
(E673), each value is hashed where it is encoded (E674), and a whole
graph's output list is kept by its id, so an exact rerun reads no content
(E675), and on the pack store's ref log a run's step refs wait for the
store's next sync, so a crash costs only work done again (E677); on a pack
store with ref files (`db serve --packs`) step refs are records in its
packs too, in place of a ref file each (E678); a per-node check runs
its heavy nodes on more cores, each from the inputs its step recorded
(E679); a whole graph's first run also files the values at a few cuts,
stored as they are, so its check runs the graph in parts on more cores
(E680); and a whole graph's inputs and outputs, once hashed, are kept with
their ids for the store handle that hashed them, so a value that matches
one bit for bit is compared, not hashed again (E681). The pinned product
runs 16, 8 or 4 columns at once, each dot product still summed in index
order, and the same bits come out about five times faster (E682); step
values are stored as they are and a per-node check reads the ones it runs
nodes from without their hash, comparing each with the value it computes;
a check prices `tanh`, `exp` and the like by what they cost, and a whole
graph's parts are cut so the costliest is as cheap as it can be (E683).
On a pack store with ref files alone, step refs wait in memory and are
written as files at the store's next sync (E684). E671 to E684 measure
each against the memo.

Hypotheses (E810): `hypo` builds hypotheses about one series from the
other series a graph holds (an expression, a dynamical system or a small
net, each an op graph fitted with the solver above), refines them by
edits under a keep rule, stores each as a graph object with its model,
parameters, score, the series it reads and its parent, and scores the
champion against the target's own past. `examples/e810_hypotheses.rs`
runs the loop from a YAML spec (`examples/e810/`) and judges it three
ways: the loop's own validation score, the whole search rerun on shifted
drivers, and a sealed test window. Options measured in rounds after
E810 (E815, E820 to E827): a screen over products of two series, a
refine finish that sets lags and transforms by train loss and drops
columns by BIC, calendar columns in the baseline, and two ridge
references on real data. Since E828 each hypothesis serves a decision
named in the spec (the prediction itself, a level with over and under
costs, or an alarm with act and miss costs), is fitted and judged by
that decision's cost, and is stored with its model, action and cost as
one op graph and the outcomes it is judged on pinned, so `hypo::rejudge`
recomputes its verdict from the graph alone. Stated claims, a person's
or an agent's, are judged beside the loop's champion. On hourly
ETTh1, once a level's offset is set on the latest rows before the
sealed ones (`decision.calibrate: val`), no load adds confirmed value
(E829 to E831); weighting every fit toward recent rows
(`decision.halflife`) does part of that recalibration and adds nothing
to it, and on ETTh2 fitting to the level cuts its cost by a fifth
(E833). A fitted model can be kept in the graph (`models.fit`,
`hypo::Learned`, in the raw series' units) and read back as a
hypothesis's form (`stored.<model>.<frozen|head|tune>`), penalized
toward the stored model: on few rows it reaches the true model's
skill where a net fitted from scratch does not, and the judge rejects
a stored model of the wrong target (E835). See
`docs/plans/2026-12-06-hypotheses.md`.

```
cargo test
cargo run --release --example engine_numbers
cargo run --release --example e439_paths
cargo run --release --example float_bounds
cargo run --release --example e457_incremental
cargo run --release --example e458_traced
cargo run --release --example e670_steps
cargo run --release --example e810_hypotheses -- examples/e810/planted-ladder-fixed.yaml
cargo run --release --example e810_hypotheses -- examples/e810/e825-planted-pairs-refine-cv.yaml
cargo run --release --example e810_hypotheses -- examples/e810/e828-planted-quantile-decision.yaml
cargo run --release --example e810_hypotheses -- examples/e810/e833-etth1-quantile-decision-recent.yaml
```
