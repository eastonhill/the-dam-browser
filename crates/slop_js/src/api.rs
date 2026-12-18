//! The embedding API: everything a host needs to create a runtime, exchange
//! values with scripts, expose native functions and host objects, and drive
//! the job queue. See the crate documentation for the rooting rules.

use crate::ast::FuncKind;
use crate::bytecode::{EvalLevel, EvalScope, FuncProto, Op, PropIc, Source, TemplateSite};
use crate::compiler::{self, ScriptKind};
use crate::heap::*;
use crate::interner::{Interner, atoms};
use crate::interp::{ConsoleLevel, Frame, Intrinsics, MAX_FRAMES, Runtime};
use crate::ops::PropDesc;
use crate::parser::{self, ParseOptions};
use crate::value::{Atom, JsStr, ObjId, PropKey, PropertyKey, Value};
use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Handle returned by [`Runtime::root`].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct RootId(u32);

/// A pre-computed property layout for fast host object allocation.
#[derive(Clone)]
pub struct ObjectShape(Rc<Shape>);

/// An uncaught JavaScript exception (or a forced termination).
#[derive(Clone, Debug)]
pub struct JsError {
    /// `name` of the error object ("TypeError", ...); "Error" for non-error values.
    pub name: String,
    pub message: String,
    /// The `stack` property if the thrown value has one.
    pub stack: String,
    /// Script the error was thrown from, with 1-based line and column (0 if unknown).
    pub file: String,
    pub line: u32,
    pub column: u32,
    /// The thrown value itself.
    pub value: Value,
    /// Execution was stopped by the step/time budget or the interrupt flag.
    pub terminated: bool,
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.terminated {
            return write!(f, "{}", self.message);
        }
        if self.message.is_empty() {
            write!(f, "{}", self.name)?;
        } else {
            write!(f, "{}: {}", self.name, self.message)?;
        }
        if self.line > 0 {
            write!(f, " ({}:{}:{})", self.file, self.line, self.column)?;
        }
        Ok(())
    }
}

impl std::error::Error for JsError {}

