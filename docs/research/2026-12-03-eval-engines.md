# Eval engines for improving ikam's behaviors

Harbor, RELAI and similar, against ikam's experiment loop and self-loop

Date of review: 2026-12-03. The owner asked to check out "harbor and relai and similar for an eval engine for continuously improving ikam behaviors", and to see whether ikam should use one or build something similar. This note says what each tool is, how it fits the loop in `docs/experiments/README.md` and the self-loop (E400, E401, `docs/plans/2026-11-24-self-loop.md`), and what to build. E660 measures the one claim the recommendation rests on that could be measured here. The planned experiments are E661 to E667.

## The question

ikam already has an eval engine for one behavior: storage. `examples/bench.rs` is a fixed command with two scores, hard gates and a keep rule, and the self-loop runs candidates through it from a Petri net on IKAM. Every other behavior has its own harness, written once: search quality (`experiments/officeqa/officeqa_bench.py`, E500, E501; FinanceBench, E640), the MCP tools (`experiments/agent-tools/*_check.py`), an agent's goal end to end (`examples/goal.rs`, E133), the A/B harness (`experiments/ab/ab_bench.py`). None of them runs on a schedule, none keeps its results anywhere but a log entry, and the self-loop cannot use any of them as a scorer. "Continuously improving behaviors" needs the missing parts: one way to declare a behavior's tasks, metrics and gates; results kept as history; a schedule; regressions noticed; and candidates proposed against any of those scores, not only the storage bench.

## Which tools

- **Harbor** is `harbor-framework/harbor`, the framework from the Terminal-Bench team, the official harness for Terminal-Bench 2.0. Not `av/harbor` (a launcher for local LLM stacks) or Harbor the container registry.
- **Relai** is RELAI (relai.ai), the "simulate, evaluate, optimize" SDK for AI agents (PyPI `relai`, GitHub `relai-ai/relai-sdk`). Relari's `continuous-eval` has a similar name and is covered below too.

## Sources read

- **Harbor:** the GitHub README, PyPI page (0.27.0, Nov 21, 2026; Apache-2.0; Python 3.12 or later), docs pages on tasks, the verifier, custom agents, ATIF and sandboxes, and the cookbook's index. Installed 0.27.0 and ran it for E660.
- **RELAI:** the PyPI page (0.3.30, Apache-2.0), the Show HN post, the landing page, and the Maestro abstract (arXiv 2509.04642). The SDK's docs were not read.
- **Similar:** Inspect AI (home page, `llms.txt`, eval logs page), Prime Intellect `verifiers` (README, Environments Hub post), Relari `continuous-eval` (README), promptfoo (CI page), GEPA (arXiv 2507.19457 abstract and method, Berkeley project page), OpenEvolve (Hugging Face post), Agent Lightning 1.0 (Microsoft Research blog).

## What each one is

### Harbor

- **A task is a directory**, and "Harbor tasks have no dependency on the Harbor framework": `instruction.md`, `task.toml` (timeouts, network mode, verifier mode), `environment/` (a Dockerfile, a compose file, or an Apptainer definition), `solution/solve.sh` (what the `oracle` agent runs) and `tests/test.sh`, which writes `/logs/verifier/reward.txt` (one number) or `/logs/verifier/reward.json` (named metrics; preferred when both exist). Multi-step tasks have `steps/step-N/`.
- **A trial** is one agent's attempt at one task: start the environment, run the agent, run the verifier. Agents write an ATIF trajectory (Agent Trajectory Interchange Format, v1.8: agent, ordered steps with tool calls and observations, metrics) as JSON. Jobs run many trials in parallel. `regrade` reruns the verifier on recorded outputs without rerunning the agent.
- **Agents:** installed agents run inside the environment (Claude Code, Codex CLI, OpenHands); external ones drive it from outside (Terminus-2); `oracle` runs the reference solution and `nop` does nothing. A custom agent is a Python class named by its import path.
- **Sandboxes:** Docker by default; Podman, Apple's container, Singularity, and about 30 remote providers (Daytona, Modal, E2B and others).
- **Datasets** are versioned (`terminal-bench@2.0`) and shared through a registry and Harbor Hub; adapters wrap other benchmarks (SWE-Bench, Aider Polyglot).
- **Optimization** is outside the core: the cookbook shows RL on Harbor tasks (Tinker, SkyRL, Prime RL with `verifiers`) and agent-harness optimization with GEPA.
- **Telemetry:** the installed package sends anonymous usage events to PostHog unless `HARBOR_TELEMETRY=0` is set (`harbor/telemetry.py`). E660 ran with it off; anything run for the owner's private projects should too.

