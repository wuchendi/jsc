# Phase 5d design: ECMAScript modules

**Status: approved with the default of every question (§15); every stage
is implemented (DESIGN §7.11).** The implementation differs from this
document in:

- **An evaluator only with top-level `await` or `import()`** (§3.3, Q5): the order and the
  error behaviour of a static graph without it are known at compile time, so
  the bodies are lowered into `main` in evaluation order (Q5 b), and only a
  graph with one of the two has module body functions (§3.2).
- **The evaluator is JavaScript** (§3.3, §6.2): `codegen/evaluator.js`,
  compiled into the program, instead of hand-written helpers over a module table
  (§10.3). The async bodies are plain `async` functions, so neither
  `__async_spawn` nor the builtins change.
- **`import()` is a call of a JavaScript function** (§7.1): there is no
  `IrNode::ImportCall`; the specifier table (§7.2) is a generated chain of
  comparisons. A failure that is found at compile time rejects with the bare
  message, without the source excerpt (§7.3).
- **An unhandled rejection is reported before an unsettled entry** (§6.4 swaps
  them): it is the likely cause.
- **No `TYPE_NAMESPACE`** (§4.3): a namespace object is a `TYPE_PROXY` block of
  its own class, so every place that hands a proxy to its helpers handles
  namespaces without a second dispatch.
- **`ns.x` is resolved at compile time** (§10.2) where `ns` cannot be shadowed;
  most programs then create no namespace object.
- **Files**: `modules.rs` and `codegen/link.rs` instead of `modules/`.
- **The JSON grammar check** (§8.2) is `serde_json`'s, not a validator of our
  own.
- **`file://` specifiers** (§2.2 rule 1) are not accepted.

Design for the "ES modules" item of DESIGN §14 phase 5 (ECMA-262 §16.2
Modules, §10.4.6 Module Namespace Exotic Objects, §13.3.10 `import()`,
§13.3.12 `import.meta`, plus the module-goal early errors). Every claim about
current behaviour cites the tree at `da5c281` (`feat/phase-5c`); paths are
repository-relative, `codegen/` = `crates/jsc-core/src/codegen/`, `emit/` =
`crates/jsc-core/src/emit/`, `abi.rs` = `crates/jsc-core/src/abi.rs`.
test262 counts come from the CI per-test results of the phase-5b closeout
(`.tmp/ci/rx-final/test262-results.tsv`, 35,988 / 38,229 eligible pass) and
the pinned checkout `2e0a5676` (frontmatter `flags:` / `features:` /
`negative:`); the counting method is in §12.1. Proposed names (helpers,
files, flags, tests) are normative unless §14 lists them as a decision.
Shared numbers (`TYPE_*` bytes, `CLASS_*` bytes, `__prop_throw` modes,
registry positions) are **allocated by L1 at implementation time**; this
document never fixes them.

Contents: 0 Summary · 1 Current state · 2 Goals, inputs and resolution ·
3 Module records, linking and evaluation · 4 Bindings and namespace objects ·
5 Default exports · 6 Top-level await · 7 Dynamic `import()` ·
8 `import.meta`, import attributes, out-of-scope proposals ·
9 Module-goal semantics and early errors · 10 Shaking, layout and cost ·
11 Diagnostics · 12 test262 runner · 13 Stages · 14 Risks ·
15 Open questions · DESIGN.md changes on implementation.

---

## 0. Summary

**Recommendation.** The compiler bundles the static module graph of the
entry file into **one** wasm module, exactly as the roadmap says: modules
are resolved, parsed, linked and checked at compile time; each module body
becomes one lifted function; every binding that crosses a module boundary
lives in a module cell shared by exporter and importers (live bindings for
free, TDZ by the existing `HOLE` check); a small guest **module evaluator**
(`emit/modules.rs`) runs the spec's `InnerModuleEvaluation` over a static
module table, so cycles, evaluation-once, errors, top-level `await` and
dynamic `import()` share one algorithm. Module namespace objects are a new
exotic object type with dispatch arms in the generic property helpers, the
same pattern as `TYPE_PROXY` (DESIGN §6.11), emitted only under a new
`namespaces` gate.

**Goal selection.** Script stays the default goal; a file is a Module when
its extension says so (`.mjs` / `.mts`), when `--module` is passed, or when
the source uses module syntax (Node-style detection, §2.1). `--script`
forces Script. The npm package and `jsc-wasm` take a virtual file map
instead of a file system (§2.4).

**Scope.** Static `import` / `export` in every form (named, default,
namespace, `export * from`, `export * as ns from`, string export names),
live bindings, cycles, namespace objects, top-level `await` with the spec's
async evaluation order, dynamic `import()` (literal and statically
discoverable specifiers bundled; anything else rejects at run time),
`import.meta`, import attributes with `type: "json"` and JSON modules,
`--preload` scripts (the test262 harness), all module early errors. Out:
`import defer`, source-phase imports, `import text` / `bytes`, bare
specifiers / `node_modules`, CommonJS interop (§8.3, Q2, Q13).

**Size.** ≈ 8,900–11,800 Rust LOC including tests (≈ −250 deleted). No
change to Script programs: the opcount snapshot is byte-identical for every
existing program (§10.4).

**test262.** 1,805 module-related tests are skipped today; 1,242 of them
become eligible (the rest stay out: deferred proposals, sloppy mode, other
denied features). Estimate ≈ +1,141 passing (range +1,040 … +1,200),
including ≈ +28 currently eligible tests fixed by turning `const`
reassignment into a run-time `TypeError` (§4.5). End state ≈ 37,129 /
39,471 = 94.1 %. Derivation in §12.1 and §13.3.

**Stages.** Five: M0 module goal (single module) and runner support, M1
static graph / linking / namespaces, M2 top-level `await`, M3 `import()` and
`import.meta`, M4 import attributes, JSON modules and closeout.

