# slop_js

An ECMAScript engine written from scratch for SlopBrowse, with no dependencies. Source
text is tokenized, parsed into an AST, compiled to bytecode and run by a stack VM over a
garbage-collected heap, with the standard library, a regular expression engine, promises,
generators, async functions and ES modules. It sits beside the rendering pipeline
(fetch -> HTML parse -> CSS parse -> style -> layout -> paint): the `slopbrowse` crate
runs page scripts in a `Runtime` on a per-tab thread and exposes the DOM, timers, `fetch`
and friends through the embedding API (native functions, host objects, rooting).

## Features

**Language** (ECMA-262)
- Lexer on UTF-16 code units (§12), with context-dependent rescanning of regex literals and template continuations.
- Recursive-descent parser (§13-§15) with the cover grammars for arrow parameters and destructuring assignment.
- Classes (fields, private names, `super`, static blocks), destructuring, spread/rest, optional chaining, `??`, template literals and tagged templates, labelled statements, `with`.
- Generators, async functions, async generators, `for await`.
- Sloppy-mode mapped `arguments` objects (§10.4.4): `arguments[i]` aliases the parameter binding until deleted, redefined as an accessor or made non-writable.
- Explicit resource management: `using` and `await using` declarations in blocks, function bodies, module top level and for-of heads, disposing in reverse order on every exit and chaining errors through `SuppressedError` ([src/builtins/dispose.rs](src/builtins/dispose.rs)).
- ES modules (§16.2): `import`/`export`, live read-only bindings across cycles, `import()`, `import.meta`, top-level `await`, module early errors.
- `BigInt` primitives and literals.

**Built-ins** ([src/builtins/](src/builtins/))
- Object, Function, Array, String, Number, Boolean, Symbol, Math, JSON, Date, RegExp, Error types, Reflect, Proxy (all trap invariants of §10.5 enforced).
- Promise (with a host-driven job queue and unhandled-rejection reporting), iterators, iterator helpers and generators.
- Map, Set (with the set methods), WeakMap, WeakSet, WeakRef, FinalizationRegistry.
- ArrayBuffer (resizable via `maxByteLength`/`resize`, `transfer`/`transferToFixedLength`, detached buffers), DataView and typed arrays including `Float16Array`; views on resizable buffers can track their length and go out of bounds.
- `Uint8Array.fromBase64`/`fromHex` and `toBase64`/`toHex`/`setFromBase64`/`setFromHex` ([src/builtins/base64.rs](src/builtins/base64.rs)).
- `Math.sumPrecise` (exact, rounded once) and `Math.f16round`.
- `DisposableStack`, `AsyncDisposableStack` (in [src/builtins/prelude.js](src/builtins/prelude.js)), `SuppressedError`, `Symbol.dispose`/`Symbol.asyncDispose`.
- V8-style stacks: `error.stack` is `Name: message` plus `    at f (file:line:col)` lines (`at new F` for constructor frames), limited by `Error.stackTraceLimit`; `Error.captureStackTrace(obj, constructorOpt)` hides the frames above `constructorOpt`.
- Global functions (`parseInt`, `parseFloat`, URI encoding, indirect `eval`, ...), `console` routed to a host sink.
- Number <-> string conversion following §6.1.6.1.20 and §7.1.4.1 ([src/numconv.rs](src/numconv.rs)).

**Regular expressions** ([src/regex.rs](src/regex.rs), §22.2 + Annex B.1.2)
- Flags `dgimsuy`, named groups, lookahead and lookbehind, backreferences, `\p{...}` Unicode property escapes (general categories, scripts and common binary properties, some from approximate tables).

**Embedding** ([src/api.rs](src/api.rs))
- `Runtime::eval`, `call`, `construct`, `get`/`set`, `new_function`/`new_constructor`, host objects with `Rc<dyn Any>` data and `HostHooks` for exotic behaviour.
- `run_jobs` / `has_pending_jobs` microtask checkpoint, `take_unhandled_rejections`.
- Module loader hook (`set_module_loader`, `run_module`, `import_module`) and `scan_imports` so a host can prefetch a module graph in parallel.
- Limits: step budget (`set_budget`), wall-clock limit (`set_time_limit`), cross-thread `interrupt_handle`, heap cap (`set_memory_limit`); all end in an uncatchable termination (`JsError::terminated`).

## Design