/// Lets native functions use `?` on host-level API results.
impl From<JsError> for Value {
    fn from(e: JsError) -> Value {
        e.value
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

/// Thread-local post-prelude template captured once after the first `Runtime::new()`.
/// Subsequent `Runtime::new()` calls deep-clone this snapshot into a completely isolated
/// `Heap` / `Interner` / `Intrinsics` instead of re-running `builtins::init` and `PRELUDE`.
struct RuntimeSnapshot {
    heap: Heap,
    global: ObjId,
    global_env: EnvId,
    global_lex: crate::interp::GlobalLex,
    global_lex_gen: u32,
    intr: Intrinsics,
    match_shape: Option<Rc<Shape>>,
    symbols: Vec<crate::interner::SymbolData>,
    registry: crate::fxhash::FxHashMap<JsStr, crate::value::Symbol>,
    live_bytes: usize,
}

thread_local! {
    /// Cached immutable `0..256` integer strings and `0..256` single-code-unit strings shared
    /// in O(1) via `Rc` across `Runtime::new()` instances on this thread (eliminates 512 `JsStr`
    /// clones/drops and 2 `Vec` allocations/frees per runtime).
    static CACHED_RUNTIME_STRS: (Rc<Vec<JsStr>>, Rc<Vec<JsStr>>) = (
        Rc::new((0..256).map(|i| JsStr::new(&i.to_string())).collect()),
        Rc::new((0..256u16).map(|u| JsStr::from_units(vec![u])).collect()),
    );
    /// Post-prelude `Runtime` template for O(heap) `Runtime::new()` startup.
    static RUNTIME_SNAPSHOT: std::cell::OnceCell<RuntimeSnapshot> = const { std::cell::OnceCell::new() };
}

impl Runtime {
    fn from_snapshot(snap: &RuntimeSnapshot, seed: u64, small_ints: Rc<Vec<JsStr>>, char_strs: Rc<Vec<JsStr>>) -> Runtime {
        let interner = Interner::new_from_snapshot(snap.symbols.clone(), snap.registry.clone());
        Runtime {
            heap: snap.heap.clone_snapshot(),
            interner,
            frames: Vec::new(),
            temp_roots: Vec::new(),
            kept_alive: Vec::new(),
            roots: Vec::new(),
            free_roots: Vec::new(),
            global: snap.global,
            global_env: snap.global_env,
            global_lex: snap.global_lex.clone(),
            global_lex_gen: snap.global_lex_gen,
            intr: snap.intr.clone(),
            jobs: VecDeque::new(),
            native_depth: 0,
            api_depth: 0,
            steps_left: None,
            deadline: None,
            tick: 0,
            terminated: false,
            hit_stack_overflow: false,
            terminated_at: String::new(),
            terminated_reason: "budget exceeded or interrupted",
            profile: None,
            interrupt: Arc::new(AtomicBool::new(false)),
            console_sink: None,
            console_state: Default::default(),
            debugger: None,
            debug_pause_flag: Arc::new(AtomicBool::new(false)),
            scripts: Vec::new(),
            next_script_id: 1,
            cur_native: ObjId(0),
            native_calls: Vec::new(),
            native_source_prefixes: Vec::new(),
            performing_checkpoint: false,
            code_for_eval: None,
            ensure_can_compile: None,
            new_target: Value::Undefined,
            template_cache: HashMap::new(),
            template_keepalive: Vec::new(),
            small_ints,
            char_strs,
            rng: seed,
            yield_raw: false,
            last_throw: None,
            gc_enabled: true,
            gc_count: 0,
            gc_min_threshold: 20_000,
            memory_limit: None,
            live_bytes: snap.live_bytes,
            str_alloc_mark: crate::value::str_alloc_total(),
            max_str_len: 1 << 28,
            unhandled: Vec::new(),
            can_block: true,
            async_waits: Vec::new(),
            async_wait_waker: None,
            regex_cache: HashMap::new(),
            last_match: None,
            regexp_lit_ok_epoch: std::cell::Cell::new(0),
            string_case_ok_epoch: std::cell::Cell::new(0),
            html_dda: None,
            join_stack: Vec::new(),
            vec_pool: Vec::new(),
            reg_pool: Vec::new(),
            fn_shape: Some(crate::builtins::shared_fn_shape()),
            match_shape: snap.match_shape.clone(),
            modules: Default::default(),
            realm: 0,
            realms: vec![Default::default()],
        }
    }

    /// Creates a fresh realm with the full standard library.
    pub fn new() -> Runtime {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
        let (small_ints, char_strs) = CACHED_RUNTIME_STRS.with(|(si, cs)| (si.clone(), cs.clone()));
        if let Some(rt) = RUNTIME_SNAPSHOT.with(|cell| {
            cell.get().map(|snap| Runtime::from_snapshot(snap, seed, small_ints.clone(), char_strs.clone()))
        }) {
            return rt;
        }
        let mut rt = Runtime {
            heap: Heap::new(),
            interner: Interner::new_for_runtime(),
            frames: Vec::new(),
            temp_roots: Vec::new(),
            kept_alive: Vec::new(),
            roots: Vec::new(),
            free_roots: Vec::new(),
            global: ObjId(0),
            global_env: EnvId(0),
            global_lex: Default::default(),
            global_lex_gen: 0,
            intr: Intrinsics::default(),
            jobs: VecDeque::new(),
            native_depth: 0,
            api_depth: 0,
            steps_left: None,
            deadline: None,
            tick: 0,
            terminated: false,
            hit_stack_overflow: false,
            terminated_at: String::new(),
            terminated_reason: "budget exceeded or interrupted",
            profile: None,
            interrupt: Arc::new(AtomicBool::new(false)),
            console_sink: None,
            console_state: Default::default(),
            debugger: None,
            debug_pause_flag: Arc::new(AtomicBool::new(false)),
            scripts: Vec::new(),
            next_script_id: 1,
            cur_native: ObjId(0),
            native_calls: Vec::new(),
            native_source_prefixes: Vec::new(),
            performing_checkpoint: false,
            code_for_eval: None,
            ensure_can_compile: None,
            new_target: Value::Undefined,
            template_cache: HashMap::new(),
            template_keepalive: Vec::new(),
            small_ints,
            char_strs,
            rng: seed,
            yield_raw: false,
            last_throw: None,
            gc_enabled: false,
            gc_count: 0,
            gc_min_threshold: 20_000,
            memory_limit: None,
            live_bytes: 0,
            str_alloc_mark: crate::value::str_alloc_total(),
            max_str_len: 1 << 28,
            unhandled: Vec::new(),
            can_block: true,
            async_waits: Vec::new(),
            async_wait_waker: None,
            regex_cache: HashMap::new(),
            last_match: None,
            regexp_lit_ok_epoch: std::cell::Cell::new(0),
            string_case_ok_epoch: std::cell::Cell::new(0),
            html_dda: None,
            join_stack: Vec::new(),
            vec_pool: Vec::new(),
            reg_pool: Vec::new(),
            fn_shape: Some(crate::builtins::shared_fn_shape()),
            match_shape: None,
            modules: Default::default(),
            realm: 0,
            realms: vec![Default::default()],
        };
        rt.global_env = rt.heap.alloc_env(None, 0);
        crate::builtins::init(&mut rt);
        rt.temp_roots.clear();
        rt.gc_enabled = true;
        rt.enter();
        let prelude_res = rt.run_prelude();
        if let Err(e) = rt.leave(prelude_res) {
            debug_assert!(false, "builtin prelude failed: {e}");
        } else {
            rt.interner.snapshot_init();
            rt.temp_roots.clear();
            rt.collect();
            rt.gc_count = 0;
            if rt.template_cache.is_empty() {
                RUNTIME_SNAPSHOT.with(|cell| {
                    let _ = cell.get_or_init(|| RuntimeSnapshot {
                        heap: rt.heap.clone_snapshot(),
                        global: rt.global,
                        global_env: rt.global_env,
                        global_lex: rt.global_lex.clone(),
                        global_lex_gen: rt.global_lex_gen,
                        intr: rt.intr.clone(),
                        match_shape: rt.match_shape.clone(),
                        symbols: rt.interner.symbols.clone(),
                        registry: rt.interner.registry.clone(),
                        live_bytes: rt.live_bytes,
                    });
                });
            }
        }
        rt.temp_roots.clear();
        rt
    }

    // ---- host-level entry bookkeeping ----

    fn enter(&mut self) {
        if self.api_depth == 0 && self.native_depth == 0 {
            if self.terminated {
                // Start the next task from a measured heap.
                self.collect();
            }
            self.terminated = false;
            self.terminated_reason = "budget exceeded or interrupted";
            self.last_throw = None;
        }
        self.api_depth += 1;
    }
    fn leave<T>(&mut self, r: Result<T, Value>) -> Result<T, JsError> {
        self.api_depth -= 1;
        match r {
            Ok(v) => Ok(v),
            Err(e) => Err(self.to_js_error(e)),
        }
    }

    /// Describes a thrown value. Never runs script code.
    pub fn to_js_error(&mut self, value: Value) -> JsError {
        if self.terminated {
            return JsError {
                name: "Terminated".into(),
                message: format!("Script execution was terminated ({})", self.terminated_reason),
                // Where it was stopped: what ran too long.
                stack: self.terminated_at.clone(),
                file: String::new(),
                line: 0,
                column: 0,
                value: Value::Undefined,
                terminated: true,
            };
        }
        let mut e = JsError { name: "Error".into(), message: String::new(), stack: String::new(), file: String::new(), line: 0, column: 0, value: value.clone(), terminated: false };
        // Data properties only, looked up along the prototype chain by hand.
        let lookup = |rt: &Runtime, o: ObjId, k: PropKey| -> Option<Value> {
            let mut cur = Some(o);
            let mut n = 0;
            while let Some(c) = cur {
                if let Some(Prop { slot: Slot::Data(v), .. }) = rt.heap.get(c).props.get(k) {
                    return Some(v.clone());
                }
                cur = rt.heap.get(c).proto;
                n += 1;
                if n > 1000 {
                    break;
                }
            }
            None
        };
        match &value {
            Value::Object(o) => {
                let is_error = matches!(self.heap.get(*o).kind, Kind::Error(_));
                if let Some(Value::String(s)) = lookup(self, *o, PropKey::Atom(atoms::NAME)) {
                    e.name = s.to_rust_string();
                }
                match lookup(self, *o, PropKey::Atom(atoms::MESSAGE)) {
                    Some(Value::String(s)) => e.message = s.to_rust_string(),
                    Some(other) if !other.is_object() => e.message = self.describe(&other),
                    _ => {
                        if !is_error {
                            e.message = "uncaught exception: [object]".into();
                        }
                    }
                }
                if let Some(Value::String(s)) = self.error_stack(*o).map(Value::String).or_else(|| lookup(self, *o, PropKey::Atom(atoms::STACK))) {
                    e.stack = s.to_rust_string();
                }
                if let Some(Value::String(s)) = lookup(self, *o, PropKey::Atom(atoms::FILE_NAME)) {
                    e.file = s.to_rust_string();
                }
                if let Some(Value::Number(n)) = lookup(self, *o, PropKey::Atom(atoms::LINE_NUMBER)) {
                    e.line = n as u32;
                }
                if let Some(Value::Number(n)) = lookup(self, *o, PropKey::Atom(atoms::COLUMN_NUMBER)) {
                    e.column = n as u32;
                }
            }
            Value::String(s) => e.message = s.to_rust_string(),
            other => e.message = self.describe(other),
        }
        if e.line == 0 {
            if let Some(p) = &self.last_throw {
                e.file = p.file.clone();
                e.line = p.line;
                e.column = p.column;
            }
        }
        e
    }

    /// Treats scripts whose name starts with `prefix` as part of the
    /// platform, as a browser's own DOM bindings are: their functions print
    /// as `function name() { [native code] }` and their frames are left out
    /// of `Error.stack`.
    pub fn set_native_sources(&mut self, prefix: &str) {
        self.native_source_prefixes.push(prefix.to_string());
    }

    /// HostGetCodeForEval: `eval(obj)` of an object runs the string `f(obj)`
    /// returns, if it returns one (otherwise eval returns `obj` unchanged,
    /// as the language says). For Trusted Types' `TrustedScript`.
    pub fn set_code_for_eval(&mut self, f: Value) {
        if let Some(old) = self.code_for_eval.take() {
            self.unroot(old);
        }
        self.code_for_eval = Some(self.root(f));
    }

    /// HostEnsureCanCompileStrings: called by `eval`, direct `eval`, and
    /// `Function`/`AsyncFunction`/`GeneratorFunction`/`AsyncGeneratorFunction`
    /// with `(code_string, is_trusted_script, sink_name)`. May throw (e.g. CSP
    /// `'unsafe-eval'` or Trusted Types) or return a transformed code string.
    pub fn set_ensure_can_compile(&mut self, f: Value) {
        if let Some(old) = self.ensure_can_compile.take() {
            self.unroot(old);
        }
        if !matches!(f, Value::Undefined | Value::Null) {
            self.ensure_can_compile = Some(self.root(f));
        }
    }

    // ---- running code ----

    /// Evaluates a script in the global scope and returns its completion value.
    /// `filename` is used in error positions and stack traces.
    pub fn eval(&mut self, source: &str, filename: &str) -> Result<Value, JsError> {
        self.enter();
        let r = self.run_script(source, filename, ScriptKind::Script);
        self.leave(r)
    }

    /// Evaluates a script using a process-wide compiled bytecode cache (and an
    /// optional on-disk binary cache at `cache_path`), skipping lexing, parsing
    /// and bytecode compilation on cache hits across runtimes, realms and
    /// worker threads.
    pub fn eval_cached(&mut self, source: &str, filename: &str, cache_path: Option<&Path>) -> Result<Value, JsError> {
        self.enter();
        let r = self.run_cached_script(source, filename, cache_path);
        self.leave(r)
    }

    /// Installs the module loader used for `import` declarations and
    /// `import()`: given a specifier and the URL of the importing script or
    /// module, it returns the module's resolved URL and source text, or an
    /// error message. It may block (fetch over the network); modules are
    /// cached by resolved URL, so each is loaded and evaluated once.
    pub fn set_module_loader(&mut self, loader: impl FnMut(&str, &str) -> Result<(String, String), String> + 'static) {
        self.modules.loader = Some(Box::new(loader));
    }

    /// Makes `import()` asynchronous: the graph's modules are asked of
    /// `requester` (`(request id, specifier, referrer)`), which answers at
    /// once if it can and otherwise returns `None`, fetches in the
    /// background and hands the answer to [`Runtime::finish_module_request`]
    /// in a later task. Meanwhile other tasks run. The blocking loader of
    /// [`Runtime::set_module_loader`] is still used by `run_module` and
    /// `import_module`, which must finish before they return.
    pub fn set_module_requester(&mut self, requester: impl FnMut(u64, &str, &str) -> Option<Result<(String, String), String>> + 'static) {
        self.modules.requester = Some(Box::new(requester));
    }

    /// The answer to request `id` of the requester: `(resolved URL, source)`
    /// or an error message. Loading goes on; once a graph has loaded, its
    /// `import()` links and evaluates it. Run the jobs afterwards, as after
    /// any task. Answers to requests no longer wanted are ignored.
    pub fn finish_module_request(&mut self, id: u64, answer: Result<(String, String), String>) {
        self.enter();
        self.complete_request(id, answer);
        self.api_depth -= 1;
    }

    /// How many requests of the requester are still unanswered.
    pub fn pending_module_requests(&self) -> usize {
        self.modules.requests.len()
    }

    /// Lets the host fetch modules ahead of the loader: called with the
    /// `(specifier, referrer)` pairs of `import()`s waiting to be loaded,
    /// when there are several, before the loader is asked for the first.
    pub fn set_module_prefetcher(&mut self, prefetcher: impl FnMut(&[(String, String)]) + 'static) {
        self.modules.prefetcher = Some(Box::new(prefetcher));
    }

    /// How `import.meta.resolve(specifier)` resolves, `(specifier, module URL)
    /// -> URL` (import maps and the like). Without one, URLs and relative
    /// specifiers resolve against the module's URL.
    pub fn set_module_resolver(&mut self, resolver: impl Fn(&str, &str) -> Result<String, String> + 'static) {
        self.modules.resolver = Some(std::rc::Rc::new(resolver));
    }

    /// Runs `source` as a module (an inline `<script type="module">`): loads
    /// and links its imports, then evaluates the graph. `url` is the base for
    /// its relative specifiers and its `import.meta.url`; the module itself
    /// is not entered in the module map. Returns the module namespace object.
    /// Link errors (a missing export) are SyntaxErrors; a failed load is a
    /// TypeError. If a module awaits at the top level on something not yet
    /// settled, the rest of the graph runs later from the job queue, and a
    /// failure then shows up in [`Runtime::take_unhandled_rejections`].
    pub fn run_module(&mut self, url: &str, source: &str) -> Result<Value, JsError> {
        self.enter();
        let root = self.create_root_module(url, source);
        let r = self.evaluate_root(root);
        self.leave(r)
    }

    /// Imports `specifier` (relative to `referrer`) through the module
    /// loader and evaluates it, like [`Runtime::run_module`]: for a
    /// `<script type="module" src=...>`.
    pub fn import_module(&mut self, specifier: &str, referrer: &str) -> Result<Value, JsError> {
        self.enter();
        let root = self.load_and_link(specifier, referrer);
        let r = self.evaluate_root(root);
        self.leave(r)
    }

    /// Calls a function. Arguments stay alive for the duration of the call.
    pub fn call(&mut self, func: &Value, this: &Value, args: &[Value]) -> Result<Value, JsError> {
        self.enter();
        let r = self.call_value(func, this, args);
        self.leave(r)
    }

    /// `new func(...args)`.
    pub fn construct(&mut self, func: &Value, args: &[Value]) -> Result<Value, JsError> {
        self.enter();
        let r = self.construct_value(func, args, None);
        self.leave(r)
    }

    /// Runs all pending promise jobs (microtasks), including those queued by
    /// the jobs themselves. Call it after each task (script, event handler,
    /// timer callback). At host level this is also where temporaries are
    /// released: afterwards only rooted values and values reachable from
    /// script remain valid.
    pub fn run_jobs(&mut self) {
        self.enter();
        // `Atomics.waitAsync` waiters that woke (or timed out) settle here,
        // and their reactions run in the same turn: looked at after every
        // job while there are any, as a job queue that never empties (a
        // promise-loop timer) would otherwise starve them.
        while !self.terminated {
            if self.run_one_job() {
                if !self.async_waits.is_empty() {
                    self.poll_async_waits();
                }
            } else if !self.poll_async_waits() {
                break;
            }
        }
        self.api_depth -= 1;
        if self.api_depth == 0 && self.native_depth == 0 && self.frames.is_empty() {
            self.temp_roots.clear();
            // ClearKeptObjects (§9.10): the job is over.
            self.kept_alive.clear();
        }
    }

    /// The target of a WeakRef, without keeping it alive for the rest of the
    /// job as `deref()` does: for host code that keeps its own weak lists.
    pub fn weak_ref_target(&self, v: &Value) -> Option<Value> {
        match v {
            Value::Object(o) => match &self.heap.get(*o).kind {
                Kind::WeakRef(t) if !t.is_undefined() => Some(t.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// HTML's microtask checkpoint after a callback: runs the pending jobs
    /// if no script is running but the host's own (the sources given to
    /// [`Runtime::set_native_sources`]), as when the host's code fires an
    /// event at a page's listeners. Returns whether it ran them.
    pub fn microtask_checkpoint(&mut self) -> bool {
        if self.performing_checkpoint || self.frames.iter().rev().any(|f| !self.is_native_source(&f.code.source.name)) {
            return false;
        }
        while !self.terminated && self.run_one_job() {}
        true
    }

    /// Holds back (`true`) or allows again the checkpoints of
    /// [`Runtime::microtask_checkpoint`]; returns what was set before. For
    /// host code that fires events from within a job, where HTML's
    /// "performing a microtask checkpoint" flag is set and later jobs must
    /// wait for the running one.
    pub fn hold_checkpoints(&mut self, hold: bool) -> bool {
        std::mem::replace(&mut self.performing_checkpoint, hold)
    }

    pub fn has_pending_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Promises rejected without a handler since the last call (the HTML
    /// "unhandledrejection" candidates), as (promise, reason) pairs.
    /// Give an object the [[IsHTMLDDA]] internal slot (ECMA-262 B.3.6):
    /// it is false as a condition, loosely equal to null and undefined,
    /// and `typeof` says "undefined" of it. One object at a time has it;
    /// the embedder keeps it alive (`document.all` of a browser).
    pub fn set_html_dda(&mut self, object: &Value) {
        self.html_dda = match object {
            Value::Object(o) => Some(*o),
            _ => None,
        };
    }

    pub fn take_unhandled_rejections(&mut self) -> Vec<(Value, Value)> {
        let list = std::mem::take(&mut self.unhandled);
        let mut out = Vec::new();
        for p in list {
            if let Kind::Promise(d) = &self.heap.get(p).kind {
                if !d.handled {
                    out.push((Value::Object(p), d.value.clone()));
                }
            }
        }
        for (p, v) in &out {
            self.keep(p);
            self.keep(v);
        }
        out
    }

    // ---- limits ----

    /// Limits execution to `steps` loop iterations + calls (`None`: unlimited).
    /// When exhausted, running script is terminated: no `catch`/`finally`
    /// runs and the host call returns a [`JsError`] with `terminated` set.
    /// The budget is not reset automatically.
    pub fn set_budget(&mut self, steps: Option<u64>) {
        self.steps_left = steps;
    }
    /// Remaining step budget.
    pub fn budget(&self) -> Option<u64> {
        self.steps_left
    }
    /// Limits the memory held by live script data to roughly `bytes`
    /// (objects, array storage, strings, buffers; an estimate, not an exact
    /// figure). The heap is measured at each collection, which is also
    /// triggered by allocation volume; a script still above the limit after a
    /// collection is terminated like one that exhausts its step budget
    /// (uncatchable, `JsError::terminated`). Single allocations that could
    /// never fit (huge strings or buffers) throw a RangeError instead.
    pub fn set_memory_limit(&mut self, bytes: Option<usize>) {
        self.memory_limit = bytes;
        self.max_str_len = match bytes {
            Some(b) => (b / 4).clamp(1 << 16, 1 << 28),
            None => 1 << 28,
        };
    }
    /// Estimated live bytes as of the last collection.
    pub fn memory_usage(&self) -> usize {
        self.live_bytes
    }
    /// Terminates script still running `limit` from now (`None`: no limit).
    pub fn set_time_limit(&mut self, limit: Option<std::time::Duration>) {
        self.deadline = limit.map(|d| std::time::Instant::now() + d);
    }
    /// Starts a sampling profiler: every so often, the time since the last
    /// sample is charged to the functions on the stack.
    pub fn start_profiler(&mut self) {
        self.profile = Some(Box::new(crate::interp::Profile { last: std::time::Instant::now(), functions: Default::default() }));
    }
    /// The profile so far, as text: the `n` functions with the most self
    /// time, then the `n` with the most total time.
    pub fn profile_report(&self, n: usize) -> String {
        let Some(profile) = &self.profile else { return String::new() };
        let mut rows: Vec<&(String, std::time::Duration, std::time::Duration)> = profile.functions.values().collect();
        let mut out = String::from("self ms  function\n");
        rows.sort_by_key(|r| std::cmp::Reverse(r.1));
        for r in rows.iter().take(n) {
            out.push_str(&format!("{:7.0}  {}\n", r.1.as_secs_f64() * 1000.0, r.0));
        }
        out.push_str("total ms  function\n");
        rows.sort_by_key(|r| std::cmp::Reverse(r.2));
        for r in rows.iter().take(n) {
            out.push_str(&format!("{:8.0}  {}\n", r.2.as_secs_f64() * 1000.0, r.0));
        }
        out
    }
    /// When running script will be terminated, if ever (see [`Runtime::set_time_limit`]).
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.deadline
    }
    /// Terminates running script at `deadline` (`None`: no limit). A host
    /// that runs a nested script from a native function can give it its
    /// own limit and restore the caller's afterwards.
    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline;
    }
    /// A flag another thread (or a signal handler) can set to terminate
    /// running script. The host clears it again.
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.interrupt.clone()
    }
    /// Convenience for `interrupt_handle().store(false)`.
    pub fn clear_interrupt(&self) {
        self.interrupt.store(false, Ordering::Relaxed);
    }
    /// True if this runtime ever threw a stack-overflow `RangeError`
    /// (`Maximum call stack size exceeded`), even if caught by user code.
    pub fn hit_stack_overflow(&self) -> bool {
        self.hit_stack_overflow
    }

    /// Receives `console.log/info/warn/error/debug` output, already formatted.
    /// Without a sink, console output goes to stderr.
    pub fn set_console_sink(&mut self, sink: impl FnMut(ConsoleLevel, &str) + 'static) {
        self.console_sink = Some(Box::new(sink));
    }

    // ---- garbage collection ----

    /// Keeps `value` alive until [`Runtime::unroot`].
    pub fn root(&mut self, value: Value) -> RootId {
        match self.free_roots.pop() {
            Some(i) => {
                self.roots[i as usize] = Some(value);
                RootId(i)
            }
            None => {
                self.roots.push(Some(value));
                RootId(self.roots.len() as u32 - 1)
            }
        }
    }
    /// Releases a root; returns the value it held.
    pub fn unroot(&mut self, id: RootId) -> Value {
        match self.roots.get_mut(id.0 as usize).and_then(|s| s.take()) {
            Some(v) => {
                self.free_roots.push(id.0);
                self.keep(&v);
                v
            }
            None => Value::Undefined,
        }
    }
    /// The value held by a root.
    pub fn rooted(&self, id: RootId) -> Value {
        self.roots.get(id.0 as usize).cloned().flatten().unwrap_or(Value::Undefined)
    }
    /// Runs a full collection now. At host level, values not rooted and not
    /// obtained since the last `run_jobs` may be freed.
    pub fn gc(&mut self) {
        self.collect();
    }
    /// Debugging aid: collect at every safe point (very slow). Shakes out
    /// values that Rust code holds without rooting them.
    pub fn set_gc_stress(&mut self, on: bool) {
        self.gc_min_threshold = if on { 0 } else { 20_000 };
        self.heap.threshold = self.gc_min_threshold;
    }
    /// Number of collections so far.
    pub fn gc_count(&self) -> u64 {
        self.gc_count
    }
    /// Number of live heap cells (objects + environments), for diagnostics.
    pub fn heap_size(&self) -> usize {
        self.heap.objects.len() - self.heap.free_objects.len() + self.heap.envs.len() - self.heap.free_envs.len()
    }
    /// Runs `f` like a native function: values it obtains are released when it returns.
    /// Useful for long host-level loops that never reach `run_jobs`.
    pub fn with_scope<T>(&mut self, f: impl FnOnce(&mut Runtime) -> T) -> T {
        let base = self.temp_roots.len();
        let r = f(self);
        self.temp_roots.truncate(base);
        r
    }

    // ---- realms ----

    /// Creates another realm in the same heap: a new global object with
    /// its own intrinsics (`Object`, `Function`, `Array`, `Error`,
    /// `Promise`, ...), as an iframe's window has in a browser. Returns
    /// its global object. Functions keep the realm they were made in:
    /// calling one makes its realm current, so `new w.Array()` is a
    /// `w.Array` and not an `Array` of this realm.
    pub fn new_realm(&mut self) -> Value {
        let idx = self.realms.len();
        assert!(idx < u16::MAX as usize, "too many realms");
        let idx = idx as u16;
        self.realms.push(Default::default());
        let prev = self.realm;
        let tbase = self.temp_roots.len();
        let gc = std::mem::replace(&mut self.gc_enabled, false);
        // The new slot is empty: switching to it leaves the defaults.
        self.switch_realm(idx);
        self.global_env = self.heap.alloc_env(None, 0);
        crate::builtins::init(self);
        self.temp_roots.truncate(tbase);
        self.gc_enabled = gc;
        let r = self.run_prelude();
        debug_assert!(r.is_ok(), "builtin prelude failed in a new realm");
        let global = self.global;
        self.switch_realm(prev);
        self.temp_roots.truncate(tbase);
        Value::Object(global)
    }

    /// The realm whose global object is `global`.
    fn realm_index(&self, global: &Value) -> Option<u16> {
        let Value::Object(g) = global else { return None };
        if *g == self.global {
            return Some(self.realm);
        }
        self.realms.iter().position(|r| r.global == *g).map(|i| i as u16)
    }

    /// Whether `global` is the global object of a realm.
    pub fn is_realm_global(&self, global: &Value) -> bool {
        self.realm_index(global).is_some()
    }

    /// Runs `f` with the realm of `global` current (objects and functions
    /// it makes belong to that realm). Runs it in the current realm if
    /// `global` is not a realm's global object.
    pub fn in_realm<T>(&mut self, global: &Value, f: impl FnOnce(&mut Runtime) -> T) -> T {
        let prev = self.realm;
        if let Some(r) = self.realm_index(global) {
            self.switch_realm(r);
        }
        let out = f(self);
        self.switch_realm(prev);
        out
    }

    /// The global object of the JavaScript caller's realm (one frame below the
    /// currently running JS helper, falling back to its `caller_realm`). Used
    /// by host bindings like `postMessage` to identify `MessageEvent.source`.
    pub fn caller_realm_global(&self) -> Value {
        let r = if self.frames.len() >= 2 {
            self.frames[self.frames.len() - 2].realm
        } else {
            self.frames.last().map_or(self.realm, |f| f.caller_realm)
        };
        if r == self.realm {
            Value::Object(self.global)
        } else {
            Value::Object(self.realms[r as usize].global)
        }
    }

    /// A built-in function of the realm of `global` that calls `target`
    /// with its own `this` and arguments: `target` made to belong to that
    /// realm (its `Function.prototype`, `[native code]` source).
    pub fn new_function_in_realm(&mut self, global: &Value, name: &str, arity: u32, target: &Value) -> Value {
        fn forward(rt: &mut Runtime, this: &Value, args: &[Value]) -> Result<Value, Value> {
            let t = rt.native_slot(0);
            rt.call_value(&t, this, args)
        }
        let target = target.clone();
        self.in_realm(global, move |rt| Value::Object(rt.new_native_with(name, arity, forward, vec![target])))
    }

    // ---- creating values ----

    /// The global object (`globalThis`).
    pub fn global(&self) -> Value {
        Value::Object(self.global)
    }
    pub fn new_object(&mut self) -> Value {
        Value::Object(self.new_plain_object())
    }
    /// An ordinary object with the given prototype (an object or `null`).
    pub fn new_object_with_prototype(&mut self, proto: &Value) -> Value {
        Value::Object(self.new_object_with_proto(proto.as_object()))
    }
    pub fn new_array(&mut self, items: Vec<Value>) -> Value {
        Value::Object(self.new_array_from(items))
    }
    pub fn new_string(&mut self, s: &str) -> Value {
        Value::String(JsStr::new(s))
    }
    /// A new unique symbol.
    pub fn new_symbol_value(&mut self, description: &str) -> Value {
        Value::Symbol(self.new_symbol(Some(JsStr::new(description))))
    }

    /// An `Error` object; return it as `Err(...)` from a native function to throw.
    pub fn throw_error(&mut self, msg: &str) -> Value {
        self.make_error(crate::interp::ErrKind::Error, msg)
    }
    pub fn throw_type_error(&mut self, msg: &str) -> Value {
        self.type_error(msg)
    }
    pub fn throw_range_error(&mut self, msg: &str) -> Value {
        self.range_error(msg)
    }
    pub fn throw_syntax_error(&mut self, msg: &str) -> Value {
        self.syntax_error(msg)
    }
    pub fn throw_reference_error(&mut self, msg: &str) -> Value {
        self.reference_error(msg)
    }
    /// An error object of the class named by a global constructor
    /// (e.g. a host-defined `DOMException`); falls back to `Error`.
    pub fn throw_named_error(&mut self, ctor_name: &str, msg: &str) -> Value {
        self.construct_error(ctor_name, &[Value::str(msg)], msg)
    }

    /// A `DOMException` with this `name` (e.g. "HierarchyRequestError"),
    /// if the host defines the class; else an `Error`.
    pub fn throw_dom_exception(&mut self, name: &str, msg: &str) -> Value {
        self.construct_error("DOMException", &[Value::str(msg), Value::str(name)], msg)
    }

    fn construct_error(&mut self, ctor_name: &str, args: &[Value], msg: &str) -> Value {
        let g = self.global;
        let k = self.key(ctor_name);
        let c = match self.heap.get(g).props.get(k) {
            Some(Prop { slot: Slot::Data(v), .. }) => v.clone(),
            _ => Value::Undefined,
        };
        if self.is_constructor(&c) {
            if let Ok(v) = self.construct_value(&c, args, None) {
                return v;
            }
        }
        self.throw_error(msg)
    }

    /// A function backed by a Rust closure. `this` is passed as given by the
    /// caller (no sloppy-mode coercion). Returning `Err(value)` throws `value`.
    /// Not usable with `new`; see [`Runtime::new_constructor`].
    ///
    /// The closure may capture Rust state, but any [`Value`] handles it
    /// captures must be rooted (the collector cannot see inside closures).
    pub fn new_function(&mut self, name: &str, arity: u32, f: impl Fn(&mut Runtime, Value, &[Value]) -> Result<Value, Value> + 'static) -> Value {
        Value::Object(self.new_native_full(name, arity, NativeFn::Closure(Rc::new(f)), Ctor::None, Vec::new()))
    }

    /// A constructor backed by a Rust closure, with a fresh `prototype` object.
    /// Under `new`, `this` is a new object inheriting from
    /// `new.target.prototype` (so script classes can extend it) and is the
    /// result unless the closure returns another object. Called without
    /// `new`, [`Runtime::is_constructing`] is false and `this` is whatever
    /// the caller passed.
    pub fn new_constructor(&mut self, name: &str, arity: u32, f: impl Fn(&mut Runtime, Value, &[Value]) -> Result<Value, Value> + 'static) -> Value {
        let c = self.new_native_full(name, arity, NativeFn::Closure(Rc::new(f)), Ctor::Base, Vec::new());
        let proto = self.new_plain_object();
        self.raw_set(c, PropKey::Atom(atoms::PROTOTYPE), Value::Object(proto), W);
        self.raw_set(proto, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(c), WC);
        Value::Object(c)
    }

    /// Inside a native function: was it invoked with `new`?
    pub fn is_constructing(&self) -> bool {
        !self.new_target.is_undefined()
    }
    /// Inside a native constructor: the `new.target` value.
    pub fn new_target(&self) -> Value {
        self.new_target.clone()
    }

    // ---- host objects ----

    /// An object carrying an opaque Rust payload, e.g. a DOM node wrapper.
    /// `proto` is an object or `null`.
    pub fn new_host_object(&mut self, proto: &Value, data: Rc<dyn Any>) -> Value {
        let o = self.new_object_with_proto(proto.as_object());
        self.heap.get_mut(o).host = Some(Box::new(HostData { data: Some(data), hooks: None, trace: None }));
        Value::Object(o)
    }
    /// An object carrying an opaque Rust payload whose contained JS [`Value`]s
    /// are traced by the garbage collector via `trace`.
    pub fn new_host_object_traced(
        &mut self,
        proto: &Value,
        data: Rc<dyn Any>,
        trace: fn(&dyn Any, &mut dyn FnMut(&Value)),
    ) -> Value {
        let o = self.new_object_with_proto(proto.as_object());
        self.heap.get_mut(o).host = Some(Box::new(HostData { data: Some(data), hooks: None, trace: Some(trace) }));
        Value::Object(o)
    }
    /// The payload of a host object, if it is of type `T`.
    pub fn host_data<T: 'static>(&self, v: &Value) -> Option<Rc<T>> {
        let o = v.as_object()?;
        let d = self.heap.get(o).host.as_ref()?.data.clone()?;
        d.downcast::<T>().ok()
    }
    /// Attaches (or replaces) the payload of any object.
    pub fn set_host_data(&mut self, v: &Value, data: Rc<dyn Any>) {
        if let Some(o) = v.as_object() {
            let obj = self.heap.get_mut(o);
            match &mut obj.host {
                Some(h) => {
                    h.data = Some(data);
                    h.trace = None;
                }
                None => obj.host = Some(Box::new(HostData { data: Some(data), hooks: None, trace: None })),
            }
        }
    }
    /// Attaches (or replaces) a GC-traced payload on any object.
    pub fn set_host_data_traced(
        &mut self,
        v: &Value,
        data: Rc<dyn Any>,
        trace: fn(&dyn Any, &mut dyn FnMut(&Value)),
    ) {
        if let Some(o) = v.as_object() {
            let obj = self.heap.get_mut(o);
            match &mut obj.host {
                Some(h) => {
                    h.data = Some(data);
                    h.trace = Some(trace);
                }
                None => obj.host = Some(Box::new(HostData { data: Some(data), hooks: None, trace: Some(trace) })),
            }
        }
    }
    /// Pre-computes a shared hidden class (`Shape`) for own data properties
    /// given in insertion order.
    pub fn shape_for(&mut self, keys: &[&str]) -> ObjectShape {
        let pkeys: Vec<PropKey> = keys.iter().map(|k| self.key(k)).collect();
        ObjectShape(Shape::of(&pkeys))
    }
    /// Allocates an ordinary object with `proto` and pre-populated writable,
    /// enumerable, configurable data properties matching `shape`.
    pub fn new_object_with_shape(&mut self, proto: &Value, shape: &ObjectShape, vals: Vec<Value>) -> Value {
        let mut o = Object::new(proto.as_object(), Kind::Ordinary);
        let props: Vec<Prop> = vals.into_iter().map(|v| Prop::data(v, WEC)).collect();
        o.props = PropMap::with_shape(shape.0.clone(), props);
        Value::Object(self.alloc(o))
    }
    /// Like [`Runtime::new_object_with_shape`], but properties are non-enumerable
    /// (`writable: true, enumerable: false, configurable: true`), matching
    /// internal DOM wrapper fields (`_id`, `_kind`, `_localName`, `_ns`).
    pub fn new_object_with_shape_hidden(&mut self, proto: &Value, shape: &ObjectShape, vals: Vec<Value>) -> Value {
        let mut o = Object::new(proto.as_object(), Kind::Ordinary);
        let props: Vec<Prop> = vals.into_iter().map(|v| Prop::data(v, W | C)).collect();
        o.props = PropMap::with_shape(shape.0.clone(), props);
        Value::Object(self.alloc(o))
    }
    #[inline]
    fn unwrap_proxy_target(&self, mut o: ObjId) -> Option<ObjId> {
        for _ in 0..4 {
            match &self.heap.get(o).kind {
                Kind::Proxy(p) => o = p.target?,
                _ => return Some(o),
            }
        }
        None
    }
    /// Updates an existing own writable data property in place without running setters.
    pub fn fast_set_own_data(&mut self, obj: &Value, key: &str, val: Value) -> bool {
        let Some(o) = obj.as_object().and_then(|o| self.unwrap_proxy_target(o)) else { return false };
        let k = self.key(key);
        if let Some(Prop { slot: Slot::Data(slot), flags }) = self.heap.get_mut(o).props.get_mut(k) {
            if *flags & W != 0 {
                *slot = val;
                return true;
            }
        }
        false
    }
    /// Whether `obj` has an own property named `key` (does not walk prototypes
    /// or invoke proxies).
    pub fn has_own_prop(&mut self, obj: &Value, key: &str) -> bool {
        let Some(o) = obj.as_object() else { return false };
        let k = self.key(key);
        self.heap.get(o).props.contains(k)
    }
    /// Own data property value on `obj`, without walking prototypes or running getters.
    pub fn fast_get_own_data(&mut self, obj: &Value, key: &str) -> Option<Value> {
        let o = self.unwrap_proxy_target(obj.as_object()?)?;
        let k = self.key(key);
        match self.heap.get(o).props.get(k) {
            Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
            _ => None,
        }
    }
    /// Own data property value on `obj` using a pre-interned [`PropKey`] (zero
    /// string allocation or interner lookup).
    #[inline]
    pub fn fast_get_own_data_key(&self, obj: &Value, k: PropKey) -> Option<Value> {
        let o = self.unwrap_proxy_target(obj.as_object()?)?;
        match self.heap.get(o).props.get(k) {
            Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
            _ => None,
        }
    }
    /// Direct dense-array element read without JS call overhead.
    pub fn fast_array_get(&self, arr: &Value, idx: usize) -> Option<Value> {
        let o = arr.as_object()?;
        let obj = self.heap.get(o);
        if let Kind::Array(a) = &obj.kind {
            if let Some(Some(v)) = a.elems.get(idx) {
                return Some(v.clone());
            }
            if a.sparse > 0 && idx < u32::MAX as usize {
                if let Some(crate::heap::Prop { slot: crate::heap::Slot::Data(v), .. }) =
                    obj.props.get(PropKey::Index(idx as u32))
                {
                    return Some(v.clone());
                }
            }
        }
        None
    }
    /// Zero-allocation own-property existence check using a pre-interned `PropKey`.
    #[inline]
    pub fn has_own_prop_key(&self, obj: &Value, key: PropKey) -> bool {
        let Some(o) = obj.as_object() else { return false };
        let ob = self.heap.get(o);
        if ob.props.contains(key) {
            return true;
        }
        if let PropKey::Index(i) = key {
            if let Kind::Array(a) = &ob.kind {
                return a.elems.get(i as usize).is_some_and(Option::is_some);
            }
        }
        false
    }
    /// Direct dense-array element write, extending `elems` and `len` if needed.
    pub fn fast_array_set(&mut self, arr: &Value, idx: usize, val: Value) {
        let Some(o) = arr.as_object() else { return };
        if let Kind::Array(a) = &mut self.heap.get_mut(o).kind {
            if a.sparse == 0 {
                if idx >= a.elems.len() {
                    a.elems.resize(idx + 1, None);
                }
                a.elems[idx] = Some(val);
                if (idx as u32) >= a.len {
                    a.len = idx as u32 + 1;
                }
                return;
            }
        }
        let _ = self.set_index(arr, idx as u32, val);
    }
    /// DetachArrayBuffer (§25.1.3.5): empties an ArrayBuffer so every view on it
    /// becomes out of bounds (e.g. after transferring its contents elsewhere).
    /// Returns `false` when `v` is not an ArrayBuffer.
    pub fn detach_array_buffer(&mut self, v: &Value) -> bool {
        match v.as_object() {
            Some(o) if matches!(self.heap.get(o).kind, Kind::ArrayBuffer(_)) => {
                self.detach_buffer(o);
                true
            }
            _ => false,
        }
    }
    /// A SharedArrayBuffer over a block other agents may hold: of fixed
    /// length `len`, or growable (following the block's length) when `len`
    /// is `None`. How the host hands a shared buffer to another agent.
    pub fn new_shared_array_buffer(&mut self, mem: std::sync::Arc<slop_shmem::SharedMemory>, len: Option<usize>) -> Value {
        Value::Object(self.shared_buffer_over(mem, len))
    }
    /// The block of a SharedArrayBuffer and its fixed length (`None` for a
    /// growable one); `None` when `v` is not a SharedArrayBuffer.
    pub fn shared_array_buffer_memory(&self, v: &Value) -> Option<(std::sync::Arc<slop_shmem::SharedMemory>, Option<usize>)> {
        match &self.heap.get(v.as_object()?).kind {
            Kind::ArrayBuffer(b) => {
                let mem = b.shared.clone()?;
                Some((mem, if b.max.is_some() { None } else { Some(b.shared_len) }))
            }
            _ => None,
        }
    }
    /// An ArrayBuffer over bytes the host owns and accounts for itself (a
    /// WebAssembly memory): they are not charged to the memory limit.
    pub fn new_host_array_buffer(&mut self, bytes: Vec<u8>) -> Value {
        let p = self.intr.arraybuffer_proto;
        let data = crate::heap::BufferData::new(bytes, None, true);
        Value::Object(self.alloc(crate::heap::Object::new(Some(p), Kind::ArrayBuffer(Box::new(data)))))
    }
    /// Exchanges the bytes of an ArrayBuffer with `bytes`, so that a host
    /// can work on them in place while no script runs and hand them back.
    /// Returns `false` (and exchanges nothing) when `v` is not an
    /// ArrayBuffer or is detached.
    pub fn swap_array_buffer_bytes(&mut self, v: &Value, bytes: &mut Vec<u8>) -> bool {
        match v.as_object().map(|o| &mut self.heap.get_mut(o).kind) {
            Some(Kind::ArrayBuffer(b)) if !b.detached && !b.is_shared() => {
                std::mem::swap(&mut b.bytes, bytes);
                true
            }
            _ => false,
        }
    }
    /// Stops the running script the way the time limit does: a native
    /// function returns the value this gives as its error, and no script
    /// code (not even `finally`) runs before the host's call returns.
    pub fn terminate_execution(&mut self) -> Value {
        self.terminate()
    }
    /// A copy of the bytes a BufferSource holds (WebIDL 3.2.x "get a copy of
    /// the bytes held by the buffer source"): the whole of an ArrayBuffer, or
    /// the viewed range of a typed array or DataView. `None` when `v` is none
    /// of these; empty for a detached buffer or an out-of-bounds view.
    pub fn buffer_source_bytes(&self, v: &Value) -> Option<Vec<u8>> {
        let o = v.as_object()?;
        match &self.heap.get(o).kind {
            Kind::ArrayBuffer(b) => Some(if b.detached { Vec::new() } else { b.read_vec(0, b.len()).unwrap_or_default() }),
            Kind::TypedArray(_) | Kind::DataView(_) => Some(self.typed_read_bytes(o).unwrap_or_default()),
            _ => None,
        }
    }
    /// Encodes UTF-16 `units` as UTF-8 directly into a `Uint8Array` view `v`,
    /// returning `(read_code_units, written_bytes)` per WHATWG Encoding §8.5
    /// `TextEncoder.prototype.encodeInto`. Returns `None` if `v` is not a `Uint8Array`.
    pub fn uint8_array_write_utf8(&mut self, v: &Value, units: &[u16]) -> Option<(usize, usize)> {
        let o = v.as_object()?;
        let (kind, buf, off, _) = self.typed_info(o)?;
        if !matches!(kind, crate::heap::TaKind::U8) {
            return None;
        }
        let Some(cap) = self.typed_view_len(o) else {
            return Some((0, 0));
        };
        if cap == 0 || units.is_empty() {
            return Some((0, 0));
        }
        let mut read = 0usize;
        let mut written = 0usize;
        let mut encode_into = |dst: &mut [u8]| {
            let n = units.len();
            let mut i = 0usize;
            while i < n {
                let c = units[i] as u32;
                if c < 0x80 {
                    if written + 1 > cap {
                        break;
                    }
                    dst[written] = c as u8;
                    written += 1;
                    read += 1;
                } else if c < 0x800 {
                    if written + 2 > cap {
                        break;
                    }
                    dst[written] = (0xC0 | (c >> 6)) as u8;
                    dst[written + 1] = (0x80 | (c & 0x3F)) as u8;
                    written += 2;
                    read += 1;
                } else if (0xD800..=0xDBFF).contains(&c) {
                    let c2 = if i + 1 < n { units[i + 1] as u32 } else { 0 };
                    if (0xDC00..=0xDFFF).contains(&c2) {
                        if written + 4 > cap {
                            break;
                        }
                        let cp = 0x10000 + ((c - 0xD800) << 10) + (c2 - 0xDC00);
                        dst[written] = (0xF0 | (cp >> 18)) as u8;
                        dst[written + 1] = (0x80 | ((cp >> 12) & 0x3F)) as u8;
                        dst[written + 2] = (0x80 | ((cp >> 6) & 0x3F)) as u8;
                        dst[written + 3] = (0x80 | (cp & 0x3F)) as u8;
                        written += 4;
                        read += 2;
                        i += 1;
                    } else {
                        if written + 3 > cap {
                            break;
                        }
                        dst[written] = 0xEF;
                        dst[written + 1] = 0xBF;
                        dst[written + 2] = 0xBD;
                        written += 3;
                        read += 1;
                    }
                } else if (0xDC00..=0xDFFF).contains(&c) {
                    if written + 3 > cap {
                        break;
                    }
                    dst[written] = 0xEF;
                    dst[written + 1] = 0xBF;
                    dst[written + 2] = 0xBD;
                    written += 3;
                    read += 1;
                } else {
                    if written + 3 > cap {
                        break;
                    }
                    dst[written] = (0xE0 | (c >> 12)) as u8;
                    dst[written + 1] = (0x80 | ((c >> 6) & 0x3F)) as u8;
                    dst[written + 2] = (0x80 | (c & 0x3F)) as u8;
                    written += 3;
                    read += 1;
                }
                i += 1;
            }
        };
        if let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind {
            if b.detached {
                return Some((0, 0));
            }
            if !b.is_shared() && off + cap <= b.bytes.len() {
                encode_into(&mut b.bytes[off..off + cap]);
            } else {
                let mut tmp = vec![0u8; cap];
                encode_into(&mut tmp);
                b.write(off, &tmp[..written]);
            }
        }
        Some((read, written))
    }
    /// A new `Uint8Array` over a fresh ArrayBuffer holding `bytes`. Throws
    /// (a RangeError) when the allocation is over the engine's limits.
    pub fn new_uint8_array(&mut self, bytes: Vec<u8>) -> Result<Value, Value> {
        let len = bytes.len();
        let buf = self.new_buffer_with_bytes(bytes)?;
        Ok(Value::Object(self.new_u8_view(buf, len)))
    }
    /// Attaches property-interception hooks to an object (see [`HostHooks`]).
    pub fn set_host_hooks(&mut self, v: &Value, hooks: Rc<dyn HostHooks>) {
        if let Some(o) = v.as_object() {
            let obj = self.heap.get_mut(o);
            obj.has_host_hooks = true;
            match &mut obj.host {
                Some(h) => h.hooks = Some(hooks),
                None => obj.host = Some(Box::new(HostData { data: None, hooks: Some(hooks), trace: None })),
            }
            self.heap.maybe_bump_proto_epoch(o);
        }
    }

    /// Defines an accessor property with explicit enumerable/configurable flags.
    pub fn define_accessor_with(
        &mut self,
        obj: &Value,
        name: &str,
        getter: Value,
        setter: Option<Value>,
        enumerable: bool,
        configurable: bool,
    ) {
        if let Some(o) = obj.as_object() {
            let k = self.key(name);
            let flags = if enumerable { E } else { 0 } | if configurable { C } else { 0 };
            self.heap.get_mut(o).props.insert(
                k,
                Prop { slot: Slot::Accessor { get: getter.as_object(), set: setter.and_then(|s| s.as_object()) }, flags },
            );
            self.heap.maybe_bump_proto_epoch(o);
        }
    }

    /// Defines an accessor property (enumerable, configurable) whose getter
    /// and optional setter are functions, typically from `new_function`.
    /// Define it on a prototype object to share it between all wrappers.
    pub fn define_accessor(&mut self, obj: &Value, name: &str, getter: Value, setter: Option<Value>) {
        if let Some(o) = obj.as_object() {
            let k = self.key(name);
            self.heap.get_mut(o).props.insert(k, Prop { slot: Slot::Accessor { get: getter.as_object(), set: setter.and_then(|s| s.as_object()) }, flags: E | C });
            self.heap.maybe_bump_proto_epoch(o);
        }
    }

    /// Defines (or redefines) a data property with explicit attributes, bypassing setters.
    pub fn define_property(&mut self, obj: &Value, name: &str, value: Value, writable: bool, enumerable: bool, configurable: bool) {
        if let Some(o) = obj.as_object() {
            let k = self.key(name);
            let flags = if writable { W } else { 0 } | if enumerable { E } else { 0 } | if configurable { C } else { 0 };
            let _ = self.define_own_property(o, k, &PropDesc::data(value, flags));
        }
    }

    /// Defines a method: a non-enumerable function property, as built-ins have.
    pub fn define_method(&mut self, obj: &Value, name: &str, arity: u32, f: impl Fn(&mut Runtime, Value, &[Value]) -> Result<Value, Value> + 'static) {
        let func = self.new_function(name, arity, f);
        self.define_property(obj, name, func, true, false, true);
    }

    /// A zero-closure native constructor that throws `TypeError("Illegal constructor")`
    /// on both call and `new`, without allocating a default `prototype` object.
    pub fn new_illegal_constructor(&mut self, name: &str, arity: u32) -> Value {
        fn illegal_ctor(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> Result<Value, Value> {
            Err(rt.type_error("Illegal constructor"))
        }
        Value::Object(self.new_native_full(name, arity, NativeFn::Ptr(illegal_ctor), Ctor::Base, Vec::new()))
    }

    /// A zero-closure native function that throws `TypeError("Illegal invocation")`.
    pub fn new_illegal_method(&mut self, name: &str, arity: u32) -> Value {
        fn illegal_invoc(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> Result<Value, Value> {
            Err(rt.type_error("Illegal invocation"))
        }
        Value::Object(self.new_native_full(name, arity, NativeFn::Ptr(illegal_invoc), Ctor::None, Vec::new()))
    }

    /// Defines a data property keyed by a [`Symbol`] with explicit attributes.
    pub fn define_symbol_property(
        &mut self,
        obj: &Value,
        sym: crate::value::Symbol,
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    ) {
        if let Some(o) = obj.as_object() {
            let flags = if writable { W } else { 0 } | if enumerable { E } else { 0 } | if configurable { C } else { 0 };
            let _ = self.define_own_property(o, PropKey::Sym(sym), &PropDesc::data(value, flags));
        }
    }

    // ---- inspecting and converting values ----

    /// `obj[key]` inside a native function without host `enter`/`leave` overhead.
    /// Runs getters and returns raw JS thrown values as `Err(Value)`.
    pub fn get_prop_raw(&mut self, obj: &Value, key: &str) -> Result<Value, Value> {
        let k = self.key(key);
        self.get_v(obj, k)
    }
    /// Whether execution has been terminated by budget/timeout/interrupt.
    pub fn is_terminated(&self) -> bool {
        self.terminated
    }
    /// `obj[key]`. Works on primitives too (`"abc".length`). May run getters.
    pub fn get(&mut self, obj: &Value, key: &str) -> Result<Value, JsError> {
        self.enter();
        let k = self.key(key);
        let r = self.get_v(obj, k);
        self.leave(r)
    }
    /// `obj[key] = value` (strict: failures throw). May run setters.
    pub fn set(&mut self, obj: &Value, key: &str, value: Value) -> Result<(), JsError> {
        self.enter();
        let k = self.key(key);
        let r = self.set_v(obj, k, value, true);
        self.leave(r)
    }
    pub fn get_index(&mut self, obj: &Value, index: u32) -> Result<Value, JsError> {
        self.enter();
        let r = self.get_v(obj, PropKey::Index(index));
        self.leave(r)
    }
    pub fn set_index(&mut self, obj: &Value, index: u32, value: Value) -> Result<(), JsError> {
        self.enter();
        let r = self.set_v(obj, PropKey::Index(index), value, true);
        self.leave(r)
    }
    /// Property access by an arbitrary key value (string, number or symbol).
    pub fn get_key(&mut self, obj: &Value, key: &Value) -> Result<Value, JsError> {
        self.enter();
        let r = match self.to_property_key(key) {
            Ok(k) => self.get_v(obj, k),
            Err(e) => Err(e),
        };
        self.leave(r)
    }
    pub fn set_key(&mut self, obj: &Value, key: &Value, value: Value) -> Result<(), JsError> {
        self.enter();
        let r = match self.to_property_key(key) {
            Ok(k) => self.set_v(obj, k, value, true),
            Err(e) => Err(e),
        };
        self.leave(r)
    }
    /// `key in obj` (false for non-objects).
    pub fn has(&mut self, obj: &Value, key: &str) -> bool {
        match obj.as_object() {
            Some(o) => {
                let k = self.key(key);
                self.has_property(o, k).unwrap_or(false)
            }
            None => false,
        }
    }
    /// `delete obj[key]`.
    pub fn delete_property(&mut self, obj: &Value, key: &str) -> bool {
        match obj.as_object() {
            Some(o) => {
                let k = self.key(key);
                self.delete(o, k).unwrap_or(false)
            }
            None => false,
        }
    }
    /// Reorders `obj`'s own properties: `names` it has come first, in that
    /// order, then the rest as they were (a host matching another engine's
    /// property order, whatever the properties' attributes).
    pub fn order_keys(&mut self, obj: &Value, names: &[String]) {
        let Some(o) = obj.as_object() else { return };
        let keys: Vec<_> = names.iter().map(|n| self.key(n)).collect();
        self.heap.get_mut(o).props.move_to_front(&keys);
        // Global name lookups cache slots of the global object.
        self.global_lex_gen = self.global_lex_gen.wrapping_add(1);
    }
    /// Own enumerable string keys, in property order (like `Object.keys`).
    pub fn keys(&mut self, obj: &Value) -> Vec<String> {
        match obj.as_object() {
            Some(o) => self.enumerable_own_keys(o).unwrap_or_default().into_iter().map(|k| self.interner.key_to_str(k).to_rust_string()).collect(),
            None => Vec::new(),
        }
    }
    pub fn prototype_of(&mut self, obj: &Value) -> Value {
        match obj.as_object() {
            Some(o) => self.get_prototype_of(o).ok().flatten().map(Value::Object).unwrap_or(Value::Null),
            None => Value::Null,
        }
    }
    pub fn set_prototype(&mut self, obj: &Value, proto: &Value) {
        if let Some(o) = obj.as_object() {
            let _ = self.set_prototype_of(o, proto.as_object());
        }
    }

    /// ToString. If conversion throws (a symbol, a failing `toString`), a
    /// placeholder is returned; use [`Runtime::to_js_string`] to observe errors.
    pub fn to_string(&mut self, v: &Value) -> String {
        self.safe_to_string(v)
    }
    /// ToNumber; NaN if conversion throws. See [`Runtime::to_num`].
    pub fn to_number(&mut self, v: &Value) -> f64 {
        self.to_num(v).unwrap_or(f64::NAN)
    }
    /// ToBoolean.
    pub fn to_bool(&self, v: &Value) -> bool {
        self.to_boolean(v)
    }
    /// Debug rendering of a value, as `console.log` prints it.
    pub fn inspect_value(&mut self, v: &Value) -> String {
        self.inspect(v, 0)
    }
    pub fn is_function(&self, v: &Value) -> bool {
        self.is_callable(v)
    }
    pub fn is_array_value(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if matches!(self.heap.get(*o).kind, Kind::Array(_)))
    }
    pub fn is_error(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if matches!(self.heap.get(*o).kind, Kind::Error(_)))
    }
    pub fn is_promise_value(&self, v: &Value) -> bool {
        self.is_promise(v).is_some()
    }
    /// `a === b`.
    pub fn strict_equal(&self, a: &Value, b: &Value) -> bool {
        Runtime::strict_equals(a, b)
    }
    /// `v instanceof ctor` (false if it throws).
    pub fn is_instance_of(&mut self, v: &Value, ctor: &Value) -> bool {
        self.instance_of(v, ctor).unwrap_or(false)
    }

    /// `length` of an array or array-like (0 for anything else).
    pub fn array_length(&mut self, v: &Value) -> usize {
        match v {
            Value::Object(o) => self.length_of(*o).unwrap_or(0.0) as usize,
            Value::String(s) => s.len(),
            _ => 0,
        }
    }
    /// The elements of an array or array-like.
    pub fn array_to_vec(&mut self, v: &Value) -> Result<Vec<Value>, JsError> {
        self.enter();
        let r = self.list_from_array_like(v);
        self.leave(r)
    }
    /// Appends to an array (like `push`).
    pub fn array_push(&mut self, array: &Value, value: Value) -> Result<(), JsError> {
        self.enter();
        let r = match array.as_object() {
            Some(o) => match self.length_of(o) {
                Ok(len) => {
                    let k = self.index_key(len);
                    self.set_v(array, k, value, true)
                }
                Err(e) => Err(e),
            },
            None => Err(self.type_error("not an array")),
        };
        self.leave(r)
    }
    /// Drains any iterable (arrays, Sets, generators, ...) into a vector.
    pub fn iterate(&mut self, iterable: &Value) -> Result<Vec<Value>, JsError> {
        self.enter();
        let r = self.iterate_to_vec(iterable);
        self.leave(r)
    }

    // ---- promises ----

    /// A new pending promise with its resolve and reject functions.
    pub fn new_promise_pair(&mut self) -> (Value, Value, Value) {
        let p = self.new_promise();
        let (res, rej) = self.resolving_functions(p);
        (Value::Object(p), res, rej)
    }
    /// A promise already resolved with `value` (thenables are followed).
    pub fn resolved_promise(&mut self, value: Value) -> Value {
        let p = self.new_promise();
        self.resolve_promise(p, value);
        Value::Object(p)
    }

    // ---- JSON ----

    pub fn json_parse(&mut self, text: &str) -> Result<Value, JsError> {
        self.enter();
        let r = crate::builtins::json::parse_text(self, &JsStr::new(text));
        self.leave(r)
    }
    /// `JSON.stringify(value)`; `None` for values JSON cannot represent (undefined, functions).
    pub fn json_stringify(&mut self, value: &Value) -> Result<Option<String>, JsError> {
        self.enter();
        let r = crate::builtins::json::stringify(self, &Value::Undefined, std::slice::from_ref(value)).map(|v| v.as_string());
        self.leave(r)
    }

    /// Converts a host-side key for use with the lower-level property methods.
    pub fn property_key(&mut self, key: &PropertyKey) -> PropKey {
        self.public_to_key(key)
    }

    fn run_prelude(&mut self) -> Result<Value, Value> {
        thread_local! {
            static CACHED_PRELUDE: std::cell::OnceCell<Option<(Arc<ScriptTemplate>, Rc<Source>)>> =
                const { std::cell::OnceCell::new() };
        }
        let cached = CACHED_PRELUDE.with(|cell| {
            cell.get_or_init(|| {
                let source = crate::builtins::PRELUDE;
                let filename = "<builtins>";
                let key = script_cache_key(filename, source);
                let template = get_or_compile_template(key, source, filename, None)?;
                let src = get_or_build_source(key, filename, source);
                Some((template, src))
            })
            .clone()
        });
        let Some((template, src)) = cached else {
            return self.run_script(crate::builtins::PRELUDE, "<builtins>", ScriptKind::Script);
        };
        let code = template.instantiate(&mut self.interner, src);
        self.run_instantiated_script(code)
    }

    fn run_cached_script(&mut self, source: &str, filename: &str, cache_path: Option<&Path>) -> Result<Value, Value> {
        self.record_script(filename, source);
        let key = script_cache_key(filename, source);
        let Some(template) = get_or_compile_template(key, source, filename, cache_path) else {
            // Parse or compile error: fall back to the normal path to produce
            // the exact realm SyntaxError with line/column info.
            return self.run_script(source, filename, ScriptKind::Script);
        };
        let src = get_or_build_source(key, filename, source);
        let code = template.instantiate(&mut self.interner, src);
        self.run_instantiated_script(code)
    }

    fn run_instantiated_script(&mut self, code: Rc<FuncProto>) -> Result<Value, Value> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let env = self.heap.alloc_env(Some(self.global_env), code.nslots as usize);
        let reg_base = self.heap.reg_stack.len() as u32;
        if code.nregs > 0 {
            self.heap.reg_stack.resize(self.heap.reg_stack.len() + code.nregs as usize, None);
        }
        let frame_base = self.heap.val_stack.len() as u32;
        let handler_base = self.heap.handler_stack.len() as u32;
        let base = self.frames.len();
        self.frames.push(Frame {
            code,
            pc: 0,
            frame_base,
            arg_base: frame_base,
            argc: 0,
            stack_base: frame_base,
            reg_base,
            handler_base,
            env,
            func: None,
            this: Value::Object(self.global),
            new_target: Value::Undefined,
            ret: Value::Undefined,
            is_construct: false,
            gen_obj: None,
            in_delegate: false,
            realm: self.realm,
            caller_realm: self.realm,
        });
        self.run(base)
    }
}

// =========================================================================
// Compiled Script Bytecode Cache (Send + Sync in-memory + binary disk cache)
// =========================================================================

const BC_MAGIC: &[u8; 8] = b"SLOPBC05";

#[derive(Clone)]
enum ConstTemplate {
    Undefined,
    Null,
    Bool(bool),
    Number(u64),
    String(Vec<u16>),
    BigInt(String),
}

#[derive(Clone)]
struct TemplateSiteTemplate {
    cooked: Vec<Option<Vec<u16>>>,
    raw: Vec<Vec<u16>>,
}

#[derive(Clone)]
enum EvalLevelTemplate {
    Env(Vec<(u32, u16, u8)>, bool),
    With,
}

#[derive(Clone)]
struct EvalScopeTemplate {
    levels: Vec<EvalLevelTemplate>,
    strict: bool,
    in_function: bool,
    allow_super_prop: bool,
    allow_super_call: bool,
    in_field_init: bool,
    in_param_expr: bool,
    var_env_level: Option<u16>,
}

struct FuncTemplate {
    ops: Vec<Op>,
    param_slots: Vec<u16>,
    entry_pc: usize,
    needs_args: bool,
    env_local: bool,
    ic_names: Vec<u32>,
    aux: Vec<u32>,
    consts: Vec<ConstTemplate>,
    funcs: Vec<FuncTemplate>,
    templates: Vec<TemplateSiteTemplate>,
    regexes: Vec<(Vec<u16>, Vec<u16>)>,
    name: u32,
    nslots: u32,
    nregs: u32,
    no_env: bool,
    length: u32,
    kind: FuncKind,
    strict: bool,
    is_async: bool,
    is_generator: bool,
    src_start: u32,
    src_end: u32,
    lines: Vec<(u32, u32)>,
    local_names: Vec<(u32, u16)>,
    global_vars: Vec<u32>,
    global_lex: Vec<(u32, bool)>,
    arg_map: Vec<u16>,
    global_fns: Vec<u32>,
    global_annex_b: Vec<u32>,
    eval_code: bool,
    eval_scopes: Vec<EvalScopeTemplate>,
    call_names: Vec<(u32, String)>,
    inferred_name: Option<String>,
    obj_shapes: Vec<Vec<u32>>,
}

struct ScriptTemplate {
    base_atoms: u32,
    extra_atoms: Vec<Vec<u16>>,
    root: FuncTemplate,
}

// SAFETY: Op is Copy (pure integer/bool fields) and all other fields are owned Vec/String/primitives.
unsafe impl Send for ScriptTemplate {}
unsafe impl Sync for ScriptTemplate {}

fn base_atom_count() -> u32 {
    static COUNT: OnceLock<u32> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let mut i = Interner::new();
        i.intern_str("\0__slop_base_atom_probe__").0
    })
}