### RELAI

- **Simulate:** functions marked `@simulated` are replaced by LLM personas, mocked MCP servers and tools, or synthetic data.
- **Evaluate (Critico):** code-based and LLM-based evaluators, weighted (`add_evaluators({evaluator: 1.0})`); human reviews can become re-runnable benchmarks.
- **Optimize (Maestro):** registered parameters (`register_param("prompt", ...)`) are tuned with `optimize_config(total_rollouts, batch_size, explore_radius, ...)`, and graph structure with `optimize_structure(code_paths=[...])`. The paper (arXiv 2509.04642, abstract) optimizes an agent's graph and each node's "models, prompts, tools, control knobs" jointly, under rollout budgets, and uses "reflective textual feedback from traces"; it reports 12%, 4.9% and 4.86% average gains over MIPROv2, GEPA and GEPA+Merge on IFBench and HotpotQA.
- **Hosted:** the quickstart needs a RELAI account and API key, the client is `AsyncRELAI()`, results are reported to platform.relai.ai, and the pages read do not say which steps run on RELAI's servers. It targets Python agent frameworks (OpenAI Agents SDK, Google ADK, LangGraph and others).

### Similar

| tool | what it is | core pieces | system under test | hosted part | license |
| --- | --- | --- | --- | --- | --- |
| Inspect AI (UK AISI) | LLM and agent evals, 200+ built in | Task = dataset + solver + scorer; sandboxes; `.eval` logs | a Python task; external agents via a bridge | none | Python (license not read) |
| `verifiers` (Prime Intellect) | RL environments and evals | an environment is a Python package with its data, harness and scoring | a model behind an OpenAI-style endpoint | Environments Hub, optional | MIT |
| `continuous-eval` (Relari) | metrics for RAG and agent pipelines | per-module metrics (precision/recall, ranked retrieval, LLM-judged), threshold tests | a Python pipeline | none (telemetry on by default) | Apache-2.0 |
| promptfoo | LLM test runner for CI | YAML config, assertions, JSON/JUnit output, fail the build on a threshold | prompts and providers | optional share link | not read |
| GEPA | optimizer of a system's text parts | a metric that returns a score and text feedback; Pareto selection; minibatch first, full validation only on improvement | any system with text parameters | none | Python |
| OpenEvolve | open AlphaEvolve | evaluator file returns a dict of metrics; program database with islands | code regions | none | Python |
| Agent Lightning 1.0 | RL for existing agent harnesses | an LLM proxy records calls per rollout; trainer on verl | a model's weights | none | Python |

GEPA's reported numbers: 6% better than GRPO on average and up to 20%, with up to 35 times fewer rollouts, and over 10% better than MIPROv2.

## How each fits ikam