| Stage | Module | Notes |
|---|---|---|
| Tokens | [src/lexer.rs](src/lexer.rs) | UTF-16 input; the parser asks for regex/template rescans. |
| AST | [src/parser.rs](src/parser.rs), [src/parser/module.rs](src/parser/module.rs), [src/ast.rs](src/ast.rs) | Nesting capped (`MAX_DEPTH` 220) so deep input cannot overflow the Rust stack. |
| Bytecode | [src/compiler.rs](src/compiler.rs), [src/bytecode.rs](src/bytecode.rs) | Scopes resolved statically to (environment hops, slot); only globals, `with` bodies and unresolvable names are looked up by name. A peephole pass fuses common sequences as they are emitted (see below). |
| Execution | [src/interp.rs](src/interp.rs) | Stack VM; JS-to-JS calls push a `Frame` in the same loop, only native-to-JS calls nest on the Rust stack (`MAX_NATIVE_DEPTH` 120, `MAX_FRAMES` 9000). Generators and async functions park their frames. Frequent instructions are handled in `run_inner`, the rest in the out-of-line `run_cold`. |
| Semantics | [src/ops.rs](src/ops.rs) | §7 abstract operations and object internal methods, including array, string, typed-array, proxy and host-object exotics. |
| Heap / GC | [src/heap.rs](src/heap.rs), [src/gc.rs](src/gc.rs) | Index-addressed objects (`ObjId`); mark-and-sweep. |
| Modules | [src/module.rs](src/module.rs) | Load graph via host loader, link, evaluate in post-order. |
| Values | [src/value.rs](src/value.rs), [src/interner.rs](src/interner.rs) | `Value`, `JsStr`, property keys, atoms and symbols. |