fn fnv1a_64(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

fn script_cache_key(filename: &str, source: &str) -> (u64, u64) {
    let h1 = fnv1a_64(0xcbf2_9ce4_8422_2325, filename.as_bytes());
    let h1 = fnv1a_64(h1 ^ 0xff, source.as_bytes());
    let h2 = fnv1a_64(0x8422_2325_cbf2_9ce4 ^ (source.len() as u64), source.as_bytes());
    let h2 = fnv1a_64(h2 ^ 0xaa, filename.as_bytes());
    (h1, h2)
}

fn exe_fingerprint() -> Option<(u64, u64, u32)> {
    static FP: OnceLock<Option<(u64, u64, u32)>> = OnceLock::new();
    *FP.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let meta = std::fs::metadata(exe).ok()?;
        let len = meta.len();
        let dur = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((len, dur.as_secs(), dur.subsec_nanos()))
    })
}

thread_local! {
    static SOURCE_CACHE: RefCell<HashMap<(u64, u64), Rc<Source>>> = RefCell::new(HashMap::new());
}

fn get_or_build_source(key: (u64, u64), filename: &str, source: &str) -> Rc<Source> {
    SOURCE_CACHE.with(|cache| {
        if let Some(s) = cache.borrow().get(&key) {
            return s.clone();
        }
        let units: Vec<u16> = if source.is_ascii() {
            source.bytes().map(|b| b as u16).collect()
        } else {
            source.encode_utf16().collect()
        };
        let s = Rc::new(Source::new(filename, units));
        let mut c = cache.borrow_mut();
        if c.len() < 16 {
            c.insert(key, s.clone());
        }
        s
    })
}