**Rules applied throughout.** No backward compatibility: the
`unsupported module item` rejection, the drain-in-place top-level `await` of
Script programs (`IrNode::Await`, `__promise_await`), the compile-time
`cannot assign to constant binding` error, the `flag:module` /
`resolution` skips of the runner and the module feature lines of
`tests/test262/unsupported-features.txt` are deleted in the stage that
supersedes them, never kept as aliases. Throw or be correct: a construct a
stage cannot yet compile is a spanned compile error ("… is not supported
yet"); a module the program cannot load at run time rejects its `import()`
promise with a `TypeError`; nothing is silently resolved to the wrong
module or binding. Tests run only in GitHub Actions CI. Workspace lints
hold (`unsafe` forbidden in `jsc-core`, no `unwrap` / `expect` / `panic`
outside tests).

---

## 1. Current state

### 1.1 Frontend

- `frontend::parse(src, dialect)` (`crates/jsc-core/src/frontend.rs`)
  calls swc's `Parser::parse_program`, which picks the goal by itself: it
  returns `Program::Module` when it meets a module item (import / export
  declarations; swc also flags `import.meta` and top-level `await` — to be
  pinned by a test for swc 46) and `Program::Script` otherwise. There is no
  way to request a goal, and the source file is always `FileName::Anon` in
  a fresh `SourceMap`, so spans carry no file identity.
- `Dialect::Ts` runs swc's `resolver` + `strip`, which already removes
  `import type` / `export type` and type-only specifiers.

### 1.2 Codegen

- `codegen::lower` (`codegen/mod.rs`) accepts both program kinds but maps
  every `ModuleItem` that is not a statement to the spanned error
  `unsupported module item`; `codegen/early.rs::check` likewise filters
  module bodies to their statements. So a `Program::Module` without
  import / export (a file whose only module trait is top-level `await`)
  is lowered with **Script** semantics today: top-level `this` is the
  global object, top-level `var` / functions may become global properties
  (`GlobalFacts::observes_global`, `global_decls`), and the module-goal
  early errors are not checked. M0 removes this silently-wrong path.
- Top-level bindings referenced from a top-level function live in **module
  cells** (DESIGN §7.1): a `TYPE_CELL` whose pointer sits in an `i64`
  global `MODULE_CELL_GLOBAL_BASE + slot` (`emit/mod.rs`,
  `MODULE_CELL_GLOBAL_BASE = 52`; DESIGN §7.1 still says `30 + slot`, a
  stale number fixed with the M1 DESIGN update), allocated in `main`'s
  prologue holding `HOLE`, read TDZ-checked (`IrNode::ModuleCell`,
  `emit/expr.rs`), and traced as GC roots (`emit/gc.rs`). Slots are
  allocated by `CaptureResolver::module_names` per **program**, keyed by
  bare name; top-level function signatures are one program-wide
  `HashMap<String, FnSig>` (`Shared::funcs`), whose duplicate check
  (`duplicate function declaration`) assumes one scope.
- `GlobalFacts::scan(program)` (`codegen/globals.rs`) computes the
  whole-program facts (`sealed`, `intrinsics_sealed`, `observes_global`,
  `reaches_builtins`, `call_arity`) from one `Program`.
- A read in `main`'s own code of a top-level `let` / `const` / `class`
  before its declaration is a global-object lookup (DESIGN §13). In module
  code that fallback would be silently wrong (`instn-local-bndng-const.js`
  expects `typeof test262` to throw), so module bodies must declare their
  lexical bindings up front, in their TDZ, the way function bodies already
  do (DESIGN §7.1).
- Assignment to a `const` binding is a compile-time error
  (`codegen/expr.rs` and `codegen/stmt.rs`, `cannot assign to constant
  binding`); the spec makes it a run-time `TypeError`. 31 currently
  eligible test262 tests are `compile-error` for exactly this reason
  (`grep -c` on the TSV detail column), and the module suites test the
  same rule for import bindings (`instn-named-bndng-var.js`: `y = null`
  must throw `TypeError`).
- `import(…)` (`Callee::Import`) and `import.meta`
  (`MetaPropKind::ImportMeta`) reach the unsupported-expression arm of
  `codegen/expr.rs`.

### 1.3 Top-level `await` today

`Expr::Await` at the top level lowers to `IrNode::Await`, emitted as
`__promise_await` (`emit/promise_engine.rs`): `PromiseResolve`, mark
handled, **drain the whole microtask queue**, then continue (DESIGN §6.7,
§7.8 "Top-level `await` is supported in `main`"). That is observably wrong
against the spec, where the module body suspends and other jobs interleave:

```js
Promise.resolve().then(() => console.log(1)).then(() => console.log(2));
await 0;
console.log(3);   // spec: 1 3 2; jsc today: 1 2 3
```

M2 replaces it with real async module evaluation and deletes
`IrNode::Await` and `__promise_await`; `tests/promises.rs`
(`top_level_await_of_async_result`, `top_level_await_drains`) are rewritten
as module tests with the spec order.

### 1.4 Entry points

- CLI (`crates/jsc/src/main.rs`): `jsc FILE`, `-e`, `-p`, `jsc build FILE
  -o OUT`; `file_dialect` picks `Dialect::Ts` for `.ts` / `.mts` / `.cts`,
  rejects `.tsx`. One source string is read; nothing else touches the file
  system.
- `jsc-wasm` (`crates/jsc-wasm/src/lib.rs`): `compile(src, options?)`,
  `options.printCompletion` only, always `Dialect::Js`, label `<source>`.
- `@cdlab/jsc` (`packages/jsc/src/index.ts`): `compile(src, options?)` and
  `run(src, options?)` forward to it. No file system exists there.

### 1.5 test262 runner

- `filter.rs::classify` skips any test flagged `module`, and any
  `negative.phase: resolution` test, as `flag:module`.
- `walk.rs` never collects `*_FIXTURE*` files (correct: fixtures are only
  imported).
- `exec.rs::run` writes the assembled program to a scratch file
  `<pid>-<index>.js` and runs `jsc <scratch file>`; a relative import from
  there would resolve against the scratch directory, and 38 tests in
  `language/module-code/` import **themselves** by file name
  (`import * as ns from './instn-star-binding.js'`), so module tests must
  run from their real path.
- `assemble.rs::program` prepends `"use strict";` + harness to the source;
  for a module test the harness must instead be **script** code evaluated
  before the module graph (test262 `INTERPRETING.md`), because fixtures and
  the module itself see `assert`, `$DONE`, … as globals.
- `unsupported-features.txt` denies `dynamic-import`, `import-attributes`,
  `json-modules`, `source-phase-imports*`, `import-defer`,
  `export-defer`, `import-text`, `import-bytes`. `top-level-await`,
  `import.meta`, `arbitrary-module-namespace-names` and
  `export-star-as-namespace-from-module` are not listed: their tests are
  all flagged `module` (or also carry `dynamic-import`).

---

## 2. Goals, inputs and resolution

### 2.1 Goals and the goal of a source

Goals: spec-conformant modules for real multi-file programs compiled to one
self-contained WASI command; test262 module suites eligible; zero cost for
Script programs. Non-goals: a module loader at run time (no file system
access in the guest), `node_modules` / package resolution, CommonJS
(`require`, `module.exports`), TypeScript `import x = require()` /
`export =` (spanned compile errors), deferred / source-phase imports.

`frontend::parse` gains a goal: `parse(src, dialect, goal: Goal)` with
`Goal::{Script, Module}` calling swc's `parse_script` / `parse_module`
(never `parse_program`). The goal of the **entry** source is decided by the
CLI (Q1, default):

| input | goal |
|---|---|
| `--module` | Module |
| `--script` | Script (mutually exclusive with `--module`) |
| `FILE.mjs` / `FILE.mts` | Module |
| `FILE.cjs` / `FILE.cts` | Script |
| other `FILE`, `-e SRC` | Script, unless the source contains an import / export declaration, `import.meta`, or a top-level `await` (Node's syntax detection: parse as Script; if the first error sits on one of these forms, parse as Module) |
| `-p SRC` | Script; with `--module`, or when detection would pick Module, a usage error (`-p` prints a Script completion value; a module has none) |

Every **imported** source is a Module, whatever its extension (spec: the
import graph is module code). Detection never applies to imported files.

Script stays the default because (a) the 36,000 currently eligible test262
tests are scripts and their semantics (global `var`s, global `this`) must not
move, (b) Node keeps `.js` as Script without detection signals, and
(c) detection makes ordinary ESM files work with no flag. Product stage: the
old implicit `parse_program` behaviour is deleted, not kept as a mode.

### 2.2 Specifier resolution (CLI)

Resolution maps `(referrer path, specifier)` to a canonical module path, at
compile time, through a `Loader` trait in `jsc-core`
(`crates/jsc-core/src/modules/resolve.rs`):

```text
trait Loader { fn read(&self, path: &Path) -> Result<String, LoadError>;
               fn is_file(&self, path: &Path) -> bool;
               fn canonical(&self, path: &Path) -> Result<PathBuf, LoadError>; }
```

`jsc-core` stays file-system free; the CLI implements `FsLoader` with
`std::fs` (`canonicalize` resolves symlinks, so two specifiers naming the
same file share one record), `jsc-wasm` implements `MapLoader` over the
virtual file map. Rules (Q3, default "bundler" style):

1. A specifier starting with `./` or `../` is joined to the referrer's
   directory; one starting with `/` is absolute; `file://` URLs are
   accepted and converted. Anything else is a **bare specifier** →
   compile error (Q2).
2. If the joined path is a file, it is the module.
3. Else, for a referrer that is TypeScript, a trailing `.js` / `.mjs` /
   `.cjs` is replaced by `.ts` / `.mts` / `.cts` (the TypeScript
   convention of importing the emitted name).
4. Else, an extensionless path tries, in order, `.ts`, `.mts`, `.js`,
   `.mjs`, `.json`, then `/index.ts`, `/index.js`. More than one hit is a
   compile error listing the candidates (never a silent preference
   between `x.ts` and `x.js`).
5. No hit: the static import is a compile error listing the tried paths
   (§11); a dynamic import of it becomes a run-time rejection (§7.3).

Extension → kind: `.ts` / `.mts` / `.cts` are TypeScript modules
(`Dialect::Ts`), `.tsx` / `.jsx` are compile errors, `.json` is a JSON
module **only** under `with { type: "json" }` (§8.2; without the attribute
it is the spec's `SyntaxError`-at-load, a compile error), everything else
is a JavaScript module.

File system access happens only at compile time, in the CLI process, and
only for files reachable from the entry through import declarations and
discoverable `import()` specifiers (§7.2). The artifact embeds no paths
except `import.meta.url` (Q8).

### 2.3 TypeScript inputs

TypeScript modules parse with `Syntax::Typescript`, then `resolver` +
`strip`. Strip removes type-only imports / exports and elides import
specifiers used only as types; it keeps side-effect imports
(`import './x'`). Linking runs on the stripped AST, so a value import of
a name the exporter only exports as a type is the ordinary missing-export
`SyntaxError` (§11). `import x = require(…)`, `export = x`, `export as
namespace`, `declare module` with a body that survives strip are spanned
compile errors. `verbatimModuleSyntax` semantics are not emulated: the
elision is swc's.

### 2.4 npm / browser package

`jsc-wasm::compile(src, options?)` gains two options (Q4, default):

- `filename?: string` — the virtual absolute POSIX path of `src`
  (default `/main.js`); its extension selects dialect and goal like the
  CLI (§2.1), so the browser also gets TypeScript;
- `files?: Record<string, string>` — other sources keyed by absolute POSIX
  path; `MapLoader` resolves against these keys with the rules of §2.2
  (canonicalization = `.` / `..` normalization; no symlinks);
- `module?: boolean` — the `--module` / `--script` override (absent =
  detection).

`@cdlab/jsc` forwards the same fields in `CompileOptions` (typed in
`index.ts`; the wasm-bindgen `typescript_type` string grows accordingly).
Diagnostics are labelled with the virtual path instead of `<source>`. A
resolver callback (Q4 b) is rejected because wasm-bindgen calls into JS
synchronously only and a callback would invite async loaders.

### 2.5 `--preload` scripts

`jsc --preload FILE [--preload FILE …] ENTRY` (Q10) evaluates the listed
files as **Scripts**, in order, in the same realm, before the entry is
linked and evaluated; their top-level `var` / function declarations are
global-object properties (DESIGN §6.4 `global_decls` forced on for them),
so modules see them through ordinary unresolved-name lookups. This is the
host behaviour `INTERPRETING.md` requires for module tests (harness first,
as scripts), and it doubles as a polyfill mechanism. `jsc build` takes the
same flag. The `jsc-wasm` API has no preload (a playground has no harness).

---

## 3. Module records, linking and evaluation

### 3.1 The graph (compile time)

New `crates/jsc-core/src/modules/` (`mod.rs`, `resolve.rs`, `link.rs`):

- **Load.** Breadth-first from the entry: parse each module (one shared
  swc `SourceMap`, one `SourceFile` per module named by its path, so every
  span identifies its file; §11.1), collect its `[[RequestedModules]]` in
  source order (import and re-export declarations; then `import()`
  specifiers, §7.2, which do not join the static graph), resolve each with
  §2.2, and deduplicate records by canonical path. A record is
  `ModuleRecord { id, path, kind: Js | Json, ast, requested: Vec<(specifier,
  span, attrs, ModuleId)>, import_entries, local_export_entries,
  indirect_export_entries, star_export_entries, has_tla, status }` — the
  spec's Source Text Module Record fields, computed from the AST exactly by
  the spec's `ParseModule` rules (§16.2.1.7).
- **Link.** For every import entry, `ResolveExport(module, name,
  resolveSet)` (§16.2.1.7.2.2, with the `resolveSet` cycle guard and
  `export *` ambiguity rule) returns `Resolved { module, binding }`,
  `Namespace(module)`, `Ambiguous` or `NotFound`. `NotFound` / `Ambiguous`
  / a circular indirect export are link errors (§11). Link errors in the
  **static** graph abort compilation before any code exists, which is
  observably the same as the spec's link-time `SyntaxError` (nothing has
  run); in a dynamically imported subgraph they are recorded on the
  record and surface as a run-time rejection (§7.3).
- **Order.** `ModuleId`s are assigned in DFS post-order of the static graph
  from the entry (the spec's evaluation order for an acyclic, TLA-free
  graph); dynamically reachable modules follow. The ids index the static
  module table (§3.3).

### 3.2 Lowering

`codegen::lower` takes the linked graph instead of one `Program`:

- **Whole-graph facts.** `GlobalFacts::scan` runs over every module and
  preload script (the realm is shared: a write to `Array.prototype` in any
  module unseals it for all). `arity.rs` scans every body for `K`.
- **Per-module scopes.** `Shared::funcs` and the capture analysis become
  per module (a function `f` in `a.js` and one in `b.js` are distinct);
  function indices stay program-wide. The `main_ctx` special cases of
  `scope.rs` / `stmt.rs` (outermost scope = module cells, completion
  tracking) generalize to "the outermost scope of a module body or
  script".
- **Module body function.** Each module body lowers to one lifted
  `IrFunction` of a new `FnKind::ModuleBody` (no parameters, `env =
  undefined`, `this = undefined`), or `FnKind::AsyncModuleBody` when it
  contains top-level `await` (§6). Its hoisted function declarations are
  lowered as top-level functions of that module (direct-call fast path when
  their binding is never assigned, as today).
- **Module cells.** A module's top-level binding is a module cell when it
  is (a) referenced from a function, as today, (b) the target of an import
  in another module or of a namespace (export reachable from outside), or
  (c) live across an `await` of an async module body that does not keep it
  in its generator environment. Slots are allocated program-wide, keyed by
  `(ModuleId, binding)`. An import binding is no binding at all: it
  resolves to the exporter's slot (or, for `import * as ns`, to the slot
  holding that module's namespace object). Non-exported, uncaptured
  top-level bindings stay locals of the body function.
- **`main`.** `main` becomes the instantiation prologue plus the call into
  the evaluator: allocate every module cell (`HOLE`; `var` bindings
  `undefined`), create the function objects of **all** modules' hoisted
  function declarations and store them in their cells (the spec's
  `InitializeEnvironment` of every module runs before any evaluation, so a
  cycle partner can call an imported function early —
  `instn-iee-bndng-fun.js`), create the namespace objects of §4.3, run the
  preload scripts (lowered as today's Script `main` bodies, in order), then
  `__mod_evaluate(entry)`. Initializing dynamically reachable modules up
  front is unobservable: nothing can name their bindings before they link.
  A Script entry (no module graph) keeps today's `main` unchanged.

### 3.3 The evaluator (guest)

`emit/modules.rs` holds a static **module table** (data segment) and the
evaluator helpers. Table row per module: body function index (table slot),
flags (`HAS_TLA`, `JSON`, `ERRORED`), requested-module ids (offset + count
into a `u32` array), the namespace's cell slot, and for an `ERRORED` record
the error kind and message string (§7.3). Dynamic state per module is one
`TYPE_ENV` block of jsval slots (no new type), held from the rooted array
global `$__modules` (allocated by L1 among the globals): `status`
(`linked` / `evaluating` / `evaluating-async` / `evaluated`), `dfs_index`,
`dfs_ancestor`, `cycle_root`, `async_order`, `pending_deps`,
`async_parents` (array), `capability` (the top-level promise of a cycle
root), `error` (the evaluation error, `HOLE` when none), `meta` (the
`import.meta` object, §8.1).

`__mod_evaluate(id) -> i64` is the spec's `Evaluate()` (§16.2.1.5.3):
returns the cycle root's top-level promise, created on first call; it runs
`InnerModuleEvaluation` (DFS with `dfs_index` / `dfs_ancestor`, an explicit
heap stack — no wasm recursion proportional to graph depth), calls each
module's body through `call_indirect` (sync bodies) or starts it through the
async-module driver (§6), and on an abrupt completion marks every module on
the stack `evaluated` with `error` set, rejecting the capability. A module
already `evaluated` returns at once (evaluation once; `eval-self-once.js`,
`eval-rqstd-once.js`); one `evaluated` with an error rethrows the same
value (`import-errored-module.js`). Requested modules are visited in
`[[RequestedModules]]` order (`eval-rqstd-order.js`,
`instn-resolve-order-depth.js`).

One algorithm serves every module program (Q5, default): a sync-only static
graph could be called in compile-time post-order, but the guest evaluator
is required by M2 / M3 anyway and costs a few hundred instructions per
program.

### 3.4 Cycles, TDZ and errors

- Cycles: the DFS index / ancestor bookkeeping is the spec's, so a module
  in a cycle evaluates after its non-cycle dependencies and the cycle as a
  unit completes at its root (`instn-iee-iee-cycle.js`,
  `instn-star-star-cycle.js`, `verify-dfs.js`).
- TDZ across modules: an importer that reads a `let` / `const` / `class`
  binding of a cycle partner before the exporter initialized it reads a
  `HOLE` cell and throws `ReferenceError: Cannot access 'x' before
  initialization` (existing `ModuleCell` check). `var` bindings read
  `undefined`, function declarations their function object
  (`instn-iee-bndng-{let,const,cls,var,fun,gen}.js`).
- `typeof x` of an uninitialized import throws (no global fallback for a
  resolved binding).
- An exception in a body unwinds to `__mod_evaluate`, which records it and
  rejects; for the entry the run reports it after the final drain (§6.4).

---

## 4. Bindings and namespace objects

### 4.1 Live bindings and re-exports

Exporter and importers share one cell, so `export let x; x++` is visible to
every importer at once, and `export { x as y }` / `import { y as z }` are
pure compile-time renames. Re-exports never create cells:

- `export { x } from './a.js'`, `export { x as y } from …`: an indirect
  export entry; `ResolveExport` follows it to the original binding.
- `export * from './a.js'`: a star export entry; contributes every name
  of `a` except `default`, with the spec's ambiguity rule: a name provided
  by two star exports resolving to **different** bindings is ambiguous —
  excluded from the namespace (`ambiguous-export-bindings/omitted-from-namespace.js`)
  and a link error when imported by name (`error-import-named.js`); two
  paths to the same binding are not ambiguous (`instn-star-iee-cycle.js`).
- `export * as ns from './a.js'` (`export-star-as-namespace-from-module`):
  exports `a`'s namespace object under `ns` (a cell holding the namespace).
- String export names (`arbitrary-module-namespace-names`):
  `export { x as "a b" }`, `import { "a b" as y }`; an ill-formed string
  (lone surrogate) is an early `SyntaxError`
  (`early-export-ill-formed-string.js`).

### 4.2 Immutability of import bindings

Assigning to an import binding (`=`, compound, `++`, destructuring target,
`for (x of …)`) evaluates the right-hand side and then throws `TypeError:
Assignment to constant variable.` at run time (spec `SetMutableBinding` on
an immutable binding in strict code). The same lowering replaces the
compile-time `const` error (§4.5).

### 4.3 Namespace objects

A module's namespace (§10.4.6) is created in `main`'s prologue for every
module whose namespace is reachable (`import * as`, `export * as`, a
dynamic import target, a self-import), stored in a module cell, and is the
same object for every importer, for `import()` and for re-exports
(`instn-star-equality.js`, `reuse-namespace-object-from-import.js`).

**Block.** A new type byte `TYPE_NAMESPACE` (**allocated by L1**), 32 bytes:
the object prefix (`props @4` → one shared static `TYPE_PROPS` table
holding the single `@@toStringTag` entry `"Module"`, non-writable,
non-enumerable, non-configurable — safe to share because nothing can ever
mutate it; header flag non-extensible), `proto @8 = null`, `count: u32
@16`, `keys: u32 @20` → a static sorted array of the export names
(interned string addresses, ordered by code units as
`[[Exports]]` requires; `own-property-keys-sort.js`), `cells: u32 @24` → a
`TYPE_ENV` of the binding cells (a re-exported binding contributes the
original exporter's cell; an `export * as` entry the cell holding the
nested namespace). Ambiguous star names are absent. `typeof` is
`"object"`.

**Internal methods**, as arms in the generic helpers (`emit/props.rs`,
`emit/props/descriptor.rs`), in a new file `emit/props/namespace.rs`,
exactly where `TYPE_PROXY` dispatches:

| method | behaviour |
|---|---|
| `[[GetPrototypeOf]]` | `null` |
| `[[SetPrototypeOf]](V)` | `SetImmutablePrototype`: `true` iff `V` is `null` (`set-prototype-of-null.js`) |
| `[[IsExtensible]]` / `[[PreventExtensions]]` | `false` / `true` |
| `[[GetOwnProperty]](P)` | symbol: ordinary (the shared table); string not exported: `undefined`; exported: read the cell (`HOLE` → `ReferenceError`), descriptor `{ value, writable: true, enumerable: true, configurable: false }` |
| `[[DefineOwnProperty]](P, D)` | symbol: ordinary; string: `true` only if exported and `D` is compatible (no accessor, `configurable` absent/false, `enumerable` absent/true, `writable` absent/true, `value` absent or `SameValue` to the current value, which reads the cell TDZ-checked) |
| `[[HasProperty]](P)` | symbol: ordinary; string: exported (no TDZ check) |
| `[[Get]](P, R)` | symbol: ordinary; string: exported → cell value, `HOLE` → `ReferenceError` (`get-str-found-uninit.js`), else `undefined` |
| `[[Set]]` | `false` → `TypeError` in strict code (`set.js`) |
| `[[Delete]](P)` | symbol: ordinary; string: `false` if exported (`TypeError` in strict), else `true` |
| `[[OwnPropertyKeys]]` | the sorted export names, then `@@toStringTag` |

`Reflect.*`, `Object.keys` / `entries` / `getOwnPropertyDescriptor(s)` /
`freeze` / `isFrozen` / `preventExtensions` and `Object.prototype.toString`
(`[object Module]`) work through these arms with no namespace-specific
code (`object-keys-binding-uninit.js` expects the `ReferenceError` from
`[[GetOwnProperty]]` during enumeration). There is no `@@iterator`
(`namespace/Symbol.iterator.js`). The renderer prints `[Module: null
prototype] { a: 1, b: <uninitialized> }` (Node's form; Q18). The GC traces
`cells` (the keys are static). Keys are statically interned strings, so a
never-interned run-time key (`__to_key(v, 0)` returning `0`) correctly
means "not exported" — the proxy gate's always-intern rule is not needed.

**Gate.** The arms are emitted only under a new `namespaces` fact
(`Helpers::namespaces()`, set by `emit/sections.rs` from the IR: a
namespace creation in `main`'s prologue exists). Without it the emitted
code is byte-identical to today.

### 4.4 Proxy interplay

A namespace may be a proxy target or `Reflect` argument like any object;
proxy invariant checks go through the arms above (a namespace is
non-extensible with non-configurable properties, so e.g. a `get` trap
returning another value violates the invariant; covered by
`built-ins/Proxy/preventExtensions/*` once eligible).

### 4.5 `const` reassignment becomes a run-time `TypeError`

To satisfy §4.2 with one mechanism, M1 replaces the compile-time `cannot
assign to constant binding` (three sites in `codegen/expr.rs` and
`codegen/stmt.rs`) with an IR throw after the right-hand side, for `const`,
class-name inner bindings, named function expression self-bindings and
import bindings alike (Q9). The compile error, its tests and its DESIGN
§7.1 sentence are deleted. Expected: ≈ 28 of the 31 currently
`compile-error` tests pass (`language/expressions/assignment/dstr/*-put-const.js`,
`named-strict-error-reassign-fn-name-in-body*.js`,
`scope-name-lex-open-*.js`, …).

---

## 5. Default exports

| form | binding | function / class `name` |
|---|---|---|
| `export default function f() {}` | hoisted `f`, exported as `default` | `"f"` |
| `export default function () {}` | hoisted hidden `*default*` | `"default"` |
| `export default function* () {}`, `async function`, `async function*` | same as above | `"default"` |
| `export default class C {}` | lexical `C` (TDZ until evaluated) | `"C"` |
| `export default class {}` | lexical `*default*` (TDZ) | `"default"` |
| `export default AssignmentExpression;` | lexical `*default*`, initialized when the statement runs | NamedEvaluation with `"default"` when the expression is an anonymous function / class / arrow definition (parenthesized included) |

The hoisted forms are initialized by the prologue like every function
declaration (`export-default-function-declaration-binding-exists.js`);
`*default*` is unnameable by source code (a hidden binding, as
`LowerCtx::hidden_local` already provides). NamedEvaluation reuses the
phase-4 L2-N machinery (`codegen/function.rs`) with the name `"default"`
(`eval-export-dflt-expr-fn-anon.js`, `eval-export-dflt-cls-anon.js`,
`instn-named-bndng-dflt-fun-anon.js`). `export default` followed by `let`
/ `const` / `var` is a parse error (`parse-err-export-dflt-{let,const,var}.js`,
swc). `export { x as default }` and `import x from` / `import { default as
x }` are ordinary name entries.

---

## 6. Top-level await

### 6.1 Async module bodies

A module body that contains top-level `await` (or `for await` at the top
level) is `FnKind::AsyncModuleBody`: compiled by `codegen/generator.rs` like
an `async function` body (its `await e` is a `yield e`; DESIGN §7.8), with
the same restrictions (§13 "a `yield` / `await` that would carry a per-node
compiler temporary across the suspend is a compile error" applies; such a
case is a spanned error, never wrong code). Bindings live across an
`await` are module cells or generator-environment slots.

### 6.2 Async evaluation order

The evaluator implements the spec's async module algorithm in the guest
(§16.2.1.5.3.x): `[[HasTLA]]`, `[[AsyncEvaluation]]` with a global
`async_order` counter, `[[PendingAsyncDependencies]]`,
`[[AsyncParentModules]]`, `ExecuteAsyncModule`,
`AsyncModuleExecutionFulfilled` (with `GatherAvailableAncestors` sorted by
`async_order`) and `AsyncModuleExecutionRejected`. Consequences the tests
pin:

- a sibling that does not depend on a pending async module runs while it
  is suspended (`async-module-does-not-block-sibling-modules.js`);
- parents run in async-order once their last async dependency fulfills
  (`fulfillment-order.js`, `dfs-invariant.js`,
  `pending-async-dep-from-cycle.js`);
- a rejection propagates to every async ancestor in order
  (`rejection-order.js`, `module-import-rejection*.js`);
- tick counts match the spec (`module-sync-import-async-resolution-ticks.js`,
  `module-self-import-async-resolution-ticks.js`, `top-level-ticks*.js`):
  the body is started through `__async_spawn`'s driver with its result
  promise wired to two internal reaction closures (new
  `Builtin::ModuleAsync(Fulfilled | Rejected)` entries; the builtin roster
  numbering is L1's) instead of a user-visible `then`.

Cycles that contain async modules need no special diagnostic: the spec's
`[[CycleRoot]]` bookkeeping evaluates them without deadlock
(`module-graphs-does-not-hang.js`).

### 6.3 Interaction with the promise engine

No new engine primitive: module promises are `__promise_new` /
`__promise_settle` promises; continuations are `ASYNC_RESUME` reactions
(DESIGN §6.7). `IrNode::Await`, its emit arm and `__promise_await` are
deleted; a Script containing top-level `await` is a parse error (as the
spec requires; detection, §2.1, makes such a `.js` file a module first).

### 6.4 The entry promise and exit status

`main` returns after `__mod_evaluate(entry)` has produced the entry's
promise `P`, which is marked handled. `_start` drains as today, then:

1. `P` rejected → `Uncaught <rendered reason>` on fd 2, exit `1` (not
   `Uncaught (in promise)`: it is the program's error, and the test262
   runner judges runtime-negative module tests by it);
2. `P` pending after the final drain (an `await` on a promise nothing can
   settle) → Q11 (default: `Warning: unsettled top-level await` on fd 2,
   exit `13`, Node's behaviour);
3. otherwise the unhandled-rejection check as today.

The same order applies to a sync module graph whose body throws: jobs
queued before the throw still run before the report (Q12); a Script keeps
today's "pending exception: no drain".

---

## 7. Dynamic `import()`

### 7.1 Semantics

`import(spec)` / `import(spec, options)` lowers to `IrNode::ImportCall {
specifier, options, referrer: ModuleId }` (a Script referrer has its own
id, so `import()` works in scripts and preload files too). Guest helper
`__import_call(referrer, spec, options) -> promise` follows
`EvaluateImportCall` (§13.3.10.2): create a `%Promise%` capability;
`ToString(spec)` (abrupt → reject, `specifier-tostring-abrupt-rejects.js`);
validate `options` (non-object → reject `TypeError`; read `with`; every
attribute value must be a string; an unsupported key rejects, §8.2);
resolve the specifier (§7.2); then `ContinueDynamicImport`: `Evaluate()`
the target via `__mod_evaluate` and, on fulfilment, resolve with the
namespace object (the same object static `import * as` sees), on rejection
reject with the evaluation error. Evaluation happens once
(`eval-rqstd-once.js`); importing a module that is mid-evaluation in a
cycle waits for it (`dynamic-import-of-waiting-module.js`). `import()` is
never a call of a function value (`new import(…)`, `import` as a value
are parse errors, swc).

### 7.2 Which modules are bundled

- A string-literal specifier is resolved at compile time; its target joins
  the bundle (with its own static graph) as a dynamically reachable module.
- A non-literal specifier (Q6, default): every string literal of the
  **same module** that starts with `./`, `../` or `/` and resolves to a
  loadable file is a **candidate** and joins the bundle, so the common
  `const a = './x.js'; import(a)` patterns
  (`assignment-expression/identifier.js`, `ternary.js`,
  `call-expr-identifier.js`) work; candidates that fail to parse or link do
  not break compilation (they become errored records, §7.3). This scan runs
  only for modules that contain a non-literal `import()`.
- At run time the specifier string is looked up in a static table of
  `(referrer id, specifier string) → module id`, built from every literal
  and candidate. A miss rejects with `TypeError: Cannot find module
  '<spec>' imported from '<referrer>'` (also `file-does-not-exist.js`). A
  dynamically computed string naming a file that exists but was not
  bundled therefore rejects instead of loading — loud, and documented in
  DESIGN §13; never the wrong module.

### 7.3 Errored records

A dynamically reachable module whose load, parse or link failed at compile
time is kept as an `ERRORED` table row carrying the error kind and the
rendered diagnostic message; `import()` of it rejects with that
`SyntaxError` (parse / link: `eval-script-code-target.js` imports a fixture
that is valid only as a script, `instn-iee-err-circular.js`,
`instn-iee-err-ambiguous-import.js`) or `TypeError` (missing file). The
same failure in the **static** graph remains a compile error (§11).

---

## 8. `import.meta`, import attributes, out-of-scope proposals

### 8.1 `import.meta`

A per-module ordinary object with `[[Prototype]] null`, created on the
first evaluation of `import.meta` in that module and cached in the
record's `meta` slot (`same-object-returned.js`,
`distinct-for-each-module.js`, `import-meta-is-an-ordinary-object.js`).
Properties (Q8, default): `url`, the `file://` URL of the module's
canonical path (CLI) or of its virtual path (npm package). `import.meta`
in Script code is a parse error (`syntax/goal-script.js`, swc), and it is
not an assignment target (`syntax/invalid-assignment-target-*.js`).

### 8.2 Import attributes and JSON modules

`import x from './d.json' with { type: 'json' }`, the same in `export …
from` and in `import()` options. Supported keys: `type` with value
`"json"`. Any other key, or `type` with another value, is a `SyntaxError`
(compile error for static imports, rejection for `import()`), per
`HostGetSupportedImportAttributes`. The legacy `assert { … }` form is a
parse error. A `.json` file imported without `type: "json"`, or a
JavaScript file imported with it, is a load-time `SyntaxError` (§2.2), so
one path never yields two different records.

A JSON module is a synthetic module with a single `default` export. Its
text is validated at compile time by a strict JSON grammar check
(`modules/json.rs`, ≈ 150 LOC; an invalid file is a load-time
`SyntaxError`) and embedded as a static string; its body function calls
the guest `JSON.parse` (`emit/json_parse.rs`) on it at evaluation, so
`{"__proto__": 1}` produces an own property exactly as `JSON.parse` does
(lowering JSON to an object literal would set the prototype instead; Q14).

### 8.3 Out of scope

`import defer` (`import-defer`, `export-defer`), source-phase imports
(`source-phase-imports*`, `AbstractModuleSource`), `import text` / `import
bytes` stay denied in `unsupported-features.txt`; their syntax remains a
spanned compile error `… is not supported` (Q13). `import.meta.resolve`,
`import.meta.filename` / `dirname` are not provided.

---

## 9. Module-goal semantics and early errors

- Module code is always strict (the existing strict subset; no directive
  needed).
- Top-level `this` is `undefined`; it never makes the program observe the
  global object (`GlobalFacts::observes_global` ignores it in module
  bodies). Top-level `var` and function declarations are module bindings,
  never global properties (`instn-local-bndng-var.js` checks the global
  object). `arguments` at module top is an ordinary unresolved name.
- `await` is reserved in module code (`reserved-words/await-module.js`),
  also as a binding or label name inside nested functions.
- HTML-like comments are syntax errors (`comment-single-line-html-open.js`,
  `comment-*-html-close.js`).
- Early errors (swc reports most; the rest go to a new module pass in
  `codegen/early.rs`, each with a span):
  - duplicate export names, including `default` and `export * as`
    (`early-dup-export-*.js`);
  - `export { x }` of a name not declared in the module
    (`early-export-unresolvable.js`), and of a global-only name
    (`early-export-global.js`);
  - duplicate lexical / import bound names, `var` vs lexical conflict,
    duplicate top-level function declarations (module top-level functions
    are lexical: `early-dup-top-function*.js`, `early-lex-and-var.js`,
    `import/dup-bound-names.js`);
  - `import { eval }`, `import { arguments }` (`early-import-*.js`);
  - `new.target`, `super`, `return`, `yield` at module top level;
    undefined `break` / `continue` labels; duplicate labels;
  - `import` / `export` nested in a block, function or class
    (`parse-err-decl-pos-*.js`, 96 tests; swc);
  - escaped keywords in `import` / `export` / `from` / `as` / `default`
    (`escaped-*.js`);
  - private-name early errors at module level
    (`privatename-not-valid-earlyerr-module-*.js`).
- Whether swc 46 reports each item is verified by a corpus test
  (`modules::early_error_corpus`) at M0; anything swc misses is added to the
  module pass, never left as a silent acceptance.

---

## 10. Shaking, layout and cost

### 10.1 Exports

An export that nothing imports and no namespace exposes costs nothing: the
binding stays a plain local of its body function. The entry module's
exports are unobservable unless the entry imports itself or is a dynamic
import target. A module imported only for its side effects still
evaluates (dropping it would be silently wrong).

### 10.2 Namespaces and dynamic keys

The namespace arms exist only under `namespaces` (§4.3). A dynamic key on a
namespace (`ns[k]`) is an ordinary member access: it opens the existing
"left whole" shaking fallback like any computed key (DESIGN §13), no new
rule. The export-name strings of a namespace are static strings recorded
by the namespace data, so they are kept.

### 10.3 Module layout

New pieces: one function per module body (user-function index range), the
evaluator helpers and namespace arms appended to `registry::Extra`
(positions L1's), the module table data segment, the `$__modules` global,
module-cell globals growing with cross-module bindings (one `i64` global
each; far below wasm limits for realistic graphs). `IrProgram` gains
`modules: Vec<IrModule { body_fn, requested, flags, namespace_slot,
error }>` and keeps `main`.

### 10.4 Opcount

Script programs emit exactly today's code (no module table, no gate, the
same `main`), so every snapshot in `crates/jsc-core/tests/opcount/` is
unchanged; M2 changes no Script program because no opcount program uses
top-level `await`. Each stage adds one module program to the gate
(`modules_static.mjs` + fixture files in M1, `modules_tla.mjs` in M2,
`modules_dynamic.mjs` in M3), which needs the opcount runner to accept a
file path with imports (`tests/opcount.rs` compiles through the CLI path
with `FsLoader`).

---

## 11. Diagnostics

### 11.1 Multi-file spans

With one shared `SourceMap`, a `CompileError` span locates its file.
`CompileError::render(src, label)` (`crates/jsc-core/src/error.rs`)
becomes `render(&Sources)`, where `Sources` maps a `BytePos` to `(label,
text)`; the CLI labels with the path as given relative to the working
directory, `jsc-wasm` with the virtual path. Span-less errors keep their
bare message. The caret renderer itself is unchanged.

### 11.2 Messages

All compile errors exit `2` (DESIGN §9):

| case | message (spanned at) |
|---|---|
| unresolvable relative specifier | `cannot find module './x.js' imported from 'src/a.js' (tried: …)` (the specifier) |
| bare specifier | `cannot resolve bare specifier 'lodash': only relative and absolute paths are supported` |
| ambiguous extension probe | `module './x' is ambiguous: './x.ts', './x.js'` |
| missing export | `SyntaxError: The requested module './a.js' does not provide an export named 'x'` (the import specifier) |
| ambiguous star export | `SyntaxError: The requested module './a.js' contains conflicting star exports for name 'x'` |
| circular indirect export | `SyntaxError: Detected cycle while resolving name 'x' in './a.js'` |
| unsupported attribute | `SyntaxError: Import attribute 'type: "css"' is not supported` |
| JSON without attribute | `SyntaxError: './d.json' is a JSON module; import it with { type: "json" }` |
| unsupported proposal | `import defer is not supported`, `source phase imports are not supported` |
| interim stage gaps | `… is not supported yet` (e.g. `import()` before M3) |

The `SyntaxError:` prefix marks spec link errors (and lets a reader map
them to the spec), while the exit code stays the compile-error code. At run
time: `TypeError: Assignment to constant variable.`, `ReferenceError:
Cannot access 'x' before initialization`, `TypeError: Cannot find module
'<spec>' imported from '<referrer>'`, the errored-record `SyntaxError`
(its message is the compile diagnostic's message, without caret), and the
namespace `TypeError`s (`Cannot assign to read only property 'x' of object
'[object Module]'`, `Cannot delete property 'x' of [object Module]`).
New `__prop_throw` modes for these are **allocated by L1**.

---

## 12. test262 runner

### 12.1 Counting method

A throwaway script (not committed) over `.tmp/ci/rx-final/test262-results.tsv` joined with
the frontmatter of each test file of the pinned checkout: a row is
*module-related* when its status is a skip (not `pass` / `fail` /
`compile-error` / `timeout`) and the test has flag `module`, a
`resolution` negative, or any feature of {`dynamic-import`,
`import-attributes`, `json-modules`, `source-phase-imports*`,
`import-defer`, `export-defer`, `import-text`, `import-bytes`,
`top-level-await`, `import.meta`, `export-star-as-namespace-from-module`,
`arbitrary-module-namespace-names`}. The TSV records only the first skip
reason, so the full frontmatter decides the bucket: other denied features
or `noStrict` (non-module) keep a test out; deferred proposals keep it
out; then the latest stage it needs (attributes/JSON → M4; `import()` or
`import.meta` → M3; `top-level-await` → M2; any import / export
declaration or `resolution` negative → M1; else M0).

| bucket | tests | parse neg. | resolution neg. | runtime neg. | positive | main directories |
|---|---|---|---|---|---|---|
| M0 single module | 116 | 95 | 0 | 1 | 20 | `language/module-code/{parse-err,early}-*` |
| M1 static graph | 235 | 74 | 22 | 3 | 136 | `language/module-code/{instn,eval,export-expname}-*`, `namespace/` (38), `ambiguous-export-bindings/` (9), `language/{import,export}/escaped-*` |
| M2 top-level await | 248 | 8 | 0 | 3 | 237 | `language/module-code/top-level-await/` (239, of which 211 `syntax/`) |
| M3 `import()` / `import.meta` | 559 | 145 | 0 | 1 | 413 | `language/expressions/dynamic-import/` (528), `language/expressions/import.meta/` (17) |
| M4 attributes / JSON | 84 | 4 | 11 | 0 | 69 | `dynamic-import/import-attributes/` (59), `language/{import,module-code}/import-attributes/` |
| **eligible after M4** | **1,242** | | | | | |
| stays out: deferred proposals | 479 | | | | | `dynamic-import/` 355 (defer / source phase), `import/import-defer/` 103, `AbstractModuleSource/` 8 |
| stays out: `noStrict` | 63 | | | | | `dynamic-import/` sloppy-mode variants |
| stays out: other denied feature | 21 | | | | | `explicit-resource-management` 12, `immutable-arraybuffer` 5, `ShadowRealm` 4 |
| **total module-related skips** | **1,805** | | | | | |

271 of the 1,242 are `async` tests (M3 221, M2 32, M4 18); 114 list
includes, all of them already usable (`asyncHelpers.js` 27,
`fnGlobalObject.js` 23, `compareArray.js` 4, `propertyHelper.js` 3).

### 12.2 Changes

- `filter.rs`: `module` is no longer a skip flag; `Mode::Module` and
  `Mode::ModuleAsync` are added (a test flagged `module` + `async`);
  `resolution` negatives run. `raw` + `module` does not occur in the
  pinned suite; it is classified like `module` (modules ignore the
  directive anyway).
- `assemble.rs`: for module modes the harness (`sta.js`, `assert.js`,
  includes, the `print` / `$262` preludes, `doneprintHandle.js`) is
  assembled into a **preload script** (`"use strict";` + parts, unchanged
  bytes otherwise); the module source is not copied.
- `exec.rs` / `main.rs`: a module test runs `jsc --module --preload
  <scratch>/<name>.harness.js <test262>/test/<path>` — the entry is the
  **real** test file, so relative imports, `_FIXTURE.js` siblings and
  self-imports resolve exactly as written; only the preload goes to the
  scratch directory. Script tests run `jsc --script <scratch file>` (the
  explicit goal keeps detection from turning a script-goal negative test
  containing `import` into a module).
- `outcome.rs`: unchanged rules. Parse and resolution negatives both pass
  on a compile error (exit `2`); runtime negatives match the `Uncaught
  <Name>` line, which §6.4 guarantees for a rejected entry promise.
- `walk.rs` keeps skipping `_FIXTURE` files; `.json` fixtures are read
  through the loader.
- `unsupported-features.txt`: drop `dynamic-import` (M3), `import-attributes`
  and `json-modules` (M4); keep `source-phase-imports*`, `import-defer`,
  `export-defer`, `import-text`, `import-bytes`.

---

## 13. Stages

### 13.1 Stage list

Rules for every stage: the change, its tests and the deletion of every path
it supersedes land together; an interim stage rejects later-stage forms with
a spanned "… is not supported yet" compile error; each stage ends with the
CI gates green in GitHub Actions (no local test runs) and, where an opcount
program is added, a snapshot commit. New test files:
`crates/jsc-core/tests/modules.rs` (through a `MapLoader` helper),
`crates/jsc/tests/modules.rs` (CLI resolution over temporary directories),
unit tests in `modules/` and `jsc-test262`.

| stage | content | files (new / changed) | named jsc tests | named test262 tests | est. Rust LOC | test262 Δ |
|---|---|---|---|---|---|---|
| **M0** module goal, single module | `Goal` in `frontend::parse` (`parse_script` / `parse_module`; `parse_program` deleted); CLI `--module` / `--script`, extension rules, detection, `-p` restriction; module body semantics (strict, `this` undefined, module-scope `var` / functions, lexical bindings declared up front in TDZ); module early-error pass and corpus; export declarations accepted in a lone entry module, `import` declarations "not supported yet"; delete `unsupported module item`; runner `Mode::Module`, `--preload` (CLI + runner), real-path execution, `--script` for script tests | changed `frontend.rs`, `codegen/{mod,early,globals,scope,stmt}.rs`, `crates/jsc/src/main.rs`, `crates/jsc-test262/src/{filter,assemble,exec,main}.rs`, `crates/jsc/tests/cli.rs`; new `crates/jsc-core/tests/modules.rs` | `modules::this_is_undefined_at_top`, `modules::top_level_var_is_not_global`, `modules::tdz_before_declaration_throws`, `modules::await_is_reserved`, `modules::early_error_corpus`, `cli::detects_module_syntax`, `cli::script_flag_forces_script`, `cli::print_rejects_module`, `cli::preload_runs_first`, `jsc-test262 filter::module_flag_is_eligible`, `assemble::module_harness_is_preload` | `module-code/eval-this.js`, `module-code/early-dup-lex.js`, `module-code/comment-single-line-html-open.js`, `module-code/parse-err-return.js`, `reserved-words/await-module.js`, `module-code/instn-local-bndng-let.js` | 1,000–1,400 (−60) | ≈ +105 |
| **M1** static graph, linking, namespaces | `modules/{mod,resolve,link}.rs`, `Loader` + `FsLoader` (CLI) + `MapLoader` (core, `jsc-wasm` `files` / `filename` / `module` options, `@cdlab/jsc` types); shared `SourceMap`, multi-file `CompileError::render`; per-module lowering, cross-module cells, prologue instantiation of all modules; guest evaluator (sync); re-exports, star ambiguity, string names; default exports; `TYPE_NAMESPACE` (byte by L1) + arms + gate + renderer + GC; import / `const` assignment → run-time `TypeError` (delete compile error); opcount `modules_static.mjs` | new `modules/{mod,resolve,link}.rs`, `emit/modules.rs`, `emit/props/namespace.rs`; changed `error.rs`, `frontend.rs`, `ir.rs`, `abi.rs`, `codegen/{mod,scope,capture,expr,stmt,function,globals,arity}.rs`, `emit/{mod,registry,sections,shake,gc,render,props,expr,function}.rs`, `emit/props/descriptor.rs`, `crates/jsc/src/main.rs`, `crates/jsc-wasm/src/lib.rs`, `packages/jsc/src/index.ts`, `crates/jsc-core/tests/{modules,bindings}.rs`, `crates/jsc/tests/{modules,errors}.rs` | `modules::live_binding_updates`, `modules::cycle_tdz_reference_error`, `modules::hoisted_function_callable_in_cycle`, `modules::evaluation_order_post_order`, `modules::evaluates_once`, `modules::star_export_ambiguity_omitted`, `modules::missing_export_is_link_error`, `modules::default_export_names`, `modules::namespace_internal_methods`, `modules::namespace_keys_sorted`, `modules::import_assignment_throws_type_error`, `bindings::const_assignment_throws_type_error`, `cli::resolves_ts_from_js_specifier`, `cli::bare_specifier_error`, `errors::link_error_labels_imported_file`, `gc::namespace_survives_collection` | `module-code/instn-iee-bndng-let.js`, `instn-star-equality.js`, `instn-named-err-not-found.js`, `instn-iee-err-circular.js`, `eval-rqstd-order.js`, `namespace/internals/define-own-property.js`, `namespace/internals/own-property-keys-sort.js`, `ambiguous-export-bindings/omitted-from-namespace.js`, `export-expname-from-star-string.js`, `instn-named-bndng-var.js` | 4,200–5,400 (−80) | ≈ +240 (graph ≈ +212, `const` ≈ +28) |
| **M2** top-level `await` | `FnKind::AsyncModuleBody`; evaluator async algorithm; `Builtin::ModuleAsync*`; entry promise reporting and unsettled exit; delete `IrNode::Await`, its emit arm and `__promise_await`; Script top-level `await` becomes a parse error; rewrite `promises.rs` TLA tests as modules; opcount `modules_tla.mjs` | changed `codegen/{mod,generator,expr}.rs`, `ir.rs`, `emit/{modules,promise_engine,expr,render,realm}.rs`, `crates/jsc-core/tests/{promises,modules}.rs`, `crates/jsc/tests/cli.rs` | `modules::tla_interleaves_microtasks` (the §1.3 `1 3 2` example), `modules::async_sibling_not_blocked`, `modules::async_fulfillment_order`, `modules::async_rejection_reports_uncaught`, `cli::unsettled_tla_exit_code`, `promises::top_level_await_*` (rewritten) | `top-level-await/async-module-does-not-block-sibling-modules.js`, `fulfillment-order.js`, `rejection-order.js`, `module-sync-import-async-resolution-ticks.js`, `top-level-ticks.js`, `syntax/for-await-await-expr-func-expression.js` | 1,600–2,100 (−110) | ≈ +230 |
| **M3** `import()`, `import.meta` | `IrNode::ImportCall`, `__import_call`, specifier table, non-literal candidates, errored records; `IrNode::ImportMeta`, `meta` slot, `url`; drop `dynamic-import` from the denylist; opcount `modules_dynamic.mjs` | changed `modules/{mod,resolve,link}.rs`, `codegen/expr.rs`, `ir.rs`, `emit/{modules,expr,shake}.rs`, `tests/test262/unsupported-features.txt`, `crates/jsc-core/tests/modules.rs` | `modules::dynamic_import_shares_namespace`, `modules::dynamic_import_evaluates_once`, `modules::dynamic_import_missing_rejects`, `modules::dynamic_import_errored_record_rejects_syntax_error`, `modules::dynamic_import_candidate_specifiers`, `modules::import_meta_per_module`, `modules::import_in_script` | `dynamic-import/reuse-namespace-object-from-import.js`, `catch/top-level-import-catch-file-does-not-exist.js`, `catch/top-level-import-catch-eval-script-code-target.js`, `assignment-expression/ternary.js`, `usage/nested-arrow-assignment-expression-returns-thenable.js`, `import.meta/same-object-returned.js` | 1,400–1,900 | ≈ +495 |
| **M4** attributes, JSON, closeout | `with { type: "json" }` on static / re-export / dynamic forms; `modules/json.rs` validator; JSON body function via guest `JSON.parse`; attribute errors; drop `import-attributes`, `json-modules`; DESIGN.md (list below), §13 / §14 | new `modules/json.rs`; changed `modules/{mod,link}.rs`, `emit/modules.rs`, `codegen/expr.rs`, `tests/test262/unsupported-features.txt`, `DESIGN.md` | `modules::json_default_export`, `modules::json_proto_key_is_own`, `modules::invalid_json_is_compile_error`, `modules::unsupported_attribute_rejected` | `import/import-attributes/json-value-array.js`, `json-via-namespace.js`, `module-code/import-attributes/*`, `dynamic-import/import-attributes/2nd-param-await-ident.js` | 700–1,000 | ≈ +71 |

Totals: ≈ 8,900–11,800 Rust LOC (≈ 40 % tests), ≈ −250 deleted; test262
≈ +1,141.

### 13.2 L3 breakdown (at most three parallel L3s per stage)

| stage | L3s (merge order left to right) |
|---|---|
| M0 | **M0-T1** frontend goal + CLI flags / detection / `-p` + `--preload` · **M0-T2** module body semantics + early-error pass + corpus (`codegen/*`) · **M0-T3** runner (`jsc-test262`), after T1 |
| M1 | **M1-T1** `modules/` resolve + link + loaders + `SourceMap` / diagnostics + `jsc-wasm` / npm options · **M1-T2** codegen per-module lowering, cross-module cells, prologue, evaluator (sync), default exports, `const` / import `TypeError` · **M1-T3** `TYPE_NAMESPACE` arms, gate, renderer, GC (codes against the §4.3 layout; merges last) |
| M2 | **M2-T1** async module bodies (codegen) · **M2-T2** async evaluator + entry reporting + deletions, after T1 |
| M3 | **M3-T1** `import()` + specifier table + candidates + errored records · **M3-T2** `import.meta` + denylist |
| M4 | **M4-T1** attributes + JSON modules · **M4-T2** DESIGN.md closeout, after T1 |

Dependencies: M0 → M1 → M2 → M3 → M4 (M3 needs the evaluator's async
paths; Q16 allows M3-T2 to overlap M2).

### 13.3 test262 estimate (derivation)

Pools are §12.1's buckets. Pass rates: 95 % for parse / resolution
negatives (a compile error passes; the residue is swc accepting an invalid
form until the corpus closes it), 88–90 % for hand-written positive suites
(phase-3/5 families ended at 88–95 %), 97 % for the generated TLA
`syntax/` suite.

| stage | arithmetic | Δ |
|---|---|---|
| M0 | 95 parse × 0.95 + 16 positive × 0.9 + 1 runtime; the 4 `eval-code/` tests fail (`eval`) | ≈ +105 |
| M1 | 74 × 0.95 + 22 resolution × 0.95 + 136 × 0.88 + 3 runtime; plus 31 `const` compile-errors × 0.9 | ≈ +212 + 28 = +240 |
| M2 | 211 `syntax/` × 0.97 + 26 semantic × 0.85 + 8 parse + 3 runtime × 0.7 | ≈ +230 |
| M3 | 145 parse × 0.95 + 413 × 0.88 + 1 (minus the `eval`-based `usage-from-eval.js`, `eval-self-once-script.js` class) | ≈ +495 |
| M4 | 84 × 0.85 (attribute edge cases, tick-sensitive `import()` tests) | ≈ +71 |
| **total** | | **≈ +1,141** |

Eligible: 38,229 + 1,242 = 39,471; pass ≈ 35,988 + 1,141 = 37,129
(94.1 %). Range +1,040 … +1,200: the low end assumes 80 % on the
`dynamic-import/catch` / `usage` cross-product suites if a tick count is
off by one, the high end 95 % everywhere.

---

## 14. Risks

| risk | mitigation |
|---|---|
| **swc goal behaviour.** `parse_program`'s detection and the module-only early errors swc 46 does or does not report (HTML comments, duplicate exports, `export { undeclared }`) are not verified here (no local runs) | M0's corpus test lists every §9 item with its expected verdict; gaps go into the module pass; detection is jsc's own (parse Script, re-parse Module on the listed forms), not `parse_program` |
| **Negative-test false passes.** Any compile error passes a parse / resolution negative, including an unrelated "not supported yet" | interim errors carry distinct texts; the stage closeouts grep the CI results for negative passes whose stderr is a "not supported" message, as phase 5b did for regexp literals |
| **Drain-in-place top-level `await` removal** changes observable order for programs that relied on it (`tests/promises.rs`) | spec order is the target; the two tests are rewritten in M2 with the spec order asserted |
| **`const` compile error removal** turns a compile-time diagnostic into a run-time throw in dead code | spec-required; 31 test262 tests depend on it; documented in DESIGN §7.1 |
| **Program-wide name maps** (`Shared::funcs`, `module_names`, `classes`) assume one top-level scope | M1-T2 keys them by `ModuleId`; a regression test with the same function / class name in two modules |
| **Whole-graph facts.** Sealing computed per module would let one module's `Array.prototype` write invalidate another's fast path silently | `GlobalFacts::scan` runs over all modules and preloads (§3.2); test `modules::seal_fact_is_graph_wide` |
| **Spans without files** (`CompileError` renders against one source) | shared `SourceMap` + `Sources` (§11.1); every renderer call site moves in M1 |
| **Non-literal `import()` misses.** A computed specifier naming an existing but unbundled file rejects where a real host would load it | documented limitation (DESIGN §13); rejection is a `TypeError` naming the specifier; Q6 offers an explicit `--bundle` later |
| **Tick-count tests** (`*-resolution-ticks.js`, `top-level-ticks*.js`, `dynamic-import` `usage/` thenable tests) depend on the exact number of jobs per step | the evaluator follows the spec step for step and uses the internal reaction closures, not `then`; named tests pin the counts |
| **Path leakage.** `import.meta.url` embeds the build machine's absolute path into the artifact | Q8; the URL is the only embedded path |
| **Module-cell growth** for large graphs (one global per cross-module binding) | wasm allows 1,000,000 globals; programs with many exports keep unexported bindings local (§10.1) |
| **Shared files with other workstreams** (`emit/props*`, `emit/registry.rs`, `emit/gc.rs`, `emit/render.rs`, `abi.rs`, `DESIGN.md`) | additive arms only, like `TYPE_PROXY`; numbers allocated by L1; M1-T3 merges last |
| **Phase-plan assumption.** "Bundled at compile time into one module" holds for the static graph, but `import()` of computed specifiers and errored dynamic targets need run-time tables (§7.2, §7.3) | recorded here; no run-time loading is introduced |
| **DESIGN drift.** DESIGN §7.1 states module-cell globals at `30 + slot`; the code uses `MODULE_CELL_GLOBAL_BASE = 52` | fixed in the M1 DESIGN update |

---

## 15. Open questions for the user

Each item: question, options, recommended default (used if the user
approves without answering), impact.

| # | question | options | default | impact |
|---|---|---|---|---|
| Q1 | **Goal of the entry** | (a) Script default; Module by `.mjs` / `.mts`, `--module`, or syntax detection; `--script` forces Script; (b) Module default everywhere, `--script` for scripts; (c) extension / flag only, no detection | (a) | (b) moves every existing script's `this` / global `var` semantics and needs `--script` in the runner for 36,000 tests; (c) makes plain `.js` ESM files fail with a hint |
| Q2 | Bare specifiers | (a) compile error; (b) `node_modules` + `package.json` `exports` resolution | (a) | (b) ≈ +800 LOC and a conditions model; no test262 impact |
| Q3 | Resolution style | (a) exact path, TS `.js`→`.ts`, extension and `index` probing with an ambiguity error; (b) Node ESM: exact paths only | (a) | (b) rejects `import './x'` and TS sources written for bundlers |
| Q4 | npm / browser input | (a) `files` map + `filename` + `module` options; (b) synchronous resolver callback | (a) | (b) couples the compiler to JS callbacks and invites async loaders |
| Q5 | Evaluator | (a) guest evaluator for every module program from M1; (b) compile-time post-order calls for sync static graphs, guest evaluator only with TLA / `import()` | (a) | (b) saves a few hundred instructions per module program but keeps two evaluation paths |
| Q6 | Non-literal `import()` specifiers | (a) literal + same-module relative string-literal candidates, run-time miss → `TypeError`; (b) literals only, everything else rejects; (c) non-literal `import()` is a compile error; (d) (a) plus an explicit `--bundle PATH` | (a) | (b) loses ≈ 25 `assignment-expression` tests; (c) loses those plus valid programs; (d) can follow later |
| Q7 | Errors in dynamically reachable modules | (a) run-time rejection (spec), no compile failure; (b) compile error | (a) | (b) fails ≈ 30 `catch/` tests and diverges from the spec |
| Q8 | `import.meta` contents | (a) `url` (file URL of the canonical / virtual path); (b) empty object; (c) `url`, `filename`, `dirname` (Node) | (a) | (a) / (c) embed absolute paths in the artifact; (b) breaks common `new URL(..., import.meta.url)` code |
| Q9 | Assignment to `const` and import bindings | (a) run-time `TypeError` for both (spec), compile error deleted; (b) compile error for `const`, run-time for imports; (c) compile error for both | (a) | (b) keeps 31 test262 compile-errors and two mechanisms; (c) fails the module binding tests |
| Q10 | Harness for module tests | (a) CLI `--preload FILE` (repeatable, also in `build`); (b) runner concatenates the harness into the module text; (c) hidden environment variable | (a) | (b) makes harness names module-scoped (fixtures cannot see them) and breaks self-imports; (c) is an undocumented interface |
| Q11 | Unsettled top-level `await` at exit | (a) `Warning: unsettled top-level await` on fd 2, exit `13` (Node); (b) exit `1` with that line; (c) exit `0` silently | (a) | adds one row to the exit-code table (DESIGN §9) |
| Q12 | Entry evaluation error vs final drain | (a) drain, then report (promise-based, same as TLA); (b) report at once (Script parity) | (a) | (b) needs a second reporting path for sync graphs |
| Q13 | `import defer`, source phase, `import text` / `bytes` | (a) out of scope, spanned "not supported"; (b) include | (a) | (b) ≈ +2,000 LOC for 479 tests of proposals still moving |
| Q14 | JSON module evaluation | (a) compile-time validation + guest `JSON.parse` of the embedded text; (b) lower to an object literal | (a) | (b) gets `"__proto__"` keys wrong |
| Q15 | `-p` with modules | (a) usage error; (b) run and print `undefined` | (a) | (b) prints a meaningless value |
| Q16 | Scheduling | (a) M0 → M4 strictly sequential; (b) M3-T2 (`import.meta`) overlaps M2 | (b) | (b) saves one L3 round; `import.meta` touches no evaluator code |
| Q17 | TypeScript module forms (`import x = require()`, `export =`) | (a) spanned compile errors; (b) map to ESM | (a) | (b) is CommonJS interop, a non-goal |
| Q18 | Namespace console rendering | (a) `[Module: null prototype] { a: 1 }` with `<uninitialized>` for TDZ bindings (Node); (b) plain object form | (a) | cosmetic |

Decided without a question (recorded for review): one shared static
`@@toStringTag` table for all namespaces; module record dynamic state in
`TYPE_ENV` blocks (no new type); module ids in DFS post-order; static
link errors are compile errors (nothing has run, so equivalent to the
spec); `.tsx` / `.jsx` stay rejected; no run-time module loading.

---

## DESIGN.md changes on implementation

Applied by the implementing stages (not in this task):

| § | change | stage |
|---|---|---|
| §1, §2 | goal selection; `frontend::parse` goal; the module graph stage between frontend and codegen | M0, M1 |
| §3 | crate layout: `crates/jsc-core/src/modules/`, `emit/modules.rs`, `emit/props/namespace.rs`; `jsc-wasm` options | M1 |
| §4.2 | module layout: module body functions, module table segment, `$__modules`, evaluator / namespace helpers | M1–M3 |
| §5.2, §5.7 | `TYPE_NAMESPACE` layout and tracing row; module records | M1 |
| §6.3, §6.11 | namespace internal-method arms next to the proxy arms | M1 |
| §6.7 | async module evaluation; delete the drain-in-place top-level `await` paragraph | M2 |
| §7.1 | module scopes, cross-module cells, corrected `MODULE_CELL_GLOBAL_BASE`; `const` reassignment is a run-time `TypeError` | M0, M1 |
| §7.8 | delete "Top-level `await` is supported in `main`"; reference §6.7's module evaluation | M2 |
| §8 | multi-file labels; the module diagnostics of §11 | M1 |
| §9 | `--module`, `--script`, `--preload`, detection, `-p` restriction, exit code `13` (Q11) | M0, M2 |
| §10 | module modes of the runner, preload harness, real-path execution; features dropped from the denylist | M0, M3, M4 |
| §13 | delete "A single script is compiled; there are no ES modules"; add the remaining module limits (non-literal `import()` candidates, no bare specifiers, deferred proposals) | M4 |
| §14 | phase 5 ES modules done | M4 |
