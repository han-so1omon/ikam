# Univer and similar spreadsheet engines: lessons for ikam

Review date: 2026-11-29. Read-only research from official docs, architecture pages, published package docs and READMEs. Every claim below comes from a page listed in the Sources section, unless it is marked as inference or as not verified. Versions seen: Univer docs (collaboration SDK docs v1.6.2), ironcalc_base 0.9.1, formualizer 0.4 to 0.8, sheetport-spec 0.3.0.

What ikam wants from this review:
1. Run-time build specs that reference data (files, corpora, business-case workbooks, templates), with that data ingested into ikam as artifacts.
2. A shared multi-project ikam host. Projects stay separate by default, access is scoped to granular fragments, and merges happen on a scope when authorized.
3. Formulas as ikam compute graphs.

---

## 1. Univer (dream-num/univer, docs.univer.ai)

### 1.1 Document model and serialization
- **Workbook snapshot `IWorkbookData`**: `id`, `name`, `appVersion` (model version), `locale`, `styles` (a `Record<string, IStyleData>` shared across the workbook), `sheetOrder` (an array of sheet ids), `sheets` (a map from sheet id to `Partial<IWorksheetData>`), and `resources?` (plugin-owned data). Snapshots are created with `univerAPI.createWorkbook(data)` and saved with `fWorkbook.save()`. The worksheet level has `getSheet().getSnapshot()`.
- **Worksheet `IWorksheetData`**: `id`, `name`, `tabColor`, `hidden`, `freeze`, `rowCount`, `columnCount`, default sizes, `mergeData` (an array of `IRange`), `cellData`, `rowData`, `columnData`, header configuration, `showGridlines`, `rightToLeft` and `defaultStyle`.
  - `cellData` is an `IObjectMatrixPrimitiveType<ICellData>` nested by row index, then column index. It is sparse in practice: `cellData: {}` is valid for a 30×10 sheet.
- **Cell `ICellData`**:
  - `v`: the raw value. For a formula cell it holds the formula's result.
  - `f`: the formula string.
  - `si`: a shared-formula id. Many cells reuse one formula, and offsets resolve relative to the reference cell.
  - `s`: a style id into `styles`, or an inline `IStyleData`.
  - `p`: rich text, which is itself a Univer Doc. When `p` and `v` are both set, `p` is displayed.
  - `t`: a `CellValueType` (string, number, boolean or force-text).
  - `custom`: arbitrary JSON. It is overwritten on update, not merged.
- **Plugin data in snapshots (`resources`)**: a plugin calls `IResourceManagerService.registerPluginResource({ pluginName, businesses, toJson(unitId), parseJson(json), onLoad(unitId, resource), onUnLoad(unitId) })`. Data is stored under `snapshot.resources` and keyed by `pluginName`. `businesses` (sheet, doc or slide) controls when a resource is loaded.

### 1.2 Formula engine
- **Layers**: Model (raw formula data and location) → Engine (parse, dependency analysis, evaluate) → Service (environment, function registry, names, supertables, scheduling) → Command and Controller → Function implementations.
- **Pipeline**:
  1. The Lexer produces `LexerNode`s, and infix is converted to postfix.
  2. The Parser produces an `AstNode` tree: `FunctionNode`, `ReferenceNode`, `OperatorNode`, `LambdaNode`, `UnionNode`, `PrefixNode`, `SuffixNode` and `ValueNode`. `LET` is rewritten as a lambda.
  3. The Interpreter evaluates recursively over value objects: `NullValueObject`, `ErrorValueObject`, `Number/String/BooleanValueObject` (decimal.js precision), `ArrayValueObject` (matrix operations with slicing, filtering, aggregates and an inverted index for lookups), `LambdaValueObject` and `ReferenceObject`. Async functions return `AsyncObject`s, which the interpreter awaits.
- **Dependency graph and dirty tracking**: the Dependency module marks the formulas that need recalculation and outputs an execution order for the dirty subset only. The docs' example: when A1 changes, A2 to A5 are dirty, and the order is A2 → A3 → A5 → A4. INDIRECT and OFFSET are handled by running the lexer and parser ahead of time to resolve their target ranges.
  - **Not documented in the pages read**: the graph's storage structure, range indexing beyond the inverted index, and how the graph is updated after structural edits.
- **Scheduling**: `CalculateFormulaService` runs circular dependencies together and reports progress (total and completed counts). It re-marks array formulas as dirty after their results return. It uses `requestImmediateMacroTask` to avoid the 4 ms `setTimeout` clamp and to allow `stopCalculation()`.
  - Workbook-level iterative calculation: `setCalculationSettings({ iterativeCalculation, maxIterations, maxChange })`.
  - Calculation on open: `initialFormulaComputing` takes `CalculationMode.FORCED`, `WHEN_EMPTY` (the default: calculate only cells with no stored value) or `NO_CALCULATION`. In other words, the stored `v` acts as a cache.
- **Non-formula features in the same recalculation**: `IFeatureCalculationManagerService` lets pivot tables, conditional formatting and data validation register a dependency range and a `getDirtyData` callback. The callback returns a dirty area and temporary data for downstream formulas. Doc and slide formulas register through `IOtherFormulaManagerService`.
- **Dependency inspection (Facade `FFormula`)**: `getCellDependencyTree`, `getAllDependencyTrees`, `getRangeDependents`, `getInRangeFormulas`, `getFormulaExpressTree` (parse without evaluating), `executeFormulas` (batch evaluation of formula strings), `upsertExternalReference` and `removeExternalReference`.
  - Events: `calculationStart`, `calculationProcessing`, `calculationEnd` and `calculationResultApplied`.
  - The docs note that "Normal facade mutations such as range.setFormula() already mark formula data dirty and schedule calculation automatically."