static COMPILED_CACHE: OnceLock<Mutex<HashMap<(u64, u64), Arc<ScriptTemplate>>>> = OnceLock::new();

fn get_or_compile_template(
    key: (u64, u64),
    source: &str,
    filename: &str,
    cache_path: Option<&Path>,
) -> Option<Arc<ScriptTemplate>> {
    let map_lock = COMPILED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map_lock.lock() {
        if let Some(t) = guard.get(&key) {
            return Some(t.clone());
        }
    }
    let fp = exe_fingerprint();
    if let (Some(path), Some(fp)) = (cache_path, fp) {
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(tpl) = ScriptTemplate::from_bytes(&bytes, key, source.len() as u64, fp) {
                let arc = Arc::new(tpl);
                if let Ok(mut guard) = map_lock.lock() {
                    guard.insert(key, arc.clone());
                }
                return Some(arc);
            }
        }
    }
    let tpl = compile_to_template(source, filename)?;
    if let (Some(path), Some(fp)) = (cache_path, fp) {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let bytes = tpl.to_bytes(key, source.len() as u64, fp);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(path);
                if std::fs::rename(&tmp, path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }
    let arc = Arc::new(tpl);
    if let Ok(mut guard) = map_lock.lock() {
        guard.insert(key, arc.clone());
    }
    Some(arc)
}