Notable choices:
- **Strings** are immutable UTF-16 (`JsStr`) with lazy concatenation: a rope flattened on first read, so building a string piecewise is linear. Strings of up to 11 code units live inside the reference-counted header (one allocation).
- **Property maps** keep insertion order. Up to 32 keys, an object's keys live in a shared **shape** (hidden class: a transition tree keyed by the added property, children keeping their parents alive) and the object stores only the values; deleting a key or growing past 32 switches the map to dictionary mode (linear up to 8 entries, then a hash index) with a private identity token. Arrays store dense elements (holes as `None`) and spill sparse indices to the property map.
- **Property names** are interned atoms, so lookups compare integers. Internal hash tables (property indexes, atoms, Map/Set) use an Fx-style hash with a MurmurHash3 finaliser.
- **Inline caches**: every `obj.name` read, method lookup, store and global variable read has a cache in its `FuncProto` (`ics`): the receiver's layout token and the slot, for an own property or one on the receiver's direct prototype (checked through the prototype's token). Caches hold the shapes they remember so a token is never reused while cached; global-variable caches also check a generation counter of the global lexical bindings. Stores are cached only for existing properties.
- **Instruction fusion** (at emission, never across a jump target): `Dup; SetLocal; Pop` -> `SetLocal`, `SetProp; Pop` -> `SetPropPop`, `GetLocal; GetProp` -> `GetLocalProp`, `Dup; GetProp; Swap` -> `GetMethod`, statement `x++`/`++x` on a local -> `IncLocal`, comparison + `JumpIfFalse` -> `JumpIfNotCmp`; object literal fields with static keys compile to `DefFieldKey(atom)`.
- **Calls**: operand stacks and argument lists come from a vector pool and return to it; dead environments keep their slot vector for reuse; a function whose code starts with plain parameter binding gets its arguments stored straight into its environment by the call, which skips that prologue (and drops the argument list when nothing else reads it).
- **GC** runs only at safe points (loop back-edges and calls) or in `Runtime::gc`, never mid-instruction. Roots are the global object and intrinsics, all VM frames (including suspended generators), host roots (`Runtime::root`), the job queue and a temporary root stack for values held by Rust code. The next threshold is twice the live size (with a floor). Host temporaries are released at each `run_jobs` checkpoint; see the rooting rules in [src/lib.rs](src/lib.rs).
- **Modules** share one environment per module; imports compile to `GetImport`, which reads the exporter's slot through a link table. Function declarations are instantiated at link time.
- **Regex** compiles pattern -> AST -> small instruction set -> backtracking VM with an explicit stack, so input length never recurses.

## Status

| Area | State |
|---|---|
| Language core, built-ins, promises, generators, async | Solid: 96.8% of test262 `language` and 99.7% of `built-ins` pass (2026-12-05, tests for unsupported features skipped) |
| ES modules, dynamic import, top-level await | Solid: 1160 of 1167 test262 module tests pass. Async sibling modules run one after another rather than concurrently |
| Regex | Solid, including the `v` flag and pattern modifiers; Unicode property tables are partly approximate |
| Proxy | Traps and all §10.5 invariant checks |
| `using` | Blocks, function bodies, module top level and for-of heads. Not directly in a `switch` case (a compile-time SyntaxError; wrap it in a block) or in `for (;;)` heads. An `await using` resource without `Symbol.asyncDispose` is awaited as `undefined` without the spec's wrapper function |
| ArrayBuffer / typed arrays | Resizable and detachable (also by the host, `Runtime::detach_array_buffer`); species constructors, canonical numeric keys and the %TypedArray%.prototype methods follow §23.2 / §10.4.5: 2787 of 2789 test262 tests in `TypedArray`, `TypedArrayConstructors`, `DataView` and `ArrayBuffer` pass (the other two need `createRealm`). No immutable ArrayBuffer |
| SharedArrayBuffer / Atomics | Over `slop_shmem` blocks that several runtimes (threads) hold: growable form, TypedArray and DataView views, every `Atomics` operation including `wait` (refused where `Runtime::set_can_block(false)`), `waitAsync` (settled from `run_jobs`; the host polls while `pending_async_waits()`), `notify` and `pause`. The host moves blocks between runtimes with `shared_array_buffer_memory` and `new_shared_array_buffer`. test262: SharedArrayBuffer 103/103, Atomics 380/380, with the multi-agent tests on threads (2026-12-13) |
| `error.stack` | JS frames only (native frames and `async` continuations are not shown); `captureStackTrace` writes a data property, not V8's lazy accessor |
| WeakMap / WeakSet / WeakRef | Hold their keys/targets strongly |
| Date | Local time is UTC unless the embedder sets a zone for the thread ([src/timezone.rs](src/timezone.rs): TZif files and POSIX `TZ` rules) |
| `eval` | Direct eval sees the caller's scope (locals, `this`, `arguments`, `with`); a sloppy direct eval's `var` stays local to the eval instead of joining the calling function. `Error.stack` follows V8's frame format |
| `super` | Postfix update of a super property (`super.x++`) is a compile-time error |
| Missing | `Intl` (a small English-only `Intl` is provided by the browser crate, not here), tail calls, Temporal, ShadowRealm (import attributes parse; what a JSON or CSS module is, is the loader's business) |
| Performance | The micro benchmarks in [tests/bench.rs](tests/bench.rs) take 51-66% of the time they took before the fusion / inline-cache / call-path work (JSON and regex, which mostly run Rust code, about 87-91%); a simple instruction costs about 5 ns. Still a `match`-dispatched stack VM over 16-byte `Value`s; inline caches are monomorphic and reach one prototype level; stores that add a property are not cached; the collector is a full, non-generational mark-and-sweep |
| `arguments` | Never mapped to the parameters, also in sloppy mode (`a = 1` does not change `arguments[0]`) |
| Missing | BigInt (integer literals read as the nearest Number), `Intl` (a small English-only `Intl` is provided by the browser crate, not here), tail calls, `FinalizationRegistry`, iterator helpers, Set methods, `Array.fromAsync`, `Float16Array`, resizable ArrayBuffer, Temporal, ShadowRealm, import attributes / JSON modules |

The list of features test262 skips is the `UNSUPPORTED` table in [examples/test262.rs](examples/test262.rs).

## Testing

- 97 `#[test]` functions: [tests/language.rs](tests/language.rs) (23), [tests/builtins.rs](tests/builtins.rs) (23), [tests/modules.rs](tests/modules.rs) (14), [tests/embedding.rs](tests/embedding.rs) (9), and 28 unit tests (24 in [src/regex.rs](src/regex.rs), 2 in [src/builtins/base64.rs](src/builtins/base64.rs), 1 each in [src/bigint.rs](src/bigint.rs) and [src/normalize.rs](src/normalize.rs)). Most integration tests check many snippets each through the small harness in [tests/common/mod.rs](tests/common/mod.rs) (evaluate, render the completion value or uncaught error, compare). The crate-level doc example in `lib.rs` is a doctest.
- 103 `#[test]` functions: [tests/language.rs](tests/language.rs) (18), [tests/builtins.rs](tests/builtins.rs) (18), [tests/modules.rs](tests/modules.rs) (14), [tests/embedding.rs](tests/embedding.rs) (9), [tests/fast_paths.rs](tests/fast_paths.rs) (10: fused instructions, inline caches, shapes, parameter binding and number/string fast paths against the general semantics), and 34 unit tests in `src/` (regex 24, shapes 3, hashing 3, strings, number formatting, BigInt, normalisation). Most integration tests check many snippets each through the small harness in [tests/common/mod.rs](tests/common/mod.rs) (evaluate, render the completion value or uncaught error, compare). The crate-level doc example in `lib.rs` is a doctest.
- 14 micro benchmarks in [tests/bench.rs](tests/bench.rs), `#[ignore]`d: property access, method calls, calls, closures, array push/index, string building, JSON, regex, regex calls on short strings, Map/Set, object allocation, built-in calls, array callbacks and global variables. Each checks its result and prints the best thread CPU time of 5 runs (Linux and Windows; wall time elsewhere).
- test262 conformance runner (not vendored; point it at a checkout):

```sh
cargo test -p slop_js
cargo test -p slop_js --release --test bench -- --ignored --nocapture --test-threads 1
cargo run -p slop_js --release --example test262 -- /path/to/test262 \
    language built-ins [--fail-log failures.txt] [--filter substr] [--jobs N]
cargo run -p slop_js --release --example run -- script.js   # or: -- -e "1 + 1"
```

## Debugging

- `SLOP_GC_STRESS=1` collects at every safe point; honoured by the test harness, the `run` example and the test262 runner. Use it to find unrooted handles in native code.
- In the browser, `SLOP_DEBUG_JS=1` prints page `console` output and script errors, and `SLOP_NO_JS=1` (or `--no-js`) disables scripts; both are read by the `slopbrowse` crate, not this one.