- **Web worker and server**:
  - The main thread loads the formula plugins with `notExecuteFormula: true`.
  - The worker loads `UniverSheetsPlugin` with `onlyRegisterFormulaRelatedMutations: true`, plus `UniverFormulaEnginePlugin`, `UniverRPCWorkerThreadPlugin` and `UniverRemoteSheetsFormulaPlugin`.
  - `DataSyncPrimaryController` calls `createInstance` and `syncMutation` on the worker's `IRemoteInstanceService`. The worker sends its results back as mutations through `IRemoteSyncService`.
  - `@univerjs/rpc` uses `toModule` and `fromModule` proxies over a channel. The same RPC works "between any two Univer instances" (server, Electron) given a `messageProtocol`.
  - Headless Univer runs on Node.js 18.17 or later ("isomorphic by design").

### 1.3 Plugins, dependency injection, commands and Facade
- **Plugins**: everything is a plugin, typed by `UniverInstanceType` (UNKNOWN or global, DOC, SHEET, SLIDE, and so on).
  - Dependencies are declared with `@DependentOn` and topologically sorted. A missing dependency is auto-registered with its default configuration.
  - Lifecycle hooks: `onStarting` (register into DI), `onReady`, `onRendered` and `onSteady`.
  - A non-global plugin starts when the first unit of its type is created.
- **Dependency injection (redi)**: modules are lazily initialized. Public modules are exported from the plugin's `index.ts`. Plugins with an `override` config field can replace internal modules. Passing `null` falls back to the parent injector. Services sit behind abstract interfaces, for example `IClipboardService` with browser and mobile implementations.
- **Commands**: `ICommandService.registerCommand` and `executeCommand` handle three kinds:
  - **COMMAND**: business logic. It may be async and may dispatch others.
  - **MUTATION**: a change to snapshot-saved data. It is synchronous, dispatches nothing, and is "the smallest unit of conflict resolution."
  - **OPERATION**: non-persisted state such as scroll or selection. It is synchronous and not conflict-resolved.

  Undo is implemented by generating inverse mutations. Command events carry `ICommandInfo { id, type, params }` with serializable params. This is what allows collaboration, recording and other non-intrusive extensions.
- **Facade**: `univerAPI` wraps the services, for example `getFormula()`, `getActiveWorkbook()`, `createWorkbook()` and `disposeUnit()`.

### 1.4 Configuration and extension without core changes
- **Functions**:
  - Through plugin configuration: `univer.registerPlugin(UniverFormulaEnginePlugin, { function: [[Customsum, 'CUSTOMSUM']] })` or the preset `formula.function`.
  - At run time through DI: `IFunctionService.registerExecutors(...)`, `IDescriptionService.registerDescription(...)` and `LocaleService.load(...)`.
  - Through the Facade service: `registerFunction({ name, func, description, locales, async })` and `registerAsyncFunction(...)`, which return an `IDisposable`, so a function can be unregistered.
  - Descriptions and locales (`IFunctionInfo`) are data kept separate from the implementation.
  - Caveat: "if `UniverFormulaEnginePlugin` runs in a worker, you need to register the formula algorithm there."
- **Behaviour**: plugin config objects such as `notExecuteFormula` and `initialFormulaComputing`, presets, DI overrides, and `resources` for plugin models.

### 1.5 Collaboration and versioning
- **Algorithm**: OT, not CRDT. Operations carry type, params, coordinates and `baseRevision`. The server assigns a globally unique `revision`, transforms stale operations, ACKs the sender and broadcasts to others.
  - Every pair of operation types needs a transform, which scales as O(n²). Document types register transforms with a `TransformService`.
  - Consecutive operations merge into **changesets**.
  - Conflicts that can't be resolved automatically "disconnect collaborative editing ... while preserving the conflict context."
- **History**: the server stores every operation and replays to any revision, with periodic snapshots to speed this up.
- **Client**: a seven-state machine (Synced, Pending, Awaiting, AwaitingWithPending, FetchMiss, Offline, Conflict), with offline caching and fetch of missed revisions.
- **Collaboration SDK** (`UniverCollabEndpoint`, `UniverCollabService`): it uses a Database Adapter to store "snapshots, changesets, revisions, and submission idempotency state atomically," with Redis pub/sub for multiple nodes. "The SDK provides only the collaboration core." Users, roles and sharing belong to the application.

### 1.6 Import and export
- `.xls`, `.xlsx`, `.csv` and `.tsv` import, and `.xlsx`, `.csv` and `.tsv` export, go through a **server-side conversion backend** (`@univerjs-pro/exchange-node`, `@univerjs-pro/exchange-client`), with or without collaboration.
- Built-in import and export menus were removed in v1.2.0.
- Exports are licence-metered (error codes such as `LICENSE_EXPORT_QUOTA_EXCEEDED`).

### 1.7 Templates
- There is no first-class template concept in the pages read. Templates amount to snapshots passed to `createWorkbook`, plus `custom` and `resources` for metadata.

### 1.8 Licence
- Open-source core and plugins: **Apache-2.0**.
- **Univer Pro** (collaboration, import and export, printing, pivot) is commercial. "Commercial production deployments require a valid Business or Enterprise license."
- The free tier includes 1 collaboration node, 3 connections and 10 watermark-free exports a month.

---

## 2. HyperFormula (Handsontable)

- **Model**: a headless engine built from arrays or sheets (`buildEmpty`, `buildFromArray`).
  - Address mapping per sheet is configurable through `chooseAddressMappingPolicy` (default AlwaysDense).
  - `maxRows` defaults to 40,000 and `maxColumns` to 18,278.
  - No file format of its own was documented in the pages read.
- **Parsing**: the Chevrotain LL(k) grammar in `FormulaParser.ts`.
  - **AST cache with relative addressing**: references are stored as offsets from the host cell, so `B2`, `B3` and `B4` with the same relative form share one AST. The offsets are lossless given the absolute address.