fn compile_to_template(source: &str, filename: &str) -> Option<ScriptTemplate> {
    let mut interner = Interner::new();
    let units: Vec<u16> = if source.is_ascii() {
        source.bytes().map(|b| b as u16).collect()
    } else {
        source.encode_utf16().collect()
    };
    let src = Rc::new(Source::new(filename, units));
    let prog = parser::parse_program(&src.text, &mut interner, &ParseOptions::default()).ok()?;
    let code = compiler::compile_script(&prog, src, &mut interner, ScriptKind::Script).ok()?;
    drop(prog);
    let base = base_atom_count();
    let mut probe_idx = 0u32;
    let end = loop {
        let probe = JsStr::new(&format!("\0__slop_end_probe_{probe_idx}__"));
        if interner.lookup(&probe).is_none() {
            break interner.intern(&probe).0;
        }
        probe_idx += 1;
    };
    let mut extra_atoms = Vec::with_capacity((end - base) as usize);
    for i in base..end {
        extra_atoms.push(interner.get(Atom(i)).as_slice().to_vec());
    }
    let root = FuncTemplate::from_proto(&code);
    Some(ScriptTemplate { base_atoms: base, extra_atoms, root })
}

impl FuncTemplate {
    fn from_proto(p: &FuncProto) -> Self {
        let consts = p.consts.iter().map(|v| match v {
            Value::Undefined => ConstTemplate::Undefined,
            Value::Null => ConstTemplate::Null,
            Value::Bool(b) => ConstTemplate::Bool(*b),
            Value::Number(n) => ConstTemplate::Number(n.to_bits()),
            Value::String(s) => ConstTemplate::String(s.as_slice().to_vec()),
            Value::BigInt(bi) => ConstTemplate::BigInt(bi.to_string_radix(10)),
            Value::Symbol(_) | Value::Object(_) => ConstTemplate::Undefined,
        }).collect();
        let funcs = p.funcs.iter().map(|f| FuncTemplate::from_proto(f)).collect();
        let templates = p.templates.iter().map(|t| TemplateSiteTemplate {
            cooked: t.cooked.iter().map(|c| c.as_ref().map(|s| s.as_slice().to_vec())).collect(),
            raw: t.raw.iter().map(|s| s.as_slice().to_vec()).collect(),
        }).collect();
        let regexes = p.regexes.iter().map(|(a, b)| (a.as_slice().to_vec(), b.as_slice().to_vec())).collect();
        let eval_scopes = p.eval_scopes.iter().map(|s| EvalScopeTemplate {
            levels: s.levels.iter().map(|l| match l {
                EvalLevel::Env(v, ev) => EvalLevelTemplate::Env(v.iter().map(|&(a, slot, k)| (a.0, slot, k)).collect(), *ev),
                EvalLevel::With => EvalLevelTemplate::With,
            }).collect(),
            strict: s.strict,
            in_function: s.in_function,
            allow_super_prop: s.allow_super_prop,
            allow_super_call: s.allow_super_call,
            in_field_init: s.in_field_init,
            in_param_expr: s.in_param_expr,
            var_env_level: s.var_env_level,
        }).collect();
        FuncTemplate {
            ops: p.ops.clone(),
            param_slots: p.param_slots.clone(),
            entry_pc: p.entry_pc,
            needs_args: p.needs_args,
            env_local: p.env_local,
            ic_names: p.ics.iter().map(|ic| ic.name.0).collect(),
            aux: p.aux.clone(),
            consts,
            funcs,
            templates,
            regexes,
            name: p.name.0,
            nslots: p.nslots,
            nregs: p.nregs,
            no_env: p.no_env,
            length: p.length,
            kind: p.kind,
            strict: p.strict,
            is_async: p.is_async,
            is_generator: p.is_generator,
            src_start: p.src_start,
            src_end: p.src_end,
            lines: p.lines.clone(),
            local_names: p.local_names.iter().map(|&(a, slot)| (a.0, slot)).collect(),
            global_vars: p.global_vars.iter().map(|a| a.0).collect(),
            global_lex: p.global_lex.iter().map(|&(a, c)| (a.0, c)).collect(),
            arg_map: p.arg_map.clone(),
            global_fns: p.global_fns.iter().map(|a| a.0).collect(),
            global_annex_b: p.global_annex_b.iter().map(|a| a.0).collect(),
            eval_code: p.eval_code,
            eval_scopes,
            call_names: p.call_names.iter().map(|(pc, n)| (*pc, n.to_string())).collect(),
            inferred_name: p.inferred_name.as_ref().map(|n| n.to_string()),
            obj_shapes: p.obj_shapes.iter().map(|s| {
                s.keys().iter().map(|k| match *k {
                    PropKey::Atom(a) => a.0,
                    _ => unreachable!("obj_shapes only contain atom keys"),
                }).collect()
            }).collect(),
        }
    }