- **Harbor fits one part well: behaviors with an agent in the loop.** Its task directory is plain files with a verifier contract (`reward.json` of named metrics), which matches the owner's rule that methods and inputs are data, not code (build specs, E510), and a task directory can be stored, versioned and shared on IKAM like any other tree. It can run Claude Code or Codex against an environment where ikam is installed, which ikam cannot measure today: whether an agent using ikam's search, MCP tools and edits does the job better or cheaper than without them. Its trajectories (ATIF JSON) are what IKAM stores well: many near-identical JSON files. What it does not have: a keep rule, tolerances, two runs against noise, history across runs, or a schedule. It is Python and starts a container per trial: in E660 a trial took about 17.5 s, of which ikam's own work and the check took under 1 s, against about 50 ms for the same work on the host. That suits an agent task of minutes and not a storage or search check of milliseconds.
- **RELAI fits as ideas, not as a dependency.** Its SDK needs an account and reports results to RELAI's platform, which this public repository and the owner's private projects should not depend on; it is built for Python agent frameworks, and ikam is not an LLM agent. Two ideas transfer: an evaluator that is a weighted mix of code checks, LLM judges and human reviews turned into reruns; and Maestro's joint search over configuration and structure, which in ikam is a build spec and the Petri net or computation graph it runs.
- **Inspect, `verifiers`, `continuous-eval` and promptfoo** each solve part of the same problem for LLM applications. Inspect overlaps Harbor (both run agents in sandboxes) and needs a Python task per eval; `verifiers` and Agent Lightning train model weights, relevant only once ikam trains its own models (candle); `continuous-eval`'s ranked-retrieval metrics are what `officeqa_bench.py` already computes; promptfoo's YAML assertions and CI gating are the shape an eval spec's gates should have.
- **GEPA is the optimizer that fits the self-loop best.** Its evaluator returns text feedback with the score, and the self-loop's findings graph already holds that text (hints such as "this constant does not move north at this commit"); its minibatch-then-full validation is the self-loop's north-first procedure (E322); its Pareto selection keeps candidates that are best on any one objective, where ikam's keep rule needs one score better and the rest held.
- **OpenEvolve, ShinkaEvolve and the Darwin Gödel Machine** were already taken into E401 (archive of parents, novelty).

## Recommendation: build, on what ikam has; Harbor as an optional runner; RELAI not used

Build an eval layer as configuration, the way E401 made the self-loop configuration, and not a separate engine:

1. **An eval spec (YAML)** names suites. A suite has tasks, a runner, metrics, hard gates and tolerances. Runners: `bench` (the fixed command), `retrieval` (questions, gold pages, recall@k and MRR, as `officeqa_bench.py`), `cli` (a task directory in Harbor's format run directly on the host: `solve.sh` or a candidate's command, then `tests/test.sh` writing `reward.json`), and `harbor` (the same directory run by Harbor in a sandbox, with an agent). Scoring and keep rules stay in a protected file, as `fixed.py` does for the self-loop.
2. **Results on IKAM.** Every trial's `reward.json`, its spec lock and its trajectory are committed as facts to the findings graph (`loop/findings`), so history accumulates, deduplicates, merges across stores and can be shared on chaotica.
3. **A net drives it.** An `eval.net` (schedule, run, score, keep or flag) run by `ikam net`, on a schedule and on each merge to main. A result worse than the last kept one beyond tolerance is a regression: a contradiction fact and a `reopen`, as E401 does for a reversed keep.
4. **Any suite can score the self-loop.** Candidates become spec variants once components read build specs (E510), so a candidate costs no build; proposers stay pluggable: the catalog (today), a GEPA-style proposer that reads the hints' text and metric deltas, and later a Maestro-style one that changes a net's structure with its parameters.
5. **Off by default, and optional.** Harbor and any LLM proposer or judge are options a spec names; nothing in the kernel depends on Python or containers.

### Where it sits: on top of the compute layer, using it, not part of it

The owner asked (Dec 3) whether the eval engine should be part of the compute engine, built on top of it, or make use of it. Built on top and using it:

- **Not in the kernel.** The kernel stays generic: it has no notion of a suite, a metric or a keep rule. Eval specs, runners, scoring files and the eval net are configuration plus a runner outside the kernel (as the self-loop is `experiments/self-loop` driven by `ikam net`), so the layer can be swapped or left out, in line with the owner's rule that self-improvement is configured, not a tightly coupled feature.
- **Not in `ikam-compute` either.** That crate holds tensors and op graphs (E430 on). A trial runs a program (ikam on a corpus, Harbor, an agent); it is not a float op, so it does not belong in an op graph.
- **Using the kernel's step layer, which is already on main:**
  - A suite is a spec (`spec.rs`, E510), so its lock id names every run made under it. E661 first tries the existing kinds (a `Case` spec at a suite's root); an `Eval` kind would be a small kernel change, made only if a `Case` cannot carry a suite.
  - A trial that runs a program is a recorded step (`record_step`, E441): its output kept as bytes, a rerun a check. Trials go through the step cache (`stepcache.rs`, E428 and E443): the key is the runner, the inputs (the ikam binary's id, the corpus tree, the spec lock) and the platform's properties. A timing is reused only on the same platform; agent and LLM-judge trials are marked do-not-cache or salted, so each run is new evidence, not a cache hit.
  - Scoring is a pure derivation (`apply`): a score is a function of the answer, the gold and the scorer, memoized in the ledger and recomputed by fsck. Changing a scorer or a gate rescores stored answers without rerunning a trial.
  - The eval net fires its transitions through steps (`net_fire_step`, E441), so every firing names the step that made its output and `net_verify_steps` re-checks a history. Every number traces back to a firing, a step, its inputs and the spec lock.
- **What incremental buys, and what it does not.** A rerun with the same binary, corpus and spec is a cache hit; a changed scorer reruns only scoring; a changed corpus reruns only the trials that read it. A new ikam binary changes every trial's key, so every trial reruns after a code change [inference: a narrower key, such as a hash of only the crates a runner calls, would make that incremental too; not built]. Op-graph features (E450 incremental graph compute, E458 traced evaluation) apply only where a scorer is itself a compute graph, such as an embedding-based metric.

## Hypotheses

- **H1. Harbor can drive ikam from a task directory with no model and no change to ikam.** Source: Harbor's task and verifier docs. Status: confirmed by E660 (`experiments/eval-engine/ikam-search`: the oracle scored recall, precision and F1 of 1.0 on 6 of 6 trials, `nop` 0.0; about 17.5 s a trial, 5.5 s of setup and 10.8 s after the check).
- **H2. A local `cli` runner gives the same rewards as Harbor on the same task directories, at a small fraction of the time a trial takes.** Source: E660 (the same solution and check on the host: about 50 ms). Status: open (E661).
- **H3. Trial results stored as facts on IKAM cost a small fraction of the raw JSON across repeated runs, and replay exactly.** Source: E401's findings graph at 5% of `log.md`; E579's backups. Status: open (E662).
- **H4. The retrieval harnesses expressed as eval specs reproduce E501's and E640's numbers.** Source: E500, E501, E640. Status: open (E663).
- **H5. An eval net run on each merge would have flagged the regressions found by hand, with few false alarms under the two-run rule.** Source: the experiments README's keep rule; the merges of PRs 161 to 213. Status: open (E664).
- **H6. An agent that uses ikam's MCP tools completes search-and-edit tasks with fewer tokens or more correct answers than the same agent with plain file tools.** Source: the agent-tools checks; Harbor's installed agents. Status: open (E665; needs a model API key and money, so it waits on the owner).
- **H7. A reflective proposer that reads the hints' text keeps more changes per test-hour than the catalog proposer.** Source: GEPA (arXiv 2507.19457), Maestro (arXiv 2509.04642). Status: open (E666; needs build specs read by the bench and an LLM).
- **H8. A Pareto archive over the suites' metrics finds candidates the single keep rule discards.** Source: GEPA's Pareto selection. Status: open (E667; an option, off by default).

## Unknowns

- Whether Harbor's Apple container runtime works on the owner's Mac with ikam's binary [not tried; Docker is the documented default].
- Where RELAI's optimizer runs (local or on its servers) [the pages read do not say].
- Inspect's and promptfoo's licenses [not read].
- How much a Claude Code or Codex trial costs on ikam tasks [needs E665].
