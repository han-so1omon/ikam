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

```
cargo test
cargo run --release --example engine_numbers
cargo run --release --example e439_paths
cargo run --release --example float_bounds
cargo run --release --example e457_incremental
cargo run --release --example e458_traced
```