    fn instantiate(&self, remap: &[Atom], source: &Rc<Source>) -> Rc<FuncProto> {
        let mut ops = self.ops.clone();
        let mut aux = self.aux.clone();
        for op in &mut ops {
            match op {
                Op::GetLocalChecked { name, .. }
                | Op::SetLocalChecked { name, .. }
                | Op::SetGlobal(name)
                | Op::InitGlobalLex(name)
                | Op::DefGlobalFunc(name)
                | Op::AnnexBGlobal(name)
                | Op::DeleteGlobal(name)
                | Op::ThrowConst(name)
                | Op::WithGet { name, .. }
                | Op::WithGetCall { name, .. }
                | Op::WithSet { name, .. }
                | Op::WithResolve { name, .. }
                | Op::WithGetRef { name, .. }
                | Op::WithPutRef { name, .. }
                | Op::WithDelete { name, .. }
                | Op::DeclEvalVar { name, .. }
                | Op::InitEvalVar { name, .. }
                | Op::GetRegChecked { name, .. }
                | Op::SetRegChecked { name, .. }
                | Op::DeleteProp(name)
                | Op::NewPrivateName(name)
                | Op::GetCaptured(name) => {
                    *name = remap[*name as usize].0;
                }
                Op::IncLocal { name, .. }
                | Op::DecLocal { name, .. }
                | Op::IncReg { name, .. }
                | Op::DecReg { name, .. } => {
                    if *name != u32::MAX {
                        *name = remap[*name as usize].0;
                    }
                }
                Op::GetLocalCheckedProp { aux: a, .. } | Op::GetRegCheckedProp { aux: a, .. } => {
                    let i = *a as usize;
                    aux[i] = remap[aux[i] as usize].0;
                }
                _ => {}
            }
        }
        let ics = self.ic_names.iter().map(|&a| PropIc::new(remap[a as usize])).collect();
        let consts = self.consts.iter().map(|c| match c {
            ConstTemplate::Undefined => Value::Undefined,
            ConstTemplate::Null => Value::Null,
            ConstTemplate::Bool(b) => Value::Bool(*b),
            ConstTemplate::Number(bits) => Value::Number(f64::from_bits(*bits)),
            ConstTemplate::String(u) => Value::String(JsStr::from_slice(u)),
            ConstTemplate::BigInt(s) => Value::BigInt(Rc::new(
                crate::bigint::BigInt::parse_str(s).unwrap_or_else(crate::bigint::BigInt::zero),
            )),
        }).collect();
        let funcs = self.funcs.iter().map(|f| f.instantiate(remap, source)).collect();
        let templates = self.templates.iter().map(|t| TemplateSite {
            cooked: t.cooked.iter().map(|c| c.as_ref().map(|u| JsStr::from_slice(u))).collect(),
            raw: t.raw.iter().map(|u| JsStr::from_slice(u)).collect(),
        }).collect();
        let regexes = self.regexes.iter().map(|(a, b)| (JsStr::from_slice(a), JsStr::from_slice(b))).collect();
        let eval_scopes = self.eval_scopes.iter().map(|s| Rc::new(EvalScope {
            levels: s.levels.iter().map(|l| match l {
                EvalLevelTemplate::Env(v, ev) => EvalLevel::Env(v.iter().map(|&(a, slot, k)| (remap[a as usize], slot, k)).collect(), *ev),
                EvalLevelTemplate::With => EvalLevel::With,
            }).collect(),
            strict: s.strict,
            in_function: s.in_function,
            allow_super_prop: s.allow_super_prop,
            allow_super_call: s.allow_super_call,
            in_field_init: s.in_field_init,
            in_param_expr: s.in_param_expr,
            var_env_level: s.var_env_level,
        })).collect();
        let upval_fast = crate::bytecode::detect_upval_fast(
            &ops,
            self.no_env,
            self.nregs,
            &self.param_slots,
            self.needs_args,
            self.entry_pc,
            self.kind,
            self.is_async,
            self.is_generator,
        );
        let fast_reg_call = crate::bytecode::detect_fast_reg_call(
            self.no_env,
            self.nregs,
            &self.param_slots,
            self.needs_args,
            self.kind,
            self.is_async,
            self.is_generator,
            upval_fast,
        );
        Rc::new(FuncProto {
            ops,
            param_slots: self.param_slots.clone(),
            entry_pc: self.entry_pc,
            needs_args: self.needs_args,
            env_local: self.env_local,
            ics,
            aux,
            consts,
            funcs,
            templates,
            regexes,
            name: remap[self.name as usize],
            nslots: self.nslots,
            nregs: self.nregs,
            no_env: self.no_env,
            length: self.length,
            kind: self.kind,
            strict: self.strict,
            is_async: self.is_async,
            is_generator: self.is_generator,
            source: source.clone(),
            src_start: self.src_start,
            src_end: self.src_end,
            lines: self.lines.clone(),
            local_names: self.local_names.iter().map(|&(a, slot)| (remap[a as usize], slot)).collect(),
            global_vars: self.global_vars.iter().map(|&a| remap[a as usize]).collect(),
            global_lex: self.global_lex.iter().map(|&(a, c)| (remap[a as usize], c)).collect(),
            arg_map: self.arg_map.clone(),
            global_fns: self.global_fns.iter().map(|&a| remap[a as usize]).collect(),
            global_annex_b: self.global_annex_b.iter().map(|&a| remap[a as usize]).collect(),
            eval_code: self.eval_code,
            eval_scopes,
            call_names: self.call_names.iter().map(|(pc, n)| (*pc, Rc::from(n.as_str()))).collect(),
            inferred_name: self.inferred_name.as_deref().map(Rc::from),
            obj_shapes: self.obj_shapes.iter().map(|ks| {
                let pks: Vec<PropKey> = ks.iter().map(|&a| PropKey::Atom(remap[a as usize])).collect();
                crate::heap::Shape::of(&pks)
            }).collect(),
            hotness: std::cell::Cell::new(0),
            upval_fast,
            fast_reg_call,
            #[cfg(target_arch = "x86_64")]
            jit: std::cell::RefCell::new(crate::jit::JitState::Uncompiled),
        })
    }
}

impl ScriptTemplate {
    fn instantiate(&self, interner: &mut Interner, source: Rc<Source>) -> Rc<FuncProto> {
        let total = self.base_atoms as usize + self.extra_atoms.len();
        let mut remap = Vec::with_capacity(total);
        for i in 0..self.base_atoms {
            remap.push(Atom(i));
        }
        for units in &self.extra_atoms {
            remap.push(interner.intern_units(units));
        }
        self.root.instantiate(&remap, &source)
    }

    fn to_bytes(&self, key: (u64, u64), source_len: u64, fp: (u64, u64, u32)) -> Vec<u8> {
        let mut w = BcWriter(Vec::with_capacity(1 << 20));
        w.0.extend_from_slice(BC_MAGIC);
        w.u32(std::mem::size_of::<Op>() as u32);
        w.u32(self.base_atoms);
        w.u64(fp.0);
        w.u64(fp.1);
        w.u32(fp.2);
        w.u64(key.0);
        w.u64(key.1);
        w.u64(source_len);
        let payload_start = w.0.len();
        w.u32(self.extra_atoms.len() as u32);
        for u in &self.extra_atoms {
            w.u16_str(u);
        }
        self.root.write(&mut w);
        let crc = fnv1a_64(0xcbf2_9ce4_8422_2325, &w.0[payload_start..]);
        w.u64(crc);
        w.0
    }

    fn from_bytes(bytes: &[u8], key: (u64, u64), source_len: u64, fp: (u64, u64, u32)) -> Option<Self> {
        if bytes.len() < 8 + 4 + 4 + 8 + 8 + 4 + 8 + 8 + 8 + 8 {
            return None;
        }
        if &bytes[..8] != BC_MAGIC {
            return None;
        }
        let payload_end = bytes.len() - 8;
        let expected_crc = u64::from_le_bytes(bytes[payload_end..].try_into().ok()?);
        let mut r = BcReader { buf: &bytes[..payload_end], pos: 8 };
        if r.u32()? != std::mem::size_of::<Op>() as u32 {
            return None;
        }
        let base_atoms = r.u32()?;
        if base_atoms != base_atom_count() {
            return None;
        }
        if (r.u64()?, r.u64()?, r.u32()?) != fp {
            return None;
        }
        if (r.u64()?, r.u64()?) != key {
            return None;
        }
        if r.u64()? != source_len {
            return None;
        }
        if fnv1a_64(0xcbf2_9ce4_8422_2325, &bytes[r.pos..payload_end]) != expected_crc {
            return None;
        }
        let n_extra = r.u32()? as usize;
        let mut extra_atoms = Vec::with_capacity(n_extra);
        for _ in 0..n_extra {
            extra_atoms.push(r.u16_str()?);
        }
        let root = FuncTemplate::read(&mut r)?;
        if r.pos != payload_end {
            return None;
        }
        Some(ScriptTemplate { base_atoms, extra_atoms, root })
    }
}

struct BcWriter(Vec<u8>);

impl BcWriter {
    #[inline]
    fn u8(&mut self, v: u8) { self.0.push(v); }
    #[inline]
    fn bool(&mut self, v: bool) { self.0.push(v as u8); }
    #[inline]
    fn u16(&mut self, v: u16) { self.0.extend_from_slice(&v.to_le_bytes()); }
    #[inline]
    fn u32(&mut self, v: u32) { self.0.extend_from_slice(&v.to_le_bytes()); }
    #[inline]
    fn i32(&mut self, v: i32) { self.0.extend_from_slice(&v.to_le_bytes()); }
    #[inline]
    fn u64(&mut self, v: u64) { self.0.extend_from_slice(&v.to_le_bytes()); }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn u16_str(&mut self, s: &[u16]) {
        if s.iter().all(|&u| u < 128) {
            self.u32((s.len() as u32) << 1);
            self.0.reserve(s.len());
            for &u in s {
                self.0.push(u as u8);
            }
        } else {
            self.u32(((s.len() as u32) << 1) | 1);
            self.0.reserve(s.len() * 2);
            for &u in s {
                self.0.extend_from_slice(&u.to_le_bytes());
            }
        }
    }
}

struct BcReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BcReader<'a> {
    #[inline]
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Some(s)
    }
    #[inline]
    fn u8(&mut self) -> Option<u8> { Some(self.take(1)?[0]) }
    #[inline]
    fn bool(&mut self) -> Option<bool> { Some(self.u8()? != 0) }
    #[inline]
    fn u16(&mut self) -> Option<u16> { Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?)) }
    #[inline]
    fn u32(&mut self) -> Option<u32> { Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?)) }
    #[inline]
    fn i32(&mut self) -> Option<i32> { Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?)) }
    #[inline]
    fn u64(&mut self) -> Option<u64> { Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?)) }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        std::str::from_utf8(self.take(len)?).ok().map(str::to_string)
    }
    fn u16_str(&mut self) -> Option<Vec<u16>> {
        let tag = self.u32()?;
        let len = (tag >> 1) as usize;
        if tag & 1 == 0 {
            let bytes = self.take(len)?;
            Some(bytes.iter().map(|&b| b as u16).collect())
        } else {
            let bytes = self.take(len.checked_mul(2)?)?;
            let mut out = Vec::with_capacity(len);
            for chunk in bytes.chunks_exact(2) {
                out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
            Some(out)
        }
    }
}

fn write_op(w: &mut BcWriter, op: Op) {
    match op {
        Op::Nop => w.u8(0),
        Op::Undef => w.u8(1),
        Op::Null => w.u8(2),
        Op::True => w.u8(3),
        Op::False => w.u8(4),
        Op::Int(x) => { w.u8(5); w.i32(x); }
        Op::Const(x) => { w.u8(6); w.u32(x); }
        Op::Pop => w.u8(7),
        Op::Dup => w.u8(8),
        Op::Dup2 => w.u8(9),
        Op::Swap => w.u8(10),
        Op::DupAt(x) => { w.u8(11); w.u32(x); }
        Op::Rot3 => w.u8(12),
        Op::GetLocal { hops, slot } => { w.u8(13); w.u16(hops); w.u16(slot); }
        Op::GetLocalChecked { hops, slot, name } => { w.u8(14); w.u16(hops); w.u16(slot); w.u32(name); }
        Op::SetLocal { hops, slot } => { w.u8(15); w.u16(hops); w.u16(slot); }
        Op::SetLocalChecked { hops, slot, name } => { w.u8(16); w.u16(hops); w.u16(slot); w.u32(name); }
        Op::GetGlobal(x) => { w.u8(17); w.u32(x); }
        Op::GetGlobalOpt(x) => { w.u8(18); w.u32(x); }
        Op::SetGlobal(x) => { w.u8(19); w.u32(x); }
        Op::InitGlobalLex(x) => { w.u8(20); w.u32(x); }
        Op::DeclGlobals => w.u8(21),
        Op::DefGlobalFunc(x) => { w.u8(22); w.u32(x); }
        Op::AnnexBGlobal(x) => { w.u8(23); w.u32(x); }
        Op::DeleteGlobal(x) => { w.u8(24); w.u32(x); }
        Op::ThrowConst(x) => { w.u8(25); w.u32(x); }
        Op::GetImport { module, index } => { w.u8(26); w.u32(module); w.u32(index); }
        Op::ImportMeta(x) => { w.u8(27); w.u32(x); }
        Op::DynamicImport => w.u8(28),
        Op::PushEnv(x) => { w.u8(29); w.u32(x); }
        Op::PopEnv => w.u8(30),
        Op::CopyEnv => w.u8(31),
        Op::PushWith => w.u8(32),
        Op::WithGet { hops, name, target } => { w.u8(33); w.u16(hops); w.u32(name); w.u32(target); }
        Op::WithGetCall { hops, name, target } => { w.u8(34); w.u16(hops); w.u32(name); w.u32(target); }
        Op::WithSet { hops, name, target } => { w.u8(35); w.u16(hops); w.u32(name); w.u32(target); }
        Op::LoadThis => w.u8(36),
        Op::LoadCallee => w.u8(37),
        Op::LoadNewTarget => w.u8(38),
        Op::LoadArg(x) => { w.u8(39); w.u32(x); }
        Op::RestArgs(x) => { w.u8(40); w.u32(x); }
        Op::CreateArguments => w.u8(41),
        Op::Closure(x) => { w.u8(42); w.u32(x); }
        Op::GetProp(x) => { w.u8(43); w.u32(x); }
        Op::GetElem => w.u8(44),
        Op::SetProp(x) => { w.u8(45); w.u32(x); }
        Op::SetPropPop(x) => { w.u8(46); w.u32(x); }
        Op::GetLocalProp { hops, slot, name } => { w.u8(47); w.u16(hops); w.u16(slot); w.u32(name); }
        Op::GetLocalCheckedProp { hops, slot, aux } => { w.u8(48); w.u16(hops); w.u16(slot); w.u32(aux); }
        Op::GetMethod(x) => { w.u8(49); w.u32(x); }
        Op::SetElemPop => w.u8(50),
        Op::IncLocal { hops, slot, name } => { w.u8(51); w.u16(hops); w.u16(slot); w.u32(name); }
        Op::DecLocal { hops, slot, name } => { w.u8(52); w.u16(hops); w.u16(slot); w.u32(name); }
        Op::GetReg(x) => { w.u8(53); w.u16(x); }
        Op::GetRegChecked { slot, name } => { w.u8(54); w.u16(slot); w.u32(name); }
        Op::SetReg(x) => { w.u8(55); w.u16(x); }
        Op::SetRegChecked { slot, name } => { w.u8(56); w.u16(slot); w.u32(name); }
        Op::GetRegProp { slot, name } => { w.u8(57); w.u16(slot); w.u32(name); }
        Op::GetRegCheckedProp { slot, aux } => { w.u8(58); w.u16(slot); w.u32(aux); }
        Op::IncReg { slot, name } => { w.u8(59); w.u16(slot); w.u32(name); }
        Op::DecReg { slot, name } => { w.u8(60); w.u16(slot); w.u32(name); }
        Op::CmpRR { a, b } => { w.u8(61); w.u16(a); w.u16(b); }
        Op::CmpRI { a, imm } => { w.u8(62); w.u16(a); w.i32(imm); }
        Op::CmpRK { a, k } => { w.u8(63); w.u16(a); w.u32(k); }
        Op::ArithRR { a, b } => { w.u8(64); w.u16(a); w.u16(b); }
        Op::ArithRI { a, imm } => { w.u8(65); w.u16(a); w.i32(imm); }
        Op::ArithRK { a, k } => { w.u8(66); w.u16(a); w.u32(k); }
        Op::CmpTR { b } => { w.u8(67); w.u16(b); }
        Op::CmpTI { imm } => { w.u8(68); w.i32(imm); }
        Op::CmpTK { k } => { w.u8(69); w.u32(k); }
        Op::ArithTR { b } => { w.u8(70); w.u16(b); }
        Op::ArithTI { imm } => { w.u8(71); w.i32(imm); }
        Op::ArithTK { k } => { w.u8(72); w.u32(k); }
        Op::ClearRegs { start, count } => { w.u8(73); w.u16(start); w.u16(count); }
        Op::SetElem => w.u8(74),
        Op::DeleteProp(x) => { w.u8(75); w.u32(x); }
        Op::DeleteElem => w.u8(76),
        Op::GetSuper => w.u8(77),
        Op::SetSuper => w.u8(78),
        Op::GetPrivate => w.u8(79),
        Op::SetPrivate => w.u8(80),
        Op::PrivateIn => w.u8(81),
        Op::NewPrivateName(x) => { w.u8(82); w.u32(x); }
        Op::NewObject => w.u8(83),
        Op::NewArray => w.u8(84),
        Op::ArrayPush => w.u8(85),
        Op::ArrayPushKeep => w.u8(86),
        Op::ArrayHole => w.u8(87),
        Op::ArraySpread => w.u8(88),
        Op::DefField => w.u8(89),
        Op::DefFieldKey(x) => { w.u8(90); w.u32(x); }
        Op::NewObjectCap(x) => { w.u8(91); w.u32(x); }
        Op::DefMethod { enumerable } => { w.u8(92); w.bool(enumerable); }
        Op::DefGetter { enumerable } => { w.u8(93); w.bool(enumerable); }
        Op::DefSetter { enumerable } => { w.u8(94); w.bool(enumerable); }
        Op::ObjSpread => w.u8(95),
        Op::SetProtoLit => w.u8(96),
        Op::ObjRest => w.u8(97),
        Op::SetFuncName => w.u8(98),
        Op::TemplateObject(x) => { w.u8(99); w.u32(x); }
        Op::RegExp(x) => { w.u8(100); w.u32(x); }
        Op::MakeClass { has_super, func } => { w.u8(101); w.bool(has_super); w.u32(func); }
        Op::AddField(x) => { w.u8(102); w.u8(x); }
        Op::InitStaticField => w.u8(103),
        Op::StaticBlock => w.u8(104),
        Op::InitFields => w.u8(105),
        Op::InitThis { hops, slot } => { w.u8(106); w.u16(hops); w.u16(slot); }
        Op::SuperCall(x) => { w.u8(107); w.u32(x); }
        Op::SuperCallSpread => w.u8(108),
        Op::SuperCallForward => w.u8(109),
        Op::CheckCtorRet { hops, slot } => { w.u8(110); w.u16(hops); w.u16(slot); }
        Op::Call(x) => { w.u8(111); w.u32(x); }
        Op::CallEval { argc, scope } => { w.u8(112); w.u16(argc); w.u32(scope); }
        Op::CallSpread => w.u8(113),
        Op::New(x) => { w.u8(114); w.u32(x); }
        Op::NewSpread => w.u8(115),
        Op::Add => w.u8(116),
        Op::Sub => w.u8(117),
        Op::Mul => w.u8(118),
        Op::Div => w.u8(119),
        Op::Mod => w.u8(120),
        Op::Exp => w.u8(121),
        Op::BitAnd => w.u8(122),
        Op::BitOr => w.u8(123),
        Op::BitXor => w.u8(124),
        Op::Shl => w.u8(125),
        Op::Shr => w.u8(126),
        Op::UShr => w.u8(127),
        Op::Eq => w.u8(128),
        Op::Ne => w.u8(129),
        Op::StrictEq => w.u8(130),
        Op::StrictNe => w.u8(131),
        Op::Lt => w.u8(132),
        Op::Gt => w.u8(133),
        Op::Le => w.u8(134),
        Op::Ge => w.u8(135),
        Op::In => w.u8(136),
        Op::InstanceOf => w.u8(137),
        Op::Not => w.u8(138),
        Op::Neg => w.u8(139),
        Op::Plus => w.u8(140),
        Op::BitNot => w.u8(141),
        Op::TypeOf => w.u8(142),
        Op::Inc => w.u8(143),
        Op::Dec => w.u8(144),
        Op::ToNumeric => w.u8(145),
        Op::ToStr => w.u8(146),
        Op::ToPropKey => w.u8(147),
        Op::RequireCoercible => w.u8(148),
        Op::Jump(x) => { w.u8(149); w.u32(x); }
        Op::Loop(x) => { w.u8(150); w.u32(x); }
        Op::JumpIfFalse(x) => { w.u8(151); w.u32(x); }
        Op::JumpIfTrue(x) => { w.u8(152); w.u32(x); }
        Op::JumpIfNotCmp { cmp, target } => { w.u8(153); w.u8(cmp); w.u32(target); }
        Op::JumpIfFalseKeep(x) => { w.u8(154); w.u32(x); }
        Op::JumpIfTrueKeep(x) => { w.u8(155); w.u32(x); }
        Op::JumpIfNotNullishKeep(x) => { w.u8(156); w.u32(x); }
        Op::JumpIfNullish(x) => { w.u8(157); w.u32(x); }
        Op::JumpIfNullish2(x) => { w.u8(158); w.u32(x); }
        Op::JumpIfNotUndef(x) => { w.u8(159); w.u32(x); }
        Op::Case(x) => { w.u8(160); w.u32(x); }
        Op::Throw => w.u8(161),
        Op::Return => w.u8(162),
        Op::SetRet => w.u8(163),
        Op::GetRet => w.u8(164),
        Op::ReturnRet => w.u8(165),
        Op::PushCatch(x) => { w.u8(166); w.u32(x); }
        Op::PushFinally(x) => { w.u8(167); w.u32(x); }
        Op::PushIterClose => w.u8(168),
        Op::PopHandler => w.u8(169),
        Op::EndFinally => w.u8(170),
        Op::IfKind { k, target } => { w.u8(171); w.u32(k); w.u32(target); }
        Op::NewDisposeCapability => w.u8(172),
        Op::AddDisposable(b) => { w.u8(173); w.bool(b); }
        Op::DisposeSetError => w.u8(174),
        Op::DisposeAll => w.u8(175),
        Op::DisposeStep => w.u8(176),
        Op::DisposeFinish => w.u8(177),
        Op::ThrowError { kind, msg } => { w.u8(178); w.u8(kind); w.u32(msg); }
        Op::GetIter => w.u8(179),
        Op::GetAsyncIter => w.u8(180),
        Op::IterNext(x) => { w.u8(181); w.u32(x); }
        Op::IterValue => w.u8(182),
        Op::IterRest => w.u8(183),
        Op::IterClose => w.u8(184),
        Op::AsyncIterNext => w.u8(185),
        Op::AsyncIterValue(x) => { w.u8(186); w.u32(x); }
        Op::AsyncIterClose => w.u8(187),
        Op::ForInStart => w.u8(188),
        Op::ForInNext(x) => { w.u8(189); w.u32(x); }
        Op::GenStart => w.u8(190),
        Op::Yield(x) => { w.u8(191); w.u32(x); }
        Op::YieldStar(x) => { w.u8(192); w.u32(x); }
        Op::Await => w.u8(193),
        Op::AsyncDelegateCall { mode, target } => { w.u8(194); w.u8(mode); w.u32(target); }
        Op::DelegateResult(x) => { w.u8(195); w.u32(x); }
        Op::NewObjectShape(x) => { w.u8(196); w.u32(x); }
        Op::ClosureCap { func, reg } => { w.u8(197); w.u32(func); w.u16(reg); }
        Op::GetCaptured(x) => { w.u8(198); w.u32(x); }
        Op::WithDelete { hops, name, target } => { w.u8(199); w.u16(hops); w.u32(name); w.u32(target); }
        Op::DeclEvalVar { hops, name } => { w.u8(200); w.u16(hops); w.u32(name); }
        Op::InitEvalVar { hops, name } => { w.u8(201); w.u16(hops); w.u32(name); }
        Op::RequireObjCoercibleAt(d) => { w.u8(202); w.u8(d); }
        Op::WithResolve { hops, name, target } => { w.u8(203); w.u16(hops); w.u32(name); w.u32(target); }
        Op::WithGetRef { name, target } => { w.u8(204); w.u32(name); w.u32(target); }
        Op::WithPutRef { name, target } => { w.u8(205); w.u32(name); w.u32(target); }
        Op::DynamicImportSource => w.u8(206),
        Op::Debugger => w.u8(207),
    }
}