- **Dependency graph**: every cell is a node, and every range used in formulas is also a node. There is an edge X→Y "iff the formula in cell X includes the address of cell Y."
  - **Range decomposition**: a range is built from a smaller existing range plus its last row. For example, B5:D20 is B5:D19 plus B20, C20 and D20. This avoids n²/2 edges for growing ranges and lets associative functions (SUM, MAX, COUNT) reuse shared range nodes.
  - Evaluation follows topological order, which "exists if and only if there is no cycle."
  - Inspection: `getCellPrecedents` and `getCellDependents` return the immediate neighbours. A breadth-first search gives the transitive closure.
- **Recalculation**: "Usually, only cells marked as 'dirty' are calculated selectively."
  - Volatile functions "are always treated as 'dirty'".
  - COLUMN, ROW, COLUMNS, ROWS and FORMULATEXT behave as volatile only for structural operations such as adding or removing rows or columns.
- **Lazy CRUD**: row and column inserts and moves don't rewrite references at once. The history of operations is recorded and applied when a formula is displayed or recalculated, capped by `maxPendingLazyTransformations` (default 50).
- **Batching and undo**:
  - `batch(cb)` and `suspendEvaluation()` / `resumeEvaluation()` evaluate once and return the list of changed cells.
  - Undo and redo cover CRUD and move operations, keep `undoLimit` entries (default 20), and treat a batch as one undo entry.
- **Configuration**: `ConfigParams` covers the following.
  - Engine: `licenseKey`, `chooseAddressMappingPolicy`, `context` (arbitrary data passed to custom functions), `evaluateNullToZero`, `maxRows`, `maxColumns`, `useArrayArithmetic`, `useColumnIndex`, `useStats`.
  - Syntax: argument and array separators, `functionPlugins`, `ignoreWhiteSpace`, `language`.
  - Dates: `dateFormats`, `leapYear1900`, `nullDate`, `nullYear`, parse and stringify hooks, `timeFormats`.
  - Numbers: `currencySymbol`, `decimalSeparator`, `precisionEpsilon`, `precisionRounding`, `smartRounding`, `thousandSeparator`.
  - Strings: `accentSensitive`, `caseFirst`, `caseSensitive`, `ignorePunctuation`, `localeLang`, `matchWholeCell`, `useRegularExpressions`, `useWildcards`.
- **Custom functions**: a `FunctionPlugin` subclass with static `implementedFunctions`. Each entry gives a `method` and `parameters` (`argumentType`, `defaultValue`, `optionalArg`), plus `repeatLastArgs`, `isVolatile` and `sizeOfResultArrayMethod`.
  - Translations per language are mandatory, and there are `aliases`.
  - Registration is through the static `HyperFormula.registerFunctionPlugin(Plugin, Translations)` "**before** you create your HyperFormula instance," or the `functionPlugins` config option.
- **Collaboration and templates**: none in the pages read.
- **Licence**: **GPLv3** (`licenseKey: 'gpl-v3'`) or a proprietary licence bought from Handsontable.

---

## 3. IronCalc (Rust)

- **Repository**: the engine plus an xlsx reader and writer, organised as `base`, `xlsx`, `bindings` and `webapp`. Bindings target Python, JavaScript (wasm: `@ironcalc/wasm`, `@ironcalc/wasm-xlsx`) and Node.js.
- **Model**: `Model` holds `workbook: Workbook` ("A Rust internal representation of an Excel workbook"), parsed formulas and "a list of cells with its status (evaluating, evaluated, not evaluated)."
  - Input goes through `set_user_input(sheet, row, column, value)`, which takes strings and casts them to typed values.
  - Persistence uses `to_bytes()` and `from_bytes()`, an internal binary representation. The crate depends on bitcode and serde. xlsx is the interchange format.
- **Evaluation**: `evaluate()` uses "a two-phase algorithm that correctly handles dynamic arrays."
  - Phase 1 handles spill-capable cells first, with restarts capped at N².
  - Phase 2 "evaluates every remaining cell in natural order."
  - Inference: this is a full pass with on-demand recursion and per-cell state, not an incremental dependency graph. No persistent dependency graph is documented in the pages read.
- **UserModel**: undo and redo as user diffs, in a careful order to avoid index drift; for example, `DeleteRow` diffs run bottom to top. `pause_evaluation` and `resume_evaluation` control automatic evaluation.
  - **Collaboration primitive**: `flush_send_queue()`, which returns pending diffs as bytes, and `apply_external_diffs()`, used "to keep two remote models in sync." There is no server or OT layer.
- **Custom functions and templates**: not documented in the pages read.
- **Licence**: **MIT or Apache-2.0**. Bundled Unicode CLDR data is under Unicode License v3, and the fonts are under SIL OFL 1.1.

---

## 4. Formualizer (Rust, with Python bindings) and SheetPort

- **Crates**: `formualizer-parse` (tokenize, parse, pretty-print), `formualizer-eval` (the calculation core with resolver and provider traits), `formualizer-workbook` (the workbook API with undo and redo), and `sheetport`. I/O features: `calamine` (xlsx and ods read), `umya` (xlsx read and write) and `json`.
  - The project claims more than 320 Excel functions.
- **Engine** ("Formualizer Dependency Graph Engine ... incremental formula evaluation with dependency tracking"):
  - An incremental dependency graph with CSR edges plus `delta_edges`, cycle detection and topological scheduling (`Scheduler`, `Schedule`, `Layer`).
  - `EvalDelta` and `RecalcPlan` describe incremental recalculation.
  - Optional Rayon parallelism.
  - Apache Arrow columnar sheet storage with delta and spill overlays.
