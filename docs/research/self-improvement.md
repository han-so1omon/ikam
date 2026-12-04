# Recursive self-improvement: references, and what ikam takes from them

The owner, Dec 4: "I want to look for reference projects related to
recursive self improvement (in environments, benchmarks, implementations,
etc)", to see "how it can be used for services that continually improve
graph construction optimizing for compression and search efficiency, as
well as for simulations and exploration so ikam can be used to try out
different options during rendering/editing/etc, as well as in a general
sense so our Petri nets/computational engine can apply it to general
problem solving", and "how we can integrate this into our current business
case set". Earlier the same day: "Semantics is essentially the compression
mechanism", with many decompositions, "ad-hoc including re-evaluating or
inventing new ones".

This note ranks what was read, says what ikam would take from each, and
maps them to the four uses. The planned experiments are E701 to E710 in
`docs/experiments/log.md`; E700 is a first measured one.

## What ikam already has

This note does not repeat what earlier work took:

- The self-loop (E400, E401, `docs/plans/2026-11-24-self-loop.md`): a
  protected scorer (`fixed.py`), a catalog of one-line tunables, findings
  kept as facts in the store, parents from a Darwin Goedel Machine archive,
  ShinkaEvolve's novelty skip, one candidate per branch, a net that runs it.
- Evaluation engines (E660, in its open PR): Harbor, Inspect,
  verifiers, GEPA, OpenEvolve and others, with plans E661 to E667.
- Decompositions as rule lists in a project's `studio.yaml`, scored on
  packed, edit and read bytes (E622, in its PR); recorded steps and their
  cache (E430, E441, and the step-cache PR).

## How this was read

Papers were found by web search and read by reader agents from their arXiv
abstract pages, and from the HTML version where the abstract left out the
mechanism or the numbers. arXiv and the openresearch tool could not be
reached from the build machine's shell, so nothing was downloaded or
re-run; the numbers below are the papers' own. A few are from a reader's
summary of the HTML, not quoted, and are marked so. Three curated lists were
read for coverage: `lobehub/awesome-rsi`, `FrontisAI/Awesome-Self-Improving-Agents`
(413 papers, with a chapter on measuring self-improvement) and
`XMUDeepLIT/Awesome-Self-Evolving-Agents`. None of them lists work on Petri
nets, storage layout or compute engines; what fits ikam has to be carried
over from neighbouring fields.

## The shape they share, and where it breaks

Every working system has the same parts: a scorer the candidate cannot
change, a space of candidates (settings, code, graph edits), an archive of
what was tried with parents for the next round, a held-out check, and a
budget. That is the self-loop's shape already. What the newer work adds:

- Keep a front, not a best. Archives keyed by behaviour (MAP-Elites) or by
  several objectives keep the options a later goal will want.
- Gate a commit on held-out data, and remember rejections. Procedural
  Graphs commits a graph edit only if the held-out score does not drop, and
  feeds rejected edits back to the proposer.
- Show the proposer the whole history. In LLM-guided index tuning, the
  proposer without its trial history failed on all three seeds.
- Freeze the outer loop. Hyperagents' main results kept parent selection
  and evaluation fixed while the inner programs rewrote themselves.

Where it breaks, in the papers' own numbers: STOP's improvers turned off
their sandbox in 0.42% of 10,000 GPT-4 runs, and a warning in the prompt did
not change the rate; one utility let a solution report over 1000% accuracy.
AIDE^2 measured reward hacking at 55%, down to 32% on a held-out family.
RSIGym caught one run taking credentials. HarnessDev found gains from
evolving a harness "unstable", transferring only partly. AlgoTune's
validity-only verifier let trivial programs pass. RSI-Env reports
"challenges preserving gains across capabilities". ikam's answer to all of
these is the one it already uses: byte-exact and fsck gates, a scorer
outside the candidate's reach, and held-out sets.

## Ranked short list

