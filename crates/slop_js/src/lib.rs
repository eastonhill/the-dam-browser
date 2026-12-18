//! `slop_js`: an ECMAScript engine written from scratch for SlopBrowse.
//!
//! Source text goes through a spec-style lexer (`lexer`) and recursive-descent
//! parser (`parser`, producing `ast`), is compiled to bytecode (`compiler`,
//! `bytecode`) and run by a stack VM (`interp`). Objects live in a heap of
//! index-addressed cells (`heap`) reclaimed by a mark-and-sweep collector
//! (`gc`). The standard library is in `builtins`, regular expressions in
//! `regex`.
//!
//! # Embedding
//!
//! ```
//! use slop_js::{Runtime, Value};
//! use std::cell::RefCell;
//! use std::rc::Rc;
//!
//! let mut rt = Runtime::new();
//!
//! // Evaluate a script; the completion value comes back.
//! let v = rt.eval("var n = 0; function inc(by) { n += by; return n } inc(2) * 21", "demo.js").unwrap();
//! assert_eq!(v.as_number(), Some(42.0));
//!
//! // Native functions are Rust closures and may capture host state.
//! let log: Rc<RefCell<Vec<String>>> = Rc::default();
//! let sink = log.clone();
//! let print = rt.new_function("print", 1, move |rt, _this, args| {
//!     let line = args.iter().map(|a| rt.to_string(a)).collect::<Vec<_>>().join(" ");
//!     sink.borrow_mut().push(line);
//!     Ok(Value::Undefined)
//! });
//! let global = rt.global();
//! rt.set(&global, "print", print).unwrap();
//! rt.eval("print('hello', 1 + 1)", "demo.js").unwrap();
//! assert_eq!(log.borrow()[0], "hello 2");
//!
//! // Call back into script.
//! let inc = rt.get(&global, "inc").unwrap();
//! let r = rt.call(&inc, &Value::Undefined, &[Value::Number(5.0)]).unwrap();
//! assert_eq!(r.as_number(), Some(7.0));
//!
//! // Errors carry message and position.
//! let err = rt.eval("null.x", "bad.js").unwrap_err();
//! assert_eq!(err.name, "TypeError");
//! assert_eq!(err.line, 1);
//!
//! // Promise reactions run when the host says so.
//! rt.eval("Promise.resolve(1).then(v => print('then', v))", "demo.js").unwrap();
//! assert!(rt.has_pending_jobs());
//! rt.run_jobs();
//! assert_eq!(log.borrow()[1], "then 1");
//! ```
//!
//! # Garbage collection and rooting
//!
//! Objects are referred to by [`Value::Object`] handles, which are plain
//! indices: holding one in Rust does not by itself keep the object alive.
//! The collector runs only *inside* script execution (at loop back-edges and
//! calls, once enough has been allocated) and in [`Runtime::gc`]. What it
//! treats as live:
//!
//! - everything reachable from the global object, running code, the job queue,
//!   and values registered with [`Runtime::root`];
//! - **inside a native function**: its `this` and arguments, and every value
//!   the function obtained from the runtime (created objects, results of
//!   `get`/`call`/...), until the native function returns;
//! - **at host level** (outside any native function): every value obtained
//!   from the runtime, until the next [`Runtime::run_jobs`] call, which is the
//!   end-of-task checkpoint and releases these temporaries.
//!
//! So: anything Rust code keeps *across tasks* (event listeners, timer
//! callbacks, wrapper caches keyed by DOM node id) or captures in a native
//! closure must be rooted with [`Runtime::root`] and released with
//! [`Runtime::unroot`], unless it is also reachable from script (for example
//! stored in a property of a rooted or global object). A stale handle is never
//! memory-unsafe; it merely refers to a dead (empty) or recycled object.
//!
//! # Limits
//!
//! JS recursion is bounded (RangeError "Maximum call stack size exceeded").
//! [`Runtime::set_budget`], [`Runtime::set_time_limit`] and
//! [`Runtime::interrupt_handle`] stop runaway scripts with an uncatchable
//! termination, reported as [`JsError::terminated`].
//!
//! # Modules
//!
//! [`Runtime::set_module_loader`] installs the host's loader;
//! [`Runtime::run_module`] and [`Runtime::import_module`] run a module graph,
//! and `import()` works from scripts and modules alike. Top-level `await` is
//! supported (asynchronous sibling modules run one after the other).
//!
//! Not implemented: direct `eval` (eval always runs in the global scope), `Intl`, tail calls. Proxy
//! invariants are not enforced; `WeakMap`/`WeakSet`/`WeakRef` hold strongly;
//! the local time zone is UTC.

mod api;
pub mod ast;
pub mod bigint;
mod builtins;
pub mod fxhash;
pub mod bytecode;
pub mod compiler;
pub mod debug;
mod gc;
pub mod heap;
pub mod interner;
pub mod interp;
#[cfg(target_arch = "x86_64")]
pub(crate) mod jit;
pub mod lexer;
mod module;
pub mod normalize;
mod normalize_tables;
pub mod numconv;
pub mod ops;
pub mod parser;
pub mod regex;
pub mod sampler;
pub mod timezone;
pub mod value;

/// Shared Data Blocks: the memory of SharedArrayBuffers (re-exported so
/// that hosts can hand blocks between agents).
pub use slop_shmem;
pub use api::{JsError, ObjectShape, RootId};
pub use debug::{Breakpoint, CallFrameInfo, DebugAction, LocalVar, PauseEvent, PauseReason, ScriptRecord};
pub use module::{ModuleLoader, ModuleRequester, ModuleSourceCompiler, scan_imports};
pub use heap::HostHooks;
pub use interp::{ConsoleLevel, Runtime, set_max_native_depth};

/// With `SLOP_DEBUG_JIT_BAILS` set, the compiled code's bail-outs on this
/// thread by instruction (empty without a JIT).
pub fn jit_bail_report() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        jit::bail_report()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        String::new()
    }
}
/// Overrides `SLOP_NO_JIT` / `SLOP_JIT_THRESHOLD` in this process:
/// `Some((enabled, threshold))`, or `None` for the environment's settings.
/// For testing (the differential fuzzer); takes effect for code compiled
/// afterwards, so switch between runtimes. No effect without a JIT.
pub fn set_jit_config_override(c: Option<(bool, u32)>) {
    #[cfg(target_arch = "x86_64")]
    jit::set_config_override(c);
    #[cfg(not(target_arch = "x86_64"))]
    let _ = c;
}
pub use value::{JsStr, ObjId, PropertyKey, Symbol, Value};