- **`EvalConfig` options** (the field comments are useful design notes):
  - `range_expansion_limit`: "Ranges with size <= this limit are expanded into individual Cell dependencies."
  - `stripe_height`, `stripe_width` and `enable_block_stripes`: "dense range indexing."
  - `sheet_index_mode`: `Eager` builds the full interval-tree index on insert. `Lazy` defers it until the first range query. `FastBatch` batch-builds for bulk loads.
  - `defer_graph_building`: ingest values now, build graph edges on demand.
  - `use_dynamic_topo`: "Pearce-Kelly algorithm."
  - `pk_reject_cycle_edges`.
  - `max_layer_width`: "Maximum width for parallel evaluation layers."
  - `cycle`: detection mode and policy.
  - `max_open_ended_rows` and `max_open_ended_cols`: bounds for `A:A`-style references.
  - `deterministic_mode`: injects clock, timezone and RNG seed.
  - `date_system` (1900 or 1904), `formula_parse_policy`, and the `max_vertices`, `max_eval_time` and `max_memory_mb` hooks.
  - Change tracking and undo: `ChangeLog`, `ChangeEvent` and an `ActionJournal` with `GraphUndoBatch`.
  - `CalcObserver` has an `on_dirty_propagation` hook.
- **Function trait**: `name`, `namespace`, `eval(args, ctx)`, `caps() -> FnCaps`, `min_args`, `variadic`, `volatile`, `arg_schema`, `aliases`, **`function_salt() -> u64`**, `eval_reference` (for reference-returning functions) and `dispatch`.
  - Capability flags seen: PURE, VOLATILE, REDUCTION, RETURNS_REFERENCE.
  - `function_registry` provides `register_function`, `register_alias` and `get`.
  - The `function_contract` module is described as "Optional function-owned dependency contracts."
- **Python**:
  - `wb.register_function(...)` takes `min_args` and `max_args`. "Custom functions are workbook-local and take precedence over global built-ins." Overriding a built-in needs `allow_override_builtin=True`. Exceptions map to `#VALUE!`, and ranges arrive as nested lists.
  - `wb.get_eval_plan(...)` shows the vertices and parallel layers before computing.
  - `recalculate_file()` writes cached values back into xlsx.
- **SheetPort (FIO manifest spec 0.3.0)**: a spreadsheet as a typed function, defined in YAML or JSON.
  - Top level: `spec: fio`, `spec_version` (semver; an incompatible major version is rejected), `capabilities.profile` (`core-v0`, or the reserved `full-v0`), `manifest { id, name, description, tags, workbook { uri, locale, date_system, timezone }, metadata }`, and `ports[]`.
  - Each port has `id`, `dir` (`in` or `out`), `shape` (scalar, record, range or table), `location` (selectors `a1`, `name`, or `layout: header_contiguous_v1 { sheet, header_row, anchor_col, terminate: first_blank_row | sheet_end | until_marker }`), `schema` (types string, number, integer, boolean, date or datetime; records with fields; tables with columns and keys), `constraints` (min, max, pattern, enum, nullable), `units`, and `default` (input ports only).
  - Unknown fields are rejected.
  - Runtime flow: validate → bind selectors → write inputs → recalculate → read outputs.
  - Validation errors carry a JSON-path `path`.
  - The Python API adds batch scenarios and `evaluate_once(freeze_volatile=True)`.
- **Licence**: **MIT or Apache-2.0** (the PyPI metadata lists MIT).

---

## 5. Luckysheet and its successors

- **Status**: Luckysheet is "no longer maintained" and was archived on 2025-10-30. The README recommends **Univer**, which comes from the same organisation, as the successor. **FortuneSheet** (ruilisi) is a community TypeScript fork with "the same" data structure apart from renames.
- **Model**: `celldata` is a 1-D `{r, c, v}` list used only at initialization, which is expanded into the 2-D `data[r][c]` matrix.
  - Cell fields: `v` (value), `m` (display text) and `ct { fa, t }` (format).
  - **`calcChain`** is persisted in the file as an array of `{r, c, index, func:[result, formula], color, parent, chidren, times}`. When a referenced cell changes, the formulas that use it are refreshed.
  - `config` holds `merge` (keyed `"r_c"`), `rowlen` and `columnlen`.
- **Collaboration**: with `allowUpdate` and `updateUrl` set, each operation is sent over WebSocket with a type code: `v`, `cg`, `all`, `fc` (calcChain add, update or delete), `drc` and `arc` (row and column delete and add), filter operations, sheet operations, and so on.
  - No OT or conflict policy is documented.
  - FortuneSheet emits path-based ops (`replace` at `["data",1,0,"bl"]`) through `onOp`, using immer for state.
- **Formulas**: FortuneSheet uses "a forked handsontable/formula-parser".
- **Licence**: Luckysheet **MIT**; FortuneSheet **MIT**.

---

## 6. ONLYOFFICE Docs (Document Server) and Document Builder

- **Formats**: native OOXML ("fully compatible with ... .docx, .xlsx, .pptx"), with a conversion core for legacy Office, ODF, PDF, RTF, HTML, EPUB and CSV.
- **Configuration**: the editor configuration object includes `document.key`, `editorConfig.coEditing.mode` and `callbackUrl`.
  - Users with the same `document.key` share one editing session. Keys allow up to 128 characters from `0-9a-zA-Z-._=`.
  - Fast mode (the default) shows changes in real time and has no redo. Strict mode keeps edits isolated until save, with dashed-line regions marking areas several people are editing.
  - Saves go back to `callbackUrl` with a `url` to the edited file. Status 6 is a forcesave, with `forcesavetype` 0, 1 or 2. Once a save succeeds the key can no longer open the document for editing, so the integrator must issue a new key.
- **Document Builder**: generates documents from `.js` scripts (`docbuilder mydocument.js`, or `CDocBuilder.Run` and `RunText` in integrations).
  - **Arguments are passed "as a JSON object and accessed via the global `Argument` object"** (CLI `--argument`).
  - `GlobalVariable` persists across files, and `OpenTmpFile` supports mail-merge style work.
- **Custom functions**: `Api.AddCustomFunction(fCustom)`, declared with JSDoc. The `@customfunction` tag is required, and types include number, string, boolean, any and their 2-D arrays. Arguments can be optional or have defaults, and async functions are supported. `this.address` and `this.args[i].address` give cell context. Document Builder uses `AddCustomFunctionLibrary` instead.
- **Licence**: the Community Edition is **AGPL-3.0**. The Enterprise and Developer editions are proprietary.