fn read_op(r: &mut BcReader<'_>) -> Option<Op> {
    Some(match r.u8()? {
        0 => Op::Nop,
        1 => Op::Undef,
        2 => Op::Null,
        3 => Op::True,
        4 => Op::False,
        5 => Op::Int(r.i32()?),
        6 => Op::Const(r.u32()?),
        7 => Op::Pop,
        8 => Op::Dup,
        9 => Op::Dup2,
        10 => Op::Swap,
        11 => Op::DupAt(r.u32()?),
        12 => Op::Rot3,
        13 => Op::GetLocal { hops: r.u16()?, slot: r.u16()? },
        14 => Op::GetLocalChecked { hops: r.u16()?, slot: r.u16()?, name: r.u32()? },
        15 => Op::SetLocal { hops: r.u16()?, slot: r.u16()? },
        16 => Op::SetLocalChecked { hops: r.u16()?, slot: r.u16()?, name: r.u32()? },
        17 => Op::GetGlobal(r.u32()?),
        18 => Op::GetGlobalOpt(r.u32()?),
        19 => Op::SetGlobal(r.u32()?),
        20 => Op::InitGlobalLex(r.u32()?),
        21 => Op::DeclGlobals,
        22 => Op::DefGlobalFunc(r.u32()?),
        23 => Op::AnnexBGlobal(r.u32()?),
        24 => Op::DeleteGlobal(r.u32()?),
        25 => Op::ThrowConst(r.u32()?),
        26 => Op::GetImport { module: r.u32()?, index: r.u32()? },
        27 => Op::ImportMeta(r.u32()?),
        28 => Op::DynamicImport,
        29 => Op::PushEnv(r.u32()?),
        30 => Op::PopEnv,
        31 => Op::CopyEnv,
        32 => Op::PushWith,
        33 => Op::WithGet { hops: r.u16()?, name: r.u32()?, target: r.u32()? },
        34 => Op::WithGetCall { hops: r.u16()?, name: r.u32()?, target: r.u32()? },
        35 => Op::WithSet { hops: r.u16()?, name: r.u32()?, target: r.u32()? },
        36 => Op::LoadThis,
        37 => Op::LoadCallee,
        38 => Op::LoadNewTarget,
        39 => Op::LoadArg(r.u32()?),
        40 => Op::RestArgs(r.u32()?),
        41 => Op::CreateArguments,
        42 => Op::Closure(r.u32()?),
        43 => Op::GetProp(r.u32()?),
        44 => Op::GetElem,
        45 => Op::SetProp(r.u32()?),
        46 => Op::SetPropPop(r.u32()?),
        47 => Op::GetLocalProp { hops: r.u16()?, slot: r.u16()?, name: r.u32()? },
        48 => Op::GetLocalCheckedProp { hops: r.u16()?, slot: r.u16()?, aux: r.u32()? },
        49 => Op::GetMethod(r.u32()?),
        50 => Op::SetElemPop,
        51 => Op::IncLocal { hops: r.u16()?, slot: r.u16()?, name: r.u32()? },
        52 => Op::DecLocal { hops: r.u16()?, slot: r.u16()?, name: r.u32()? },
        53 => Op::GetReg(r.u16()?),
        54 => Op::GetRegChecked { slot: r.u16()?, name: r.u32()? },
        55 => Op::SetReg(r.u16()?),
        56 => Op::SetRegChecked { slot: r.u16()?, name: r.u32()? },
        57 => Op::GetRegProp { slot: r.u16()?, name: r.u32()? },
        58 => Op::GetRegCheckedProp { slot: r.u16()?, aux: r.u32()? },
        59 => Op::IncReg { slot: r.u16()?, name: r.u32()? },
        60 => Op::DecReg { slot: r.u16()?, name: r.u32()? },
        61 => Op::CmpRR { a: r.u16()?, b: r.u16()? },
        62 => Op::CmpRI { a: r.u16()?, imm: r.i32()? },
        63 => Op::CmpRK { a: r.u16()?, k: r.u32()? },
        64 => Op::ArithRR { a: r.u16()?, b: r.u16()? },
        65 => Op::ArithRI { a: r.u16()?, imm: r.i32()? },
        66 => Op::ArithRK { a: r.u16()?, k: r.u32()? },
        67 => Op::CmpTR { b: r.u16()? },
        68 => Op::CmpTI { imm: r.i32()? },
        69 => Op::CmpTK { k: r.u32()? },
        70 => Op::ArithTR { b: r.u16()? },
        71 => Op::ArithTI { imm: r.i32()? },
        72 => Op::ArithTK { k: r.u32()? },
        73 => Op::ClearRegs { start: r.u16()?, count: r.u16()? },
        74 => Op::SetElem,
        75 => Op::DeleteProp(r.u32()?),
        76 => Op::DeleteElem,
        77 => Op::GetSuper,
        78 => Op::SetSuper,
        79 => Op::GetPrivate,
        80 => Op::SetPrivate,
        81 => Op::PrivateIn,
        82 => Op::NewPrivateName(r.u32()?),
        83 => Op::NewObject,
        84 => Op::NewArray,
        85 => Op::ArrayPush,
        86 => Op::ArrayPushKeep,
        87 => Op::ArrayHole,
        88 => Op::ArraySpread,
        89 => Op::DefField,
        90 => Op::DefFieldKey(r.u32()?),
        91 => Op::NewObjectCap(r.u32()?),
        92 => Op::DefMethod { enumerable: r.bool()? },
        93 => Op::DefGetter { enumerable: r.bool()? },
        94 => Op::DefSetter { enumerable: r.bool()? },
        95 => Op::ObjSpread,
        96 => Op::SetProtoLit,
        97 => Op::ObjRest,
        98 => Op::SetFuncName,
        99 => Op::TemplateObject(r.u32()?),
        100 => Op::RegExp(r.u32()?),
        101 => Op::MakeClass { has_super: r.bool()?, func: r.u32()? },
        102 => Op::AddField(r.u8()?),
        103 => Op::InitStaticField,
        104 => Op::StaticBlock,
        105 => Op::InitFields,
        106 => Op::InitThis { hops: r.u16()?, slot: r.u16()? },
        107 => Op::SuperCall(r.u32()?),
        108 => Op::SuperCallSpread,
        109 => Op::SuperCallForward,
        110 => Op::CheckCtorRet { hops: r.u16()?, slot: r.u16()? },
        111 => Op::Call(r.u32()?),
        112 => Op::CallEval { argc: r.u16()?, scope: r.u32()? },
        113 => Op::CallSpread,
        114 => Op::New(r.u32()?),
        115 => Op::NewSpread,
        116 => Op::Add,
        117 => Op::Sub,
        118 => Op::Mul,
        119 => Op::Div,
        120 => Op::Mod,
        121 => Op::Exp,
        122 => Op::BitAnd,
        123 => Op::BitOr,
        124 => Op::BitXor,
        125 => Op::Shl,
        126 => Op::Shr,
        127 => Op::UShr,
        128 => Op::Eq,
        129 => Op::Ne,
        130 => Op::StrictEq,
        131 => Op::StrictNe,
        132 => Op::Lt,
        133 => Op::Gt,
        134 => Op::Le,
        135 => Op::Ge,
        136 => Op::In,
        137 => Op::InstanceOf,
        138 => Op::Not,
        139 => Op::Neg,
        140 => Op::Plus,
        141 => Op::BitNot,
        142 => Op::TypeOf,
        143 => Op::Inc,
        144 => Op::Dec,
        145 => Op::ToNumeric,
        146 => Op::ToStr,
        147 => Op::ToPropKey,
        148 => Op::RequireCoercible,
        149 => Op::Jump(r.u32()?),
        150 => Op::Loop(r.u32()?),
        151 => Op::JumpIfFalse(r.u32()?),
        152 => Op::JumpIfTrue(r.u32()?),
        153 => Op::JumpIfNotCmp { cmp: r.u8()?, target: r.u32()? },
        154 => Op::JumpIfFalseKeep(r.u32()?),
        155 => Op::JumpIfTrueKeep(r.u32()?),
        156 => Op::JumpIfNotNullishKeep(r.u32()?),
        157 => Op::JumpIfNullish(r.u32()?),
        158 => Op::JumpIfNullish2(r.u32()?),
        159 => Op::JumpIfNotUndef(r.u32()?),
        160 => Op::Case(r.u32()?),
        161 => Op::Throw,
        162 => Op::Return,
        163 => Op::SetRet,
        164 => Op::GetRet,
        165 => Op::ReturnRet,
        166 => Op::PushCatch(r.u32()?),
        167 => Op::PushFinally(r.u32()?),
        168 => Op::PushIterClose,
        169 => Op::PopHandler,
        170 => Op::EndFinally,
        171 => Op::IfKind { k: r.u32()?, target: r.u32()? },
        172 => Op::NewDisposeCapability,
        173 => Op::AddDisposable(r.bool()?),
        174 => Op::DisposeSetError,
        175 => Op::DisposeAll,
        176 => Op::DisposeStep,
        177 => Op::DisposeFinish,
        178 => Op::ThrowError { kind: r.u8()?, msg: r.u32()? },
        179 => Op::GetIter,
        180 => Op::GetAsyncIter,
        181 => Op::IterNext(r.u32()?),
        182 => Op::IterValue,
        183 => Op::IterRest,
        184 => Op::IterClose,
        185 => Op::AsyncIterNext,
        186 => Op::AsyncIterValue(r.u32()?),
        187 => Op::AsyncIterClose,
        188 => Op::ForInStart,
        189 => Op::ForInNext(r.u32()?),
        190 => Op::GenStart,
        191 => Op::Yield(r.u32()?),
        192 => Op::YieldStar(r.u32()?),
        193 => Op::Await,
        194 => Op::AsyncDelegateCall { mode: r.u8()?, target: r.u32()? },
        195 => Op::DelegateResult(r.u32()?),
        196 => Op::NewObjectShape(r.u32()?),
        197 => Op::ClosureCap { func: r.u32()?, reg: r.u16()? },
        198 => Op::GetCaptured(r.u32()?),
        199 => Op::WithDelete { hops: r.u16()?, name: r.u32()?, target: r.u32()? },
        200 => Op::DeclEvalVar { hops: r.u16()?, name: r.u32()? },
        201 => Op::InitEvalVar { hops: r.u16()?, name: r.u32()? },
        202 => Op::RequireObjCoercibleAt(r.u8()?),
        203 => Op::WithResolve { hops: r.u16()?, name: r.u32()?, target: r.u32()? },
        204 => Op::WithGetRef { name: r.u32()?, target: r.u32()? },
        205 => Op::WithPutRef { name: r.u32()?, target: r.u32()? },
        206 => Op::DynamicImportSource,
        207 => Op::Debugger,
        _ => return None,
    })
}