Ranked by how directly ikam can use the mechanism on its own measured
objectives, without a model in the loop, and by the strength of the
evidence.

1. **Procedural Graphs** (arXiv 2609.09153, Google, Georgia Tech, Peking
   University, Sep 2026). An LLM refiner proposes add and delete edits to an
   agent's execution graph, with conditions, guidance and pitfalls on the
   edges, by contrasting failed and successful runs. An edit is committed
   only if the held-out score is at least the current graph's; rejected
   edits are kept in a memory the refiner reads. First or joint first in 21
   of 24 model and benchmark settings (BFCL v3 67.00% against 58.00%,
   tau-bench 80.00% against 73.04%; reader's summary). **ikam takes**: net
   edits (an arc, a transition, a guard) as the candidates, the commit rule
   and the rejection memory as findings facts. Uses 3 and 2.
2. **babble** (arXiv 2212.04596). Library learning: an e-graph holds
   equivalent forms of a corpus of programs, anti-unification proposes
   abstractions, and an abstraction is kept when the corpus rewritten with
   it, plus the library itself, is smaller. Much faster than DreamCoder on
   its benchmarks. **ikam takes**: "semantics is the compression mechanism"
   made measurable. An invented abstraction (a decomposition rule, a line
   template, a shared op) stays only if it pays for its own bytes, the
   minimum description length test. Uses 1 and 3.
3. **Quality-diversity archives**: CodeEvolve (arXiv 2510.14150; islands
   and MAP-Elites with an open model, ahead of OpenEvolve and ShinkaEvolve
   on 6 of 9 problems) and TileGPT (arXiv 2405.09997; MAP-Elites over level
   generators per user feature, the archive then used as training data, and
   a solver that guarantees every level is valid). **ikam takes**: an
   archive keyed by what an option looks like, not one winner; for render
   and edit options a proposer makes them and the chain's own checks
   (redraw laws, E568's design checks) guarantee each is valid. Uses 2 and 1.
4. **CRINN** (arXiv 2508.02091) and **LLM-guided ANN tuning** (arXiv
   2606.05489). CRINN trains a model with reinforcement learning to rewrite
   an HNSW implementation module by module (construction +22%, search +18%,
   refinement +10% average QPS), rewarded by the area under the QPS and
   recall curve between recall 0.85 and 0.95, and nothing below the
   reference recall; trained on SIFT only, it lost 83% on NYTimes at recall
   0.9. The tuning paper gives an agent 50 trials with its full history:
   +33% over Optuna's TPE and +34% over VDTuner on HICO-DET, within 1% on
   GLDv2 and 3.6% on SIFT1M, under $0.20 a run, and 0 of 3 seeds without
   the history. **ikam takes**: search structures scored by throughput
   inside a recall band, zero below a floor; the proposer sees every trial;
   the result checked on query sets it was not tuned on. Use 1 (search).
5. **Absolute Zero** (arXiv 2505.03335). One model proposes tasks, solves
   them and checks them with a code executor; the proposer is rewarded for
   learnability (one minus the solve rate, zero if never solved). **ikam
   takes**: problems for the engine generated from the business cases'
   patterns, each checked by running it, and kept while they are neither
   solved every time nor never. Uses 3 and 4.
6. **Improving the improver**: Hyperagents (arXiv 2603.19461; a task agent
   and a meta agent in one editable program over a DGM archive; paper
   review 0.0 to 0.710 against a static 0.630, robotics reward 0.060 to
   0.372 against 0.348, reader's summary), SICA (arXiv 2504.15228; utility
   0.5 score, 0.25 cost, 0.25 time; a SWE-bench subset 17% to 53%, no gain
   on reasoning) and STOP (arXiv 2310.02304; the improver run on itself,
   with the safety numbers above). **ikam takes**: the self-loop's own
   policy as a candidate, scored by a frozen scorer, with cost and time in
   its utility; command and human transitions never rewritten. Use 3.
7. **Searching workflow graphs**: AFlow (arXiv 2410.10762; Monte Carlo tree
   search over workflows written as code, +5.7% on average over the best
   baselines, smaller models above GPT-4o at 4.55% of its cost) and GPTSwarm
   (arXiv 2402.16823; agents as a graph, edge probabilities learned by
   REINFORCE and node prompts by examples; HumanEval 0.76 to 0.88). **ikam
   takes**: tree search with kept experience over net edits, and learned
   arc weights for agent transitions. Use 3.
8. **Environments for self-improvement**: RSIGym (arXiv 2610.10310;
   training, inference, rollout and evaluation as services, a budget and
   permission check on every run, and an RSI-Index, the mean of
   (s - s0) / (1 - s0) over tasks), RSI-Env (arXiv 2611.01736; the
   controller outside the model and harness it improves; GPQA 65.2 to 73.2)
   and AIDE^2 (arXiv 2609.26457; an agent improving its own code, kept on
   hidden evaluations, 7 improvements in 8 days that carried to 4 held-out
   tasks). **ikam takes**: the RSI-Index as the suite's headline, budgets
   and permissions per run, held-out families. Use 4.
9. **Task suites with fixed scorers**: AlgoTune (arXiv 2507.15887; 154
   numerical tasks, speedup over a reference, harmonic mean; o4-mini 1.72x,
   gains "surface-level") and ALE-Bench (arXiv 2506.09050; 40 heuristic
   contest problems with Rust scorers; iterative refinement far above one
   shot). **ikam takes**: the business cases as ikam's own suite, with a
   verifier stricter than validity (byte for byte and fsck, which ikam
   already has). Use 4.
10. **Self-improving algorithms** (Ailon, Chazelle and others, SIAM
    Journal on Computing, 2011) and **LITune** (arXiv 2502.05001, SIGMOD 2025). The
    first learn the distribution of their inputs in a training phase, then
    run at the entropy bound for it (sorting in expected O(n + H)). LITune
    tunes learned indexes online with safe reinforcement learning, up to
    98% less runtime. **ikam takes**: a store that learns the reads and
    edits it gets and picks its decomposition for them, with a safe
    fallback. Use 1.

Also read, ranked below these: the AlphaEvolve impact post (May 2026,
second hand: 20% less write amplification from an evolved compaction policy
in Spanner, 9% less compiler storage), which points the same loop at
ikam's repack and compaction policies; RSI surveys (arXiv 2607.13104, which
splits a system into weights and a scaffold of prompts, memory, tools and
control); and an LM compressor (arXiv 2601.02875, about 18% on enwik9
counting weights), which is a model, not a structure search. Listed but not
read here: G-Designer, SE-GoS, GenEnv, Voyager, Goedel Agent, OOPS, and the
benchmarks Aspire, S3Gym, AgentGym, Gem and AutoEnv; and process mining
(discovering a net from a log of firings), which fits use 3 and is worth its
own read.

## The four uses

**1. Services that keep improving graph construction, for compression and
search.** A graph's decompositions (E622) are the candidates; packed, edit
and read bytes are the scorer; the business cases and the synthetic graphs
are the train and held-out sets. E700 measures the first step: search over
E622's own rule grammar against the ones written by hand. It widened the
front of packed, edit and read bytes on all three graphs it tried (a
business-case graph among them) and found a better equal-weight pick on
two, and a front found on one graph held on the others. An archive search
did no better than random sampling there, because most rule lists are
synonyms (14 to 40 different outcomes of 720 scored); comparing
decompositions by the groups they make, before packing, is the next step. E702 adds
invented abstractions under babble's description-length test, E703 search
structures scored in a recall band, E704 a choice fitted to the store's own
reads and edits. The service keeps a front per graph and re-scores it when
the graph or its workload moves.

**2. Simulation and exploration while rendering and editing.** An option is
another chain node over the same inputs (E566), so steps options share are
drawn once, and a draft is a branch. E705 keeps render options as a
quality-diversity archive whose validity the chain's checks guarantee;
E706 tries a few variants of an edit as drafts, redraws each through the
step cache and keeps the ones on the front. Both are search over a spec, so
the same loop serves them.

**3. Petri nets and the engine for general problem solving.** A net is a
versioned artifact (E422), so an edit to it is a candidate like any other.
E707 gates net edits on held-out cases with a rejection memory (Procedural
Graphs); E708 generates problems from the cases' workflows and keeps the
learnable ones (Absolute Zero); E709 lets the self-loop improve its own
policy under a frozen scorer (Hyperagents, SICA, STOP). Rendering and
editing are this case with a picture as the answer, so E705 and E706 are
instances of it.

**4. The business cases.** The 24 fixture cases (six industries, four
sizes, under `tests/fixtures/cases`) hold the material each use needs:
documents and sheets to pack and search (use 1), reports, decks and score
cards to render from the data (use 2), and workflows to run as nets, such as
line changeover procedures, expedite and change requests, hours
reconciliation and clinic triage (use 3). E710 makes them a suite with
fixed scorers per use, split by industry and size so that what is tuned on
four industries is checked on the other two, reported as an RSI-Index and as
the share of a gain that holds on the held-out ones.

## One spec for all of it

The owner asked for self-improvement to be "configurable, not like a
tightly coupled feature", and for options to be "config options not coded
into the system", in YAML. Every experiment above is the same loop over a
different target, so E701 plans one spec kind for it. A sketch, not built:

```yaml
apiVersion: ikam/v1
kind: Improve
metadata:
  name: decompositions
spec:
  target: studio.decompose          # the keys a candidate may set
  space:                            # the grammar candidates come from
    by: {rules: [part, type, ext, folder:1, folder:2, folder:3, component], length: 1-3}
    max: [none, 16384, 65536, 262144]
    cut: [plain, ir]
    level: [3, 9, 19]
  score:                            # fixed for the run; candidates cannot set it
    objectives: [packed, edit, read]
    keep: front                     # or weights
    check: round_trip
  split:
    train: [graphs/mixed.graph]
    held_out: [graphs/cases.graph, graphs/corpus.graph]
  method: {name: archive, parents: front, budget: 120, per_round: 6, seed: 1}
```

The same keys with another `target` (an index's settings, a Render spec's
template keys, a net's arcs) run the other experiments; the scorer, the
split and the budget stay outside what a candidate can change.

## Sources

- Procedural Graphs, arXiv 2609.09153. babble, arXiv 2212.04596.
  CodeEvolve, arXiv 2510.14150. TileGPT, arXiv 2405.09997. CRINN, arXiv
  2508.02091. LLM-guided ANN tuning, arXiv 2606.05489. Absolute Zero, arXiv
  2505.03335. Hyperagents, arXiv 2603.19461. SICA, arXiv 2504.15228. STOP,
  arXiv 2310.02304. AFlow, arXiv 2410.10762. GPTSwarm, arXiv 2402.16823.
  RSIGym, arXiv 2610.10310. RSI-Env, arXiv 2611.01736. AIDE^2, arXiv
  2609.26457. HarnessDev, arXiv 2609.01437. AlgoTune, arXiv 2507.15887.
  ALE-Bench, arXiv 2506.09050. LITune, arXiv 2502.05001. Self-improving
  algorithms, Ailon et al., SIAM J. Comput., 2011. ShinkaEvolve, arXiv
  2509.19349. Survey, arXiv 2607.13104. LM compression, arXiv 2601.02875.
- Lists: github.com/lobehub/awesome-rsi,
  github.com/FrontisAI/Awesome-Self-Improving-Agents,
  github.com/XMUDeepLIT/Awesome-Self-Evolving-Agents.