---

## 7. LibreOffice and OpenOffice Calc (briefly)

- **Listeners**: a formula cell listens to the cells it references (`StartListeningTo` / `EndListeningTo`). A placeholder cell is created so that empty cells can still be listened to.
- **Ranges**: each range dependency is an `ScBroadcastArea`, and identical ranges share one. Areas are stored in `ScBroadcastAreaSlot`s managed by `ScBroadcastAreaSlotMachine`, with "57,344 slots in one table".
- **Dirty propagation**: `Notify()` marks a formula dirty and appends it to `FormulaTrackList`. `TrackFormulas()` then walks the list to reach indirect dependents.
- **Evaluation**: dirty cells are computed lazily, when needed for painting or saving, starting with the visible area.
- **Formula groups**: shared formulas over many rows use one `sc::FormulaGroupAreaListener` per referenced range instead of one per cell. A changed row span is mapped to the affected cells according to whether each end of the reference is absolute or relative. The source comments record workarounds for bugs (tdf#90717, tdf#89957), which shows that group listeners are hard to keep correct after row deletes.
- **Licence**: not verified from a page read in this review.

---

## 8. Comparison

| | Univer | HyperFormula | IronCalc | Formualizer | Luckysheet / FortuneSheet | ONLYOFFICE | LibreOffice Calc |
|---|---|---|---|---|---|---|---|
| Language | TS | TS | Rust | Rust (+Python) | JS / TS | C++/JS | C++ |
| Native format | JSON snapshot (`IWorkbookData`) | none (arrays) | bitcode bytes + xlsx | xlsx/ods via backends, JSON | JSON with `calcChain` | OOXML | ODF |
| Incremental recalculation | yes (dirty subset, ordered) | yes (dirty), lazy CRUD | full pass (as documented) | yes (graph, delta, layers) | calcChain refresh | n/a (not documented) | yes (listeners, lazy) |
| Range dependencies | inverted index (detail not documented) | range nodes, prefix decomposition | n/a | small ranges expanded; stripes and interval tree | n/a | n/a | broadcast areas in slots; group listeners |
| Run-time functions | `registerFunction` → `IDisposable`; DI | static before instance, or `functionPlugins` config | not documented | trait + registry; Python `register_function` | custom formulas (README) | `AddCustomFunction` (JSDoc) | n/a |
| Collaboration | OT, server revisions, changesets (Pro) | undo only | diff queue sync | changelog and undo | WebSocket ops, no OT documented | Fast / Strict co-editing | n/a |
| Templates | snapshot | none | none | **SheetPort typed ports** | none | Builder `Argument` JSON | n/a |
| Licence | Apache-2.0 (Pro commercial) | GPLv3 / proprietary | MIT / Apache-2.0 | MIT / Apache-2.0 | MIT | AGPL-3.0 / proprietary | not verified |

---

## 9. Recommendations for ikam

### (a) Storing workbooks and business-case templates as granular, shareable, mergeable fragments

1. **Decompose like `IWorkbookData`, but as a tree of ikam objects**, not one JSON blob:

   ```
   workbook/               tree
     meta                  {name, locale, model_version, calc_profile -> hash}
     sheet_order           [sheet_id, ...]                  (Univer sheetOrder)
     styles/<hash>         style objects, deduped           (Univer styles registry)
     names/                defined names, tables, named ranges
     ext/<namespace>/      plugin side-data: cond. formats, validation, comments, pivots
                           (Univer resources keyed by pluginName; unknown namespaces round-trip)
     sheets/<sheet_id>/    tree
       meta                IWorksheetData minus cellData (dims, freeze, merges, headers)
       rows, cols          axis objects: sizes, hidden flags
       tiles/<r0>_<c0>     sparse cells for one tile: {pos -> cell}
     formula_shapes/<hash> relative-reference ASTs (see b.1), shared across cells and workbooks
   cell = { input: value | formula: (shape hash, anchor) , style: hash, rich: doc-tree hash, custom: json }
   ```

   - Cells go in **sparse positional tiles**, because Univer's `cellData` is sparse.
   - Rich text (`p`) is a Doc, so in ikam it is a doc tree. That lets the same text in docx, pptx and xlsx be stored once, as ikam already does for markup text.
   - Unknown or unsupported xlsx parts go under `ext/` so that round-trips are lossless.
2. **Computed values are derivations, not source.** Univer stores the formula result in `v` and treats stored values as a cache (`CalculationMode.WHEN_EMPTY`). Luckysheet persists and even syncs `calcChain` (`fc` ops).
   - In ikam, the canonical cell holds only the input or formula. The value of a formula cell is a ledger entry keyed by the formula shape, its input value hashes, the calc profile hash and the function registry hash.
   - On xlsx ingest, keep `<v>` from `sheetN.xml` as an "imported, unverified cache" derivation, which is useful for parity checks. Drop `calcChain.xml`, because it is derived.
   - This keeps merges free of cache conflicts: merge inputs and formulas, then recompute.
3. **Commits carry typed mutations as well as tree snapshots.** Univer's split is the right one: COMMAND (intent), MUTATION (persisted data, the smallest unit of conflict resolution, with inverse mutations for undo) and OPERATION (view state, never persisted).
   - Record structural mutations (insert or delete rows and columns, move ranges, rename sheets) in the commit alongside the tree diff, so a merge on a scope can transform a structural edit against cell edits. Univer's OT blog works through insert-cell versus insert-column. IronCalc shows how to order structural diffs so indices don't drift: deletes bottom to top, right to left.
   - Use this for **branch merges, not a real-time revision server**.
4. **Scopes are selectors that resolve to fragments.** Reuse SheetPort's selector vocabulary (`a1` ranges, workbook `name`s, `layout` tables) plus sheet and namespace paths. A scoped share is the subset of tiles, cells, shapes, styles and `ext/` entries that the selector covers. A scoped merge is a three-way merge restricted to those paths, with conflicts at cell granularity and structural conflicts handled by the mutation transforms above.
   - On a multi-project host, keep content-hash existence checks per project, or per authorized scope. Otherwise cross-project deduplication can reveal that another project holds a given cell or tile. (This is an inference about content-addressed stores in general, not taken from the sources.)
5. **Use permissive Rust parsers for ingestion.** IronCalc's `xlsx` crate (MIT/Apache) and formualizer's `calamine` and `umya` backends (MIT/Apache) can parse sheet XML into the tile model, with ikam's existing zip and markup split underneath. Don't depend on Univer's exchange server (commercial, export metered) or ONLYOFFICE (AGPL) for canonical ingestion.

### (b) Formulas as ikam compute graphs

1. **Formula shapes.** Parse each formula once into an AST with **relative (R1C1-style) references** and content-address it. HyperFormula shares one AST across `B2`, `B3` and `B4`. Univer's `si` shares one formula across cells. LibreOffice formula groups share one listener.
   - A filled-down column of 10,000 formulas then becomes one shape object plus 10,000 tiny `(shape, anchor)` instances, and the same model template across projects deduplicates to the same shapes.
2. **Node kinds**:
   - Input cell.
   - Formula instance `(shape, anchor)`.
   - **Range vertex**, as in HyperFormula.
   - **Spill or array output**: a tensor in the ikam compute crate. Univer has `ArrayValueObject`; IronCalc and formualizer use two-phase or policy-driven spill.
   - **Feature node** for pivots, conditional formatting, validation and ikam db views. Univer's `IFeatureCalculationManagerService` registers a dependency range plus a `getDirtyData` callback, which is the same idea.
   - **External reference node**: another ikam artifact or ref. This is Univer's `upsertExternalReference`, but resolved by hash or ref, so build specs can point at data in other projects.
3. **Range edges, hybrid**:
   - Expand small ranges into cell edges, as formualizer does with `range_expansion_limit`.
   - Index large or open-ended ranges in an **interval tree or stripes**: formualizer's `stripe_height`, `stripe_width`, block stripes and `sheet_index_mode` Eager, Lazy or FastBatch. LibreOffice's broadcast-area slots are the same idea.
   - For associative aggregates over growing ranges, reuse **prefix ranges** (HyperFormula: B5:D20 = B5:D19 + last row) and keep them as monoid nodes that update by delta. This is the same mechanism as ikam's incremental db views.
4. **Recompute from a delta**:
   1. Take the commit diff to get the changed input cells.
   2. Query the range index to find the dirty formula vertices.
   3. Order them with **dynamic topological ordering** (formualizer `use_dynamic_topo`, Pearce–Kelly) so edits don't trigger full re-sorts.
   4. Group them into parallel **layers** (`max_layer_width`; Python `get_eval_plan` shows layers before running).
   5. Evaluate against the ledger. Add **early cut-off**: if a recomputed node's value hash is unchanged, don't dirty its dependents. The engines reviewed don't advertise this; ikam's content hashes provide it almost for free (inference).
   - Expose the plan, as Univer's `getCellDependencyTree` and `getRangeDependents` do, so a build can show what it will recompute.
5. **Dynamic references and volatility**:
   - INDIRECT and OFFSET: Univer pre-resolves their ranges during dependency analysis. In ikam, record the **actual reads** in the derivation's provenance, so the memo key reflects what was really read.
   - Volatile functions (NOW, RAND) are always dirty in HyperFormula. Adopt formualizer's **deterministic mode**: clock, timezone and RNG seed are explicit inputs from the build spec, which makes these nodes reproducible and memoizable.
   - Treat ROW, COLUMN and similar functions as dirty only on structural mutations, as HyperFormula does.
6. **Cycles**: put iterative calculation in the calc profile, using Univer's `iterativeCalculation`, `maxIterations` and `maxChange`, and formualizer's `cycle` policy. Evaluate a strongly connected component as one fixed-point node; Univer runs circular dependencies together. Use a compute-crate solver where one fits.
7. **Use existing engines as oracles.** Use IronCalc and formualizer (both MIT/Apache Rust) for differential testing of Excel semantics, and consider reusing `formualizer-parse` instead of writing a new parser. Don't adopt either engine's in-memory graph as ikam's canonical store.

### (c) A run-time function and plugin registry configured by the build spec

1. **The registry is content-addressed data referenced by the spec**, not compiled-in code. Each entry has:
   - `namespace`, `name` and `aliases` (formualizer).
   - `impl`: a WASM module hash plus export name.
   - A **signature** following HyperFormula's metadata: parameters with `argumentType`, `defaultValue`, `optionalArg`, `repeatLastArgs`; the result shape; a size function for array results.
   - **Capability flags** following formualizer: PURE, VOLATILE, REDUCTION, RETURNS_REFERENCE, plus ASYNC from Univer and ONLYOFFICE.
   - `descriptions` and `locales` kept separate from `impl`, as Univer's `IFunctionInfo` does.
   - A `salt` or version. formualizer's `function_salt()` is exactly the hook needed so the memo key changes when an implementation changes.

   The registry hash enters every formula derivation's key.
2. **Precedence and overrides**: spec-local functions take precedence over imported registries, which take precedence over built-ins. Overriding a built-in needs an explicit flag (formualizer's `allow_override_builtin=True`, and workbook-local functions that "take precedence over global built-ins").
3. **The same registry wherever evaluation runs.** Univer warns that functions must also be registered in the worker. In ikam, evaluation hosts resolve functions only from the spec's registry hash, so a host or worker can't silently diverge.
4. **Plugins beyond functions**: ingest codecs (xlsx, csv), feature nodes (pivot, validation), validators and exporters, each declared in the spec with dependencies. Borrow Univer's `@DependentOn` topological ordering and its `override` replacement idea, as data rather than DI code.
5. **A calc profile object.** Every engine setting that changes results lives in one hashed object referenced by the workbook and the spec. HyperFormula's `ConfigParams` is a good checklist:
   - Date system: `nullDate`, `leapYear1900`, `nullYear`, date and time formats.
   - Separators and locale.
   - Case and accent sensitivity, wildcards and regular expressions in criteria, `matchWholeCell`.
   - `precisionEpsilon`, `smartRounding`, `useArrayArithmetic`, `evaluateNullToZero`.

   Add Univer's iterative calculation settings and number semantics (decimal versus float), and formualizer's `date_system`, `cycle` and determinism settings. Changing any of these changes the memo keys automatically.
6. **Per-tenant, not global.** HyperFormula's static `registerFunctionPlugin`, which must run before instance creation, is a process-global registry that fits a multi-project host badly. Use the per-spec registry instead.

### (d) Templates as fill-in starting specs

1. **A template is a workbook commit plus a typed port manifest**, modelled on SheetPort (FIO):
   - `ports[]` with `dir`, `shape`, `location`, `schema`, `constraints`, `units` and `default` (inputs only).
   - Selectors: `a1`, `name`, or a `layout` table with `header_contiguous_v1` and bounded termination.
   - `spec_version` semver, where an incompatible major version is rejected, and unknown fields are denied.
   - Validation errors carry a JSON-path location.
2. **A build spec fills the template**: `{ template: ref | hash, inputs: { port_id: literal | ikam artifact ref | ikam query/db view }, calc_profile?, registry, determinism: {clock, tz, seed}, outputs: [port_id] }`. The run follows SheetPort's flow:
   1. Validate.
   2. Bind selectors.
   3. Write inputs, producing an instance commit or branch.
   4. Recompute through the ledger.
   5. Read the output ports, which are recorded as derivations with provenance.

   Inputs that reference data files are table-shaped ports bound to ingested artifacts such as csv, xlsx sheets or db views.
3. **Scenarios** (SheetPort's batch scenarios in Python) become a matrix of input sets. They share every unchanged node through the ledger, which makes them cheap.
4. **Template evolution**: an instance is a branch from a template commit. A template upgrade merges into instances on the **template's scope** (formulas, sheets, `ext/`), while instance-owned input ports keep their values. Because the merge is scoped, the user's filled-in data is not touched.
5. **Document outputs** (docx or pptx reports from a template) can follow ONLYOFFICE Document Builder's "script + `Argument` JSON" pattern. In ikam that pattern becomes a pure WASM function `(template doc tree, args) -> doc tree`, not an imperative JS run.

### What not to borrow, and why

- **Univer's real-time OT server as the core model.** Server-assigned revisions, an O(n²) transform matrix and "disconnect on conflict" fit live co-editing. ikam is content-addressed and merges by branch. Take the mutation taxonomy and the transform examples for merges, not the central revision authority.
- **Univer Pro dependencies** (collaboration SDK, exchange import and export). They are commercial, need a licence in production, and exports are metered. Univer's open-source core is Apache-2.0, so ideas and even code from it are reusable. Do not make the JSON snapshot ikam's canonical store either: its positional `cellData` keys and inline caches (`v`) cause churn and merge noise.
- **Persisting or syncing derived data.** Luckysheet stores and syncs `calcChain` (`fc` ops), and xlsx stores `calcChain.xml` and cached values. Derived data belongs in the ledger only.
- **Overwrite-on-update metadata.** Univer's `custom` field is overwritten, not merged. ikam's metadata needs defined merge semantics.
- **HyperFormula code.** It is GPLv3 or proprietary. Vendoring it into a permissively licensed Rust project brings GPL obligations, and it is TypeScript anyway. Borrow its ideas (AST cache, range decomposition, lazy CRUD, the config checklist), not its code. Its process-global function registration is also unsuitable for multiple tenants.
- **ONLYOFFICE as an embedded component.** The Community Edition is AGPL-3.0, so a network-service host linking it takes on AGPL obligations. Its session-key co-editing and imperative JS builder scripts are neither deterministic nor content-addressed. At most, use it as an optional external converter process, after a licence review.
- **IronCalc's full-pass `evaluate()` as the recalculation model.** It is fine for small workbooks, but ikam needs delta-driven recomputation. IronCalc is still valuable for xlsx I/O and as an oracle.
- **Lazy, visible-area-first evaluation (LibreOffice) and suspend or resume flags (HyperFormula).** These are UI-driven scheduling choices. ikam builds are batch and demand-driven by output ports.
- **Formula-group listener bookkeeping** that has to be kept in sync with row deletes (LibreOffice's tdf#90717 and tdf#89957 workarounds). Prefer an index that is rebuilt from the content-addressed tree, or updated by mutation, over long-lived mutable listener objects.

### Licence notes for reuse

- **Univer core: Apache-2.0.** Code is reusable with attribution and NOTICE. **Univer Pro is commercial.**
- **IronCalc: MIT or Apache-2.0.** Bundled CLDR data is under Unicode License v3 and the fonts under SIL OFL 1.1. It is directly usable from Rust.
- **Formualizer and SheetPort: MIT or Apache-2.0.** Directly usable from Rust. SheetPort's manifest format can be adopted or extended.
- **HyperFormula: GPLv3 or proprietary.** Borrow ideas only.
- **Luckysheet and FortuneSheet: MIT.** Luckysheet is archived.
- **ONLYOFFICE Docs Community: AGPL-3.0.** The other editions are proprietary.
- **LibreOffice: not verified** in this review.

---

## 10. Proposed experiments

Not yet run or numbered; E510's plan lists them as follow-ups.

- **E-U1: formula-shape deduplication.** Ingest a corpus of real business-case xlsx files. Measure unique shapes against formula cells, with relative (R1C1) ASTs versus absolute formula strings. Metrics: object count and bytes. Sources: HyperFormula AST cache; Univer `si`.
- **E-U2: tile height versus structural-edit churn.** For tile heights 16, 64 and 256 rows (and row-stripe tiles), measure objects rewritten per insert-row, per edit-cell and per fill-down, plus the reference rewrites required. Compare against a stable row-id axis variant. Metrics: objects and bytes per edit, and read amplification.
- **E-U3: incremental recompute versus full pass.** Run the same workbooks through ikam incremental recompute (with and without early cut-off), formualizer's incremental engine and IronCalc's full `evaluate()`. Check values for parity, and measure the number of recomputed nodes and the wall time per single-cell edit.
- **E-U4: range index strategy.** Compare cell-expansion thresholds (`range_expansion_limit` style) against an interval tree against stripes, on SUMIFS- and VLOOKUP-heavy models. Metrics: dirty-set precision (false-dirty rate) and index memory.
- **E-U5: template round-trip.** Write a SheetPort-style manifest for one business-case template. Fill it from a csv artifact through a table port, run a scenario batch, then upgrade the template and merge it into the instances on the template scope. Check that the instance inputs are untouched and that the outputs re-derive.

---

## Sources (pages actually read)

Univer:
- https://github.com/dream-num/univer
- https://docs.univer.ai/guides/sheets/model/workbook-data
- https://docs.univer.ai/guides/sheets/model/worksheet-data
- https://docs.univer.ai/guides/sheets/model/cell-data
- https://docs.univer.ai/guides/recipes/architecture/formula
- https://docs.univer.ai/introduction/architecture/formula
- https://docs.univer.ai/guides/recipes/architecture/univer
- https://docs.univer.ai/introduction/architecture/web-worker
- https://docs.univer.ai/guides/recipes/tutorials/custom-formula
- https://docs.univer.ai/guides/sheets/advanced/custom-formula
- https://docs.univer.ai/guides/sheets/features/core/formula
- https://docs.univer.ai/reference/facade/f-formula
- https://cdn.jsdelivr.net/npm/@univerjs/sheets-formula@0.20.1/lib/types/services/register-function.service.d.ts (type definitions of the published npm package)
- https://cdn.jsdelivr.net/npm/@univerjs/sheets-formula@0.20.1/README.md
- https://docs.univer.ai/guides/recipes/tutorials/custom-model
- https://docs.univer.ai/guides/sheets/features/core/sheets-api
- https://docs.univer.ai/blog/ot
- https://docs.univer.ai/server/collaboration/overview.md
- https://docs.univer.ai/guides/sheets/features/import-export
- https://docs.univer.ai/server/import-export.md
- https://docs.univer.ai/guides/pro

HyperFormula:
- https://handsontable.com/docs/hyperformula/guide/key-concepts
- https://handsontable.com/docs/hyperformula/guide/dependency-graph
- https://handsontable.com/docs/hyperformula/guide/custom-functions
- https://handsontable.com/docs/hyperformula/guide/configuration-options
- https://handsontable.com/docs/hyperformula/api/interfaces/configparams
- https://handsontable.com/docs/hyperformula/guide/batch-operations
- https://handsontable.com/docs/hyperformula/guide/volatile-functions
- https://handsontable.com/docs/hyperformula/guide/undo-redo
- https://handsontable.com/docs/hyperformula/guide/license-key

IronCalc:
- https://github.com/ironcalc/IronCalc
- https://docs.rs/ironcalc_base
- https://docs.rs/ironcalc_base/latest/ironcalc_base/struct.Model.html
- https://docs.rs/ironcalc_base/latest/ironcalc_base/struct.UserModel.html

Formualizer and SheetPort:
- https://docs.rs/crate/formualizer/0.5.4/source/README.md
- https://docs.rs/crate/formualizer-eval/0.5.9/source/README.md
- https://docs.rs/formualizer-eval/0.6.0/formualizer_eval/index.html
- https://docs.rs/formualizer-eval/0.6.0/formualizer_eval/engine/index.html
- https://docs.rs/crate/formualizer-eval/0.7.0/source/src/engine/mod.rs
- https://docs.rs/formualizer-eval/0.4.3/formualizer_eval/function
- https://docs.rs/formualizer-eval/0.4.3/formualizer_eval/function/trait.Function.html
- https://docs.rs/formualizer-eval/0.1.0/formualizer_eval/function_registry
- https://pypi.org/project/formualizer/0.4.3/
- https://docs.rs/crate/sheetport-spec/0.3.0/source/SPEC.md

Luckysheet and FortuneSheet:
- https://github.com/dream-num/Luckysheet
- https://dream-num.github.io/LuckysheetDocs/guide/sheet.html
- https://dream-num.github.io/LuckysheetDocs/guide/operate.html
- https://github.com/ruilisi/fortune-sheet

ONLYOFFICE:
- https://github.com/ONLYOFFICE/DocumentServer
- https://api.onlyoffice.com/docs/office-api/usage-api/spreadsheet-api/Api/Methods/AddCustomFunction/
- https://api.onlyoffice.com/docs/document-builder/using-cli/overview/
- https://api.onlyoffice.com/editors/coedit
- https://api.onlyoffice.com/editors/save

LibreOffice and OpenOffice Calc:
- https://wiki.openoffice.org/wiki/Calc/Implementation/Formula_cell_and_cell_dependence
- https://docs.libreoffice.org/sc/html/grouparealistener_8cxx_source.html

Tried and not usable (counted as tried, not worked around):
- https://github.com/dream-num/univer/tree/dev/packages/engine-formula/src/engine/dependency (refused: robots disallowed). As a result, Univer's dependency-graph data structure is undocumented in this report.
- https://api.onlyoffice.com/docs/Docs API/Additional API/Document Builder API (client error)
- https://handsontable.com/blog/?p=9180 (a blog index with no technical content)
- https://docs.rs/crate/ironcalc_base/latest/source/src/ (no file listing returned)

Known gaps:
- Univer's internal range index and graph update after structural edits.
- HyperFormula's exact dirty-propagation algorithm beyond "dirty cells are calculated selectively".
- IronCalc custom functions.
- ONLYOFFICE element locking.
- LibreOffice licence (not verified).