impl FuncTemplate {
    fn write(&self, w: &mut BcWriter) {
        w.u32(self.ops.len() as u32);
        for &op in &self.ops {
            write_op(w, op);
        }
        w.u32(self.param_slots.len() as u32);
        for &s in &self.param_slots {
            w.u16(s);
        }
        w.u32(self.entry_pc as u32);
        let flags = (self.needs_args as u8)
            | ((self.env_local as u8) << 1)
            | ((self.no_env as u8) << 2)
            | ((self.strict as u8) << 3)
            | ((self.is_async as u8) << 4)
            | ((self.is_generator as u8) << 5)
            | ((self.eval_code as u8) << 6);
        w.u8(flags);
        w.u8(match self.kind {
            FuncKind::Normal => 0,
            FuncKind::Arrow => 1,
            FuncKind::Method => 2,
            FuncKind::Getter => 3,
            FuncKind::Setter => 4,
            FuncKind::ClassCtor => 5,
            FuncKind::DerivedCtor => 6,
        });
        w.u32(self.ic_names.len() as u32);
        for &a in &self.ic_names {
            w.u32(a);
        }
        w.u32(self.aux.len() as u32);
        for &x in &self.aux {
            w.u32(x);
        }
        w.u32(self.consts.len() as u32);
        for c in &self.consts {
            match c {
                ConstTemplate::Undefined => w.u8(0),
                ConstTemplate::Null => w.u8(1),
                ConstTemplate::Bool(b) => { w.u8(2); w.bool(*b); }
                ConstTemplate::Number(bits) => { w.u8(3); w.u64(*bits); }
                ConstTemplate::String(u) => { w.u8(4); w.u16_str(u); }
                ConstTemplate::BigInt(s) => { w.u8(5); w.str(s); }
            }
        }
        w.u32(self.funcs.len() as u32);
        for f in &self.funcs {
            f.write(w);
        }
        w.u32(self.templates.len() as u32);
        for t in &self.templates {
            w.u32(t.cooked.len() as u32);
            for c in &t.cooked {
                match c {
                    None => w.u8(0),
                    Some(u) => { w.u8(1); w.u16_str(u); }
                }
            }
            w.u32(t.raw.len() as u32);
            for u in &t.raw {
                w.u16_str(u);
            }
        }
        w.u32(self.regexes.len() as u32);
        for (a, b) in &self.regexes {
            w.u16_str(a);
            w.u16_str(b);
        }
        w.u32(self.name);
        w.u32(self.nslots);
        w.u32(self.nregs);
        w.u32(self.length);
        w.u32(self.src_start);
        w.u32(self.src_end);
        w.u32(self.lines.len() as u32);
        for &(pc, pos) in &self.lines {
            w.u32(pc);
            w.u32(pos);
        }
        w.u32(self.local_names.len() as u32);
        for &(a, slot) in &self.local_names {
            w.u32(a);
            w.u16(slot);
        }
        w.u32(self.global_vars.len() as u32);
        for &a in &self.global_vars {
            w.u32(a);
        }
        w.u32(self.global_lex.len() as u32);
        for &(a, c) in &self.global_lex {
            w.u32(a);
            w.bool(c);
        }
        w.u32(self.arg_map.len() as u32);
        for &s in &self.arg_map {
            w.u16(s);
        }
        w.u32(self.global_fns.len() as u32);
        for &a in &self.global_fns {
            w.u32(a);
        }
        w.u32(self.global_annex_b.len() as u32);
        for &a in &self.global_annex_b {
            w.u32(a);
        }
        w.u32(self.eval_scopes.len() as u32);
        for s in &self.eval_scopes {
            w.bool(s.strict);
            w.bool(s.in_function);
            w.bool(s.allow_super_prop);
            w.bool(s.allow_super_call);
            w.bool(s.in_field_init);
            w.bool(s.in_param_expr);
            match s.var_env_level {
                None => w.u8(0),
                Some(v) => { w.u8(1); w.u16(v); }
            }
            w.u32(s.levels.len() as u32);
            for l in &s.levels {
                match l {
                    EvalLevelTemplate::With => w.u8(0),
                    EvalLevelTemplate::Env(v, ev) => {
                        w.u8(1);
                        w.bool(*ev);
                        w.u32(v.len() as u32);
                        for &(a, slot, k) in v {
                            w.u32(a);
                            w.u16(slot);
                            w.u8(k);
                        }
                    }
                }
            }
        }
        w.u32(self.call_names.len() as u32);
        for (pc, n) in &self.call_names {
            w.u32(*pc);
            w.str(n);
        }
        match &self.inferred_name {
            None => w.u8(0),
            Some(n) => { w.u8(1); w.str(n); }
        }
        w.u32(self.obj_shapes.len() as u32);
        for ks in &self.obj_shapes {
            w.u32(ks.len() as u32);
            for &a in ks {
                w.u32(a);
            }
        }
    }

    fn read(r: &mut BcReader<'_>) -> Option<Self> {
        let n_ops = r.u32()? as usize;
        let mut ops = Vec::with_capacity(n_ops);
        for _ in 0..n_ops {
            ops.push(read_op(r)?);
        }
        let n_ps = r.u32()? as usize;
        let mut param_slots = Vec::with_capacity(n_ps);
        for _ in 0..n_ps {
            param_slots.push(r.u16()?);
        }
        let entry_pc = r.u32()? as usize;
        let flags = r.u8()?;
        let kind = match r.u8()? {
            0 => FuncKind::Normal,
            1 => FuncKind::Arrow,
            2 => FuncKind::Method,
            3 => FuncKind::Getter,
            4 => FuncKind::Setter,
            5 => FuncKind::ClassCtor,
            6 => FuncKind::DerivedCtor,
            _ => return None,
        };
        let n_ics = r.u32()? as usize;
        let mut ic_names = Vec::with_capacity(n_ics);
        for _ in 0..n_ics {
            ic_names.push(r.u32()?);
        }
        let n_aux = r.u32()? as usize;
        let mut aux = Vec::with_capacity(n_aux);
        for _ in 0..n_aux {
            aux.push(r.u32()?);
        }
        let n_consts = r.u32()? as usize;
        let mut consts = Vec::with_capacity(n_consts);
        for _ in 0..n_consts {
            consts.push(match r.u8()? {
                0 => ConstTemplate::Undefined,
                1 => ConstTemplate::Null,
                2 => ConstTemplate::Bool(r.bool()?),
                3 => ConstTemplate::Number(r.u64()?),
                4 => ConstTemplate::String(r.u16_str()?),
                5 => ConstTemplate::BigInt(r.str()?),
                _ => return None,
            });
        }
        let n_funcs = r.u32()? as usize;
        let mut funcs = Vec::with_capacity(n_funcs);
        for _ in 0..n_funcs {
            funcs.push(FuncTemplate::read(r)?);
        }
        let n_tpls = r.u32()? as usize;
        let mut templates = Vec::with_capacity(n_tpls);
        for _ in 0..n_tpls {
            let n_cooked = r.u32()? as usize;
            let mut cooked = Vec::with_capacity(n_cooked);
            for _ in 0..n_cooked {
                cooked.push(match r.u8()? {
                    0 => None,
                    1 => Some(r.u16_str()?),
                    _ => return None,
                });
            }
            let n_raw = r.u32()? as usize;
            let mut raw = Vec::with_capacity(n_raw);
            for _ in 0..n_raw {
                raw.push(r.u16_str()?);
            }
            templates.push(TemplateSiteTemplate { cooked, raw });
        }
        let n_rx = r.u32()? as usize;
        let mut regexes = Vec::with_capacity(n_rx);
        for _ in 0..n_rx {
            regexes.push((r.u16_str()?, r.u16_str()?));
        }
        let name = r.u32()?;
        let nslots = r.u32()?;
        let nregs = r.u32()?;
        let length = r.u32()?;
        let src_start = r.u32()?;
        let src_end = r.u32()?;
        let n_lines = r.u32()? as usize;
        let mut lines = Vec::with_capacity(n_lines);
        for _ in 0..n_lines {
            lines.push((r.u32()?, r.u32()?));
        }
        let n_ln = r.u32()? as usize;
        let mut local_names = Vec::with_capacity(n_ln);
        for _ in 0..n_ln {
            local_names.push((r.u32()?, r.u16()?));
        }
        let n_gv = r.u32()? as usize;
        let mut global_vars = Vec::with_capacity(n_gv);
        for _ in 0..n_gv {
            global_vars.push(r.u32()?);
        }
        let n_gl = r.u32()? as usize;
        let mut global_lex = Vec::with_capacity(n_gl);
        for _ in 0..n_gl {
            global_lex.push((r.u32()?, r.bool()?));
        }
        let n_am = r.u32()? as usize;
        let mut arg_map = Vec::with_capacity(n_am);
        for _ in 0..n_am {
            arg_map.push(r.u16()?);
        }
        let n_gf = r.u32()? as usize;
        let mut global_fns = Vec::with_capacity(n_gf);
        for _ in 0..n_gf {
            global_fns.push(r.u32()?);
        }
        let n_gab = r.u32()? as usize;
        let mut global_annex_b = Vec::with_capacity(n_gab);
        for _ in 0..n_gab {
            global_annex_b.push(r.u32()?);
        }
        let n_es = r.u32()? as usize;
        let mut eval_scopes = Vec::with_capacity(n_es);
        for _ in 0..n_es {
            let strict = r.bool()?;
            let in_function = r.bool()?;
            let allow_super_prop = r.bool()?;
            let allow_super_call = r.bool()?;
            let in_field_init = r.bool()?;
            let in_param_expr = r.bool()?;
            let var_env_level = match r.u8()? {
                0 => None,
                1 => Some(r.u16()?),
                _ => return None,
            };
            let n_lv = r.u32()? as usize;
            let mut levels = Vec::with_capacity(n_lv);
            for _ in 0..n_lv {
                levels.push(match r.u8()? {
                    0 => EvalLevelTemplate::With,
                    1 => {
                        let ev = r.bool()?;
                        let n_v = r.u32()? as usize;
                        let mut v = Vec::with_capacity(n_v);
                        for _ in 0..n_v {
                            v.push((r.u32()?, r.u16()?, r.u8()?));
                        }
                        EvalLevelTemplate::Env(v, ev)
                    }
                    _ => return None,
                });
            }
            eval_scopes.push(EvalScopeTemplate { levels, strict, in_function, allow_super_prop, allow_super_call, in_field_init, in_param_expr, var_env_level });
        }
        let n_cn = r.u32()? as usize;
        let mut call_names = Vec::with_capacity(n_cn);
        for _ in 0..n_cn {
            call_names.push((r.u32()?, r.str()?));
        }
        let inferred_name = match r.u8()? {
            0 => None,
            1 => Some(r.str()?),
            _ => return None,
        };
        let n_shapes = r.u32()? as usize;
        let mut obj_shapes = Vec::with_capacity(n_shapes);
        for _ in 0..n_shapes {
            let n_ks = r.u32()? as usize;
            let mut ks = Vec::with_capacity(n_ks);
            for _ in 0..n_ks {
                ks.push(r.u32()?);
            }
            obj_shapes.push(ks);
        }
        Some(FuncTemplate {
            ops,
            param_slots,
            entry_pc,
            needs_args: flags & 1 != 0,
            env_local: flags & 2 != 0,
            no_env: flags & 4 != 0,
            strict: flags & 8 != 0,
            is_async: flags & 16 != 0,
            is_generator: flags & 32 != 0,
            eval_code: flags & 64 != 0,
            ic_names,
            aux,
            consts,
            funcs,
            templates,
            regexes,
            name,
            nslots,
            nregs,
            length,
            kind,
            src_start,
            src_end,
            lines,
            local_names,
            global_vars,
            global_lex,
            arg_map,
            global_fns,
            global_annex_b,
            eval_scopes,
            call_names,
            inferred_name,
            obj_shapes,
        })
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn eval_cached_remaps_atoms_and_roundtrips_bytes() {
        let src = r#"
            let total = 0;
            const customObj = { alphaProp: 10, betaProp: 20 };
            class Boxed {
                #secret = 7;
                constructor(v) { this.val = v + this.#secret; }
                add(x) { return this.val + x; }
            }
            for (let i = 0; i < 5; i++) {
                total += customObj.alphaProp + customObj.betaProp;
            }
            const b = new Boxed(total);
            const tag = (s, x) => s[0] + x + s[1];
            const re = /foo(\d+)/;
            const big = 100000000000000000000n + 23n;
            tag`res=${b.add(3)}:` + re.exec('foo42')[1] + ':' + big.toString();
        "#;
        let key = script_cache_key("test_cache.js", src);
        let tpl = compile_to_template(src, "test_cache.js").expect("compile template");
        let fp = (1234, 5678, 9);
        let bytes = tpl.to_bytes(key, src.len() as u64, fp);
        let decoded = ScriptTemplate::from_bytes(&bytes, key, src.len() as u64, fp).expect("decode template");

        // Run in a Runtime whose interner has been polluted with many extra atoms first,
        // proving atom remapping works regardless of prior interner state.
        let mut rt = Runtime::new();
        rt.eval("var zzz_pre1 = 1, zzz_pre2 = 2, zzz_pre3 = { zzz_prop: 3 };", "pre.js").unwrap();
        let src_rc = get_or_build_source(key, "test_cache.js", src);
        let code = decoded.instantiate(&mut rt.interner, src_rc);
        let env = rt.heap.alloc_env(Some(rt.global_env), code.nslots as usize);
        let reg_base = rt.heap.reg_stack.len() as u32;
        if code.nregs > 0 {
            rt.heap.reg_stack.resize(rt.heap.reg_stack.len() + code.nregs as usize, None);
        }
        let frame_base = rt.heap.val_stack.len() as u32;
        let handler_base = rt.heap.handler_stack.len() as u32;
        let base = rt.frames.len();
        rt.frames.push(Frame {
            code, pc: 0, frame_base, arg_base: frame_base, argc: 0, stack_base: frame_base,
            reg_base, handler_base, env, func: None,
            this: Value::Object(rt.global), new_target: Value::Undefined,
            ret: Value::Undefined, is_construct: false, gen_obj: None,
            in_delegate: false, realm: rt.realm, caller_realm: rt.realm,
        });
        let v = rt.run(base).expect("run decoded");
        assert_eq!(v.as_string().as_deref(), Some("res=160:42:100000000000000000023"));

        // Also test Runtime::eval_cached directly (both miss and in-memory hit).
        let mut rt2 = Runtime::new();
        rt2.eval("var different_atoms_1 = 9, different_atoms_2 = 8;", "pre2.js").unwrap();
        let v2 = rt2.eval_cached(src, "test_cache_direct.js", None).unwrap();
        assert_eq!(v2.as_string().as_deref(), Some("res=160:42:100000000000000000023"));
        let mut rt3 = Runtime::new();
        let v3 = rt3.eval_cached(src, "test_cache_direct.js", None).unwrap();
        assert_eq!(v3.as_string().as_deref(), Some("res=160:42:100000000000000000023"));
    }
}
