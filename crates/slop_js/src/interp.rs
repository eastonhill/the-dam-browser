//! The virtual machine: runtime state, call frames, the bytecode loop,
//! calls/construction, exceptions, generators and async functions.
//!
//! JS-to-JS calls push a `Frame` and stay in the same loop; only native
//! functions calling back into JS nest `run` on the Rust stack (bounded by
//! `MAX_NATIVE_DEPTH`).

use crate::ast::FuncKind;
use crate::bytecode::{FuncProto, Op, REG_FLAG, Source, UNMAPPED};
use crate::compiler::{self, ScriptKind};
use crate::heap::*;
use crate::interner::{Interner, atoms, sym};
use crate::lexer::SyntaxError;
use crate::numconv;
use crate::ops::{Hint, PropDesc};
use crate::parser::{self, ParseOptions};
use crate::value::{Atom, JsStr, ObjId, PropKey, Symbol, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_FRAMES: usize = 9000;
pub const MAX_NATIVE_DEPTH: u32 = 120;

static MAX_NATIVE_DEPTH_LIMIT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MAX_NATIVE_DEPTH);

/// Raise (or lower) the nested native↔JS re-entry depth limit. Hosts that run
/// scripts on a large thread stack (such as SlopBrowse's 256 MB script stack)
/// raise this so deeply recursive libraries using native array callbacks (e.g.
/// AJV's `Array.prototype.reduce` AST walks) do not prematurely throw
/// `RangeError: Maximum call stack size exceeded`.
pub fn set_max_native_depth(depth: u32) {
    MAX_NATIVE_DEPTH_LIMIT.store(depth.max(1), std::sync::atomic::Ordering::Relaxed);
}

#[inline]
pub(crate) fn max_native_depth() -> u32 {
    MAX_NATIVE_DEPTH_LIMIT.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ErrKind {
    Error = 0,
    Type = 1,
    Range = 2,
    Syntax = 3,
    Reference = 4,
    Eval = 5,
    Uri = 6,
    Aggregate = 7,
}

macro_rules! intrinsics {
    ($($name:ident),* $(,)?) => {
        /// Well-known objects the engine needs direct access to.
        #[derive(Clone, Default)]
        pub struct Intrinsics {
            $(pub $name: ObjId,)*
            pub error_protos: [ObjId; 8],
            pub typed_protos: [ObjId; 12],
            pub typed_ctors: [ObjId; 12],
            /// RegExp.prototype's `flags` getter and the flag getters it reads.
            pub regexp_flag_getters: [ObjId; 9],
        }
        impl Intrinsics {
            pub fn each(&self, mut f: impl FnMut(ObjId)) {
                $(f(self.$name);)*
                for o in self.error_protos { f(o); }
                for o in self.typed_protos { f(o); }
                for o in self.typed_ctors { f(o); }
                for o in self.regexp_flag_getters { f(o); }
            }
        }
    };
}

impl Default for ObjId {
    fn default() -> ObjId {
        ObjId(0)
    }
}

intrinsics! {
    object_proto, function_proto, array_proto, string_proto, number_proto, boolean_proto, symbol_proto,
    iterator_proto, async_iterator_proto, array_iter_proto, string_iter_proto, map_iter_proto, set_iter_proto,
    regexp_string_iter_proto, generator_proto, async_generator_proto, generator_fn_proto, async_fn_proto,
    async_generator_fn_proto, promise_proto, promise_ctor, regexp_proto, regexp_ctor, date_proto, map_proto,
    set_proto, weakmap_proto, weakset_proto, array_ctor, object_ctor, has_instance, array_values, array_iter_next,
    string_iter_next, map_iter_next, set_iter_next, map_entries_fn, set_values_fn, string_iter_fn,
    arraybuffer_proto, typed_array_proto, typed_array_ctor, dataview_proto, async_from_sync_proto, regexp_exec,
    promise_then, promise_resolve_fn, throw_type_error, bigint_proto, iterator_helper_proto, wrap_for_valid_iter_proto,
    error_ctor, suppressed_error_proto, typed_length_getter, eval_fn, sab_proto,
    regexp_test, regexp_sym_match, regexp_sym_replace, string_match, string_replace,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum HKind {
    Catch,
    Finally,
    IterClose,
}

#[derive(Copy, Clone)]
pub struct HandlerRec {
    pub kind: HKind,
    pub pc: u32,
    pub stack_len: u32,
    pub env: EnvId,
}

/// `shape` of a global-variable inline cache that remembers a global lexical
/// binding rather than a property of the global object (no shape token has
/// this value: they are 1 or addresses).
const LEX_IC: usize = usize::MAX;

/// The global lexical bindings (top-level `let`, `const` and `class`): each
/// has a value (`None` while uninitialised) and whether it is constant.
/// They live in a vector, so that an inline cache can remember a binding by
/// its index; bindings are never removed.
#[derive(Clone, Default)]
pub(crate) struct GlobalLex {
    index: crate::fxhash::FxHashMap<Atom, u32>,
    slots: Vec<(Option<Value>, bool)>,
}

impl GlobalLex {
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
    pub(crate) fn contains_key(&self, name: &Atom) -> bool {
        self.index.contains_key(name)
    }
    pub(crate) fn get(&self, name: &Atom) -> Option<&(Option<Value>, bool)> {
        self.index.get(name).map(|&i| &self.slots[i as usize])
    }
    pub(crate) fn get_mut(&mut self, name: &Atom) -> Option<&mut (Option<Value>, bool)> {
        self.index.get(name).map(|&i| &mut self.slots[i as usize])
    }
    pub(crate) fn insert(&mut self, name: Atom, binding: (Option<Value>, bool)) {
        match self.index.get(&name) {
            Some(&i) => self.slots[i as usize] = binding,
            None => {
                self.index.insert(name, self.slots.len() as u32);
                self.slots.push(binding);
            }
        }
    }
    pub(crate) fn values(&self) -> impl Iterator<Item = &(Option<Value>, bool)> {
        self.slots.iter()
    }
    /// The index of a binding, for an inline cache.
    pub(crate) fn index_of(&self, name: &Atom) -> Option<u32> {
        self.index.get(name).copied()
    }
    /// The value of the binding at `index`, if it is initialised.
    #[inline]
    pub(crate) fn value_at(&self, index: u32) -> Option<&Value> {
        self.slots.get(index as usize).and_then(|b| b.0.as_ref())
    }
}

pub struct Frame {
    pub code: Rc<FuncProto>,
    pub pc: usize,
    /// Start of this frame's slice on `Heap::val_stack` (truncation point on return/unwind).
    pub frame_base: u32,
    /// Start of this frame's arguments on `Heap::val_stack`.
    pub arg_base: u32,
    /// Number of arguments preserved on `Heap::val_stack` (0 unless `code.needs_args`).
    pub argc: u32,
    /// Start of this frame's operand stack on `Heap::val_stack`.
    pub stack_base: u32,
    /// Start of this frame's registers on `Heap::reg_stack`.
    pub reg_base: u32,
    /// Start of this frame's exception handlers on `Heap::handler_stack`.
    pub handler_base: u32,
    pub env: EnvId,
    pub func: Option<ObjId>,
    pub this: Value,
    pub new_target: Value,
    pub ret: Value,
    pub is_construct: bool,
    /// The generator / async driver object owning this frame.
    pub gen_obj: Option<ObjId>,
    pub in_delegate: bool,
    /// The realm the code runs in, and the one to go back to when the
    /// frame is left (returning, throwing, yielding or awaiting).
    pub realm: u16,
    pub caller_realm: u16,
}

/// Snapshot of a suspended generator or async function frame off the contiguous stacks.
pub struct SuspendedFrame {
    pub frame: Frame,
    pub stack: Vec<Value>,
    pub args: Vec<Value>,
    pub regs: Vec<Option<Value>>,
    pub handlers: Vec<HandlerRec>,
}

/// What a realm has of its own while another one is current (the current
/// realm's are the `Runtime` fields of the same names).
#[derive(Default)]
pub(crate) struct RealmState {
    pub(crate) global: ObjId,
    pub(crate) global_env: Option<EnvId>,
    pub(crate) global_lex: GlobalLex,
    pub(crate) intr: Intrinsics,
}

pub enum Job {
    Reaction { reaction: Reaction, arg: Value },
    Thenable { promise: ObjId, thenable: Value, then: Value },
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ConsoleLevel {
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

pub struct ThrowPos {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

/// A JavaScript realm with its heap. See the crate documentation.
/// What the sampling profiler found: by function, (description, self time, total time).
pub(crate) struct Profile {
    pub(crate) last: std::time::Instant,
    pub(crate) functions: std::collections::HashMap<usize, (String, std::time::Duration, std::time::Duration)>,
}

pub struct Runtime {
    pub(crate) heap: Heap,
    pub(crate) interner: Interner,
    pub(crate) frames: Vec<Frame>,
    pub(crate) temp_roots: Vec<ObjId>,
    /// WeakRef targets kept alive until the current job ends (the
    /// [[KeptAlive]] list, §9.12).
    pub(crate) kept_alive: Vec<ObjId>,
    pub(crate) roots: Vec<Option<Value>>,
    pub(crate) free_roots: Vec<u32>,
    pub(crate) global: ObjId,
    pub(crate) global_env: EnvId,
    pub(crate) global_lex: GlobalLex,
    /// Bumped whenever `global_lex` changes, so that global-variable inline
    /// caches notice a new lexical binding shadowing a global property.
    pub(crate) global_lex_gen: u32,
    pub(crate) intr: Intrinsics,
    pub(crate) jobs: VecDeque<Job>,
    pub(crate) native_depth: u32,
    pub(crate) api_depth: u32,
    pub(crate) steps_left: Option<u64>,
    pub(crate) deadline: Option<std::time::Instant>,
    pub(crate) tick: u32,
    pub(crate) terminated: bool,
    pub(crate) hit_stack_overflow: bool,
    /// The stack where script was terminated, for the error that reports it.
    pub(crate) terminated_at: String,
    pub(crate) terminated_reason: &'static str,
    /// The sampling profiler, when on (see [`Runtime::start_profiler`]).
    pub(crate) profile: Option<Box<Profile>>,
    pub(crate) interrupt: Arc<AtomicBool>,
    pub(crate) console_sink: Option<Box<dyn FnMut(ConsoleLevel, &str)>>,
    pub(crate) console_state: crate::debug::ConsoleState,
    pub(crate) debugger: Option<Box<crate::debug::DebuggerState>>,
    pub(crate) debug_pause_flag: Arc<AtomicBool>,
    pub(crate) scripts: Vec<crate::debug::ScriptRecord>,
    pub(crate) next_script_id: u32,
    pub(crate) cur_native: ObjId,
    /// The native calls in progress, outermost first: (function, receiver,
    /// a construct call, the number of JS frames when it was called), for
    /// stack traces.
    pub(crate) native_calls: Vec<(ObjId, Value, bool, usize)>,
    /// Name prefixes of scripts whose functions count as built-in: they print
    /// as `function f() { [native code] }` and stay out of stack traces, as
    /// a browser's own DOM bindings do (see `Runtime::set_native_sources`).
    pub(crate) native_source_prefixes: Vec<String>,
    /// Set while the host holds checkpoints back (HTML's "performing a
    /// microtask checkpoint" flag, for host code running inside a job):
    /// `microtask_checkpoint` then does not run later jobs early.
    pub(crate) performing_checkpoint: bool,
    /// HostGetCodeForEval: a function the host gives (see
    /// `Runtime::set_code_for_eval`) that turns a code-like object, such as
    /// a Trusted Types `TrustedScript`, into the source `eval` runs.
    pub(crate) code_for_eval: Option<crate::api::RootId>,
    /// HostEnsureCanCompileStrings: native CSP / Trusted Types check for
    /// `eval` and `Function` constructors without wrapping `window.eval`.
    pub(crate) ensure_can_compile: Option<crate::api::RootId>,
    pub(crate) new_target: Value,
    pub(crate) template_cache: HashMap<(usize, u32), ObjId>,
    pub(crate) small_ints: Rc<Vec<JsStr>>,
    pub(crate) char_strs: Rc<Vec<JsStr>>,
    pub(crate) rng: u64,
    pub(crate) yield_raw: bool,
    pub(crate) last_throw: Option<ThrowPos>,
    pub(crate) gc_enabled: bool,
    pub(crate) gc_count: u64,
    pub(crate) gc_min_threshold: usize,
    pub(crate) memory_limit: Option<usize>,
    /// Approximate live bytes found by the last collection.
    pub(crate) live_bytes: usize,
    pub(crate) str_alloc_mark: usize,
    pub(crate) max_str_len: usize,
    /// Rejected promises without handlers (for host-side reporting).
    pub(crate) unhandled: Vec<ObjId>,
    pub(crate) regex_cache: HashMap<(JsStr, JsStr), Rc<crate::regex::Regex>>,
    /// The last successful regular expression match: its input, the
    /// whole match and the first nine groups, and how many groups there
    /// were (for the legacy `RegExp.$1` ... properties).
    pub(crate) last_match: Option<(JsStr, [Option<(usize, usize)>; 10], usize)>,
    /// Cached `heap.proto_epoch` for which `RegExp.prototype`/`String.prototype` literal fast paths are intact.
    pub(crate) regexp_lit_ok_epoch: std::cell::Cell<u64>,
    /// Cached `heap.proto_epoch` for which `String.prototype.toLowerCase`/`toUpperCase` are untouched.
    pub(crate) string_case_ok_epoch: std::cell::Cell<u64>,
    /// The one object with the [[IsHTMLDDA]] internal slot (ECMA-262
    /// B.3.6), if the embedder named one: `document.all`. It converts to
    /// false, equals null and undefined loosely, and its typeof is "undefined".
    pub(crate) html_dda: Option<ObjId>,
    pub(crate) template_keepalive: Vec<Rc<FuncProto>>,
    /// Arrays currently being joined (cycle guard).
    pub(crate) join_stack: Vec<ObjId>,
    /// Empty vectors kept for reuse as frame operand stacks and argument lists,
    /// so that a JS-to-JS call does not have to allocate them.
    pub(crate) vec_pool: Vec<Vec<Value>>,
    pub(crate) reg_pool: Vec<Vec<Option<Value>>>,
    /// Shape of a fresh closure (`length`, `name`).
    pub(crate) fn_shape: Option<Rc<Shape>>,
    pub(crate) match_shape: Option<Rc<Shape>>,
    /// Loaded ES modules and the host's module loader.
    pub(crate) modules: crate::module::Modules,
    /// The current realm (an index into `realms`), and every realm's own
    /// state: the current one's slot is a placeholder while its state is
    /// in `global`, `global_env`, `global_lex` and `intr`.
    pub(crate) realm: u16,
    pub(crate) realms: Vec<RealmState>,
    /// The agent's [[CanBlock]]: whether `Atomics.wait` may suspend it
    /// (false for a window's main thread, HTML 8.1.2).
    pub(crate) can_block: bool,
    /// `Atomics.waitAsync` waiters of this agent, until they settle.
    pub(crate) async_waits: Vec<crate::builtins::atomics::AsyncWaitEntry>,
    /// Called (from any thread) when one of them is notified, to wake the
    /// host's event loop.
    pub(crate) async_wait_waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// `Vec::push` with the growth path out of line, so that the push itself is
/// always inlined into the interpreter loop (the plain `push` was not, and
/// its call showed up as a tenth of the time of number-crunching loops).
pub(crate) trait FastPush<T> {
    fn fpush(&mut self, v: T);
}

impl<T> FastPush<T> for Vec<T> {
    #[inline(always)]
    fn fpush(&mut self, v: T) {
        if self.len() == self.capacity() {
            grow_one(self);
        }
        let len = self.len();
        // SAFETY: there is spare capacity for one more element (ensured
        // above); writing it and bumping the length is what `push` does.
        unsafe {
            self.as_mut_ptr().add(len).write(v);
            self.set_len(len + 1);
        }
    }
}

#[cold]
#[inline(never)]
fn grow_one<T>(v: &mut Vec<T>) {
    v.reserve(v.capacity().max(8));
}

#[cold]
#[inline(never)]
fn grow_n<T>(v: &mut Vec<T>, n: usize) {
    v.reserve(v.capacity().max(n).max(8));
}

#[inline(always)]
fn push_regs(reg_stack: &mut Vec<Option<Value>>, n: usize) -> u32 {
    let base = reg_stack.len();
    if n == 0 {
        return base as u32;
    }
    if reg_stack.capacity() - base < n {
        grow_n(reg_stack, n);
    }
    // SAFETY: spare capacity for `n` elements is ensured above; every slot is
    // written before `set_len` exposes it.
    unsafe {
        let p = reg_stack.as_mut_ptr().add(base);
        for i in 0..n {
            p.add(i).write(None);
        }
        reg_stack.set_len(base + n);
    }
    base as u32
}

/// Pushes a copy of `v`. Building each variant in place lets the compiler
/// store it straight into the stack buffer instead of assembling the value
/// in a temporary and copying that (a store-forwarding stall in the hottest
/// instruction).
#[inline(always)]
fn push_clone(stack: &mut Vec<Value>, v: &Value) {
    match v {
        Value::Number(n) => push_num(stack, *n),
        Value::Object(o) => {
            if stack.len() == stack.capacity() {
                grow_one(stack);
            }
            // SAFETY: as in `push_num`.
            unsafe {
                crate::value::store::object(stack.as_mut_ptr().add(stack.len()), *o);
                stack.set_len(stack.len() + 1);
            }
        }
        Value::Undefined => stack.fpush(Value::Undefined),
        Value::Bool(b) => stack.fpush(Value::Bool(*b)),
        other => stack.fpush(other.clone()),
    }
}

/// The right operand of a register fast path, if it is a number.
#[inline(always)]
fn fast_right(rb: usize, code: &FuncProto, regs: &[Option<Value>], op: &Op) -> Option<f64> {
    match *op {
        Op::CmpRR { b, .. } | Op::ArithRR { b, .. } | Op::CmpTR { b } | Op::ArithTR { b } => match regs.get(rb + b as usize) {
            Some(Some(Value::Number(y))) => Some(*y),
            _ => None,
        },
        Op::CmpRI { imm, .. } | Op::ArithRI { imm, .. } | Op::CmpTI { imm } | Op::ArithTI { imm } => Some(imm as f64),
        Op::CmpRK { k, .. } | Op::ArithRK { k, .. } | Op::CmpTK { k } | Op::ArithTK { k } => match code.consts.get(k as usize) {
            Some(Value::Number(y)) => Some(*y),
            _ => None,
        },
        _ => None,
    }
}

/// The rest of a comparison fast path: `x` and `y` are the operands, which
/// take `skip` instructions (2: both from registers or constants; 1: `x` is
/// the top of the stack, a number). Compares as the `JumpIfNotCmp` after
/// them says and jumps; does nothing if that is not what follows.
#[inline(always)]
fn fast_cmp(ops_ptr: *const Op, ops_len: usize, pc: &mut usize, stack: &mut Vec<Value>, x: f64, y: f64, skip: usize) {
    let idx = *pc + skip;
    if idx < ops_len {
        if let Op::JumpIfNotCmp { cmp, target } = unsafe { *ops_ptr.add(idx) } {
            let r = match cmp {
                0 => x < y,
                1 => x > y,
                2 => x <= y,
                3 => x >= y,
                4 => x == y,
                _ => x != y,
            };
            if skip == 1 {
                // SAFETY: the top of the stack is a number (the caller read it).
                unsafe { stack.set_len(stack.len() - 1) };
            }
            *pc = if r { idx + 1 } else { target as usize };
        }
    }
}

/// The rest of an arithmetic fast path (see `fast_cmp` for the arguments):
/// the result of the operation after the operands goes to the register a
/// following store names, or on the stack.
#[inline(always)]
fn fast_store(
    ops_ptr: *const Op,
    ops_len: usize,
    pc: &mut usize,
    rb: usize,
    sb: usize,
    stack: &mut Vec<Value>,
    regs: &mut [Option<Value>],
    x: f64,
    y: f64,
    skip: usize,
) {
    let idx = *pc + skip;
    if idx >= ops_len {
        return;
    }
    let Some(r) = crate::bytecode::fast_arith(unsafe { &*ops_ptr.add(idx) }, x, y) else { return };
    // `d = a + b`: straight to the register (one that is initialised, if
    // the store checks that).
    let dest = if idx + 1 < ops_len {
        match unsafe { *ops_ptr.add(idx + 1) } {
            Op::SetReg(d) => regs.get_mut(rb + d as usize),
            Op::SetRegChecked { slot: d, .. } => regs.get_mut(rb + d as usize).filter(|s| s.is_some()),
            _ => None,
        }
    } else {
        None
    };
    match dest {
        Some(slot) => {
            if matches!(slot, Some(Value::Number(_)) | None) {
                // SAFETY: the register holds a number or nothing (nothing to
                // drop); a `Some` slot has the value's layout.
                unsafe { crate::value::store::number(slot as *mut Option<Value> as *mut Value, r) };
            } else {
                *slot = Some(Value::Number(r));
            }
            if skip == 1 {
                // SAFETY: the top of the stack is a number.
                unsafe { stack.set_len(stack.len() - 1) };
            }
            *pc = idx + 2;
        }
        None => {
            *pc = idx + 1;
            if skip == 1 {
                let top = stack.len() - 1;
                // SAFETY: the top of the stack is a number, replaced by one.
                unsafe { crate::value::store::number(stack.as_mut_ptr().add(top), r) };
            } else {
                push_num_or_fuse_add(ops_ptr, ops_len, pc, rb, sb, stack, regs, r);
            }
        }
    }
}

/// Pushes a numeric property result, or fuses with an immediately following `Op::Add`
/// (and optional `Op::SetReg`/`Op::SetRegChecked`) when the top of the stack is a number.
#[inline(always)]
fn push_num_or_fuse_add(
    ops_ptr: *const Op,
    ops_len: usize,
    pc: &mut usize,
    rb: usize,
    sb: usize,
    val_stack: &mut Vec<Value>,
    reg_stack: &mut [Option<Value>],
    num: f64,
) {
    if *pc < ops_len && matches!(unsafe { *ops_ptr.add(*pc) }, Op::Add) && val_stack.len() > sb {
        let top = val_stack.len() - 1;
        if let &Value::Number(lhs) = unsafe { val_stack.get_unchecked(top) } {
            let sum = lhs + num;
            let next_pc = *pc + 1;
            if next_pc < ops_len {
                match unsafe { *ops_ptr.add(next_pc) } {
                    Op::SetReg(d) => {
                        if let Some(slot @ (Some(Value::Number(_)) | None)) = reg_stack.get_mut(rb + d as usize) {
                            unsafe {
                                crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                val_stack.set_len(top);
                            }
                            *pc = next_pc + 1;
                            return;
                        }
                    }
                    Op::SetRegChecked { slot: d, .. } => {
                        if let Some(slot @ Some(Value::Number(_))) = reg_stack.get_mut(rb + d as usize) {
                            unsafe {
                                crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                val_stack.set_len(top);
                            }
                            *pc = next_pc + 1;
                            return;
                        }
                    }
                    _ => {}
                }
            }
            unsafe { crate::value::store::number(val_stack.as_mut_ptr().add(top), sum) };
            *pc = next_pc;
            return;
        }
    }
    push_num(val_stack, num);
}

/// Replaces `val_stack[top_idx]` (which holds an `Object`, non-dropping) with `num`, or fuses
/// with a following `Op::Add` (and optional `SetReg`/`SetRegChecked`) when `val_stack[top_idx - 1]` is a number.
#[inline(always)]
fn replace_obj_num_or_fuse_add(
    ops_ptr: *const Op,
    ops_len: usize,
    pc: &mut usize,
    rb: usize,
    sb: usize,
    val_stack: &mut Vec<Value>,
    reg_stack: &mut [Option<Value>],
    top_idx: usize,
    num: f64,
) {
    if *pc < ops_len && matches!(unsafe { *ops_ptr.add(*pc) }, Op::Add) && top_idx > sb {
        let lhs_idx = top_idx - 1;
        if let &Value::Number(lhs) = unsafe { val_stack.get_unchecked(lhs_idx) } {
            let sum = lhs + num;
            let next_pc = *pc + 1;
            if next_pc < ops_len {
                match unsafe { *ops_ptr.add(next_pc) } {
                    Op::SetReg(d) => {
                        if let Some(slot @ (Some(Value::Number(_)) | None)) = reg_stack.get_mut(rb + d as usize) {
                            unsafe {
                                crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                val_stack.set_len(lhs_idx);
                            }
                            *pc = next_pc + 1;
                            return;
                        }
                    }
                    Op::SetRegChecked { slot: d, .. } => {
                        if let Some(slot @ Some(Value::Number(_))) = reg_stack.get_mut(rb + d as usize) {
                            unsafe {
                                crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                val_stack.set_len(lhs_idx);
                            }
                            *pc = next_pc + 1;
                            return;
                        }
                    }
                    _ => {}
                }
            }
            unsafe {
                crate::value::store::number(val_stack.as_mut_ptr().add(lhs_idx), sum);
                val_stack.set_len(top_idx);
            }
            *pc = next_pc;
            return;
        }
    }
    unsafe { crate::value::store::number(val_stack.as_mut_ptr().add(top_idx), num) };
}

/// Pushes a number with one 16-byte store (see `value::store`).
#[inline(always)]
fn push_num(stack: &mut Vec<Value>, x: f64) {
    if stack.len() == stack.capacity() {
        grow_one(stack);
    }
    // SAFETY: there is spare capacity for one more element (ensured above),
    // and the slot past the length is uninitialised.
    unsafe {
        crate::value::store::number(stack.as_mut_ptr().add(stack.len()), x);
        stack.set_len(stack.len() + 1);
    }
}

#[inline(always)]
fn num_op(a: f64, b: f64, op: Op) -> f64 {
    match op {
        Op::Sub => a - b,
        Op::Mul => a * b,
        Op::Div => a / b,
        Op::Mod => js_mod(a, b),
        Op::Exp => js_pow(a, b),
        _ => f64::NAN,
    }
}

#[inline(always)]
pub fn js_mod(a: f64, b: f64) -> f64 {
    let ai = a as u32;
    let bi = b as u32;
    if bi != 0 && (a.to_bits() >> 63) == 0 && (ai as f64) == a && (bi as f64) == b {
        return (ai % bi) as f64;
    }
    js_mod_slow(a, b)
}

#[cold]
#[inline(never)]
fn js_mod_slow(a: f64, b: f64) -> f64 {
    if b.is_infinite() && a.is_finite() {
        return a;
    }
    let r = a % b;
    if r == 0.0 && a.is_sign_negative() { -0.0 } else { r }
}

pub fn js_pow(a: f64, b: f64) -> f64 {
    if b.is_nan() {
        return f64::NAN;
    }
    if b == 0.0 {
        return 1.0;
    }
    if (a == 1.0 || a == -1.0) && b.is_infinite() {
        return f64::NAN;
    }
    a.powf(b)
}

impl Runtime {
    // ---- allocation and rooting ----

    /// Allocates an object; it stays alive at least until the current native
    /// call (or host-level scope) ends.
    pub(crate) fn alloc(&mut self, o: Object) -> ObjId {
        let id = self.heap.alloc(o);
        self.temp_roots.fpush(id);
        id
    }
    #[inline]
    pub(crate) fn keep(&mut self, v: &Value) {
        if let Value::Object(o) = v {
            self.temp_roots.fpush(*o);
        }
    }
    pub(crate) fn new_plain_object(&mut self) -> ObjId {
        let p = self.intr.object_proto;
        self.alloc(Object::new(Some(p), Kind::Ordinary))
    }
    pub(crate) fn new_object_with_proto(&mut self, proto: Option<ObjId>) -> ObjId {
        self.alloc(Object::new(proto, Kind::Ordinary))
    }
    pub(crate) fn new_array_from(&mut self, items: Vec<Value>) -> ObjId {
        let len = items.len() as u32;
        self.charge(items.len() * 16);
        let elems = items.into_iter().map(Some).collect();
        let p = self.intr.array_proto;
        self.alloc(Object::new(Some(p), Kind::Array(ArrayData { elems, len, len_writable: true, sparse: 0 })))
    }

    // ---- errors ----

    /// Charge the time since the last sample to the functions on the stack.
    fn sample(&mut self) {
        let Some(mut profile) = self.profile.take() else { return };
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(profile.last).min(std::time::Duration::from_millis(50));
        profile.last = now;
        let mut seen: Vec<usize> = Vec::new();
        for (depth, f) in self.frames.iter().rev().enumerate() {
            let key = Rc::as_ptr(&f.code) as usize;
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let entry = profile.functions.entry(key).or_insert_with(|| {
                let pos = f.code.pos_at(0);
                let (line, col) = f.code.source.line_col(pos);
                let name = self.interner.atom_string(f.code.name);
                let file: String = f.code.source.name.rsplit('/').next().unwrap_or("").chars().take(40).collect();
                (format!("{} ({}:{}:{})", if name.is_empty() { "<anonymous>" } else { &name }, file, line, col), std::time::Duration::ZERO, std::time::Duration::ZERO)
            });
            entry.2 += elapsed;
            if depth == 0 {
                entry.1 += elapsed;
            }
        }
        self.profile = Some(profile);
    }

    pub(crate) fn stack_trace(&self) -> String {
        self.stack_trace_from(None)
    }

    /// `Error.stackTraceLimit` as a frame count: the data property on the
    /// intrinsic Error constructor (never runs a getter); 10 when it is not a
    /// number, 0 when it is negative or NaN.
    fn stack_trace_limit(&self) -> usize {
        let key = match self.interner.lookup(&JsStr::new("stackTraceLimit")) {
            Some(a) => PropKey::Atom(a),
            None => return 10,
        };
        match self.heap.get(self.intr.error_ctor).props.get(key) {
            Some(Prop { slot: Slot::Data(Value::Number(n)), .. }) => {
                if n.is_nan() || *n <= 0.0 { 0 } else { n.min(10_000.0) as usize }
            }
            Some(_) => 0,
            None => 10,
        }
    }

    /// The `    at ...` lines of the current stack, innermost first, as V8
    /// writes them: script frames and the native (builtin) calls between
    /// them. With `skip_to`, the frames above and including the innermost
    /// call of that function are left out (V8's `constructorOpt`); if it is
    /// not on the stack, there are no frames.
    pub(crate) fn stack_trace_from(&self, skip_to: Option<ObjId>) -> String {
        enum Entry<'a> {
            Js(&'a Frame),
            Native(ObjId, &'a Value, bool),
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut ni = self.native_calls.len();
        for (i, f) in self.frames.iter().enumerate().rev() {
            while ni > 0 && self.native_calls[ni - 1].3 > i {
                ni -= 1;
                let (fo, this, construct, _) = &self.native_calls[ni];
                entries.push(Entry::Native(*fo, this, *construct));
            }
            match f.func {
                // Built-ins written in JS: the engine's look like V8's
                // builtins (`at Array.map (<anonymous>)`); a host's are DOM
                // bindings, which V8 does not show at all.
                Some(fo) if self.is_native_source(&f.code.source.name) => {
                    if &*f.code.source.name == "<builtins>" {
                        entries.push(Entry::Native(fo, &f.this, f.is_construct));
                    }
                }
                _ => entries.push(Entry::Js(f)),
            }
        }
        while ni > 0 {
            ni -= 1;
            let (fo, this, construct, _) = &self.native_calls[ni];
            entries.push(Entry::Native(*fo, this, *construct));
        }
        // What made the error is not part of its stack: the Error
        // constructors, captureStackTrace, and eval (V8 shows neither).
        entries.retain(|e| match e {
            Entry::Native(fo, ..) => !self.hidden_native(*fo),
            Entry::Js(_) => true,
        });
        if let Some(f) = skip_to {
            match entries.iter().position(|e| matches!(e, Entry::Js(fr) if fr.func == Some(f))) {
                Some(i) => {
                    entries.drain(..=i);
                }
                None => entries.clear(),
            }
        }
        let mut out = String::new();
        for e in entries.into_iter().take(self.stack_trace_limit()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("    at ");
            match e {
                Entry::Js(f) => out.push_str(&self.js_frame_text(f)),
                Entry::Native(fo, this, construct) => {
                    let name = self.function_name(fo);
                    if construct || matches!(name.as_str(), "Function" | "GeneratorFunction" | "AsyncFunction" | "AsyncGeneratorFunction") {
                        out.push_str(&format!("new {name}"));
                    } else if self.is_toplevel_receiver(this) {
                        out.push_str(&name);
                    } else {
                        out.push_str(&self.method_call_text(this, Some(fo), &name));
                    }
                    out.push_str(" (<anonymous>)");
                }
            }
        }
        out
    }

    /// Whether code from the script `name` is built-in (the engine's own JS
    /// prelude, or a host's, see `set_native_sources`).
    pub(crate) fn is_native_source(&self, name: &str) -> bool {
        name == "<builtins>" || self.native_source_prefixes.iter().any(|p| name.starts_with(p.as_str()))
    }

    /// The source of `v` when it is a code-like object (HostGetCodeForEval
    /// of the dynamic code brand checks proposal): what the host's function
    /// returns for it, if a string.
    pub(crate) fn code_for_eval(&mut self, v: &Value) -> Result<Option<JsStr>, Value> {
        let (Some(id), Value::Object(_)) = (self.code_for_eval, v) else { return Ok(None) };
        let f = self.rooted(id);
        match self.call_value(&f, &Value::Undefined, std::slice::from_ref(v))? {
            Value::String(s) => Ok(Some(s)),
            _ => Ok(None),
        }
    }

    /// HostEnsureCanCompileStrings: validates/transforms dynamic code before
    /// compilation (CSP `'unsafe-eval'` / Trusted Types).
    pub(crate) fn ensure_can_compile(&mut self, src: JsStr, trusted: bool, sink: &str) -> Result<JsStr, Value> {
        let Some(id) = self.ensure_can_compile else {
            return Ok(src);
        };
        let f = self.rooted(id);
        let args = [Value::String(src.clone()), Value::Bool(trusted), Value::String(JsStr::new(sink))];
        match self.call_value(&f, &Value::Undefined, &args)? {
            Value::String(s) => Ok(s),
            _ => Ok(src),
        }
    }

    fn hidden_native(&self, fo: ObjId) -> bool {
        if fo == self.intr.eval_fn || fo == self.intr.error_ctor {
            return true;
        }
        let name = self.function_name(fo);
        name == "captureStackTrace" || (name.ends_with("Error") && matches!(&self.heap.get(fo).kind, Kind::Native(_)))
    }

    /// The `name` data property of a function, or "".
    fn function_name(&self, fo: ObjId) -> String {
        match self.heap.get(fo).props.get(PropKey::Atom(atoms::NAME)) {
            Some(Prop { slot: Slot::Data(Value::String(s)), .. }) => s.to_rust_string(),
            _ => match &self.heap.get(fo).kind {
                Kind::Closure(c) if c.lazy_fn_props => self.interner.atom_string(c.proto.name),
                _ => String::new(),
            },
        }
    }

    /// A function's name for stack traces: its `name`, else the name V8
    /// would infer for it.
    fn debug_name(&self, fo: ObjId) -> String {
        let name = self.function_name(fo);
        if !name.is_empty() {
            return name;
        }
        match &self.heap.get(fo).kind {
            Kind::Closure(c) => c.proto.inferred_name.as_deref().unwrap_or("").to_string(),
            _ => String::new(),
        }
    }

    fn is_toplevel_receiver(&self, this: &Value) -> bool {
        match this {
            Value::Undefined | Value::Null => true,
            Value::Object(o) => *o == self.global,
            _ => false,
        }
    }

    /// A script frame of a stack trace (V8's CallSite::toString).
    fn js_frame_text(&self, f: &Frame) -> String {
        let loc = self.frame_location(f);
        let in_eval = f.code.source.eval_origin.is_some();
        let mut name = self.interner.atom_string(f.code.name);
        if name.is_empty() {
            if let Some(n) = &f.code.inferred_name {
                name = n.to_string();
            }
        }
        if f.func.is_none() {
            // The top level of a script, or of eval code.
            return if in_eval { format!("eval ({loc})") } else { loc };
        }
        // V8 names unnamed functions in eval code, and the function that
        // `Function` makes, "eval".
        if in_eval && (name.is_empty() || (f.code.source.name == "<Function>" && name == "anonymous")) {
            name = "eval".into();
        }
        if f.is_construct {
            return format!("new {} ({loc})", if name.is_empty() { "<anonymous>" } else { &name });
        }
        if f.code.is_arrow() || self.is_toplevel_receiver(&f.this) {
            return if name.is_empty() { loc } else { format!("{name} ({loc})") };
        }
        format!("{} ({loc})", self.method_call_text(&f.this, f.func, &name))
    }

    /// Where a frame is: `file:line:col`, or for eval code
    /// `eval at f (file:line:col), <anonymous>:line:col`.
    pub(crate) fn frame_location(&self, f: &Frame) -> String {
        let pos = f.code.pos_at(f.pc.saturating_sub(1));
        let (line, col) = f.code.source.line_col(pos);
        match &f.code.source.eval_origin {
            Some(origin) => format!("eval at {origin}, <anonymous>:{line}:{col}"),
            None => format!("{}:{}:{}", f.code.source.name, line, col),
        }
    }

    /// The "eval at ..." origin for code that eval or Function is about to
    /// compile: the innermost script frame, the caller.
    pub(crate) fn eval_origin(&self) -> Option<String> {
        let f = self.frames.last()?;
        let name = self.interner.atom_string(f.code.name);
        let name = if name.is_empty() || f.func.is_none() { "<anonymous>".to_string() } else { name };
        Some(format!("{name} ({})", self.frame_location(f)))
    }

    /// `Type.name [as key]` for a function called as a method (V8's
    /// AppendMethodCall).
    fn method_call_text(&self, this: &Value, func: Option<ObjId>, name: &str) -> String {
        let type_name = self.receiver_type_name(this);
        let method = func.and_then(|fo| self.method_name(this, fo, name));
        if name.is_empty() {
            return format!("{type_name}.{}", method.as_deref().unwrap_or("<anonymous>"));
        }
        let mut s = String::new();
        if !type_name.is_empty() && !name.starts_with(type_name.as_str()) && !name.contains('.') {
            s.push_str(&type_name);
            s.push('.');
        }
        s.push_str(name);
        if let Some(m) = method {
            if m != name && !name.ends_with(&format!(".{m}")) {
                s.push_str(&format!(" [as {m}]"));
            }
        }
        s
    }

    /// The name of the receiver's constructor, as V8's GetConstructorName
    /// finds it (here: the nearest `constructor` data property that is a
    /// named function).
    fn receiver_type_name(&self, this: &Value) -> String {
        let o = match this {
            Value::Object(o) => *o,
            Value::String(_) => return "String".into(),
            Value::Number(_) => return "Number".into(),
            Value::Bool(_) => return "Boolean".into(),
            Value::Symbol(_) => return "Symbol".into(),
            Value::BigInt(_) => return "BigInt".into(),
            _ => return String::new(),
        };
        if self.heap.get(o).is_callable() {
            // V8 names a function receiver by the function itself.
            let name = self.debug_name(o);
            return if name.is_empty() { "Function".into() } else { name };
        }
        let mut cur = Some(o);
        let mut n = 0;
        while let Some(c) = cur {
            if let Some(Prop { slot: Slot::Data(Value::Object(ctor)), .. }) = self.heap.get(c).props.get(PropKey::Atom(atoms::CONSTRUCTOR)) {
                if self.heap.get(*ctor).is_callable() {
                    let name = self.debug_name(*ctor);
                    if !name.is_empty() {
                        return name;
                    }
                }
            }
            cur = self.heap.get(c).proto;
            n += 1;
            if n > 64 {
                break;
            }
        }
        "Object".into()
    }

    /// The property of the receiver (or its prototypes) that holds `fo`
    /// (V8's GetMethodName): `name` if it does, else the only one that does.
    fn method_name(&self, this: &Value, fo: ObjId, name: &str) -> Option<String> {
        let Value::Object(o) = this else { return None };
        let holds = |p: &Prop| match &p.slot {
            Slot::Data(Value::Object(x)) => *x == fo,
            Slot::Accessor { get, set } => *get == Some(fo) || *set == Some(fo),
            _ => false,
        };
        if !name.is_empty() {
            if let Some(a) = self.interner.lookup(&JsStr::new(name)) {
                let mut cur = Some(*o);
                let mut n = 0;
                while let Some(c) = cur {
                    if let Some(p) = self.heap.get(c).props.get(PropKey::Atom(a)) {
                        if holds(p) {
                            return Some(name.to_string());
                        }
                        break;
                    }
                    cur = self.heap.get(c).proto;
                    n += 1;
                    if n > 64 {
                        break;
                    }
                }
            }
        }
        let mut found: Option<String> = None;
        let mut cur = Some(*o);
        let mut n = 0;
        while let Some(c) = cur {
            for (k, p) in self.heap.get(c).props.iter() {
                if let PropKey::Atom(a) = k {
                    if holds(p) {
                        let key = self.interner.atom_string(a);
                        match &found {
                            Some(f) if *f != key => return None,
                            _ => found = Some(key),
                        }
                    }
                }
            }
            cur = self.heap.get(c).proto;
            n += 1;
            if n > 64 {
                break;
            }
        }
        found
    }

    pub(crate) fn current_pos(&self) -> Option<ThrowPos> {
        let f = self.frames.last()?;
        let pos = f.code.pos_at(f.pc.saturating_sub(1));
        let (line, column) = f.code.source.line_col(pos);
        Some(ThrowPos { file: f.code.source.name.clone(), line, column })
    }

    pub(crate) fn err_name(kind: ErrKind) -> &'static str {
        match kind {
            ErrKind::Error => "Error",
            ErrKind::Type => "TypeError",
            ErrKind::Range => "RangeError",
            ErrKind::Syntax => "SyntaxError",
            ErrKind::Reference => "ReferenceError",
            ErrKind::Eval => "EvalError",
            ErrKind::Uri => "URIError",
            ErrKind::Aggregate => "AggregateError",
        }
    }

    pub(crate) fn make_error(&mut self, kind: ErrKind, msg: &str) -> Value {
        let proto = self.intr.error_protos[kind as usize];
        let o = self.alloc(Object::new(Some(proto), Kind::Error(None)));
        self.raw_set(o, PropKey::Atom(atoms::MESSAGE), Value::str(msg), WC);
        self.attach_stack(o, &format!("{}: {}", Self::err_name(kind), msg));
        Value::Object(o)
    }

    /// Stores the stack trace in an error object's [[ErrorData]] slot, where
    /// the `Error.prototype.stack` getter finds it.
    pub(crate) fn set_error_stack(&mut self, o: ObjId, stack: JsStr) {
        if let Kind::Error(slot) = &mut self.heap.get_mut(o).kind {
            *slot = Some(stack);
        }
    }

    /// The stack of an error object without running code: an own `stack`
    /// data property (set by assignment or `captureStackTrace`) wins over the
    /// one recorded at construction.
    pub(crate) fn error_stack(&self, o: ObjId) -> Option<JsStr> {
        let obj = self.heap.get(o);
        if let Some(Prop { slot: Slot::Data(Value::String(s)), .. }) = obj.props.get(PropKey::Atom(atoms::STACK)) {
            return Some(s.clone());
        }
        match &obj.kind {
            Kind::Error(s) => s.clone(),
            _ => None,
        }
    }

    /// Records the stack (and Firefox-style position properties) of a new error object.
    pub(crate) fn attach_stack(&mut self, o: ObjId, header: &str) {
        let trace = self.stack_trace();
        let stack = if trace.is_empty() { header.to_string() } else { format!("{}\n{}", header, trace) };
        self.set_error_stack(o, JsStr::new(&stack));
        if let Some(p) = self.current_pos() {
            self.raw_set(o, PropKey::Atom(atoms::FILE_NAME), Value::str(&p.file), WC);
            self.raw_set(o, PropKey::Atom(atoms::LINE_NUMBER), Value::Number(p.line as f64), WC);
            self.raw_set(o, PropKey::Atom(atoms::COLUMN_NUMBER), Value::Number(p.column as f64), WC);
        }
    }

    pub(crate) fn syntax_error_from(&mut self, e: &SyntaxError, source: &Source) -> Value {
        let (line, col) = source.line_col(e.pos);
        let proto = self.intr.error_protos[ErrKind::Syntax as usize];
        let o = self.alloc(Object::new(Some(proto), Kind::Error(None)));
        self.raw_set(o, PropKey::Atom(atoms::MESSAGE), Value::str(&e.msg), WC);
        // Code compiled while a script runs (eval, Function) gets the
        // stack of its caller, as in V8; a script that does not parse
        // points at itself.
        let stack = if self.frames.is_empty() {
            format!("SyntaxError: {}\n    at {}:{}:{}", e.msg, source.name, line, col)
        } else {
            let trace = self.stack_trace_from(None);
            if trace.is_empty() { format!("SyntaxError: {}", e.msg) } else { format!("SyntaxError: {}\n{}", e.msg, trace) }
        };
        self.set_error_stack(o, JsStr::new(&stack));
        self.raw_set(o, PropKey::Atom(atoms::FILE_NAME), Value::str(&source.name), WC);
        self.raw_set(o, PropKey::Atom(atoms::LINE_NUMBER), Value::Number(line as f64), WC);
        self.raw_set(o, PropKey::Atom(atoms::COLUMN_NUMBER), Value::Number(col as f64), WC);
        Value::Object(o)
    }

    /// Short description of a value for error messages (never runs user code).
    pub(crate) fn describe(&self, v: &Value) -> String {
        match v {
            Value::Undefined => "undefined".into(),
            Value::Null => "null".into(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => numconv::num_to_string(*n),
            Value::String(s) => {
                let t = s.to_rust_string();
                if t.chars().count() > 40 { format!("\"{}...\"", t.chars().take(40).collect::<String>()) } else { format!("\"{}\"", t) }
            }
            Value::BigInt(b) => format!("{}n", b.to_string_radix(10)),
            Value::Symbol(s) => {
                let d = self.interner.symbols.get(s.0 as usize).and_then(|d| d.description.clone()).map(|d| d.to_rust_string()).unwrap_or_default();
                format!("Symbol({})", d)
            }
            Value::Object(o) => match &self.heap.get(*o).kind {
                Kind::Closure(c) => format!("function {}", self.interner.atom_string(c.proto.name)),
                Kind::Native(_) | Kind::Bound(_) => "function".into(),
                Kind::Array(_) => "[object Array]".into(),
                _ => "#<Object>".into(),
            },
        }
    }

    // ---- frames ----

    /// An empty vector from the pool (operand stack / argument list).
    #[inline]
    pub(crate) fn take_vec(&mut self) -> Vec<Value> {
        self.vec_pool.pop().unwrap_or_else(|| Vec::with_capacity(8))
    }
    /// A frame's registers, all uninitialised (kept for API/pool compatibility).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn take_regs(&mut self, n: usize) -> Vec<Option<Value>> {
        if n == 0 {
            return Vec::new();
        }
        let mut v = self.reg_pool.pop().unwrap_or_default();
        v.reserve(n);
        unsafe {
            let p = v.as_mut_ptr();
            for i in 0..n {
                p.add(i).write(None);
            }
            v.set_len(n);
        }
        v
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn recycle_regs(&mut self, mut v: Vec<Option<Value>>) {
        if v.capacity() != 0 && self.reg_pool.len() < 256 && v.capacity() <= 1024 {
            v.clear();
            self.reg_pool.push(v);
        }
    }
    /// Returns a vector to the pool.
    #[inline(always)]
    pub(crate) fn recycle_vec(&mut self, mut v: Vec<Value>) {
        // (Most are empty already, or were never allocated.)
        if v.capacity() == 0 {
            return;
        }
        if self.vec_pool.len() < 256 && v.capacity() <= 1024 {
            if !v.is_empty() {
                v.clear();
            }
            self.vec_pool.push(v);
        }
    }

    #[inline(always)]
    fn cur_stack_base(&self) -> usize {
        self.frames[self.frames.len() - 1].stack_base as usize
    }
    #[inline(always)]
    fn pop_raw(&mut self) -> Value {
        let base = self.cur_stack_base();
        if self.heap.val_stack.len() > base {
            self.heap.val_stack.pop().unwrap()
        } else {
            Value::Undefined
        }
    }
    #[inline]
    fn pop(&mut self) -> Value {
        let v = self.pop_raw();
        if let Value::Object(o) = &v {
            self.temp_roots.fpush(*o);
        }
        v
    }
    #[inline(always)]
    fn push(&mut self, v: Value) {
        self.heap.val_stack.fpush(v);
    }
    #[inline]
    fn peek(&self, depth: usize) -> Value {
        let base = self.cur_stack_base();
        let n = self.heap.val_stack.len();
        if depth < n - base { self.heap.val_stack[n - 1 - depth].clone() } else { Value::Undefined }
    }
    /// Both top stack entries, if they are numbers.
    #[inline(always)]
    fn top_nums(stack: &[Value], stack_base: usize) -> Option<(f64, f64)> {
        let n = stack.len();
        if n < stack_base + 2 {
            return None;
        }
        match (&stack[n - 2], &stack[n - 1]) {
            (Value::Number(x), Value::Number(y)) => Some((*x, *y)),
            _ => None,
        }
    }
    /// Replaces the top two stack entries, which `top_nums` found to be
    /// numbers, with the number `x`.
    #[inline(always)]
    fn replace_top2_num(stack: &mut Vec<Value>, x: f64) {
        let n = stack.len();
        debug_assert!(n >= 2 && matches!((&stack[n - 2], &stack[n - 1]), (Value::Number(_), Value::Number(_))));
        // SAFETY: `top_nums` saw two numbers on top: nothing to drop, and
        // slot `n - 2` is inside the vector.
        unsafe {
            stack.set_len(n - 1);
            crate::value::store::number(stack.as_mut_ptr().add(n - 2), x);
        }
    }
    /// The same, with the boolean `b`.
    #[inline(always)]
    fn replace_top2_bool(stack: &mut Vec<Value>, b: bool) {
        let n = stack.len();
        debug_assert!(n >= 2 && matches!((&stack[n - 2], &stack[n - 1]), (Value::Number(_), Value::Number(_))));
        // SAFETY: as in `replace_top2_num`.
        unsafe {
            stack.set_len(n - 1);
            crate::value::store::boolean(stack.as_mut_ptr().add(n - 2), b);
        }
    }
    // ---- inline caches ----

    /// Whether a [[Get]]/[[Set]] of a plain (non-index) key on this object is
    /// an ordinary lookup in its property map.
    #[inline]
    fn ic_plain(o: &Object) -> bool {
        !o.has_host_hooks && !matches!(&o.kind, Kind::Proxy(_)) && !matches!(&o.kind, Kind::Closure(c) if c.lazy_fn_props)
    }

    /// The data property that inline cache `e` remembers for receiver `o`,
    /// if the cache applies to it (the interpreter's fast path; everything
    /// else goes through `get_ic`).
    #[inline(always)]
    pub(crate) fn ic_hit<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, o: ObjId) -> Option<&'h Value> {
        match Self::ic_find(heap, e, o) {
            Some(Prop { slot: Slot::Data(v), .. }) => Some(v),
            _ => None,
        }
    }

    /// The property that inline cache `e` remembers for receiver `o`.
    #[inline(always)]
    fn ic_find<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, o: ObjId) -> Option<&'h Prop> {
        let obj = heap.get(o);
        if obj.props.token() != e.shape.get() {
            let poly = e.poly_len.get();
            return if poly == crate::bytecode::IC_MEGA {
                Self::ic_find_mega(heap, e, obj).or_else(|| Self::ic_find_proto_mega(heap, e, obj))
            } else if poly != 0 {
                Self::ic_find_poly(heap, e, obj).or_else(|| Self::ic_find_proto_mega(heap, e, obj))
            } else {
                Self::ic_find_proto_mega(heap, e, obj)
            };
        }
        if !Self::ic_plain(obj) {
            return None;
        }
        let h = e.holder.get();
        let src = if h == u32::MAX {
            obj
        } else if h == crate::bytecode::IC_DEEP {
            match Self::ic_chain(heap, e, obj) {
                Some(ho) => ho,
                None => return Self::ic_find_proto_mega(heap, e, obj),
            }
        } else {
            if obj.proto != Some(ObjId(h)) {
                let poly = e.poly_len.get();
                if poly != 0 && poly != crate::bytecode::IC_MEGA {
                    if let Some(p) = Self::ic_find_poly(heap, e, obj) {
                        return Some(p);
                    }
                }
                return Self::ic_find_proto_mega(heap, e, obj);
            }
            let ho = heap.get(ObjId(h));
            if ho.props.token() != e.holder_shape.get() || !Self::ic_plain(ho) {
                return None;
            }
            ho
        };
        src.props.slot(e.slot.get() as usize)
    }

    /// Direct-mapped megamorphic own-property lookup (zero RefCell, zero scan).
    #[inline(always)]
    fn ic_find_mega<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, obj: &'h Object) -> Option<&'h Prop> {
        if !Self::ic_plain(obj) || heap.mega_ic.is_empty() {
            return None;
        }
        let tok = obj.props.shaped_token();
        if tok == 0 {
            return None;
        }
        let entry = &heap.mega_ic[crate::heap::mega_ic_index(tok, e.name.0)];
        if entry.shape == tok && entry.atom == e.name.0 {
            obj.props.shaped_slot(entry.slot as usize)
        } else {
            None
        }
    }

    /// Direct-mapped megamorphic prototype-chain data-property lookup (O(1), guarded by `Heap::proto_epoch`).
    #[inline(always)]
    fn ic_find_proto_mega<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, obj: &'h Object) -> Option<&'h Prop> {
        if heap.proto_mega_ic.is_empty() || !Self::ic_plain(obj) || matches!(obj.kind, Kind::TypedArray(_)) {
            return None;
        }
        let proto = obj.proto?.0;
        let tok = obj.props.token();
        let entry = &heap.proto_mega_ic[crate::heap::proto_mega_ic_index(tok, proto, e.name.0)];
        if entry.epoch == heap.proto_epoch
            && entry.receiver_shape == tok
            && entry.receiver_proto == proto
            && entry.atom == e.name.0
        {
            let hi = entry.holder as usize;
            if hi < heap.objects.len() {
                let ho = &heap.objects[hi];
                if !ho.free {
                    if let p @ Some(Prop { slot: Slot::Data(_), .. }) = ho.props.slot(entry.slot as usize) {
                        return p;
                    }
                }
            }
        }
        None
    }

    /// `ic_find` among the other layouts the cache remembers.
    #[inline(never)]
    fn ic_find_poly<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, obj: &'h Object) -> Option<&'h Prop> {
        if !Self::ic_plain(obj) {
            return None;
        }
        let token = obj.props.token();
        let proto_id = obj.proto.map(|p| p.0);
        let (holder, holder_shape, slot) = {
            let extra = e.extra.borrow();
            let ex = extra.as_deref()?;
            let p = ex.poly.iter().find(|p| p.shape == token && (p.holder == u32::MAX || Some(p.holder) == proto_id))?;
            (p.holder, p.holder_shape, p.slot)
        };
        if holder == u32::MAX {
            return obj.props.slot(slot as usize);
        }
        if obj.proto != Some(ObjId(holder)) {
            return None;
        }
        let ho = heap.get(ObjId(holder));
        if ho.props.token() != holder_shape || !Self::ic_plain(ho) {
            return None;
        }
        ho.props.slot(slot as usize)
    }

    /// Before an own-property or prototype-property cache `e` is refilled
    /// for `(token, new_holder)`: what it holds for another `(shape, holder)`
    /// moves to its list of other layouts, so that a site that sees a few
    /// layouts or prototypes in turn does not miss every time.
    fn ic_displace(e: &crate::bytecode::PropIc, token: usize, new_holder: u32) {
        let (old, h) = (e.shape.get(), e.holder.get());
        if old == 0 && e.poly_len.get() == 0 {
            return;
        }
        e.with_extra_mut(|ex| {
            ex.poly.retain(|p| !(p.shape == token && p.holder == new_holder));
            if old != 0 && !(old == token && h == new_holder) && h != crate::bytecode::IC_DEEP && h != crate::bytecode::IC_ADD {
                if ex.poly.len() >= crate::bytecode::IC_POLY_MAX {
                    ex.poly.remove(0);
                }
                ex.poly.push(crate::bytecode::PolyEntry { shape: old, holder: h, holder_shape: e.holder_shape.get(), slot: e.slot.get(), keep: ex.keep.clone() });
            }
            e.poly_len.set(ex.poly.len() as u8);
        });
    }

    /// Follows the prototype chain an `IC_DEEP` cache remembers, checking that
    /// every link and layout is unchanged; the holder object.
    #[inline(never)]
    fn ic_chain<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, obj: &'h Object) -> Option<&'h Object> {
        let extra = e.extra.borrow();
        let ex = extra.as_deref()?;
        let mut cur = obj;
        for &(p, tok, _) in ex.chain.iter() {
            if cur.proto != Some(ObjId(p)) {
                return None;
            }
            let po = heap.get(ObjId(p));
            if po.props.token() != tok || !Self::ic_plain(po) {
                return None;
            }
            cur = po;
        }
        Some(cur)
    }

    /// The property of `String.prototype` that cache `e` remembers for a
    /// string primitive receiver.
    #[inline(always)]
    fn ic_find_str<'h>(heap: &'h Heap, e: &crate::bytecode::PropIc, string_proto: ObjId) -> Option<&'h Prop> {
        if e.shape.get() != crate::bytecode::IC_STRING || e.holder.get() != string_proto.0 {
            return None;
        }
        let ho = heap.get(string_proto);
        if ho.props.token() != e.holder_shape.get() || !Self::ic_plain(ho) {
            return None;
        }
        ho.props.slot(e.slot.get() as usize)
    }

    /// Records that `length` on typed array `o` resolved to the intrinsic getter: if `o` has no
    /// own properties, remembers its prototype for the JIT's inline `.length` (`Heap::ta_len_protos`),
    /// after checking the chain from that prototype itself.
    #[inline]
    pub(crate) fn note_typed_length_proto(&self, o: ObjId) {
        let obj = self.heap.get(o);
        if obj.props.token() != 1 {
            return;
        }
        let Some(p) = obj.proto else { return };
        let h = &self.heap;
        let id = u64::from(p.0);
        let same_epoch = h.ta_len_epoch.get() == h.proto_epoch;
        if same_epoch && h.ta_len_protos.iter().any(|c| c.get() == id) {
            return;
        }
        if !self.typed_length_from_proto(p) {
            return;
        }
        if !same_epoch {
            for c in &h.ta_len_protos {
                c.set(u64::MAX);
            }
            h.ta_len_epoch.set(h.proto_epoch);
            h.ta_len_next.set(0);
        }
        let i = usize::from(h.ta_len_next.get()) % h.ta_len_protos.len();
        h.ta_len_protos[i].set(id);
        h.ta_len_next.set(((i + 1) % h.ta_len_protos.len()) as u8);
    }

    /// Whether a lookup of `length` that starts at `p` finds this realm's `%TypedArray%.prototype`
    /// getter, through ordinary objects only (an array, a string wrapper or a function on the way
    /// has a `length` of its own that is not in its property map).
    pub(crate) fn typed_length_from_proto(&self, p: ObjId) -> bool {
        let mut cur = Some(p);
        for _ in 0..16 {
            let Some(id) = cur else { return false };
            let obj = self.heap.get(id);
            if obj.has_host_hooks || !matches!(obj.kind, Kind::Ordinary) {
                return false;
            }
            if let Some(prop) = obj.props.get(PropKey::Atom(atoms::LENGTH)) {
                return matches!(prop.slot, Slot::Accessor { get: Some(g), .. } if g == self.intr.typed_length_getter);
            }
            cur = obj.proto;
        }
        false
    }

    /// `v.length` for an array or a string primitive, which are never cached.
    #[inline(always)]
    pub(crate) fn fast_length(heap: &Heap, v: &Value) -> Option<Value> {
        match v {
            Value::Object(o) => match &heap.get(*o).kind {
                Kind::Array(a) => Some(Value::Number(a.len as f64)),
                _ => None,
            },
            Value::String(s) => Some(Value::Number(s.len() as f64)),
            _ => None,
        }
    }

    /// The writable own data slot that store cache `e` remembers for `o`.
    #[inline(always)]
    fn ic_store_slot<'h>(objects: &'h mut [Object], mega_ic: &[MegaIcEntry], e: &crate::bytecode::PropIc, o: ObjId) -> Option<&'h mut Value> {
        let i = if (o.0 as usize) < objects.len() { o.0 as usize } else { 0 };
        let obj = &mut objects[i];
        let slot = if obj.props.token() == e.shape.get() && e.holder.get() == u32::MAX {
            e.slot.get()
        } else {
            let poly = e.poly_len.get();
            if poly == crate::bytecode::IC_MEGA {
                if mega_ic.is_empty() {
                    return None;
                }
                let tok = obj.props.shaped_token();
                if tok == 0 {
                    return None;
                }
                let entry = &mega_ic[crate::heap::mega_ic_index(tok, e.name.0)];
                if entry.shape == tok && entry.atom == e.name.0 {
                    entry.slot
                } else {
                    return None;
                }
            } else if poly != 0 {
                // One of the other layouts the cache remembers, as an own property.
                let token = obj.props.token();
                e.extra.borrow().as_deref()?.poly.iter().find(|p| p.shape == token && p.holder == u32::MAX)?.slot
            } else {
                return None;
            }
        };
        if !Self::ic_plain(obj) {
            return None;
        }
        match obj.props.slot_mut(slot as usize) {
            Some(Prop { slot: Slot::Data(v), flags }) if *flags & W != 0 => Some(v),
            _ => None,
        }
    }

    /// [[Get]] of the property behind inline cache `ic` of the running
    /// function: the interpreter loop's read through an inline cache. A getter is
    /// entered like a call rather than run to completion in a nested loop:
    /// `Ok(None)` says a frame was pushed, whose return value will land on
    /// this frame's stack.
    fn get_ic_enter(&mut self, base: &Value, ic: u32) -> Result<Option<Value>, Value> {
        self.get_ic_inner(base, ic, true)
    }

    pub(crate) fn get_ic_inner(&mut self, base: &Value, ic: u32, enter_getter: bool) -> Result<Option<Value>, Value> {
        enum Hit {
            Val(Value),
            Getter(Option<ObjId>),
            Miss(Atom),
        }
        let hit = {
            let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
            let found = match base {
                Value::Object(o) => Self::ic_find(&self.heap, e, *o),
                Value::String(_) => Self::ic_find_str(&self.heap, e, self.intr.string_proto),
                _ => None,
            };
            match found {
                Some(Prop { slot: Slot::Data(v), .. }) => Hit::Val(v.clone()),
                Some(Prop { slot: Slot::Accessor { get, .. }, .. }) => Hit::Getter(*get),
                None => Hit::Miss(e.name),
            }
        };
        match hit {
            Hit::Val(v) => {
                self.keep(&v);
                Ok(Some(v))
            }
            // `typedArray.length`, which loops read every time round: the
            // intrinsic getter's answer without the call.
            Hit::Getter(Some(g)) if g == self.intr.typed_length_getter && matches!(base, Value::Object(o) if matches!(self.heap.get(*o).kind, Kind::TypedArray(_))) => {
                let Value::Object(o) = base else { unreachable!() };
                self.note_typed_length_proto(*o);
                Ok(Some(Value::Number(self.typed_length(*o) as f64)))
            }
            // A getter written in script gets a frame when the caller has
            // nothing else to push after the result; otherwise call it now.
            Hit::Getter(Some(g)) if enter_getter && matches!(self.heap.get(g).kind, Kind::Closure(_)) => {
                if self.enter_getter_closure_fast(g, base.clone())? {
                    return Ok(None);
                }
                let args = self.take_vec();
                self.enter_call(Value::Object(g), base.clone(), args)
            }
            Hit::Getter(Some(g)) => self.call_value(&Value::Object(g), base, &[]).map(Some),
            Hit::Getter(None) => Ok(Some(Value::Undefined)),
            Hit::Miss(name) => {
                let v = self.get_v(base, PropKey::Atom(name))?;
                match base {
                    Value::Object(o) => self.fill_ic(*o, ic, name, false),
                    Value::String(_) => self.fill_ic_str(ic, name),
                    _ => {}
                }
                Ok(Some(v))
            }
        }
    }

    /// Reads global variable `ics[ic].name`, through its inline cache: a data
    /// property of the global object, as long as the object's layout and the
    /// set of global lexical bindings are unchanged (`holder` stores
    /// `global_lex_gen` for these caches).
    pub(crate) fn get_global_ic(&mut self, ic: u32, must_exist: bool) -> Result<Value, Value> {
        let name = {
            let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
            // A global lexical binding (`shape` is LEX_IC, `slot` its index)...
            if e.shape.get() == LEX_IC {
                if e.holder.get() == self.global_lex_gen {
                    if let Some(v) = self.global_lex.value_at(e.slot.get()) {
                        let v = v.clone();
                        self.keep(&v);
                        return Ok(v);
                    }
                }
            } else {
                // ... or a data property of the global object.
                let g = self.heap.get(self.global);
                if e.shape.get() == g.props.token() && e.holder.get() == self.global_lex_gen && Self::ic_plain(g) {
                    if let Some(Prop { slot: Slot::Data(v), .. }) = g.props.slot(e.slot.get() as usize) {
                        let v = v.clone();
                        self.keep(&v);
                        return Ok(v);
                    }
                }
            }
            e.name
        };
        let v = self.get_global(name, must_exist)?;
        let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
        if let Some(i) = self.global_lex.index_of(&name) {
            e.shape.set(LEX_IC);
            e.holder.set(self.global_lex_gen);
            e.slot.set(i);
            return Ok(v);
        }
        let g = self.heap.get(self.global);
        if Self::ic_plain(g) && !self.global_lex.contains_key(&name) {
            if let Some(i) = g.props.slot_of(PropKey::Atom(name)) {
                e.shape.set(g.props.token());
                e.holder.set(self.global_lex_gen);
                e.slot.set(i as u32);
                e.with_extra_mut(|ex| ex.keep = (g.props.shape().cloned(), None));
            }
        }
        Ok(v)
    }

    /// PutValue on the property behind inline cache `ic` of the running function.
    pub(crate) fn set_ic(&mut self, base: &Value, ic: u32, v: Value) -> Result<(), Value> {
        let n = self.frames.len() - 1;
        let name = {
            let e = &self.frames[n].code.ics[ic as usize];
            if let Value::Object(o) = base {
                let obj = self.heap.get_mut(*o);
                if obj.props.token() == e.shape.get() && e.holder.get() == u32::MAX && Self::ic_plain(obj) {
                    if let Some(Prop { slot: Slot::Data(slot), flags }) = obj.props.slot_mut(e.slot.get() as usize) {
                        if *flags & W != 0 {
                            *slot = v;
                            return Ok(());
                        }
                    }
                }
                // A store that adds the property (a constructor filling in
                // `this`): the same transition as last time.
                if e.holder.get() == crate::bytecode::IC_ADD && Self::ic_add_ok(&self.heap, e, *o) {
                    if let Some(to) = e.extra.borrow().as_deref().and_then(|ex| ex.keep.1.as_ref()) {
                        let obj = self.heap.get_mut(*o);
                        let is_proto = obj.is_proto;
                        obj.props.append_shaped(to, Prop::data(v, WEC));
                        if is_proto {
                            self.heap.bump_proto_epoch();
                        }
                        return Ok(());
                    }
                }
                // Cached own or prototype accessor setter (`ctx.fillStyle = ...`, `el.textContent = ...`).
                if e.holder.get() != crate::bytecode::IC_ADD {
                    if let Some(Prop { slot: Slot::Accessor { set: Some(setter), .. }, .. }) = Self::ic_find(&self.heap, e, *o) {
                        let setter = *setter;
                        let recv = *o;
                        self.call_value(&Value::Object(setter), &Value::Object(recv), &[v])?;
                        return Ok(());
                    }
                }
            }
            e.name
        };
        let strict = self.frames[n].code.strict;
        let before = match base {
            Value::Object(o) => self.heap.get(*o).props.token(),
            _ => 0,
        };
        self.set_v(base, PropKey::Atom(name), v, strict)?;
        if let Value::Object(o) = base {
            if self.heap.get(*o).props.token() == before {
                self.fill_ic(*o, ic, name, true);
            } else {
                self.fill_ic_add(*o, ic, name, before);
            }
        }
        Ok(())
    }

    /// Whether store cache `e`, which remembers an added property, applies
    /// to `o`: an ordinary extensible object with the layout the cache saw,
    /// whose whole prototype chain is the one it saw, unchanged (so no
    /// setter or read-only property of that name has appeared on it).
    #[inline]
    fn ic_add_ok(heap: &Heap, e: &crate::bytecode::PropIc, o: ObjId) -> bool {
        let obj = heap.get(o);
        if obj.props.token() != e.shape.get() || !obj.extensible || !matches!(obj.kind, Kind::Ordinary) || !Self::ic_plain(obj) || !obj.props.can_append() {
            return false;
        }
        let extra = e.extra.borrow();
        let Some(ex) = extra.as_deref() else { return false };
        let mut cur = obj;
        for &(p, tok, _) in ex.chain.iter() {
            if cur.proto != Some(ObjId(p)) {
                return false;
            }
            let po = heap.get(ObjId(p));
            if po.props.token() != tok || !Self::ic_plain(po) {
                return false;
            }
            cur = po;
        }
        cur.proto.is_none()
    }

    /// After a store that added `name` to `o` (whose layout was `before`):
    /// remembers the transition in store cache `ic`, if it was a plain one:
    /// an ordinary object that got a writable, enumerable, configurable data
    /// property in its last slot, with nothing of that name up a prototype
    /// chain of plain objects.
    fn fill_ic_add(&self, o: ObjId, ic: u32, name: Atom, before: usize) {
        let k = PropKey::Atom(name);
        let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
        let obj = self.heap.get(o);
        if !matches!(obj.kind, Kind::Ordinary) || !obj.extensible || !Self::ic_plain(obj) {
            return;
        }
        let Some(to) = obj.props.shape().cloned() else { return };
        let last = obj.props.len().wrapping_sub(1);
        if obj.props.slot_of(k) != Some(last) || !matches!(obj.props.slot(last), Some(Prop { slot: Slot::Data(_), flags }) if *flags == WEC) {
            return;
        }
        // In shaped mode still (a dictionary has no shape to go to).
        if obj.props.token() != Rc::as_ptr(&to) as usize {
            return;
        }
        let mut chain = Vec::new();
        let mut cur = obj.proto;
        while let Some(p) = cur {
            let po = self.heap.get(p);
            if chain.len() >= crate::bytecode::IC_MAX_DEPTH || !Self::ic_plain(po) || po.props.slot_of(k).is_some() {
                return;
            }
            chain.push((p.0, po.props.token(), po.props.shape().cloned()));
            cur = po.proto;
        }
        e.shape.set(before);
        e.holder.set(crate::bytecode::IC_ADD);
        e.slot.set(last as u32);
        // The new shape keeps the one before it alive, and so `before` valid.
        e.with_extra_mut(|ex| {
            ex.keep = (None, Some(to));
            ex.chain = chain;
        });
    }

    /// Records where `name` lives for receiver `o` (own property, or a property
    /// of its prototype for reads) in inline cache `ic` of the running function.
    fn fill_ic(&mut self, o: ObjId, ic: u32, name: Atom, for_set: bool) {
        let (typed_length, plain, own_slot, tok, shaped_tok, shape_rc, proto, is_ta) = {
            let obj = self.heap.get(o);
            let typed_length = name == atoms::LENGTH && !for_set && matches!(obj.kind, Kind::TypedArray(_));
            let k = PropKey::Atom(name);
            (
                typed_length,
                Self::ic_plain(obj),
                obj.props.slot_of(k),
                obj.props.token(),
                obj.props.shaped_token(),
                obj.props.shape().cloned(),
                obj.proto,
                matches!(obj.kind, Kind::TypedArray(_)),
            )
        };
        if (name == atoms::LENGTH && !typed_length) || name == atoms::PROTOTYPE || !plain {
            return;
        }
        if let Some(i) = own_slot {
            let poly = self.frames[self.frames.len() - 1].code.ics[ic as usize].poly_len.get();
            if poly == crate::bytecode::IC_MEGA {
                if shaped_tok != 0 {
                    if let Some(sh) = shape_rc {
                        self.heap.mega_ic_insert(shaped_tok, name.0, i as u32, sh);
                    }
                }
                return;
            }
            let promote_mega = {
                let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
                poly as usize >= crate::bytecode::IC_POLY_MAX
                    && e.shape.get() != 0
                    && !(e.shape.get() == tok && e.holder.get() == u32::MAX)
                    && !e.extra.borrow().as_deref().is_some_and(|ex| ex.poly.iter().any(|p| p.shape == tok && p.holder == u32::MAX))
            };
            if promote_mega {
                let mut to_insert: Vec<(usize, u32, Rc<Shape>)> = Vec::new();
                {
                    let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
                    if e.holder.get() == u32::MAX {
                        if let Some(sh) = e.extra.borrow().as_deref().and_then(|ex| ex.keep.0.clone()) {
                            let ptr = Rc::as_ptr(&sh) as usize;
                            if ptr == e.shape.get() {
                                to_insert.push((ptr, e.slot.get(), sh));
                            }
                        }
                    }
                    if let Some(ex) = e.extra.borrow().as_deref() {
                        for p in &ex.poly {
                            if p.holder == u32::MAX {
                                if let Some(sh) = &p.keep.0 {
                                    let ptr = Rc::as_ptr(sh) as usize;
                                    if ptr == p.shape {
                                        to_insert.push((ptr, p.slot, sh.clone()));
                                    }
                                }
                            }
                        }
                    }
                    e.poly_len.set(crate::bytecode::IC_MEGA);
                    e.shape.set(0);
                    e.with_extra_mut(|ex| {
                        ex.poly.clear();
                        ex.keep = (None, None);
                    });
                }
                for (ptr, slot, sh) in to_insert {
                    self.heap.mega_ic_insert(ptr, name.0, slot, sh);
                }
                if shaped_tok != 0 {
                    if let Some(sh) = shape_rc {
                        self.heap.mega_ic_insert(shaped_tok, name.0, i as u32, sh);
                    }
                }
                return;
            }
            let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
            Self::ic_displace(e, tok, u32::MAX);
            e.shape.set(tok);
            e.holder.set(u32::MAX);
            e.slot.set(i as u32);
            e.with_extra_mut(|ex| ex.keep = (shape_rc, None));
            return;
        }
        // Typed arrays answer canonical numeric strings ("1.5", "-0") themselves.
        if is_ta && !typed_length {
            return;
        }
        let k = PropKey::Atom(name);
        let Some(first_proto) = proto else {
            return;
        };
        let poly_len = self.frames[self.frames.len() - 1].code.ics[ic as usize].poly_len.get();
        if poly_len == crate::bytecode::IC_MEGA {
            if !for_set {
                // Walk prototype chain and cache plain data property in `proto_mega_ic`.
                let mut cur = Some(first_proto);
                let mut depth = 0usize;
                while let Some(p) = cur {
                    if depth >= crate::bytecode::IC_MAX_DEPTH {
                        return;
                    }
                    let po = self.heap.get(p);
                    if !Self::ic_plain(po) {
                        return;
                    }
                    if let Some(i) = po.props.slot_of(k) {
                        let is_data = matches!(po.props.slot(i), Some(Prop { slot: Slot::Data(_), .. }));
                        if is_data {
                            self.heap.proto_mega_ic_insert(tok, first_proto.0, name.0, p.0, i as u32, shape_rc);
                        }
                        return;
                    }
                    cur = po.proto;
                    depth += 1;
                }
            }
            return;
        }
        // Direct (1-hop) prototype hit.
        let direct_hit = {
            let po = self.heap.get(first_proto);
            if Self::ic_plain(po) {
                po.props.slot_of(k).map(|i| {
                    let prop = po.props.slot(i);
                    let is_data = matches!(prop, Some(Prop { slot: Slot::Data(_), .. }));
                    let is_setter = matches!(prop, Some(Prop { slot: Slot::Accessor { set: Some(_), .. }, .. }));
                    (i, po.props.token(), po.props.shape().cloned(), is_data, is_setter)
                })
            } else {
                None
            }
        };
        if let Some((i, holder_tok, holder_shape_rc, is_data, is_setter)) = direct_hit {
            if for_set && !is_setter {
                return;
            }
            let new_poly_len = {
                let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
                Self::ic_displace(e, tok, first_proto.0);
                e.shape.set(tok);
                e.holder.set(first_proto.0);
                e.holder_shape.set(holder_tok);
                e.slot.set(i as u32);
                e.with_extra_mut(|ex| {
                    ex.keep = (shape_rc.clone(), holder_shape_rc);
                    ex.chain.clear();
                });
                e.poly_len.get()
            };
            if !for_set && is_data && new_poly_len as usize >= crate::bytecode::IC_POLY_MAX {
                self.heap.proto_mega_ic_insert(tok, first_proto.0, name.0, first_proto.0, i as u32, shape_rc);
            }
            return;
        }
        // Further up (methods of class hierarchies, the DOM's prototypes).
        let fills = self.frames[self.frames.len() - 1].code.ics[ic as usize].deep_fills.get();
        let want_chain = fills < 4;
        let mut chain = Vec::new();
        let mut cur = Some(first_proto);
        let mut depth = 0usize;
        while let Some(p) = cur {
            if depth >= crate::bytecode::IC_MAX_DEPTH {
                return;
            }
            let po = self.heap.get(p);
            if !Self::ic_plain(po) {
                return;
            }
            if want_chain {
                chain.push((p.0, po.props.token(), po.props.shape().cloned()));
            }
            if let Some(i) = po.props.slot_of(k) {
                if depth < 1 {
                    return;
                }
                let prop = po.props.slot(i);
                let is_data = matches!(prop, Some(Prop { slot: Slot::Data(_), .. }));
                let is_setter = matches!(prop, Some(Prop { slot: Slot::Accessor { set: Some(_), .. }, .. }));
                if for_set && !is_setter {
                    return;
                }
                if want_chain {
                    let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
                    e.deep_fills.set(fills + 1);
                    e.shape.set(tok);
                    e.holder.set(crate::bytecode::IC_DEEP);
                    e.slot.set(i as u32);
                    e.with_extra_mut(|ex| {
                        ex.keep = (shape_rc.clone(), None);
                        ex.chain = chain;
                    });
                }
                if !for_set && is_data {
                    self.heap.proto_mega_ic_insert(tok, first_proto.0, name.0, p.0, i as u32, shape_rc);
                }
                return;
            }
            cur = po.proto;
            depth += 1;
        }
    }

    /// Records where `String.prototype` holds `name`, for reads on string primitives.
    fn fill_ic_str(&self, ic: u32, name: Atom) {
        if name == atoms::LENGTH {
            return;
        }
        let e = &self.frames[self.frames.len() - 1].code.ics[ic as usize];
        let sp = self.intr.string_proto;
        let po = self.heap.get(sp);
        if !Self::ic_plain(po) {
            return;
        }
        if let Some(i) = po.props.slot_of(PropKey::Atom(name)) {
            e.shape.set(crate::bytecode::IC_STRING);
            e.holder.set(sp.0);
            e.holder_shape.set(po.props.token());
            e.slot.set(i as u32);
            e.with_extra_mut(|ex| {
                ex.keep = (None, po.props.shape().cloned());
                ex.chain.clear();
            });
        }
    }

    /// `typeof v` as a (shared, interned) string value.
    pub(crate) fn type_of_value(&self, v: &Value) -> Value {
        let a = match self.type_of(v) {
            "undefined" => atoms::UNDEFINED,
            "object" => atoms::OBJECT,
            "boolean" => atoms::BOOLEAN,
            "number" => atoms::NUMBER,
            "string" => atoms::STRING,
            "symbol" => atoms::SYMBOL,
            "bigint" => atoms::BIGINT,
            _ => atoms::FUNCTION,
        };
        Value::String(self.interner.get(a).clone())
    }
    pub(crate) fn env_at(&self, hops: u16) -> EnvId {
        let mut e = self.frames[self.frames.len() - 1].env;
        for _ in 0..hops {
            match self.heap.env(e).parent {
                Some(p) => e = p,
                None => break,
            }
        }
        e
    }

    /// Bytes allocated since the last collection (heap cells + string storage).
    pub(crate) fn pending_bytes(&self) -> usize {
        self.heap.bytes + crate::value::str_alloc_total().wrapping_sub(self.str_alloc_mark)
    }
    fn byte_trigger(&self) -> usize {
        match self.memory_limit {
            Some(l) => {
                let headroom = l.saturating_sub(self.live_bytes);
                let scaled = (self.live_bytes / 2).max(l / 8).min(headroom / 2);
                scaled.clamp(1 << 20, 192 << 20)
            }
            None => (4 << 20).max(self.live_bytes),
        }
    }
    /// Accounts for `bytes` of growth outside object allocation (array
    /// elements, buffers). Allocating more than the whole memory limit
    /// between two safe points terminates the script.
    pub(crate) fn charge(&mut self, bytes: usize) {
        self.heap.bytes += bytes;
        if let Some(limit) = self.memory_limit {
            if self.heap.bytes > limit {
                self.terminate_with("memory limit exceeded");
            }
        }
    }
    /// RangeError if a string of `len` code units may not be created.
    pub(crate) fn check_str_len(&mut self, len: f64) -> Result<(), Value> {
        if len > self.max_str_len as f64 {
            return Err(self.range_error("Invalid string length"));
        }
        Ok(())
    }

    pub(crate) fn terminate(&mut self) -> Value {
        self.terminate_with("budget exceeded or interrupted")
    }

    pub(crate) fn terminate_with(&mut self, reason: &'static str) -> Value {
        if !self.terminated {
            self.terminated_at = self.stack_trace();
            self.terminated_reason = reason;
        }
        self.terminated = true;
        Value::Undefined
    }

    /// GC and budget check; called at loop back-edges and calls.
    #[inline]
    fn safepoint(&mut self, tbase: usize) -> Result<(), Value> {
        if let Some(s) = &mut self.steps_left {
            if *s == 0 {
                return Err(self.terminate_with("step budget exceeded"));
            }
            *s -= 1;
        }
        self.tick = self.tick.wrapping_add(1);
        if self.tick & 0x3ff == 0 {
            if self.interrupt.load(Ordering::Relaxed) {
                return Err(self.terminate_with("interrupted"));
            }
            if let Some(d) = self.deadline {
                if std::time::Instant::now() >= d {
                    return Err(self.terminate_with("time limit exceeded"));
                }
            }
            if self.profile.is_some() {
                self.sample();
            }
        }
        if self.heap.allocated >= self.heap.threshold || self.pending_bytes() >= self.byte_trigger() {
            self.temp_roots.truncate(tbase);
            self.collect();
            if let Some(limit) = self.memory_limit {
                if self.live_bytes > limit {
                    return Err(self.terminate_with("memory limit exceeded"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn make_closure(&mut self, proto: Rc<FuncProto>, env: EnvId) -> ObjId {
        let o = self.make_closure_unrooted(proto, env);
        self.temp_roots.fpush(o);
        o
    }

    #[inline]
    pub(crate) fn make_closure_unrooted(&mut self, proto: Rc<FuncProto>, env: EnvId) -> ObjId {
        self.make_closure_cap_unrooted(proto, env, None)
    }

    pub(crate) fn make_closure_cap_unrooted(&mut self, proto: Rc<FuncProto>, env: EnvId, captured: Option<Value>) -> ObjId {
        let fproto = match (proto.is_async, proto.is_generator) {
            (true, true) => self.intr.async_generator_fn_proto,
            (false, true) => self.intr.generator_fn_proto,
            (true, false) => self.intr.async_fn_proto,
            _ => self.intr.function_proto,
        };
        let lazy_proto = proto.kind == FuncKind::Normal && !proto.is_async && !proto.is_generator;
        let is_gen = proto.is_generator;
        let is_async = proto.is_async;
        let o = self.heap.alloc(Object::new(
            Some(fproto),
            Kind::Closure(Closure { proto, env, captured, extra: None, lazy_proto, lazy_fn_props: true, realm: self.realm }),
        ));
        if is_gen {
            self.temp_roots.fpush(o);
            let gp = if is_async { self.intr.async_generator_proto } else { self.intr.generator_proto };
            let p = self.alloc(Object::new(Some(gp), Kind::Ordinary));
            self.raw_set(o, PropKey::Atom(atoms::PROTOTYPE), Value::Object(p), W);
        }
        o
    }

    fn push_closure_frame(&mut self, fobj: ObjId, this: Value, mut args: Vec<Value>, new_target: Value, is_construct: bool) -> Result<(), Value> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let (code, parent, realm) = match &self.heap.get(fobj).kind {
            Kind::Closure(c) => (c.proto.clone(), c.env, c.realm),
            _ => return Err(self.type_error("not a function")),
        };
        let this = if code.kind == FuncKind::Arrow {
            Value::Object(self.global_for(realm))
        } else if code.strict {
            this
        } else {
            match this {
                Value::Undefined | Value::Null => Value::Object(self.global_for(realm)),
                Value::Object(_) => this,
                prim => Value::Object(self.to_object(&prim)?),
            }
        };
        let env = if code.no_env { parent } else { self.heap.alloc_env(Some(parent), code.nslots as usize) };
        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
        if !code.param_slots.is_empty() {
            let Heap { envs, reg_stack, .. } = &mut self.heap;
            let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
            let slots = envs[ei].slots_slice_mut();
            let rb = reg_base as usize;
            let mut put = |s: u16, v: Value| {
                let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                if let Some(slot) = slot {
                    *slot = Some(v);
                }
            };
            if code.needs_args {
                for (i, &s) in code.param_slots.iter().enumerate() {
                    put(s, args.get(i).cloned().unwrap_or(Value::Undefined));
                }
            } else {
                let n = code.param_slots.len();
                let mut it = args.drain(..);
                for &s in &code.param_slots[..n] {
                    put(s, it.next().unwrap_or(Value::Undefined));
                }
            }
        }
        let frame_base = self.heap.val_stack.len() as u32;
        let (arg_base, argc, stack_base) = if code.needs_args {
            let argc = args.len() as u32;
            self.heap.val_stack.extend(args.drain(..));
            self.recycle_vec(args);
            (frame_base, argc, self.heap.val_stack.len() as u32)
        } else {
            self.recycle_vec(args);
            (frame_base, 0u32, frame_base)
        };
        let pc = code.entry_pc;
        let handler_base = self.heap.handler_stack.len() as u32;
        let caller_realm = if realm == self.realm { realm } else { self.enter_realm(realm) };
        self.frames.push(Frame {
            code,
            pc,
            frame_base,
            arg_base,
            argc,
            stack_base,
            reg_base,
            handler_base,
            env,
            func: Some(fobj),
            this,
            new_target,
            ret: Value::Undefined,
            is_construct,
            gen_obj: None,
            in_delegate: false,
            realm,
            caller_realm,
        });
        Ok(())
    }

    /// `Op::Call(n)` of a closure: arguments stay on the contiguous stack (or
    /// move directly into `reg_stack` / `env.slots` when `!code.needs_args`),
    /// doing zero `Vec` allocations or pooling.
    #[inline(always)]
    pub(crate) fn call_closure_fast(&mut self, n: usize) -> Result<bool, Value> {
        let fi = self.frames.len() - 1;
        let stack_base = self.frames[fi].stack_base as usize;
        let slen = self.heap.val_stack.len();
        if slen < stack_base + n + 2 || self.terminated || self.frames.len() >= MAX_FRAMES {
            return Ok(false);
        }
        let callee_pos = slen - n - 2;
        let fo = match self.heap.val_stack[callee_pos] {
            Value::Object(o) => o,
            _ => return Ok(false),
        };
        let (code, parent, realm) = match &self.heap.get(fo).kind {
            Kind::Closure(c) if c.proto.fast_reg_call && c.realm == self.realm && n <= c.proto.param_slots.len() => {
                let code = c.proto.clone();
                let parent = c.env;
                let realm = c.realm;
                let this = if code.kind == FuncKind::Arrow {
                    if matches!(self.heap.val_stack[callee_pos + 1], Value::String(_) | Value::BigInt(_)) {
                        self.heap.val_stack[callee_pos + 1] = Value::Undefined;
                    }
                    Value::Object(self.global)
                } else {
                    let raw = std::mem::replace(&mut self.heap.val_stack[callee_pos + 1], Value::Undefined);
                    if code.strict {
                        raw
                    } else {
                        match raw {
                            Value::Undefined | Value::Null => Value::Object(self.global),
                            Value::Object(_) => raw,
                            prim => Value::Object(self.to_object(&prim)?),
                        }
                    }
                };
                let nregs = code.nregs as usize;
                let nparams = code.param_slots.len();
                let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                let rb = reg_stack.len();
                if nregs > 0 {
                    if reg_stack.capacity() - rb < nregs {
                        grow_n(reg_stack, nregs);
                    }
                    // SAFETY: `reg_stack` has capacity for `nregs`, `val_stack` has `n` args at `callee_pos + 2`,
                    // and `n <= nparams <= nregs`. Args are moved out before `val_stack.set_len(callee_pos)`.
                    unsafe {
                        let vp = val_stack.as_ptr().add(callee_pos + 2);
                        let rp = reg_stack.as_mut_ptr().add(rb);
                        for i in 0..n {
                            rp.add(i).write(Some(vp.add(i).read()));
                        }
                        for i in n..nparams {
                            rp.add(i).write(Some(Value::Undefined));
                        }
                        for i in nparams..nregs {
                            rp.add(i).write(None);
                        }
                        reg_stack.set_len(rb + nregs);
                    }
                }
                // SAFETY: `callee_pos` holds `Object(fo)`, `callee_pos + 1` was replaced/cleared above,
                // and `callee_pos + 2..callee_pos + 2 + n` were moved into `reg_stack`.
                unsafe { val_stack.set_len(callee_pos) };
                let pc = code.entry_pc;
                let handler_base = self.heap.handler_stack.len() as u32;
                if self.frames.len() == self.frames.capacity() {
                    grow_one(&mut self.frames);
                }
                unsafe {
                    let len = self.frames.len();
                    self.frames.as_mut_ptr().add(len).write(Frame {
                        code,
                        pc,
                        frame_base: callee_pos as u32,
                        arg_base: callee_pos as u32,
                        argc: 0,
                        stack_base: callee_pos as u32,
                        reg_base: rb as u32,
                        handler_base,
                        env: parent,
                        func: Some(fo),
                        this,
                        new_target: Value::Undefined,
                        ret: Value::Undefined,
                        is_construct: false,
                        gen_obj: None,
                        in_delegate: false,
                        realm,
                        caller_realm: realm,
                    });
                    self.frames.set_len(len + 1);
                }
                return Ok(true);
            }
            Kind::Closure(c) if !c.proto.is_class_ctor() => {
                // Fast zero-frame leaf closure (`() => x`, `get() { return this.a; }`, `() => { c++; return c; }`).
                if c.proto.upval_fast.is_some() {
                    let this_v = self.heap.val_stack[callee_pos + 1].clone();
                    if let Some(v) = self.eval_upval_fast(fo, &this_v) {
                        self.heap.val_stack.truncate(callee_pos);
                        self.heap.val_stack.fpush(v);
                        return Ok(true);
                    }
                }
                let Kind::Closure(c) = &self.heap.get(fo).kind else { unreachable!() };
                (c.proto.clone(), c.env, c.realm)
            }
            _ => return Ok(false),
        };
        let this = if code.kind == FuncKind::Arrow {
            Value::Object(self.global_for(realm))
        } else {
            let this = std::mem::replace(&mut self.heap.val_stack[callee_pos + 1], Value::Undefined);
            if code.strict {
                this
            } else {
                match this {
                    Value::Undefined | Value::Null => Value::Object(self.global_for(realm)),
                    Value::Object(_) => this,
                    prim => Value::Object(self.to_object(&prim)?),
                }
            }
        };
        let env = if code.no_env { parent } else { self.heap.alloc_env(Some(parent), code.nslots as usize) };
        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
        let (arg_base, argc, new_stack_base) = if !code.needs_args {
            if !code.param_slots.is_empty() {
                if code.no_env {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    let args_start = callee_pos + 2;
                    let rb = reg_base as usize;
                    let nparams = code.param_slots.len();
                    let copy_n = n.min(nparams);
                    let rlen = reg_stack.len();
                    // SAFETY: `val_stack[args_start..args_start+copy_n]` holds valid Values which
                    // we move out directly without overwriting with Undefined when `n <= nparams`
                    // (since `val_stack` is shrunk to `callee_pos` immediately below).
                    if n <= nparams && code.kind != FuncKind::Arrow {
                        unsafe {
                            let vp = val_stack.as_ptr().add(args_start);
                            let rp = reg_stack.as_mut_ptr().add(rb);
                            for i in 0..copy_n {
                                let idx = (*code.param_slots.get_unchecked(i) & !REG_FLAG) as usize;
                                if rb + idx < rlen {
                                    rp.add(idx).write(Some(vp.add(i).read()));
                                }
                            }
                            for i in copy_n..nparams {
                                let idx = (*code.param_slots.get_unchecked(i) & !REG_FLAG) as usize;
                                if rb + idx < rlen {
                                    rp.add(idx).write(Some(Value::Undefined));
                                }
                            }
                            val_stack.set_len(callee_pos);
                        }
                    } else {
                        for (i, &s) in code.param_slots.iter().enumerate() {
                            let v = if i < n { std::mem::replace(&mut val_stack[args_start + i], Value::Undefined) } else { Value::Undefined };
                            if let Some(slot) = reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) {
                                *slot = Some(v);
                            }
                        }
                        val_stack.truncate(callee_pos);
                    }
                } else {
                    let Heap { envs, val_stack, reg_stack, .. } = &mut self.heap;
                    let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
                    let slots = envs[ei].slots_slice_mut();
                    let args_start = callee_pos + 2;
                    let rb = reg_base as usize;
                    for (i, &s) in code.param_slots.iter().enumerate() {
                        let v = if i < n { std::mem::replace(&mut val_stack[args_start + i], Value::Undefined) } else { Value::Undefined };
                        let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                        if let Some(slot) = slot {
                            *slot = Some(v);
                        }
                    }
                    if n <= code.param_slots.len() && code.kind != FuncKind::Arrow {
                        unsafe { val_stack.set_len(callee_pos) };
                    } else {
                        val_stack.truncate(callee_pos);
                    }
                }
            } else if n == 0 && code.kind != FuncKind::Arrow {
                unsafe { self.heap.val_stack.set_len(callee_pos) };
            } else {
                self.heap.val_stack.truncate(callee_pos);
            }
            (callee_pos as u32, 0u32, callee_pos as u32)
        } else {
            if code.kind == FuncKind::Arrow {
                self.heap.val_stack[callee_pos + 1] = Value::Undefined;
            }
            if !code.param_slots.is_empty() {
                let Heap { envs, val_stack, reg_stack, .. } = &mut self.heap;
                let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
            let slots = envs[ei].slots_slice_mut();
                let args_start = callee_pos + 2;
                let rb = reg_base as usize;
                for (i, &s) in code.param_slots.iter().enumerate() {
                    let v = if i < n { val_stack[args_start + i].clone() } else { Value::Undefined };
                    let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                    if let Some(slot) = slot {
                        *slot = Some(v);
                    }
                }
            }
            ((callee_pos + 2) as u32, n as u32, slen as u32)
        };
        let pc = code.entry_pc;
        let handler_base = self.heap.handler_stack.len() as u32;
        let caller_realm = if realm == self.realm { realm } else { self.enter_realm(realm) };
        self.frames.reserve(1);
        unsafe {
            let len = self.frames.len();
            self.frames.as_mut_ptr().add(len).write(Frame {
                code,
                pc,
                frame_base: callee_pos as u32,
                arg_base,
                argc,
                stack_base: new_stack_base,
                reg_base,
                handler_base,
                env,
                func: Some(fo),
                this,
                new_target: Value::Undefined,
                ret: Value::Undefined,
                is_construct: false,
                gen_obj: None,
                in_delegate: false,
                realm,
                caller_realm,
            });
            self.frames.set_len(len + 1);
        }
        Ok(true)
    }

    /// Fast zero-argument closure frame push for script getters (`obj.prop`).
    #[inline(never)]
    fn enter_getter_closure_fast(&mut self, fo: ObjId, this: Value) -> Result<bool, Value> {
        if self.terminated || self.frames.len() >= MAX_FRAMES {
            return Ok(false);
        }
        let (code, parent, realm) = match &self.heap.get(fo).kind {
            Kind::Closure(c) if !c.proto.needs_args && !c.proto.is_class_ctor() => (c.proto.clone(), c.env, c.realm),
            _ => return Ok(false),
        };
        let this = if code.kind == FuncKind::Arrow {
            Value::Object(self.global_for(realm))
        } else if code.strict {
            this
        } else {
            match this {
                Value::Undefined | Value::Null => Value::Object(self.global_for(realm)),
                Value::Object(_) => this,
                prim => Value::Object(self.to_object(&prim)?),
            }
        };
        let env = if code.no_env { parent } else { self.heap.alloc_env(Some(parent), code.nslots as usize) };
        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
        if !code.param_slots.is_empty() {
            let Heap { envs, reg_stack, .. } = &mut self.heap;
            let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
            let slots = envs[ei].slots_slice_mut();
            let rb = reg_base as usize;
            for &s in &code.param_slots {
                let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                if let Some(slot) = slot {
                    *slot = Some(Value::Undefined);
                }
            }
        }
        let pc = code.entry_pc;
        let frame_base = self.heap.val_stack.len() as u32;
        let handler_base = self.heap.handler_stack.len() as u32;
        let caller_realm = self.enter_realm(realm);
        self.frames.reserve(1);
        unsafe {
            let len = self.frames.len();
            self.frames.as_mut_ptr().add(len).write(Frame {
                code,
                pc,
                frame_base,
                arg_base: frame_base,
                argc: 0,
                stack_base: frame_base,
                reg_base,
                handler_base,
                env,
                func: Some(fo),
                this,
                new_target: Value::Undefined,
                ret: Value::Undefined,
                is_construct: false,
                gen_obj: None,
                in_delegate: false,
                realm,
                caller_realm,
            });
            self.frames.set_len(len + 1);
        }
        Ok(true)
    }

    #[inline(never)]
    fn add_str_num(x: &JsStr, n: f64) -> Option<Value> {
        if x.len() < 64 {
            let (digits, i) = numconv::int_units(n)?;
            let digits = &digits[i..];
            let mut buf = [0u16; 80];
            let len = x.len() + digits.len();
            buf[..x.len()].copy_from_slice(x.as_slice());
            buf[x.len()..len].copy_from_slice(digits);
            Some(Value::String(JsStr::from_slice(&buf[..len])))
        } else if n >= 0.0 && n <= 9.0 && (n as usize) as f64 == n {
            Some(Value::String(JsStr::concat(x, &JsStr::ascii_digit(n as usize))))
        } else {
            let (digits, i) = numconv::int_units(n)?;
            Some(Value::String(JsStr::concat(x, &JsStr::from_slice(&digits[i..]))))
        }
    }

    #[inline(never)]
    fn try_ic_add(heap: &mut Heap, e: &crate::bytecode::PropIc, o: ObjId, v: Value) -> Result<(), Value> {
        if Self::ic_add_ok(heap, e, o) {
            if let Some(to) = e.extra.borrow().as_deref().and_then(|ex| ex.keep.1.as_ref()) {
                let obj = heap.get_mut(o);
                let is_proto = obj.is_proto;
                obj.props.append_shaped(to, Prop::data(v, WEC));
                if is_proto {
                    heap.bump_proto_epoch();
                }
                return Ok(());
            }
        }
        Err(v)
    }

    /// `Op::New(n)` of a non-derived closure whose `prototype` is a plain own
    /// object and which takes its arguments straight into registers/env.
    #[inline(always)]
    pub(crate) fn construct_closure_fast(&mut self, n: usize) -> Result<bool, Value> {
        let fi = self.frames.len() - 1;
        let stack_base = self.frames[fi].stack_base as usize;
        let slen = self.heap.val_stack.len();
        if slen < stack_base + n + 1 || self.terminated || self.frames.len() >= MAX_FRAMES {
            return Ok(false);
        }
        let callee_pos = slen - n - 1;
        let fo = match self.heap.val_stack[callee_pos] {
            Value::Object(o) => o,
            _ => return Ok(false),
        };
        let (code, parent, proto, realm) = {
            let obj = self.heap.get(fo);
            let c = match &obj.kind {
                Kind::Closure(c)
                    if !c.proto.needs_args
                        && !c.lazy_proto
                        && (c.proto.kind == FuncKind::ClassCtor
                            || (c.proto.kind == FuncKind::Normal && !c.proto.is_async && !c.proto.is_generator)) =>
                {
                    c
                }
                _ => return Ok(false),
            };
            let proto = match obj.props.get(PropKey::Atom(atoms::PROTOTYPE)) {
                Some(Prop { slot: Slot::Data(Value::Object(p)), .. }) => *p,
                _ => return Ok(false),
            };
            (c.proto.clone(), c.env, proto, c.realm)
        };
        let this = Value::Object(self.new_object_with_proto(Some(proto)));
        let env = if code.no_env { parent } else { self.heap.alloc_env(Some(parent), code.nslots as usize) };
        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
        {
            let Heap { envs, val_stack, reg_stack, .. } = &mut self.heap;
            let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
            let slots = envs[ei].slots_slice_mut();
            let args_start = callee_pos + 1;
            let rb = reg_base as usize;
            for (i, &s) in code.param_slots.iter().enumerate() {
                let v = if i < n { std::mem::replace(&mut val_stack[args_start + i], Value::Undefined) } else { Value::Undefined };
                let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                if let Some(slot) = slot {
                    *slot = Some(v);
                }
            }
            if n <= code.param_slots.len() {
                unsafe { val_stack.set_len(callee_pos) };
            } else {
                val_stack.truncate(callee_pos);
            }
        }
        let pc = code.entry_pc;
        let handler_base = self.heap.handler_stack.len() as u32;
        let caller_realm = if realm == self.realm { realm } else { self.enter_realm(realm) };
        self.frames.reserve(1);
        unsafe {
            let len = self.frames.len();
            self.frames.as_mut_ptr().add(len).write(Frame {
                code,
                pc,
                frame_base: callee_pos as u32,
                arg_base: callee_pos as u32,
                argc: 0,
                stack_base: callee_pos as u32,
                reg_base,
                handler_base,
                env,
                func: Some(fo),
                this,
                new_target: Value::Object(fo),
                ret: Value::Undefined,
                is_construct: true,
                gen_obj: None,
                in_delegate: false,
                realm,
                caller_realm,
            });
            self.frames.set_len(len + 1);
        }
        Ok(true)
    }

    /// Frees the environments of a returning frame whose code lets none of
    /// them escape: from its current environment up to (not including) the
    /// closure's own.
    fn free_frame_envs(&mut self, func: Option<ObjId>, env: EnvId) {
        let stop = match func.map(|o| &self.heap.get(o).kind) {
            Some(Kind::Closure(c)) => c.env,
            _ => return,
        };
        // Only when the chain really leads to the closure's environment.
        let mut e = env;
        let mut n = 0;
        while e != stop {
            match self.heap.env(e).parent {
                Some(p) if n < 64 => e = p,
                _ => return,
            }
            n += 1;
        }
        let mut e = env;
        while e != stop {
            let p = self.heap.env(e).parent;
            self.heap.free_env(e);
            match p {
                Some(p) => e = p,
                None => break,
            }
        }
    }

    /// "x.y is not a function" for the call instruction just executed, with
    /// the callee as the source names it (as V8 says it), else the value.
    pub(crate) fn call_site_not_callable(&mut self, v: &Value) -> Value {
        let name = self.frames.last().and_then(|f| f.code.call_name(f.pc.saturating_sub(1)).map(str::to_owned));
        match name {
            Some(n) if !n.is_empty() => self.type_error(&format!("{n} is not a function")),
            _ => self.not_callable(v),
        }
    }

    fn not_callable(&mut self, v: &Value) -> Value {
        let d = self.describe(v);
        self.type_error(&format!("{} is not a function", d))
    }

    /// Starts a call. `Ok(Some(v))`: finished (native); `Ok(None)`: a frame was pushed.
    pub(crate) fn enter_call(&mut self, mut callee: Value, mut this: Value, mut args: Vec<Value>) -> Result<Option<Value>, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 10_000 {
                return Err(self.range_error("Maximum call stack size exceeded"));
            }
            let fo = match &callee {
                Value::Object(o) => *o,
                _ => return Err(self.not_callable(&callee)),
            };
            match &self.heap.get(fo).kind {
                Kind::Closure(c) => {
                    if c.proto.is_class_ctor() {
                        let n = self.interner.atom_string(c.proto.name);
                        return Err(self.type_error(&format!("Class constructor {} cannot be invoked without 'new'", n)));
                    }
                    self.push_closure_frame(fo, this, args, Value::Undefined, false)?;
                    return Ok(None);
                }
                Kind::Native(n) => {
                    match n.special {
                        1 => {
                            if !self.is_callable(&this) {
                                return Err(self.not_callable(&this));
                            }
                            callee = this;
                            this = if args.is_empty() { Value::Undefined } else { args.remove(0) };
                            continue;
                        }
                        2 => {
                            if !self.is_callable(&this) {
                                return Err(self.not_callable(&this));
                            }
                            callee = this;
                            this = args.first().cloned().unwrap_or(Value::Undefined);
                            let list = args.get(1).cloned().unwrap_or(Value::Undefined);
                            self.keep(&callee);
                            self.keep(&this);
                            args = if list.is_nullish() { Vec::new() } else { self.list_from_array_like(&list)? };
                            continue;
                        }
                        _ => {}
                    }
                    let r = self.call_native(fo, &this, &args, Value::Undefined).map(Some);
                    self.recycle_vec(args);
                    return r;
                }
                Kind::Bound(b) => {
                    callee = Value::Object(b.target);
                    this = b.this.clone();
                    if !b.args.is_empty() {
                        let mut a = b.args.clone();
                        a.append(&mut args);
                        args = a;
                    }
                    continue;
                }
                Kind::Proxy(_) => return self.proxy_call(fo, this, args).map(Some),
                _ => return Err(self.not_callable(&callee)),
            }
        }
    }

    pub(crate) fn call_native(&mut self, fobj: ObjId, this: &Value, args: &[Value], new_target: Value) -> Result<Value, Value> {
        if self.native_depth >= max_native_depth() {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let (f, realm) = match &self.heap.get(fobj).kind {
            Kind::Native(n) => (n.f.clone(), n.realm),
            _ => return Err(self.type_error("not a function")),
        };
        let tbase = self.temp_roots.len();
        self.temp_roots.fpush(fobj);
        self.keep(this);
        for a in args {
            self.keep(a);
        }
        self.keep(&new_target);
        let saved_callee = std::mem::replace(&mut self.cur_native, fobj);
        let construct = !new_target.is_undefined();
        let saved_nt = std::mem::replace(&mut self.new_target, new_target);
        self.native_depth += 1;
        self.native_calls.push((fobj, this.clone(), construct, self.frames.len()));
        let saved_realm = self.enter_realm(realm);
        let r = match f {
            NativeFn::Ptr(p) => p(self, this, args),
            NativeFn::Closure(c) => c(self, this.clone(), args),
        };
        self.native_calls.pop();
        if self.realm != saved_realm {
            self.switch_realm(saved_realm);
        }
        self.native_depth -= 1;
        self.cur_native = saved_callee;
        self.new_target = saved_nt;
        self.temp_roots.truncate(tbase);
        match &r {
            Ok(v) | Err(v) => self.keep(v),
        }
        r
    }
}

/// Fast zero-frame evaluator for trivial pure numeric array callbacks (`x => x + 1`, `(a, b) => a + b`).
#[derive(Copy, Clone)]
pub(crate) struct PreparedFastArith {
    pub(crate) a: u8,
    pub(crate) rhs: PreparedRhs,
    pub(crate) op: Op,
}

#[derive(Copy, Clone)]
pub(crate) enum PreparedRhs {
    Reg(u8),
    Num(f64),
}

fn detect_prepared_fast_arith(code: &FuncProto) -> Option<PreparedFastArith> {
    let ep = code.entry_pc;
    let op0 = *code.ops.get(ep)?;
    let arith_op = *code.ops.get(ep + 3)?;
    if !matches!(code.ops.get(ep + 4), Some(Op::Return)) {
        return None;
    }
    if crate::bytecode::fast_arith(&arith_op, 1.0, 1.0).is_none() {
        return None;
    }
    let param_idx = |reg: u16| -> Option<u8> {
        let target = REG_FLAG | reg;
        code.param_slots.iter().position(|&s| s == target).and_then(|i| (i < 4).then_some(i as u8))
    };
    match op0 {
        Op::ArithRR { a, b } => Some(PreparedFastArith {
            a: param_idx(a)?,
            rhs: PreparedRhs::Reg(param_idx(b)?),
            op: arith_op,
        }),
        Op::ArithRI { a, imm } => Some(PreparedFastArith {
            a: param_idx(a)?,
            rhs: PreparedRhs::Num(imm as f64),
            op: arith_op,
        }),
        Op::ArithRK { a, k } => {
            let Value::Number(y) = *code.consts.get(k as usize)? else { return None };
            Some(PreparedFastArith {
                a: param_idx(a)?,
                rhs: PreparedRhs::Num(y),
                op: arith_op,
            })
        }
        _ => None,
    }
}

/// Pre-validated JS closure state for tight native callback loops (`Array.prototype.forEach`,
/// `map`, `filter`, `every`, `some`, `find`, `reduce`, etc.). Hoists closure lookup, `this`
/// binding, realm check, and `native_depth` bookkeeping out of the per-element loop.
pub(crate) struct PreparedCallback {
    pub(crate) fo: ObjId,
    pub(crate) code: Rc<FuncProto>,
    pub(crate) env: EnvId,
    pub(crate) this: Value,
    pub(crate) realm: u16,
    pub(crate) nparams: usize,
    pub(crate) base: usize,
    pub(crate) tbase: usize,
    pub(crate) fast_arith: Option<PreparedFastArith>,
    #[cfg(target_arch = "x86_64")]
    pub(crate) opt_fn: Option<crate::jit::opt_fn::OptFnCall>,
}

impl Runtime {
    /// Prepares a fast callback handle if `f` is a simple same-realm register-only closure
    /// whose `this` value can be pre-bound once. Caller MUST pair a `Some` return with
    /// `finish_prepared_callback` on every exit path.
    pub(crate) fn prepare_callback(&mut self, f: &Value, this: &Value) -> Result<Option<PreparedCallback>, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        let Value::Object(fo) = *f else { return Ok(None) };
        let (code, env, realm) = match &self.heap.get(fo).kind {
            Kind::Closure(c)
                if !c.proto.needs_args
                    && !c.proto.is_class_ctor()
                    && !c.proto.is_generator
                    && !c.proto.is_async
                    && c.proto.no_env
                    && c.realm == self.realm
                    && c.proto.param_slots.iter().all(|&s| s & REG_FLAG != 0) =>
            {
                (c.proto.clone(), c.env, c.realm)
            }
            _ => return Ok(None),
        };
        let this_v = if code.kind == FuncKind::Arrow {
            Value::Object(self.global)
        } else if code.strict {
            this.clone()
        } else {
            match this {
                Value::Undefined | Value::Null => Value::Object(self.global),
                Value::Object(_) => this.clone(),
                // Sloppy-mode primitive `this` must allocate a fresh wrapper per call.
                _ => return Ok(None),
            }
        };
        if self.native_depth >= max_native_depth() || self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        let saved_tbase = self.temp_roots.len();
        self.keep(&this_v);
        let nparams = code.param_slots.len();
        let base = self.frames.len();
        #[cfg(target_arch = "x86_64")]
        let opt_fn = if crate::jit::config().enabled {
            let existing = match &*code.jit.borrow() {
                crate::jit::JitState::Compiled(cf) => cf.opt_fn.as_ref().map(|of| crate::jit::opt_fn::OptFnCall {
                    entry: of.entry_fn(),
                    nparams: of.nparams,
                    self_binding: of.self_binding,
                    env_slot: of.env_slot,
                }),
                _ => None,
            };
            let found = if existing.is_some() {
                existing
            } else if matches!(&*code.jit.borrow(), crate::jit::JitState::Uncompiled) {
                // Compile on demand for array callbacks (will run over many elements).
                if let Some(of) = crate::jit::opt_fn::compile(&code) {
                    let call = crate::jit::opt_fn::OptFnCall {
                        entry: of.entry_fn(),
                        nparams: of.nparams,
                        self_binding: of.self_binding,
                        env_slot: of.env_slot,
                    };
                    if let Some(cf) = crate::jit::baseline::compile(&code, Vec::new(), Some(of)) {
                        *code.jit.borrow_mut() = crate::jit::JitState::Compiled(cf);
                        Some(call)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            found.filter(|of| self.verify_opt_self_binding(env, &code, fo, of.self_binding))
        } else {
            None
        };
        let fast_arith = detect_prepared_fast_arith(&code);
        Ok(Some(PreparedCallback {
            fo,
            code,
            env,
            this: this_v,
            realm,
            nparams,
            base,
            tbase: saved_tbase,
            fast_arith,
            #[cfg(target_arch = "x86_64")]
            opt_fn,
        }))
    }

    /// Balances `prepare_callback`: restores `native_depth` and `temp_roots`.
    #[inline]
    pub(crate) fn finish_prepared_callback(&mut self, cb: PreparedCallback) {
        self.native_depth -= 1;
        self.temp_roots.truncate(cb.tbase);
    }

    /// Invokes a prepared callback with up to 3 arguments `(a0, k, arr)` using the
    /// contiguous stack directly, avoiding `call_value` and `run` per-call overhead.
    #[inline(always)]
    pub(crate) fn invoke_prepared_3(&mut self, cb: &PreparedCallback, a0: Value, k: f64, arr: ObjId) -> Result<Value, Value> {
        if let (Some(fa), Value::Number(x0)) = (cb.fast_arith, &a0) {
            if self.steps_left.is_none() && self.deadline.is_none() && !self.terminated {
                let get_arg = |idx: u8| -> Option<f64> {
                    match idx {
                        0 => Some(*x0),
                        1 => Some(k),
                        _ => None,
                    }
                };
                if let Some(lhs) = get_arg(fa.a) {
                    let rhs = match fa.rhs {
                        PreparedRhs::Reg(i) => get_arg(i),
                        PreparedRhs::Num(n) => Some(n),
                    };
                    if let Some(res) = rhs.and_then(|r| crate::bytecode::fast_arith(&fa.op, lhs, r)) {
                        self.tick = self.tick.wrapping_add(1);
                        if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold {
                            self.tick = self.tick.wrapping_sub(1);
                            let tkeep = self.temp_roots.len();
                            self.safepoint(tkeep)?;
                        }
                        return Ok(Value::Number(res));
                    }
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        if let (Some(of), Value::Number(x0)) = (cb.opt_fn, &a0) {
            if of.env_slot.is_none()
                && of.nparams <= 2
                && self.steps_left.is_none()
                && self.deadline.is_none()
                && self.heap.threshold > 0
                && !self.terminated
            {
                self.tick = self.tick.wrapping_add(1);
                if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold {
                    self.tick = self.tick.wrapping_sub(1);
                    let tkeep = self.temp_roots.len();
                    self.safepoint(tkeep)?;
                }
                let mut args = [*x0, k, 0.0, 0.0];
                let mut out = 0.0f64;
                let mut budget = 20_000_000u32;
                let tag = unsafe { (of.entry)(&mut budget, args.as_mut_ptr(), &mut out) };
                if tag == crate::jit::opt_fn::OPT_RET_NUM {
                    return Ok(Value::Number(out));
                } else if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                    return Ok(Value::Bool(out != 0.0));
                } else if tag == crate::jit::opt_fn::OPT_RET_UNDEF {
                    return Ok(Value::Undefined);
                }
            }
        }
        self.tick = self.tick.wrapping_add(1);
        if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold || self.steps_left.is_some() {
            self.tick = self.tick.wrapping_sub(1);
            let tkeep = self.temp_roots.len();
            self.keep(&a0);
            self.safepoint(tkeep + usize::from(a0.is_object()))?;
            self.temp_roots.truncate(tkeep);
        }
        let nregs = cb.code.nregs as usize;
        let reg_base = push_regs(&mut self.heap.reg_stack, nregs);
        let rb = reg_base as usize;
        let slots = &cb.code.param_slots;
        let nparams = cb.nparams;
        if nparams > 0 {
            self.heap.reg_stack[rb + (slots[0] & !REG_FLAG) as usize] = Some(a0);
            if nparams > 1 {
                self.heap.reg_stack[rb + (slots[1] & !REG_FLAG) as usize] = Some(Value::Number(k));
                if nparams > 2 {
                    self.heap.reg_stack[rb + (slots[2] & !REG_FLAG) as usize] = Some(Value::Object(arr));
                    for &s in &slots[3..] {
                        self.heap.reg_stack[rb + (s & !REG_FLAG) as usize] = Some(Value::Undefined);
                    }
                }
            }
        }
        let frame_base = self.heap.val_stack.len() as u32;
        let handler_base = self.heap.handler_stack.len() as u32;
        self.frames.reserve(1);
        unsafe {
            let len = self.frames.len();
            self.frames.as_mut_ptr().add(len).write(Frame {
                code: cb.code.clone(),
                pc: cb.code.entry_pc,
                frame_base,
                arg_base: frame_base,
                argc: 0,
                stack_base: frame_base,
                reg_base,
                handler_base,
                env: cb.env,
                func: Some(cb.fo),
                this: cb.this.clone(),
                new_target: Value::Undefined,
                ret: Value::Undefined,
                is_construct: false,
                gen_obj: None,
                in_delegate: false,
                realm: cb.realm,
                caller_realm: cb.realm,
            });
            self.frames.set_len(len + 1);
        }
        let run_tbase = self.temp_roots.len();
        loop {
            match self.run_inner(cb.base, run_tbase) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if let Err(e) = self.handle_throw(e, cb.base) {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Invokes a prepared callback with up to 4 arguments `(acc, elem, k, arr)` for `reduce`/`reduceRight`.
    #[inline(always)]
    pub(crate) fn invoke_prepared_4(&mut self, cb: &PreparedCallback, a0: Value, a1: Value, k: f64, arr: ObjId) -> Result<Value, Value> {
        if let (Some(fa), Value::Number(x0), Value::Number(x1)) = (cb.fast_arith, &a0, &a1) {
            if self.steps_left.is_none() && self.deadline.is_none() && !self.terminated {
                let get_arg = |idx: u8| -> Option<f64> {
                    match idx {
                        0 => Some(*x0),
                        1 => Some(*x1),
                        2 => Some(k),
                        _ => None,
                    }
                };
                if let Some(lhs) = get_arg(fa.a) {
                    let rhs = match fa.rhs {
                        PreparedRhs::Reg(i) => get_arg(i),
                        PreparedRhs::Num(n) => Some(n),
                    };
                    if let Some(res) = rhs.and_then(|r| crate::bytecode::fast_arith(&fa.op, lhs, r)) {
                        self.tick = self.tick.wrapping_add(1);
                        if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold {
                            self.tick = self.tick.wrapping_sub(1);
                            let tkeep = self.temp_roots.len();
                            self.safepoint(tkeep)?;
                        }
                        return Ok(Value::Number(res));
                    }
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        if let (Some(of), Value::Number(x0), Value::Number(x1)) = (cb.opt_fn, &a0, &a1) {
            if of.env_slot.is_none()
                && of.nparams <= 3
                && self.steps_left.is_none()
                && self.deadline.is_none()
                && self.heap.threshold > 0
                && !self.terminated
            {
                self.tick = self.tick.wrapping_add(1);
                if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold {
                    self.tick = self.tick.wrapping_sub(1);
                    let tkeep = self.temp_roots.len();
                    self.safepoint(tkeep)?;
                }
                let mut args = [*x0, *x1, k, 0.0];
                let mut out = 0.0f64;
                let mut budget = 20_000_000u32;
                let tag = unsafe { (of.entry)(&mut budget, args.as_mut_ptr(), &mut out) };
                if tag == crate::jit::opt_fn::OPT_RET_NUM {
                    return Ok(Value::Number(out));
                } else if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                    return Ok(Value::Bool(out != 0.0));
                } else if tag == crate::jit::opt_fn::OPT_RET_UNDEF {
                    return Ok(Value::Undefined);
                }
            }
        }
        self.tick = self.tick.wrapping_add(1);
        if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold || self.steps_left.is_some() {
            self.tick = self.tick.wrapping_sub(1);
            let tkeep = self.temp_roots.len();
            self.keep(&a0);
            self.keep(&a1);
            let keep_len = self.temp_roots.len();
            self.safepoint(keep_len)?;
            self.temp_roots.truncate(tkeep);
        }
        let nregs = cb.code.nregs as usize;
        let reg_base = push_regs(&mut self.heap.reg_stack, nregs);
        let rb = reg_base as usize;
        let slots = &cb.code.param_slots;
        let nparams = cb.nparams;
        if nparams > 0 {
            self.heap.reg_stack[rb + (slots[0] & !REG_FLAG) as usize] = Some(a0);
            if nparams > 1 {
                self.heap.reg_stack[rb + (slots[1] & !REG_FLAG) as usize] = Some(a1);
                if nparams > 2 {
                    self.heap.reg_stack[rb + (slots[2] & !REG_FLAG) as usize] = Some(Value::Number(k));
                    if nparams > 3 {
                        self.heap.reg_stack[rb + (slots[3] & !REG_FLAG) as usize] = Some(Value::Object(arr));
                        for &s in &slots[4..] {
                            self.heap.reg_stack[rb + (s & !REG_FLAG) as usize] = Some(Value::Undefined);
                        }
                    }
                }
            }
        }
        let frame_base = self.heap.val_stack.len() as u32;
        let handler_base = self.heap.handler_stack.len() as u32;
        self.frames.reserve(1);
        unsafe {
            let len = self.frames.len();
            self.frames.as_mut_ptr().add(len).write(Frame {
                code: cb.code.clone(),
                pc: cb.code.entry_pc,
                frame_base,
                arg_base: frame_base,
                argc: 0,
                stack_base: frame_base,
                reg_base,
                handler_base,
                env: cb.env,
                func: Some(cb.fo),
                this: cb.this.clone(),
                new_target: Value::Undefined,
                ret: Value::Undefined,
                is_construct: false,
                gen_obj: None,
                in_delegate: false,
                realm: cb.realm,
                caller_realm: cb.realm,
            });
            self.frames.set_len(len + 1);
        }
        let run_tbase = self.temp_roots.len();
        loop {
            match self.run_inner(cb.base, run_tbase) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if let Err(e) = self.handle_throw(e, cb.base) {
                        return Err(e);
                    }
                }
            }
        }
    }
}

impl Runtime {
    /// [[Call]].
    pub fn call_value(&mut self, f: &Value, this: &Value, args: &[Value]) -> Result<Value, Value> {
        let base = self.frames.len();
        if !self.terminated && base < MAX_FRAMES {
            if let Value::Object(fo) = *f {
                if let Kind::Closure(c) = &self.heap.get(fo).kind {
                    if !c.proto.needs_args && !c.proto.is_class_ctor() {
                        let code = c.proto.clone();
                        let parent = c.env;
                        let realm = c.realm;
                        let this_v = if code.kind == FuncKind::Arrow {
                            Value::Object(self.global_for(realm))
                        } else if code.strict {
                            this.clone()
                        } else {
                            match this {
                                Value::Undefined | Value::Null => Value::Object(self.global_for(realm)),
                                Value::Object(_) => this.clone(),
                                prim => Value::Object(self.to_object(prim)?),
                            }
                        };
                        let env = if code.no_env { parent } else { self.heap.alloc_env(Some(parent), code.nslots as usize) };
                        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
                        if !code.param_slots.is_empty() {
                            let Heap { envs, reg_stack, .. } = &mut self.heap;
                            let ei = (env.0 as usize).min(envs.len().saturating_sub(1));
            let slots = envs[ei].slots_slice_mut();
                            let rb = reg_base as usize;
                            for (i, &s) in code.param_slots.iter().enumerate() {
                                let v = args.get(i).cloned().unwrap_or(Value::Undefined);
                                let slot = if s & REG_FLAG != 0 { reg_stack.get_mut(rb + (s & !REG_FLAG) as usize) } else { slots.get_mut(s as usize) };
                                if let Some(slot) = slot {
                                    *slot = Some(v);
                                }
                            }
                        }
                        let pc = code.entry_pc;
                        let frame_base = self.heap.val_stack.len() as u32;
                        let handler_base = self.heap.handler_stack.len() as u32;
                        let caller_realm = self.enter_realm(realm);
                        self.frames.reserve(1);
                        unsafe {
                            let len = self.frames.len();
                            self.frames.as_mut_ptr().add(len).write(Frame {
                                code,
                                pc,
                                frame_base,
                                arg_base: frame_base,
                                argc: 0,
                                stack_base: frame_base,
                                reg_base,
                                handler_base,
                                env,
                                func: Some(fo),
                                this: this_v,
                                new_target: Value::Undefined,
                                ret: Value::Undefined,
                                is_construct: false,
                                gen_obj: None,
                                in_delegate: false,
                                realm,
                                caller_realm,
                            });
                            self.frames.set_len(len + 1);
                        }
                        #[cfg(target_arch = "x86_64")]
                        if crate::jit::config().enabled && self.native_depth + 16 < MAX_NATIVE_DEPTH {
                            let tbase = self.temp_roots.len();
                            let can_direct_ret = !self.frames[base].code.env_local && self.frames[base].caller_realm == self.realm;
                            self.native_depth += 1;
                            let try_res = self.try_run_jit(tbase, None);
                            self.native_depth -= 1;
                            match try_res {
                                Ok(()) => {
                                    if can_direct_ret && self.frames[base].pc >= self.frames[base].code.ops.len() {
                                        let f = &self.frames[base];
                                        let stack_base = f.stack_base as usize;
                                        let frame_base = f.frame_base as usize;
                                        let reg_base = f.reg_base as usize;
                                        let handler_base = f.handler_base as usize;
                                        let v = if self.heap.val_stack.len() > stack_base {
                                            self.heap.val_stack.pop().unwrap()
                                        } else {
                                            Value::Undefined
                                        };
                                        self.heap.val_stack.truncate(frame_base);
                                        if self.heap.reg_stack.len() != reg_base {
                                            self.heap.reg_stack.truncate(reg_base);
                                        }
                                        if self.heap.handler_stack.len() != handler_base {
                                            self.heap.handler_stack.truncate(handler_base);
                                        }
                                        self.frames.truncate(base);
                                        self.temp_roots.truncate(tbase);
                                        return Ok(v);
                                    }
                                }
                                Err(err) => {
                                    if let Err(e) = self.handle_throw(err, base) {
                                        self.temp_roots.truncate(tbase);
                                        return Err(e);
                                    }
                                }
                            }
                        }
                        return self.run(base);
                    }
                }
            }
        }
        let mut list = self.take_vec();
        list.extend_from_slice(args);
        match self.enter_call(f.clone(), this.clone(), list)? {
            Some(v) => Ok(v),
            None => self.run(base),
        }
    }

    /// `Ok(Some(v))`: finished; `Ok(None)`: a frame was pushed.
    pub(crate) fn enter_construct(&mut self, callee: Value, args: Vec<Value>, new_target: Value) -> Result<Option<Value>, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        let fo = match &callee {
            Value::Object(o) if self.is_constructor(&callee) => *o,
            _ => {
                let d = self.describe(&callee);
                return Err(self.type_error(&format!("{} is not a constructor", d)));
            }
        };
        enum K {
            Closure(bool),
            Native(Ctor),
            Bound(ObjId, Vec<Value>),
            Proxy,
        }
        let k = match &self.heap.get(fo).kind {
            Kind::Closure(c) => K::Closure(c.proto.kind == FuncKind::DerivedCtor),
            Kind::Native(n) => K::Native(n.ctor),
            Kind::Bound(b) => K::Bound(b.target, b.args.clone()),
            _ => K::Proxy,
        };
        match k {
            K::Closure(derived) => {
                let this = if derived {
                    Value::Undefined
                } else {
                    let proto = self.proto_from_ctor(&new_target, self.intr.object_proto)?;
                    Value::Object(self.new_object_with_proto(Some(proto)))
                };
                self.push_closure_frame(fo, this, args, new_target, true)?;
                // push_closure_frame coerces `this` for sloppy functions; undo for derived.
                if derived {
                    let n = self.frames.len() - 1;
                    self.frames[n].this = Value::Undefined;
                }
                Ok(None)
            }
            K::Native(Ctor::Builtin) => self.call_native(fo, &Value::Undefined, &args, new_target).map(Some),
            K::Native(_) => {
                let proto = self.proto_from_ctor(&new_target, self.intr.object_proto)?;
                let this = Value::Object(self.new_object_with_proto(Some(proto)));
                let r = self.call_native(fo, &this, &args, new_target)?;
                Ok(Some(if r.is_object() { r } else { this }))
            }
            K::Bound(target, mut bargs) => {
                bargs.extend(args);
                let nt = if matches!(&new_target, Value::Object(n) if *n == fo) { Value::Object(target) } else { new_target };
                self.enter_construct(Value::Object(target), bargs, nt)
            }
            K::Proxy => self.proxy_construct(fo, args, new_target).map(Some),
        }
    }

    /// [[Construct]].
    pub fn construct_value(&mut self, f: &Value, args: &[Value], new_target: Option<&Value>) -> Result<Value, Value> {
        let base = self.frames.len();
        let nt = new_target.cloned().unwrap_or_else(|| f.clone());
        match self.enter_construct(f.clone(), args.to_vec(), nt)? {
            Some(v) => Ok(v),
            None => self.run(base),
        }
    }

    /// GetPrototypeFromConstructor (§10.1.14).
    pub(crate) fn proto_from_ctor(&mut self, ctor: &Value, default: ObjId) -> Result<ObjId, Value> {
        if let Value::Object(c) = ctor {
            let p = self.get_prop(*c, PropKey::Atom(atoms::PROTOTYPE), ctor)?;
            if let Value::Object(p) = p {
                return Ok(p);
            }
            // §7.3.24 GetFunctionRealm(constructor): a revoked Proxy throws TypeError.
            let mut cur = *c;
            loop {
                match &self.heap.get(cur).kind {
                    Kind::Proxy(pd) => match pd.target {
                        Some(t) if pd.handler.is_some() => cur = t,
                        _ => return Err(self.type_error("Cannot perform 'GetFunctionRealm' on a proxy that has been revoked")),
                    },
                    Kind::Bound(b) => cur = b.target,
                    _ => break,
                }
            }
        }
        Ok(default)
    }

    /// Prototype for an object being created by a built-in constructor.
    pub(crate) fn proto_for_new(&mut self, default: ObjId) -> Result<ObjId, Value> {
        let nt = self.new_target.clone();
        if nt.is_undefined() {
            return Ok(default);
        }
        self.proto_from_ctor(&nt, default)
    }

    // ---- the loop ----

    /// Runs frames until the frame stack is back down to `base` entries.
    pub(crate) fn run(&mut self, base: usize) -> Result<Value, Value> {
        if self.native_depth >= max_native_depth() {
            self.unwind_to(base);
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        let tbase = self.temp_roots.len();
        let r = loop {
            match self.run_inner(base, tbase) {
                Ok(v) => break Ok(v),
                Err(e) => {
                    if let Err(e) = self.handle_throw(e, base) {
                        break Err(e);
                    }
                }
            }
        };
        self.native_depth -= 1;
        self.temp_roots.truncate(tbase);
        match &r {
            Ok(v) | Err(v) => self.keep(v),
        }
        r
    }

    fn unwind_to(&mut self, base: usize) {
        while self.frames.len() > base {
            self.pop_frame();
        }
    }

    /// Pops the top frame, truncates its stack/register/handler slices, and goes back to its caller's realm.
    pub(crate) fn pop_frame(&mut self) -> Option<Frame> {
        let f = self.frames.pop()?;
        self.heap.val_stack.truncate(f.frame_base as usize);
        self.heap.reg_stack.truncate(f.reg_base as usize);
        self.heap.handler_stack.truncate(f.handler_base as usize);
        if f.caller_realm != self.realm {
            self.switch_realm(f.caller_realm);
        }
        Some(f)
    }

    /// Pops the top frame and snapshots its stack/args/registers/handlers for generator/async suspension.
    fn suspend_frame(&mut self) -> Option<SuspendedFrame> {
        let f = self.frames.pop()?;
        let stack = self.heap.val_stack.split_off(f.stack_base as usize);
        let args = if f.argc > 0 {
            let a0 = f.arg_base as usize;
            let a1 = a0 + f.argc as usize;
            self.heap.val_stack[a0..a1].to_vec()
        } else {
            Vec::new()
        };
        self.heap.val_stack.truncate(f.frame_base as usize);
        let regs = self.heap.reg_stack.split_off(f.reg_base as usize);
        let handlers = self.heap.handler_stack.split_off(f.handler_base as usize);
        if f.caller_realm != self.realm {
            self.switch_realm(f.caller_realm);
        }
        Some(SuspendedFrame { frame: f, stack, args, regs, handlers })
    }

    /// The realm (its global object) of `realm`, current or not.
    #[inline(always)]
    pub(crate) fn global_for(&self, realm: u16) -> ObjId {
        if realm == self.realm { self.global } else { self.realms[realm as usize].global }
    }

    /// Makes `realm` current; returns the realm that was.
    #[inline(always)]
    pub(crate) fn enter_realm(&mut self, realm: u16) -> u16 {
        let prev = self.realm;
        if realm != prev {
            self.switch_realm(realm);
        }
        prev
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn switch_realm(&mut self, realm: u16) {
        if realm == self.realm {
            return;
        }
        // Put the current realm's state back in its slot ...
        let st = &mut self.realms[self.realm as usize];
        st.global = self.global;
        st.global_env = Some(self.global_env);
        std::mem::swap(&mut st.global_lex, &mut self.global_lex);
        std::mem::swap(&mut st.intr, &mut self.intr);
        // ... and take the other one's out of its own (leaving a placeholder).
        let st = &mut self.realms[realm as usize];
        self.global = st.global;
        if let Some(env) = st.global_env.take() {
            self.global_env = env;
        }
        std::mem::swap(&mut st.global_lex, &mut self.global_lex);
        std::mem::swap(&mut st.intr, &mut self.intr);
        self.realm = realm;
        // Global-variable caches of one realm's code must not match another's bindings.
        self.global_lex_gen = self.global_lex_gen.wrapping_add(1);
    }

    /// Finds a handler for `e`; `Err` when it escapes past `base`.
    pub(crate) fn handle_throw(&mut self, e: Value, base: usize) -> Result<(), Value> {
        self.keep(&e);
        if self.debugger.is_some() {
            self.debug_on_throw(&e);
        }
        if debug_throws() {
            // SLOP_DEBUG_THROWS: every exception as it is thrown, caught or
            // not, to see what obfuscated code (anti-bot VMs) trips over.
            let je = self.to_js_error(e.clone());
            let top: Vec<&str> = je.stack.lines().skip(1).take(2).map(str::trim).collect();
            eprintln!("[throw] {}: {} | {}", je.name, je.message.chars().take(200).collect::<String>(), top.join(" | "));
        }
        loop {
            if self.frames.len() <= base {
                return Err(e);
            }
            if self.terminated {
                self.unwind_to(base);
                return Err(e);
            }
            let n = self.frames.len() - 1;
            let handler_base = self.frames[n].handler_base as usize;
            let stack_base = self.frames[n].stack_base as usize;
            while self.heap.handler_stack.len() > handler_base {
                let h = self.heap.handler_stack.pop().unwrap();
                self.heap.val_stack.truncate(stack_base + h.stack_len as usize);
                self.frames[n].env = h.env;
                match h.kind {
                    HKind::Catch => {
                        self.heap.val_stack.fpush(e);
                        self.frames[n].pc = h.pc as usize;
                        return Ok(());
                    }
                    HKind::Finally => {
                        self.heap.val_stack.fpush(e);
                        self.heap.val_stack.fpush(Value::Number(1.0));
                        self.frames[n].pc = h.pc as usize;
                        return Ok(());
                    }
                    HKind::IterClose => {
                        let rec = if self.heap.val_stack.len() > stack_base {
                            self.heap.val_stack.last().cloned()
                        } else {
                            None
                        };
                        if let Some(Value::Object(rec)) = rec {
                            let _ = self.iter_close(rec);
                            if self.terminated {
                                self.unwind_to(base);
                                return Err(e);
                            }
                        }
                    }
                }
            }
            self.pop_frame();
        }
    }

    fn deliver(&mut self, v: Value, base: usize) -> Option<Value> {
        if self.frames.len() <= base {
            return Some(v);
        }
        self.push(v);
        None
    }

    pub(crate) fn throw_tdz(&mut self, name: u32) -> Value {
        if name == atoms::THIS.0 {
            return self.reference_error("Must call super constructor in derived class before accessing 'this' or returning from derived constructor");
        }
        let n = self.interner.atom_string(Atom(name));
        self.reference_error(&format!("Cannot access '{}' before initialization", n))
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn jit_safepoint_inner(&mut self, tbase: usize) -> Result<(), Value> {
        self.safepoint(tbase)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn jit_throw_tdz_inner(&mut self, name: u32) -> Value {
        self.throw_tdz(name)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn verify_opt_self_binding(&self, env: EnvId, proto: &FuncProto, fo: ObjId, binding: crate::jit::opt_fn::SelfBinding) -> bool {
        match binding {
            crate::jit::opt_fn::SelfBinding::None => true,
            crate::jit::opt_fn::SelfBinding::Local { hops, slot } => {
                let mut e = env;
                for _ in 0..hops {
                    match self.heap.env(e).parent {
                        Some(p) => e = p,
                        None => return false,
                    }
                }
                matches!(self.heap.env(e).slot(slot as usize), Some(Some(Value::Object(o))) if *o == fo)
            }
            crate::jit::opt_fn::SelfBinding::Global(ic) => {
                let Some(e) = proto.ics.get(ic as usize) else { return false };
                let name = e.name;
                if let Some((Some(v), _)) = self.global_lex.get(&name) {
                    return matches!(v, Value::Object(o) if *o == fo);
                }
                if self.global_lex.contains_key(&name) {
                    return false;
                }
                let g = self.heap.get(self.global);
                if g.has_host_hooks || matches!(g.kind, Kind::Proxy(_)) {
                    return false;
                }
                matches!(g.props.get(PropKey::Atom(name)), Some(Prop { slot: Slot::Data(Value::Object(o)), .. }) if *o == fo)
            }
        }
    }

    /// Evaluates a zero-frame [`crate::bytecode::UpvalFast`] leaf closure if its fast preconditions hold.
    #[inline(always)]
    pub(crate) fn eval_upval_fast(&mut self, fo: ObjId, this: &Value) -> Option<Value> {
        let inc_target = match &self.heap.get(fo).kind {
            Kind::Closure(c) => match c.proto.upval_fast? {
                crate::bytecode::UpvalFast::Captured { .. } => return c.captured.clone(),
                crate::bytecode::UpvalFast::Env { hops, slot, tdz_name } => {
                    let mut env = c.env;
                    for _ in 0..hops {
                        match self.heap.env(env).parent {
                            Some(p) => env = p,
                            None => break,
                        }
                    }
                    return match self.heap.env(env).slot(slot as usize) {
                        Some(Some(v)) => Some(v.clone()),
                        _ if tdz_name == u32::MAX => Some(Value::Undefined),
                        _ => None,
                    };
                }
                crate::bytecode::UpvalFast::ThisProp { ic } => {
                    if let Value::Object(to) = *this {
                        let e = c.proto.ics.get(ic as usize)?;
                        let shape = e.shape.get();
                        if shape != 0 && e.holder.get() == u32::MAX {
                            let obj = self.heap.get(to);
                            if obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                                if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                    return Some(v.clone());
                                }
                            }
                        }
                    }
                    return None;
                }
                crate::bytecode::UpvalFast::IncReturn { hops, slot, inc } => (c.env, hops, slot, inc),
            },
            _ => return None,
        };
        let (mut env, hops, slot, inc) = inc_target;
        for _ in 0..hops {
            match self.heap.env(env).parent {
                Some(p) => env = p,
                None => break,
            }
        }
        if let Some(Some(Value::Number(num))) = self.heap.env_mut(env).slot_mut(slot as usize) {
            if inc {
                *num += 1.0;
            } else {
                *num -= 1.0;
            }
            return Some(Value::Number(*num));
        }
        None
    }

    /// Zero-frame fast path for closures with [`crate::bytecode::UpvalFast`].
    #[inline(always)]
    pub(crate) fn try_call_upval_fast(&mut self, n: usize) -> Result<bool, Value> {
        if self.terminated || self.frames.len() >= MAX_FRAMES {
            return Ok(false);
        }
        let fi = self.frames.len() - 1;
        let stack_base = self.frames[fi].stack_base as usize;
        let slen = self.heap.val_stack.len();
        if slen < stack_base + n + 2 {
            return Ok(false);
        }
        let callee_pos = slen - n - 2;
        let Value::Object(fo) = self.heap.val_stack[callee_pos] else { return Ok(false) };
        let has_fast = matches!(&self.heap.get(fo).kind, Kind::Closure(c) if c.proto.upval_fast.is_some());
        if !has_fast {
            return Ok(false);
        }
        let this_v = self.heap.val_stack[callee_pos + 1].clone();
        let Some(val) = self.eval_upval_fast(fo, &this_v) else { return Ok(false) };
        self.heap.val_stack.truncate(callee_pos);
        self.heap.val_stack.fpush(val);
        Ok(true)
    }

    /// Fast zero-Frame invocation of a Tier-2B unboxed numeric closure (`Op::Call(n)`).
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn try_call_opt_fn_stack(&mut self, n: usize) -> Option<Value> {
        if n == 0 || n > 4 || self.steps_left.is_some() || self.deadline.is_some() || self.heap.threshold == 0 || self.terminated {
            return None;
        }
        let fi = self.frames.len().checked_sub(1)?;
        let stack_base = self.frames[fi].stack_base as usize;
        let slen = self.heap.val_stack.len();
        if slen < stack_base + n + 2 {
            return None;
        }
        let callee_pos = slen - n - 2;
        let Value::Object(fo) = self.heap.val_stack[callee_pos] else { return None };
        let mut args = [0.0f64; 4];
        for i in 0..n {
            match self.heap.val_stack[callee_pos + 2 + i] {
                Value::Number(x) => args[i] = x,
                _ => return None,
            }
        }
        let (entry, self_binding, env, proto) = {
            let Kind::Closure(c) = &self.heap.get(fo).kind else { return None };
            if c.realm != self.realm {
                return None;
            }
            let st = c.proto.jit.borrow();
            let crate::jit::JitState::Compiled(cf) = &*st else { return None };
            let of = cf.opt_fn.as_ref()?;
            if of.nparams != n || of.env_slot.is_some() {
                return None;
            }
            (of.entry_fn(), of.self_binding, c.env, c.proto.clone())
        };
        if !self.verify_opt_self_binding(env, &proto, fo, self_binding) {
            return None;
        }
        if self.interrupt.load(Ordering::Relaxed) {
            return None;
        }
        let mut out = 0.0f64;
        let mut budget = 20_000_000u32;
        let tag = unsafe { entry(&mut budget, args.as_mut_ptr(), &mut out) };
        match tag {
            crate::jit::opt_fn::OPT_RET_NUM => {
                self.heap.val_stack.truncate(callee_pos);
                Some(Value::Number(out))
            }
            crate::jit::opt_fn::OPT_RET_BOOL => {
                self.heap.val_stack.truncate(callee_pos);
                Some(Value::Bool(out != 0.0))
            }
            crate::jit::opt_fn::OPT_RET_UNDEF => {
                self.heap.val_stack.truncate(callee_pos);
                Some(Value::Undefined)
            }
            _ => None,
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn jit_call_not_callable(&mut self, callee: &Value) -> Value {
        self.call_site_not_callable(callee)
    }

    /// Runs the top frame in JIT code starting at `osr_pc` (or `entry_pc` when `osr_pc` is `None`),
    /// compiling it once `FuncProto::hotness` reaches the JIT threshold.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn try_run_jit(&mut self, tbase: usize, osr_pc: Option<u32>) -> Result<(), Value> {
        let cfg = crate::jit::config();
        if !cfg.enabled {
            return Ok(());
        }
        let code = self.frames.last().unwrap().code.clone();
        let entry: crate::jit::abi::JitEntryFn = {
            let state_ref = code.jit.borrow();
            match &*state_ref {
                crate::jit::JitState::Compiled(cf) => {
                    if cf.entry_stats[usize::from(osr_pc.is_some())].off.get() {
                        return Ok(());
                    }
                    let f = match osr_pc {
                        Some(pc) => cf.osr_fn(pc),
                        None => Some(cf.entry_fn()),
                    };
                    match f {
                        Some(fp) => fp,
                        None => return Ok(()),
                    }
                }
                crate::jit::JitState::Failed => return Ok(()),
                crate::jit::JitState::Uncompiled => {
                    drop(state_ref);
                    let h = code.hotness.get().saturating_add(1);
                    code.hotness.set(h);
                    if h < cfg.threshold {
                        return Ok(());
                    }
                    let reg_base = self.frames.last().unwrap().reg_base as usize;
                    let compiled = crate::jit::compile_proto(&code, self, reg_base);
                    *code.jit.borrow_mut() = compiled;
                    let state_ref = code.jit.borrow();
                    match &*state_ref {
                        crate::jit::JitState::Compiled(cf) => match osr_pc {
                            Some(pc) => match cf.osr_fn(pc) {
                                Some(fp) => fp,
                                None => return Ok(()),
                            },
                            None => cf.entry_fn(),
                        },
                        _ => return Ok(()),
                    }
                }
            }
        };
        let mut ctx = crate::jit::abi::JitCtx::from_runtime(self, tbase);
        let tick0 = ctx.tick;
        // SAFETY: `code` (`Rc<FuncProto>`) stays alive across the call, pinning `CodeBuf` in memory;
        // `ctx` points to valid `Runtime` / heap buffers and is synced back immediately on return.
        unsafe {
            entry(&mut ctx);
            self.heap.val_stack.set_len(ctx.val_len);
        }
        // With a step budget the tick counts every back-edge; leave those runs alone.
        if self.steps_left.is_none() && ctx.has_steps == 0 {
            if let crate::jit::JitState::Compiled(cf) = &*code.jit.borrow() {
                let useless = ctx.exit_kind == crate::jit::abi::EXIT_BAILOUT && ctx.tick == tick0;
                cf.entry_stats[usize::from(osr_pc.is_some())].record(useless);
                if ctx.exit_kind == crate::jit::abi::EXIT_BAILOUT && crate::jit::bail_stats_enabled() {
                    if let Some(op) = code.ops.get(ctx.exit_pc) {
                        let off = cf.entry_stats[usize::from(osr_pc.is_some())].off.get();
                        let name = self.interner.atom_string(code.name);
                        crate::jit::record_bail(op, useless, &format!("{}{} {:p}", if osr_pc.is_some() { "osr " } else { "" }, if off { "OFF " } else { "" }, &*code as *const _).replace("0x", &format!("{name}@")));
                    }
                }
            }
        }
        match ctx.exit_kind {
            crate::jit::abi::EXIT_RETURN => {
                let end_pc = code.ops.len();
                self.frames.last_mut().unwrap().pc = end_pc;
                Ok(())
            }
            crate::jit::abi::EXIT_BAILOUT => {
                self.frames.last_mut().unwrap().pc = ctx.exit_pc;
                Ok(())
            }
            _ => Err(ctx.thrown.take().unwrap_or(Value::Undefined)),
        }
    }

    #[allow(clippy::cognitive_complexity)]
    fn run_inner(&mut self, base: usize, tbase: usize) -> Result<Value, Value> {
        macro_rules! top {
            () => {{
                let n = self.frames.len() - 1;
                &mut self.frames[n]
            }};
        }
        if self.frames.len() <= base {
            return Ok(Value::Undefined);
        }
        #[cfg(target_arch = "x86_64")]
        let jit_enabled = crate::jit::config().enabled && self.debugger.is_none();
        #[cfg(target_arch = "x86_64")]
        if jit_enabled && self.frames.last().is_some_and(|f| f.pc == f.code.entry_pc) {
            self.try_run_jit(tbase, None)?;
        }
        let mut pc: usize;
        let mut reg_base: usize;
        let mut stack_base: usize;
        let mut code_ptr: *const FuncProto;
        let mut ops_ptr: *const Op;
        let mut ops_len: usize;
        macro_rules! reload_frame {
            () => {{
                let f = &self.frames[self.frames.len() - 1];
                pc = f.pc;
                reg_base = f.reg_base as usize;
                stack_base = f.stack_base as usize;
                code_ptr = Rc::as_ptr(&f.code);
                ops_ptr = f.code.ops.as_ptr();
                ops_len = f.code.ops.len();
            }};
        }
        macro_rules! sync_pc {
            () => {{
                let n = self.frames.len() - 1;
                self.frames[n].pc = pc;
            }};
        }
        macro_rules! jump {
            ($t:expr) => {
                pc = $t as usize
            };
        }
        reload_frame!();
        loop {
            let op = if pc < ops_len {
                // SAFETY: `ops_ptr` points to the top frame's `code.ops` of length `ops_len`,
                // kept alive by the frame's `Rc<FuncProto>`.
                let op = unsafe { *ops_ptr.add(pc) };
                pc += 1;
                op
            } else {
                pc += 1;
                Op::Return
            };
            if self.debugger.is_some() {
                sync_pc!();
                self.debug_check(matches!(op, Op::Debugger));
                reload_frame!();
            }
            match op {
                Op::Nop | Op::Debugger => {}
                Op::Undef => self.heap.val_stack.fpush(Value::Undefined),
                Op::Null => self.heap.val_stack.fpush(Value::Null),
                Op::True => self.heap.val_stack.fpush(Value::Bool(true)),
                Op::False => self.heap.val_stack.fpush(Value::Bool(false)),
                Op::Int(i) => push_num(&mut self.heap.val_stack, i as f64),
                Op::Const(i) => {
                    // SAFETY: `code_ptr` points to the top frame's `FuncProto`, alive while on `self.frames`.
                    if let Some(v) = unsafe { (&*code_ptr).consts.get(i as usize) } {
                        push_clone(&mut self.heap.val_stack, v);
                    } else {
                        self.heap.val_stack.fpush(Value::Undefined);
                    }
                }
                Op::Pop => {
                    if self.heap.val_stack.len() > stack_base {
                        self.heap.val_stack.pop();
                    }
                }
                Op::Dup => {
                    let n = self.heap.val_stack.len();
                    if n > stack_base {
                        let v = self.heap.val_stack[n - 1].clone();
                        self.heap.val_stack.fpush(v);
                    } else {
                        self.heap.val_stack.fpush(Value::Undefined);
                    }
                }
                Op::Dup2 => {
                    let a = self.peek(1);
                    let b = self.peek(0);
                    self.push(a);
                    self.push(b);
                }
                Op::Swap => {
                    let n = self.heap.val_stack.len();
                    if n >= stack_base + 2 {
                        self.heap.val_stack.swap(n - 1, n - 2);
                    }
                }
                Op::DupAt(d) => {
                    let v = self.peek(d as usize);
                    self.push(v);
                }
                Op::Rot3 => {
                    let n = self.heap.val_stack.len();
                    if n >= stack_base + 3 {
                        self.heap.val_stack[n - 3..].rotate_right(1);
                    }
                }

                Op::GetLocal { hops, slot } => {
                    let e = self.env_at(hops);
                    let Heap { envs, val_stack, .. } = &mut self.heap;
                    let ei = (e.0 as usize).min(envs.len().saturating_sub(1));
                    match envs[ei].slot(slot as usize) {
                        Some(Some(v)) => push_clone(val_stack, v),
                        _ => val_stack.fpush(Value::Undefined),
                    }
                }
                Op::GetLocalChecked { hops, slot, name } => {
                    let e = self.env_at(hops);
                    let Heap { envs, val_stack, .. } = &mut self.heap;
                    let ei = (e.0 as usize).min(envs.len().saturating_sub(1));
                    match envs[ei].slot(slot as usize) {
                        Some(Some(v)) => push_clone(val_stack, v),
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    }
                }
                Op::SetLocal { hops, slot } => {
                    let v = self.pop();
                    let e = self.env_at(hops);
                    if let Some(s) = self.heap.env_mut(e).slot_mut(slot as usize) {
                        *s = Some(v);
                    }
                }
                Op::SetLocalChecked { hops, slot, name } => {
                    let v = self.pop();
                    let e = self.env_at(hops);
                    match self.heap.env_mut(e).slot_mut(slot as usize) {
                        Some(s) if s.is_some() => *s = Some(v),
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    }
                }
                Op::GetGlobal(ic) | Op::GetGlobalOpt(ic) => {
                    let hit = {
                        // SAFETY: `ic` is a valid IC index attached to the top frame's `code.ics`.
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        if e.shape.get() == LEX_IC && e.holder.get() == self.global_lex_gen {
                            if let Some(v) = self.global_lex.value_at(e.slot.get()) {
                                push_clone(&mut self.heap.val_stack, v);
                                true
                            } else {
                                false
                            }
                        } else {
                            let Heap { objects, val_stack, .. } = &mut self.heap;
                            let gi = if (self.global.0 as usize) < objects.len() { self.global.0 as usize } else { 0 };
                            let g = &objects[gi];
                            if e.shape.get() == g.props.token() && e.holder.get() == self.global_lex_gen && Self::ic_plain(g) {
                                if let Some(Prop { slot: Slot::Data(v), .. }) = g.props.slot(e.slot.get() as usize) {
                                    push_clone(val_stack, v);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        }
                    };
                    if !hit {
                        sync_pc!();
                        let v = self.get_global_ic(ic, matches!(op, Op::GetGlobal(_)))?;
                        self.heap.val_stack.fpush(v);
                    }
                }
                Op::SetGlobal(name) => {
                    sync_pc!();
                    let v = self.pop();
                    let strict = top!().code.strict;
                    self.set_global(Atom(name), v, strict)?;
                }
                Op::LoadThis => {
                    let n = self.frames.len() - 1;
                    // Fuse `LoadThis; GetProp(ic)` for `this.prop` accesses (e.g. class/object methods).
                    if pc < ops_len {
                        if let Op::GetProp(ic) = unsafe { *ops_ptr.add(pc) } {
                            if let Value::Object(o) = self.frames[n].this {
                                let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                                let obj = self.heap.get(o);
                                let shape = e.shape.get();
                                if shape != 0 && e.holder.get() == u32::MAX && obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                                    if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                        pc += 1;
                                        match v {
                                            Value::Number(num) => {
                                                let num = *num;
                                                let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                                push_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, num);
                                            }
                                            Value::Object(id) => {
                                                let id = *id;
                                                self.heap.val_stack.fpush(Value::Object(id));
                                            }
                                            other => {
                                                let v = other.clone();
                                                self.heap.val_stack.fpush(v);
                                            }
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    push_clone(&mut self.heap.val_stack, &self.frames[n].this);
                }
                Op::LoadArg(i) => {
                    let (arg_base, argc) = {
                        let f = &self.frames[self.frames.len() - 1];
                        (f.arg_base as usize, f.argc as usize)
                    };
                    if (i as usize) < argc {
                        let v = self.heap.val_stack[arg_base + i as usize].clone();
                        self.heap.val_stack.fpush(v);
                    } else {
                        self.heap.val_stack.fpush(Value::Undefined);
                    }
                }
                Op::CopyEnv => {
                    let e = top!().env;
                    let n = self.heap.clone_env(e);
                    top!().env = n;
                }
                Op::Closure(i) => {
                    let (proto, env) = {
                        let f = top!();
                        (f.code.funcs.get(i as usize).cloned(), f.env)
                    };
                    if let Some(proto) = proto {
                        let o = self.make_closure_unrooted(proto, env);
                        self.heap.val_stack.fpush(Value::Object(o));
                    } else {
                        self.heap.val_stack.fpush(Value::Undefined);
                    }
                }
                Op::ClosureCap { func, reg } => {
                    let (proto, env) = {
                        let f = top!();
                        (f.code.funcs.get(func as usize).cloned(), f.env)
                    };
                    let cap = self.heap.reg_stack.get(reg_base + reg as usize).and_then(|s| s.clone());
                    if let Some(proto) = proto {
                        let o = self.make_closure_cap_unrooted(proto, env, cap);
                        self.heap.val_stack.fpush(Value::Object(o));
                    } else {
                        self.heap.val_stack.fpush(Value::Undefined);
                    }
                }
                Op::GetCaptured(name) => {
                    let fo = top!().func;
                    let val = fo.and_then(|id| match &self.heap.get(id).kind {
                        Kind::Closure(c) => c.captured.clone(),
                        _ => None,
                    });
                    match val {
                        Some(v) => self.heap.val_stack.fpush(v),
                        None => {
                            sync_pc!();
                            return Err(self.reference_error(&format!("Cannot access '{}' before initialization", self.interner.atom_string(Atom(name)))));
                        }
                    }
                }

                Op::GetProp(ic) => {
                    let mut fast_getter: Option<(ObjId, ObjId)> = None;
                    if self.heap.val_stack.len() > stack_base {
                        let top_idx = self.heap.val_stack.len() - 1;
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        if let Value::Object(o) = self.heap.val_stack[top_idx] {
                            let obj = self.heap.get(o);
                            let shape = e.shape.get();
                            if shape != 0 && e.holder.get() == u32::MAX && obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                                if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                    match v {
                                        Value::Number(num) => {
                                            let num = *num;
                                            let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                            replace_obj_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, top_idx, num);
                                        }
                                        _ => {
                                            let v = v.clone();
                                            // SAFETY: `val_stack[top_idx]` holds `Value::Object(o)` (no drop).
                                            unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                        }
                                    }
                                    continue;
                                }
                            } else if e.poly_len.get() == crate::bytecode::IC_MEGA && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) && !self.heap.mega_ic.is_empty() {
                                let tok = obj.props.shaped_token();
                                if tok != 0 {
                                    let entry = &self.heap.mega_ic[crate::heap::mega_ic_index(tok, e.name.0)];
                                    if entry.shape == tok && entry.atom == e.name.0 {
                                        if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(entry.slot as usize) {
                                            match v {
                                                Value::Number(num) => {
                                                    let num = *num;
                                                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                                    replace_obj_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, top_idx, num);
                                                }
                                                _ => {
                                                    let v = v.clone();
                                                    unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                                }
                                            }
                                            continue;
                                        }
                                    }
                                }
                            }
                            match Self::ic_find(&self.heap, e, o) {
                                Some(Prop { slot: Slot::Data(v), .. }) => {
                                    let v = v.clone();
                                    unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                    continue;
                                }
                                Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) => {
                                    if *g == self.intr.typed_length_getter && matches!(obj.kind, Kind::TypedArray(_)) {
                                        let len = Self::typed_length_heap(&self.heap, o) as f64;
                                        self.note_typed_length_proto(o);
                                        unsafe { crate::value::store::number(self.heap.val_stack.as_mut_ptr().add(top_idx), len) };
                                        continue;
                                    }
                                    fast_getter = Some((*g, o));
                                }
                                _ => {
                                    if e.name == atoms::LENGTH {
                                        if let Some(v) = Self::fast_length(&self.heap, &self.heap.val_stack[top_idx]) {
                                            unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                            continue;
                                        }
                                    }
                                }
                            }
                        } else if e.name == atoms::LENGTH {
                            if let Some(v) = Self::fast_length(&self.heap, &self.heap.val_stack[top_idx]) {
                                self.heap.val_stack[top_idx] = v;
                                continue;
                            }
                        }
                    }
                    sync_pc!();
                    if let Some((g, o)) = fast_getter {
                        if matches!(self.heap.get(g).kind, Kind::Closure(_)) {
                            self.heap.val_stack.pop();
                            if self.enter_getter_closure_fast(g, Value::Object(o))? {
                                reload_frame!();
                                continue;
                            }
                            self.heap.val_stack.fpush(Value::Object(o));
                        }
                    }
                    let base_v = self.pop();
                    // A getter written in script runs as a frame of this
                    // loop; its return value lands on the stack like a call's.
                    if let Some(v) = self.get_ic_enter(&base_v, ic)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::GetRegProp { slot, name: ic } => {
                    let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                    // Inline monomorphic + megamorphic own-property fast path without cloning `base_v`.
                    if let Some(Some(Value::Object(o))) = self.heap.reg_stack.get(reg_base + slot as usize) {
                        let o = *o;
                        let obj = self.heap.get(o);
                        let shape = e.shape.get();
                        if shape != 0 && e.holder.get() == u32::MAX && obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                            if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                match v {
                                    Value::Number(num) => {
                                        let num = *num;
                                        let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                        push_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, num);
                                        continue;
                                    }
                                    Value::Object(id) => {
                                        let id = *id;
                                        self.heap.val_stack.fpush(Value::Object(id));
                                        continue;
                                    }
                                    other => {
                                        let v = other.clone();
                                        self.heap.val_stack.fpush(v);
                                        continue;
                                    }
                                }
                            }
                        } else if e.poly_len.get() == crate::bytecode::IC_MEGA && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) && !self.heap.mega_ic.is_empty() {
                            let tok = obj.props.shaped_token();
                            if tok != 0 {
                                let entry = &self.heap.mega_ic[crate::heap::mega_ic_index(tok, e.name.0)];
                                if entry.shape == tok && entry.atom == e.name.0 {
                                    if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(entry.slot as usize) {
                                        match v {
                                            Value::Number(num) => {
                                                let num = *num;
                                                let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                                push_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, num);
                                                continue;
                                            }
                                            Value::Object(id) => {
                                                let id = *id;
                                                self.heap.val_stack.fpush(Value::Object(id));
                                                continue;
                                            }
                                            other => {
                                                let v = other.clone();
                                                self.heap.val_stack.fpush(v);
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let base_v = match self.heap.reg_stack.get(reg_base + slot as usize) {
                        Some(Some(v)) => v.clone(),
                        _ => Value::Undefined,
                    };
                    let mut fast_getter: Option<ObjId> = None;
                    {
                        let hit = match &base_v {
                            Value::Object(o) => match Self::ic_find(&self.heap, e, *o) {
                                Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
                                Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) => {
                                    if *g == self.intr.typed_length_getter && matches!(self.heap.get(*o).kind, Kind::TypedArray(_)) {
                                        self.note_typed_length_proto(*o);
                                        Some(Value::Number(Self::typed_length_heap(&self.heap, *o) as f64))
                                    } else {
                                        fast_getter = Some(*g);
                                        None
                                    }
                                }
                                _ => None,
                            },
                            _ => None,
                        };
                        let hit = match hit {
                            None if fast_getter.is_none() && e.name == atoms::LENGTH => Self::fast_length(&self.heap, &base_v),
                            h => h,
                        };
                        if let Some(v) = hit {
                            self.heap.val_stack.fpush(v);
                            continue;
                        }
                    }
                    sync_pc!();
                    if let Some(g) = fast_getter {
                        if matches!(self.heap.get(g).kind, Kind::Closure(_)) && self.enter_getter_closure_fast(g, base_v.clone())? {
                            reload_frame!();
                            continue;
                        }
                    }
                    // A getter written in script runs as a frame of this
                    // loop; its return value lands on the stack like a call's.
                    if let Some(v) = self.get_ic_enter(&base_v, ic)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::GetRegCheckedProp { slot, aux } => {
                    let ic = unsafe { *(&*code_ptr).aux.get_unchecked(aux as usize + 1) };
                    match self.heap.reg_stack.get(reg_base + slot as usize) {
                        Some(Some(Value::Object(o))) => {
                            let o = *o;
                            let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                            let obj = self.heap.get(o);
                            let shape = e.shape.get();
                            if shape != 0 && e.holder.get() == u32::MAX && obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                                if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                    match v {
                                        Value::Number(num) => {
                                            let num = *num;
                                            let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                            push_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, num);
                                            continue;
                                        }
                                        Value::Object(id) => {
                                            let id = *id;
                                            self.heap.val_stack.fpush(Value::Object(id));
                                            continue;
                                        }
                                        other => {
                                            let v = other.clone();
                                            self.heap.val_stack.fpush(v);
                                            continue;
                                        }
                                    }
                                }
                            } else if e.poly_len.get() == crate::bytecode::IC_MEGA && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) && !self.heap.mega_ic.is_empty() {
                                let tok = obj.props.shaped_token();
                                if tok != 0 {
                                    let entry = &self.heap.mega_ic[crate::heap::mega_ic_index(tok, e.name.0)];
                                    if entry.shape == tok && entry.atom == e.name.0 {
                                        if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(entry.slot as usize) {
                                            match v {
                                                Value::Number(num) => {
                                                    let num = *num;
                                                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                                                    push_num_or_fuse_add(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, num);
                                                    continue;
                                                }
                                                Value::Object(id) => {
                                                    let id = *id;
                                                    self.heap.val_stack.fpush(Value::Object(id));
                                                    continue;
                                                }
                                                other => {
                                                    let v = other.clone();
                                                    self.heap.val_stack.fpush(v);
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Some(_)) => {}
                        _ => {
                            let var = unsafe { *(&*code_ptr).aux.get_unchecked(aux as usize) };
                            sync_pc!();
                            return Err(self.throw_tdz(var));
                        }
                    }
                    let base_v = match self.heap.reg_stack.get(reg_base + slot as usize) {
                        Some(Some(v)) => v.clone(),
                        _ => unreachable!(),
                    };
                    let mut fast_getter: Option<ObjId> = None;
                    {
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        let hit = match &base_v {
                            Value::Object(o) => match Self::ic_find(&self.heap, e, *o) {
                                Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
                                Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) => {
                                    if *g == self.intr.typed_length_getter && matches!(self.heap.get(*o).kind, Kind::TypedArray(_)) {
                                        self.note_typed_length_proto(*o);
                                        Some(Value::Number(Self::typed_length_heap(&self.heap, *o) as f64))
                                    } else {
                                        fast_getter = Some(*g);
                                        None
                                    }
                                }
                                _ => None,
                            },
                            _ => None,
                        };
                        let hit = match hit {
                            None if fast_getter.is_none() && e.name == atoms::LENGTH => Self::fast_length(&self.heap, &base_v),
                            h => h,
                        };
                        if let Some(v) = hit {
                            self.heap.val_stack.fpush(v);
                            continue;
                        }
                    }
                    sync_pc!();
                    if let Some(g) = fast_getter {
                        if matches!(self.heap.get(g).kind, Kind::Closure(_)) && self.enter_getter_closure_fast(g, base_v.clone())? {
                            reload_frame!();
                            continue;
                        }
                    }
                    // A getter written in script runs as a frame of this
                    // loop; its return value lands on the stack like a call's.
                    if let Some(v) = self.get_ic_enter(&base_v, ic)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::GetReg(slot) => {
                    let Heap { reg_stack, val_stack, .. } = &mut self.heap;
                    match reg_stack.get(reg_base + slot as usize) {
                        Some(Some(v)) => push_clone(val_stack, v),
                        _ => val_stack.fpush(Value::Undefined),
                    }
                }
                Op::GetRegChecked { slot, name } => {
                    let Heap { reg_stack, val_stack, .. } = &mut self.heap;
                    match reg_stack.get(reg_base + slot as usize) {
                        Some(Some(v)) => push_clone(val_stack, v),
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    }
                }
                Op::SetReg(slot) => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    let v = if val_stack.len() > stack_base { val_stack.pop().unwrap() } else { Value::Undefined };
                    if let Some(s) = reg_stack.get_mut(reg_base + slot as usize) {
                        if let (Value::Number(num), Some(Value::Number(_)) | None) = (&v, &*s) {
                            unsafe { crate::value::store::number(s as *mut Option<Value> as *mut Value, *num) };
                        } else {
                            *s = Some(v);
                        }
                    }
                }
                Op::SetRegChecked { slot, name } => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    let v = if val_stack.len() > stack_base { val_stack.pop().unwrap() } else { Value::Undefined };
                    match reg_stack.get_mut(reg_base + slot as usize) {
                        Some(s) if s.is_some() => {
                            if let (Value::Number(num), Some(Value::Number(_))) = (&v, &*s) {
                                unsafe { crate::value::store::number(s as *mut Option<Value> as *mut Value, *num) };
                            } else {
                                *s = Some(v);
                            }
                        }
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    }
                }
                Op::IncReg { slot, name } | Op::DecReg { slot, name } => {
                    let inc = matches!(op, Op::IncReg { .. });
                    let old = match self.heap.reg_stack.get_mut(reg_base + slot as usize) {
                        Some(r @ Some(Value::Number(_))) => {
                            let Some(Value::Number(n)) = *r else { unreachable!() };
                            // SAFETY: the register holds a number (nothing to
                            // drop), and a `Some` slot has the value's layout.
                            unsafe { crate::value::store::number(r as *mut Option<Value> as *mut Value, if inc { n + 1.0 } else { n - 1.0 }) };
                            continue;
                        }
                        Some(Some(v)) => v.clone(),
                        _ if name == u32::MAX => Value::Undefined,
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    };
                    sync_pc!();
                    self.keep(&old);
                    let r = self.numeric_unary(&old, if inc { Op::Inc } else { Op::Dec })?;
                    if let Some(s) = self.heap.reg_stack.get_mut(reg_base + slot as usize) {
                        *s = Some(r);
                    }
                }
                // The register fast paths (see `bytecode.rs`). `continue`
                // without doing anything leaves the instructions they stand
                // in front of to run as usual. The left operand is a
                // register (the operands take two instructions) ...
                Op::CmpRR { a, .. } | Op::CmpRI { a, .. } | Op::CmpRK { a, .. } => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    let Some(Some(Value::Number(x))) = reg_stack.get(reg_base + a as usize) else { continue };
                    let x = *x;
                    let Some(y) = fast_right(reg_base, unsafe { &*code_ptr }, reg_stack, &op) else { continue };
                    fast_cmp(ops_ptr, ops_len, &mut pc, val_stack, x, y, 2);
                }
                Op::ArithRR { a, .. } | Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    let Some(Some(Value::Number(x))) = reg_stack.get(reg_base + a as usize) else { continue };
                    let x = *x;
                    let Some(y) = fast_right(reg_base, unsafe { &*code_ptr }, reg_stack, &op) else { continue };
                    fast_store(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, x, y, 2);
                }
                // ... or the top of the stack (one instruction).
                Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    if val_stack.len() <= stack_base {
                        continue;
                    }
                    let Some(Value::Number(x)) = val_stack.last() else { continue };
                    let x = *x;
                    let Some(y) = fast_right(reg_base, unsafe { &*code_ptr }, reg_stack, &op) else { continue };
                    fast_cmp(ops_ptr, ops_len, &mut pc, val_stack, x, y, 1);
                }
                Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    if val_stack.len() <= stack_base {
                        continue;
                    }
                    let Some(Value::Number(x)) = val_stack.last() else { continue };
                    let x = *x;
                    let Some(y) = fast_right(reg_base, unsafe { &*code_ptr }, reg_stack, &op) else { continue };
                    fast_store(ops_ptr, ops_len, &mut pc, reg_base, stack_base, val_stack, reg_stack, x, y, 1);
                }
                Op::ClearRegs { start, count } => {
                    let (a, b) = (reg_base + start as usize, reg_base + start as usize + count as usize);
                    if let Some(regs) = self.heap.reg_stack.get_mut(a..b) {
                        for r in regs {
                            *r = None;
                        }
                    }
                }
                Op::GetLocalProp { hops, slot, name: ic } => {
                    let e_id = self.env_at(hops);
                    let base_v = match self.heap.env(e_id).slot(slot as usize) {
                        Some(Some(v)) => v.clone(),
                        _ => Value::Undefined,
                    };
                    {
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        let hit = match &base_v {
                            Value::Object(o) => Self::ic_hit(&self.heap, e, *o).cloned(),
                            _ => None,
                        };
                        let hit = match hit {
                            None if e.name == atoms::LENGTH => Self::fast_length(&self.heap, &base_v),
                            h => h,
                        };
                        if let Some(v) = hit {
                            self.heap.val_stack.fpush(v);
                            continue;
                        }
                    }
                    sync_pc!();
                    // A getter written in script runs as a frame of this
                    // loop; its return value lands on the stack like a call's.
                    if let Some(v) = self.get_ic_enter(&base_v, ic)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::GetLocalCheckedProp { hops, slot, aux } => {
                    let (var, ic) = unsafe { (*(&*code_ptr).aux.get_unchecked(aux as usize), *(&*code_ptr).aux.get_unchecked(aux as usize + 1)) };
                    let e_id = self.env_at(hops);
                    let base_v = match self.heap.env(e_id).slot(slot as usize) {
                        Some(Some(v)) => v.clone(),
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(var));
                        }
                    };
                    {
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        let hit = match &base_v {
                            Value::Object(o) => Self::ic_hit(&self.heap, e, *o).cloned(),
                            _ => None,
                        };
                        let hit = match hit {
                            None if e.name == atoms::LENGTH => Self::fast_length(&self.heap, &base_v),
                            h => h,
                        };
                        if let Some(v) = hit {
                            self.heap.val_stack.fpush(v);
                            continue;
                        }
                    }
                    sync_pc!();
                    // A getter written in script runs as a frame of this
                    // loop; its return value lands on the stack like a call's.
                    if let Some(v) = self.get_ic_enter(&base_v, ic)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::GetMethod(ic) => {
                    if self.heap.val_stack.len() > stack_base {
                        let top_idx = self.heap.val_stack.len() - 1;
                        let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                        if let Value::Object(o) = self.heap.val_stack[top_idx] {
                            let obj = self.heap.get(o);
                            let shape = e.shape.get();
                            if shape != 0 && e.holder.get() == u32::MAX && obj.props.shaped_token() == shape && !obj.has_host_hooks && !matches!(obj.kind, Kind::Proxy(_)) {
                                if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.shaped_slot(e.slot.get() as usize) {
                                    match v {
                                        Value::Object(id) => {
                                            let id = *id;
                                            // SAFETY: `val_stack[top_idx]` holds `Value::Object(o)` (no drop).
                                            unsafe { crate::value::store::object(self.heap.val_stack.as_mut_ptr().add(top_idx), id) };
                                        }
                                        other => {
                                            let v = other.clone();
                                            unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                        }
                                    }
                                    self.heap.val_stack.fpush(Value::Object(o));
                                    continue;
                                }
                            }
                            if let Some(v) = Self::ic_hit(&self.heap, e, o) {
                                match v {
                                    Value::Object(id) => {
                                        let id = *id;
                                        unsafe { crate::value::store::object(self.heap.val_stack.as_mut_ptr().add(top_idx), id) };
                                    }
                                    other => {
                                        let v = other.clone();
                                        unsafe { std::ptr::write(self.heap.val_stack.as_mut_ptr().add(top_idx), v) };
                                    }
                                }
                                self.heap.val_stack.fpush(Value::Object(o));
                                continue;
                            }
                        } else if matches!(self.heap.val_stack[top_idx], Value::String(_)) {
                            if let Some(Prop { slot: Slot::Data(v), .. }) = Self::ic_find_str(&self.heap, e, self.intr.string_proto) {
                                let v = v.clone();
                                let base = std::mem::replace(&mut self.heap.val_stack[top_idx], v);
                                self.heap.val_stack.fpush(base);
                                continue;
                            }
                        }
                    }
                    sync_pc!();
                    let base_v = self.pop();
                    self.keep(&base_v);
                    // Run any script getter synchronously so `base_v` (as `this`)
                    // is pushed above the resolved callee on this frame's stack.
                    let v = self.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
                    self.push(v);
                    self.push(base_v);
                }
                Op::GetElem => {
                    // A dense array's or typed array's element, read where the operands lie.
                    let len = self.heap.val_stack.len();
                    if len >= stack_base + 2 {
                        if let (&Value::Object(o), &Value::Number(k)) = (&self.heap.val_stack[len - 2], &self.heap.val_stack[len - 1]) {
                            let i = k as usize;
                            if i as f64 == k {
                                match &self.heap.get(o).kind {
                                    Kind::Array(a) => {
                                        if let Some(Some(v)) = a.elems.get(i) {
                                            match v {
                                                Value::Object(id) => {
                                                    let id = *id;
                                                    // SAFETY: both `val_stack[len - 2]` (`Object`) and `val_stack[len - 1]` (`Number`) are non-dropping.
                                                    unsafe {
                                                        crate::value::store::object(self.heap.val_stack.as_mut_ptr().add(len - 2), id);
                                                        self.heap.val_stack.set_len(len - 1);
                                                    }
                                                }
                                                Value::Number(num) => {
                                                    let num = *num;
                                                    unsafe {
                                                        crate::value::store::number(self.heap.val_stack.as_mut_ptr().add(len - 2), num);
                                                        self.heap.val_stack.set_len(len - 1);
                                                    }
                                                }
                                                other => {
                                                    let v = other.clone();
                                                    unsafe {
                                                        self.heap.val_stack.set_len(len - 1);
                                                        std::ptr::write(self.heap.val_stack.as_mut_ptr().add(len - 2), v);
                                                    }
                                                }
                                            }
                                            continue;
                                        }
                                    }
                                    Kind::TypedArray(_) => {
                                        if let Some(v) = Self::typed_elem_heap(&self.heap, o, i) {
                                            // SAFETY: the key dropped is a number.
                                            unsafe { self.heap.val_stack.set_len(len - 1) };
                                            self.heap.val_stack[len - 2] = v;
                                            continue;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    sync_pc!();
                    let key = self.pop();
                    let base_v = self.pop();
                    if base_v.is_nullish() {
                        // As V8 words it: the key in single quotes, strings unquoted.
                        let d = match &key {
                            Value::String(k) => k.to_rust_string(),
                            other => self.describe(other),
                        };
                        let what = if base_v.is_null() { "null" } else { "undefined" };
                        return Err(self.type_error(&format!("Cannot read properties of {} (reading '{}')", what, d)));
                    }
                    let k = self.to_property_key(&key)?;
                    let v = self.get_v(&base_v, k)?;
                    self.push(v);
                }
                Op::SetProp(ic) | Op::SetPropPop(ic) => {
                    let len = self.heap.val_stack.len();
                    if len >= stack_base + 2 {
                        if let Value::Object(o) = self.heap.val_stack[len - 2] {
                            let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                            let Heap { objects, mega_ic, val_stack, .. } = &mut self.heap;
                            if let Some(slot) = Self::ic_store_slot(objects, mega_ic, e, o) {
                                let v = val_stack.pop().unwrap();
                                val_stack.pop();
                                if matches!(op, Op::SetProp(_)) {
                                    *slot = v.clone();
                                    val_stack.fpush(v);
                                } else {
                                    *slot = v;
                                }
                                continue;
                            }
                            if e.holder.get() == crate::bytecode::IC_ADD {
                                let v = self.heap.val_stack.pop().unwrap();
                                if matches!(op, Op::SetProp(_)) {
                                    match Self::try_ic_add(&mut self.heap, e, o, v.clone()) {
                                        Ok(()) => {
                                            self.heap.val_stack.pop();
                                            self.heap.val_stack.fpush(v);
                                            continue;
                                        }
                                        Err(_) => self.heap.val_stack.fpush(v),
                                    }
                                } else {
                                    match Self::try_ic_add(&mut self.heap, e, o, v) {
                                        Ok(()) => {
                                            self.heap.val_stack.pop();
                                            continue;
                                        }
                                        Err(v) => self.heap.val_stack.fpush(v),
                                    }
                                }
                            }
                        }
                    }
                    sync_pc!();
                    if matches!(op, Op::SetPropPop(_)) {
                        let v = self.pop();
                        let base_v = self.pop();
                        self.set_ic(&base_v, ic, v)?;
                        continue;
                    }
                    let v = self.pop();
                    let base_v = self.pop();
                    self.set_ic(&base_v, ic, v.clone())?;
                    self.push(v);
                }
                Op::SetElem | Op::SetElemPop => {
                    let keep_result = matches!(op, Op::SetElem);
                    // A store to an existing element of a dense array or typed array.
                    let len = self.heap.val_stack.len();
                    if len >= stack_base + 3 {
                        if let (&Value::Object(o), &Value::Number(k)) = (&self.heap.val_stack[len - 3], &self.heap.val_stack[len - 2]) {
                            let i = k as usize;
                            if i as f64 == k {
                                let oi = if (o.0 as usize) < self.heap.objects.len() { o.0 as usize } else { 0 };
                                if matches!(self.heap.objects[oi].kind, Kind::Array(_)) {
                                    let Heap { objects, val_stack, .. } = &mut self.heap;
                                    if let Kind::Array(a) = &mut objects[oi].kind {
                                        if let Some(Some(slot)) = a.elems.get_mut(i) {
                                            let v = val_stack.pop().unwrap();
                                            // SAFETY: the two entries dropped are the
                                            // array's handle and a number.
                                            unsafe { val_stack.set_len(len - 3) };
                                            if keep_result {
                                                *slot = v.clone();
                                                val_stack.fpush(v);
                                            } else {
                                                *slot = v;
                                            }
                                            continue;
                                        }
                                    }
                                } else if let Value::Number(num) = self.heap.val_stack[len - 1] {
                                    let v = Value::Number(num);
                                    if self.typed_store_number(o, i, &v) {
                                        // SAFETY: the three entries dropped are Object, Number, Number.
                                        unsafe { self.heap.val_stack.set_len(len - 3) };
                                        if keep_result {
                                            self.heap.val_stack.fpush(v);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    sync_pc!();
                    let v = self.pop();
                    let key = self.pop();
                    let base_v = self.pop();
                    if let (Value::Object(o), Value::Number(n)) = (&base_v, &key) {
                        if let Kind::Array(a) = &mut self.heap.get_mut(*o).kind {
                            let i = *n as usize;
                            if i as f64 == *n {
                                if let Some(Some(slot)) = a.elems.get_mut(i) {
                                    *slot = v.clone();
                                    if keep_result {
                                        self.push(v);
                                    }
                                    continue;
                                }
                            }
                        } else if matches!(v, Value::Number(_)) {
                            // A number into a typed array: no conversion that
                            // could run script.
                            let i = *n as usize;
                            if i as f64 == *n && self.typed_store_number(*o, i, &v) {
                                if keep_result {
                                    self.push(v);
                                }
                                continue;
                            }
                        }
                    }
                    if base_v.is_nullish() {
                        let d = self.describe(&key);
                        let what = if base_v.is_null() { "null" } else { "undefined" };
                        return Err(self.type_error(&format!("Cannot set properties of {} (setting {})", what, d)));
                    }
                    let k = self.to_property_key(&key)?;
                    let strict = top!().code.strict;
                    self.set_v(&base_v, k, v.clone(), strict)?;
                    if keep_result {
                        self.push(v);
                    }
                }
                Op::NewObject => {
                    let p = self.intr.object_proto;
                    let o = self.heap.alloc(Object::new(Some(p), Kind::Ordinary));
                    self.heap.val_stack.fpush(Value::Object(o));
                }
                Op::NewObjectShape(idx) => {
                    let shape = self.frames[self.frames.len() - 1].code.obj_shapes[idx as usize].clone();
                    let n = shape.len();
                    let p = self.intr.object_proto;
                    let o = self.heap.alloc_shaped_pop(p, shape, n);
                    self.heap.val_stack.fpush(Value::Object(o));
                }
                Op::NewArray => {
                    let elems = self.heap.take_array_elems();
                    let p = self.intr.array_proto;
                    let a = self.heap.alloc(Object::new(Some(p), Kind::Array(ArrayData { elems, len: 0, len_writable: true, sparse: 0 })));
                    self.heap.val_stack.fpush(Value::Object(a));
                }
                Op::ArrayPush | Op::ArrayPushKeep => {
                    let v = self.pop();
                    if let Value::Object(a) = self.peek(0) {
                        if let Kind::Array(ad) = &mut self.heap.get_mut(a).kind {
                            // Literal construction: always dense.
                            while ad.elems.len() < ad.len as usize {
                                ad.elems.push(None);
                            }
                            if matches!(op, Op::ArrayPushKeep) {
                                ad.elems.push(Some(v.clone()));
                            } else {
                                ad.elems.push(Some(v));
                                ad.len += 1;
                                self.heap.bytes += 16;
                                continue;
                            }
                            ad.len += 1;
                            self.heap.bytes += 16;
                        }
                    }
                    if matches!(op, Op::ArrayPushKeep) {
                        self.push(v);
                    }
                }
                Op::DefField => {
                    sync_pc!();
                    let v = self.pop();
                    let key = self.pop();
                    if let Value::Object(o) = self.peek(0) {
                        let k = self.to_property_key(&key)?;
                        self.create_data_property(o, k, v)?;
                    }
                }
                Op::NewObjectCap(n) => {
                    let p = self.intr.object_proto;
                    let o = self.heap.alloc(Object::new(Some(p), Kind::Ordinary));
                    self.heap.get_mut(o).props.reserve(n as usize);
                    self.heap.val_stack.fpush(Value::Object(o));
                }
                Op::DefFieldKey(ic) => {
                    // The same literal as last time: the object has the
                    // layout the cache saw, and the property is appended by
                    // the transition it remembers.
                    let len = self.heap.val_stack.len();
                    if len >= stack_base + 2 {
                        if let Value::Object(o) = self.heap.val_stack[len - 2] {
                            let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                            let oi = if (o.0 as usize) < self.heap.objects.len() { o.0 as usize } else { 0 };
                            let Heap { objects, val_stack, bytes, proto_epoch, .. } = &mut self.heap;
                            let obj = &mut objects[oi];
                            if e.holder.get() == crate::bytecode::IC_ADD
                                && obj.props.token() == e.shape.get()
                                && matches!(obj.kind, Kind::Ordinary)
                                && !obj.has_host_hooks
                                && obj.extensible
                                && obj.props.can_append()
                            {
                                if let Some(to) = e.extra.borrow().as_deref().and_then(|ex| ex.keep.1.as_ref()) {
                                    let v = val_stack.pop().unwrap();
                                    obj.props.append_shaped(to, Prop::data(v, WEC));
                                    *bytes += 56;
                                    if obj.is_proto {
                                        *proto_epoch = proto_epoch.wrapping_add(1);
                                        if *proto_epoch == 0 {
                                            *proto_epoch = 1;
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    sync_pc!();
                    let name = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) }.name;
                    let v = self.pop();
                    if self.heap.val_stack.len() > stack_base {
                        if let Some(&Value::Object(o)) = self.heap.val_stack.last() {
                            let before = self.heap.get(o).props.token();
                            self.create_data_property(o, PropKey::Atom(name), v)?;
                            // Remember a plain append: an ordinary object whose
                            // new property is its last, in a shape.
                            let obj = self.heap.get(o);
                            let last = obj.props.len().wrapping_sub(1);
                            if let Some(to) = obj.props.shape() {
                                if obj.props.token() != before
                                    && obj.props.token() == Rc::as_ptr(to) as usize
                                    && matches!(obj.kind, Kind::Ordinary)
                                    && obj.props.slot_of(PropKey::Atom(name)) == Some(last)
                                    && matches!(obj.props.slot(last), Some(Prop { slot: Slot::Data(_), flags }) if *flags == WEC)
                                {
                                    let e = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                                    e.shape.set(before);
                                    e.holder.set(crate::bytecode::IC_ADD);
                                    e.slot.set(last as u32);
                                    e.with_extra_mut(|ex| ex.keep = (None, Some(to.clone())));
                                }
                            }
                        }
                    }
                }
                Op::CallEval { argc, scope } => {
                    sync_pc!();
                    self.safepoint(tbase)?;
                    let mut n = if argc == u16::MAX {
                        let arr = self.pop();
                        let spread_args = self.list_from_array_like(&arr)?;
                        let count = spread_args.len();
                        for a in spread_args {
                            self.heap.val_stack.fpush(a);
                        }
                        count
                    } else {
                        argc as usize
                    };
                    let eval_fn = self.intr.eval_fn;
                    // eval(trustedScript): its source counts as the code.
                    let mut was_trusted = false;
                    if self.code_for_eval.is_some() {
                        let len = self.heap.val_stack.len();
                        let arg = match (n >= 1 && len >= stack_base + n + 2).then(|| (&self.heap.val_stack[len - n - 2], &self.heap.val_stack[len - n])) {
                            Some((Value::Object(o), a @ Value::Object(_))) if *o == eval_fn => Some(a.clone()),
                            _ => None,
                        };
                        if let Some(a) = arg {
                            if let Some(src) = self.code_for_eval(&a)? {
                                let len = self.heap.val_stack.len();
                                self.heap.val_stack[len - n] = Value::String(src);
                                was_trusted = true;
                            }
                        }
                    }
                    let code = {
                        let len = self.heap.val_stack.len();
                        match (n >= 1 && len >= stack_base + n + 2).then(|| (&self.heap.val_stack[len - n - 2], &self.heap.val_stack[len - n])) {
                            Some((Value::Object(o), Value::String(src))) if *o == eval_fn => Some(src.clone()),
                            _ => None,
                        }
                    };
                    if let Some(src) = code {
                        let src = self.ensure_can_compile(src, was_trusted, "eval")?;
                        // A direct eval: run the code as a closure over the
                        // caller's environment, called with no arguments.
                        let (es, env, this) = {
                            let f = top!();
                            (f.code.eval_scopes[scope as usize].clone(), f.env, f.this.clone())
                        };
                        let proto = self.compile_direct_eval(src.as_slice().to_vec(), &es)?;
                        let closure = self.make_closure(proto, env);
                        let len = self.heap.val_stack.len();
                        self.heap.val_stack.truncate(len - n - 2);
                        self.heap.val_stack.fpush(Value::Object(closure));
                        self.heap.val_stack.fpush(this);
                        n = 0;
                    }
                    let prev_frames = self.frames.len();
                    if self.call_closure_fast(n)? {
                        if self.frames.len() != prev_frames {
                            reload_frame!();
                        }
                        continue;
                    }
                    let mut args = self.take_vec();
                    let (callee, this, args) = {
                        let avail = self.heap.val_stack.len() - stack_base;
                        let n = n.min(avail);
                        args.resize(n, Value::Undefined);
                        for slot in args.iter_mut().rev() {
                            *slot = self.heap.val_stack.pop().unwrap();
                        }
                        let this = self.pop_raw();
                        let callee = self.pop_raw();
                        (callee, this, args)
                    };
                    if let Value::Object(o) = &callee {
                        if !matches!(self.heap.get(*o).kind, Kind::Closure(_)) {
                            self.keep(&callee);
                            self.keep(&this);
                        }
                    }
                    if !self.is_callable(&callee) {
                        return Err(self.call_site_not_callable(&callee));
                    }
                    if let Some(v) = self.enter_call(callee, this, args)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::Call(n) => {
                    // Safe point first: the operands are still on the frame's stack.
                    self.tick = self.tick.wrapping_add(1);
                    if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold || self.steps_left.is_some() {
                        self.tick = self.tick.wrapping_sub(1);
                        sync_pc!();
                        self.safepoint(tbase)?;
                    }
                    let n = n as usize;
                    #[cfg(target_arch = "x86_64")]
                    if jit_enabled {
                        if let Some(v) = self.try_call_opt_fn_stack(n) {
                            self.heap.val_stack.fpush(v);
                            continue;
                        }
                    }
                    sync_pc!();
                    let prev_frames = self.frames.len();
                    if self.call_closure_fast(n)? {
                        if self.frames.len() > prev_frames {
                            #[cfg(target_arch = "x86_64")]
                            if jit_enabled {
                                self.try_run_jit(tbase, None)?;
                            }
                            reload_frame!();
                        }
                        continue;
                    }
                    // Fast path for plain native calls with <= 8 args: avoid Vec pool churn.
                    let slen = self.heap.val_stack.len();
                    if n <= 8 && slen >= stack_base + n + 2 && !self.terminated {
                        if let Value::Object(fo) = self.heap.val_stack[slen - n - 2] {
                            if matches!(&self.heap.get(fo).kind, Kind::Native(nat) if nat.special == 0) {
                                let mut buf = [
                                    Value::Undefined, Value::Undefined, Value::Undefined, Value::Undefined,
                                    Value::Undefined, Value::Undefined, Value::Undefined, Value::Undefined,
                                ];
                                for i in (0..n).rev() {
                                    buf[i] = self.heap.val_stack.pop().unwrap();
                                }
                                let this = self.heap.val_stack.pop().unwrap();
                                self.heap.val_stack.pop(); // callee
                                let v = self.call_native(fo, &this, &buf[..n], Value::Undefined)?;
                                self.heap.val_stack.fpush(v);
                                continue;
                            }
                        }
                    }
                    let mut args = self.take_vec();
                    let (callee, this, args) = {
                        let avail = self.heap.val_stack.len() - stack_base;
                        let n = n.min(avail);
                        args.resize(n, Value::Undefined);
                        for slot in args.iter_mut().rev() {
                            *slot = self.heap.val_stack.pop().unwrap();
                        }
                        let this = self.pop_raw();
                        let callee = self.pop_raw();
                        (callee, this, args)
                    };
                    // Keep the operands alive across a native call.
                    if let Value::Object(o) = &callee {
                        if !matches!(self.heap.get(*o).kind, Kind::Closure(_)) {
                            self.keep(&callee);
                            self.keep(&this);
                        }
                    }
                    if !self.is_callable(&callee) {
                        return Err(self.call_site_not_callable(&callee));
                    }
                    if let Some(v) = self.enter_call(callee, this, args)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }
                Op::New(_) | Op::NewSpread => {
                    sync_pc!();
                    self.safepoint(tbase)?;
                    if let Op::New(n) = op {
                        if self.construct_closure_fast(n as usize)? {
                            reload_frame!();
                            continue;
                        }
                    }
                    let args = match op {
                        Op::New(n) => {
                            let mut args = self.take_vec();
                            let n = (n as usize).min(self.heap.val_stack.len() - stack_base);
                            args.resize(n, Value::Undefined);
                            for slot in args.iter_mut().rev() {
                                *slot = self.heap.val_stack.pop().unwrap();
                            }
                            for a in &args {
                                self.keep(a);
                            }
                            args
                        }
                        _ => {
                            let arr = self.pop();
                            self.list_from_array_like(&arr)?
                        }
                    };
                    let callee = self.pop();
                    if !self.is_constructor(&callee) {
                        // "a.b is not a constructor", naming the callee as V8 does.
                        let name = self.frames.last().and_then(|f| f.code.call_name(f.pc.saturating_sub(1)).map(str::to_owned));
                        if let Some(n) = name {
                            return Err(self.type_error(&format!("{n} is not a constructor")));
                        }
                    }
                    if let Some(v) = self.enter_construct(callee.clone(), args, callee)? {
                        self.push(v);
                    } else {
                        reload_frame!();
                    }
                }

                Op::Add => {
                    let Heap { val_stack, reg_stack, .. } = &mut self.heap;
                    if let Some((x, y)) = Self::top_nums(val_stack, stack_base) {
                        let sum = x + y;
                        // Fuse `Add; SetReg(d)` / `Add; SetRegChecked(d)` (for `s += expr`).
                        if pc < ops_len {
                            match unsafe { *ops_ptr.add(pc) } {
                                Op::SetReg(d) => {
                                    if let Some(slot @ (Some(Value::Number(_)) | None)) = reg_stack.get_mut(reg_base + d as usize) {
                                        unsafe {
                                            crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                            val_stack.set_len(val_stack.len() - 2);
                                        }
                                        pc += 1;
                                        continue;
                                    }
                                }
                                Op::SetRegChecked { slot: d, .. } => {
                                    if let Some(slot @ Some(Value::Number(_))) = reg_stack.get_mut(reg_base + d as usize) {
                                        unsafe {
                                            crate::value::store::number(slot as *mut Option<Value> as *mut Value, sum);
                                            val_stack.set_len(val_stack.len() - 2);
                                        }
                                        pc += 1;
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Self::replace_top2_num(val_stack, sum);
                        continue;
                    }
                    sync_pc!();
                    let b = self.pop();
                    let a = self.pop();
                    let r = match (a, b) {
                        (Value::Number(x), Value::Number(y)) => Value::Number(x + y),
                        (Value::String(x), Value::String(y)) => {
                            if x.len().checked_add(y.len()).is_none_or(|n| n > self.max_str_len) {
                                return Err(self.range_error("Invalid string length"));
                            }
                            if pc < ops_len && !x.ptr_eq(&y) {
                                let dst_slot = match unsafe { *ops_ptr.add(pc) } {
                                    Op::SetReg(d) => Some(d),
                                    Op::SetRegChecked { slot: d, .. } => Some(d),
                                    _ => None,
                                };
                                if let Some(d) = dst_slot {
                                    let ridx = reg_base + d as usize;
                                    if matches!(self.heap.reg_stack.get(ridx), Some(Some(Value::String(r))) if x.ptr_eq(r)) {
                                        self.heap.reg_stack[ridx] = Some(Value::Undefined);
                                    }
                                }
                            }
                            Value::String(JsStr::concat_owned(x, &y))
                        }
                        // `'item' + i`: format the integer straight into the result.
                        (Value::String(x), Value::Number(n)) if x.len() + 16 <= self.max_str_len => {
                            match Self::add_str_num(&x, n) {
                                Some(v) => v,
                                None => self.add_slow(&Value::String(x), &Value::Number(n))?,
                            }
                        }
                        (a, b) => self.add_slow(&a, &b)?,
                    };
                    self.push(r);
                }
                Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Exp => {
                    if let Some((x, y)) = Self::top_nums(&self.heap.val_stack, stack_base) {
                        Self::replace_top2_num(&mut self.heap.val_stack, num_op(x, y, op));
                        continue;
                    }
                    sync_pc!();
                    let b = self.pop();
                    let a = self.pop();
                    let r = match (&a, &b) {
                        (Value::Number(x), Value::Number(y)) => Value::Number(num_op(*x, *y, op)),
                        _ => {
                            let x = self.to_numeric(&a)?;
                            let y = self.to_numeric(&b)?;
                            self.numeric_op(&x, &y, op)?
                        }
                    };
                    self.push(r);
                }
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                    if let Some((x, y)) = Self::top_nums(&self.heap.val_stack, stack_base) {
                        let xi = crate::numconv::to_int32(x);
                        let yu = crate::numconv::to_uint32(y);
                        let r = match op {
                            Op::BitAnd => (xi & yu as i32) as f64,
                            Op::BitOr => (xi | yu as i32) as f64,
                            Op::BitXor => (xi ^ yu as i32) as f64,
                            Op::Shl => xi.wrapping_shl(yu & 31) as f64,
                            Op::Shr => (xi >> (yu & 31)) as f64,
                            _ => ((xi as u32) >> (yu & 31)) as f64,
                        };
                        Self::replace_top2_num(&mut self.heap.val_stack, r);
                        continue;
                    }
                    sync_pc!();
                    let b = self.pop();
                    let a = self.pop();
                    let r = if a.is_number() && b.is_number() {
                        let x = self.to_int32(&a)?;
                        let y = self.to_uint32(&b)?;
                        Value::Number(match op {
                            Op::BitAnd => (x & y as i32) as f64,
                            Op::BitOr => (x | y as i32) as f64,
                            Op::BitXor => (x ^ y as i32) as f64,
                            Op::Shl => x.wrapping_shl(y & 31) as f64,
                            Op::Shr => (x >> (y & 31)) as f64,
                            _ => ((x as u32) >> (y & 31)) as f64,
                        })
                    } else {
                        let x = self.to_numeric(&a)?;
                        let y = self.to_numeric(&b)?;
                        self.numeric_op(&x, &y, op)?
                    };
                    self.push(r);
                }
                Op::Eq | Op::Ne => {
                    let n = self.heap.val_stack.len();
                    if n >= stack_base + 2 {
                        let r = match (&self.heap.val_stack[n - 2], &self.heap.val_stack[n - 1]) {
                            (Value::Number(x), Value::Number(y)) => Some(x == y),
                            (Value::Object(x), Value::Object(y)) => Some(x == y),
                            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => Some(true),
                            // An object against null or undefined: the slow
                            // path, which knows the one that equals them.
                            (Value::Undefined | Value::Null, Value::Number(_) | Value::String(_) | Value::Bool(_)) | (Value::Number(_) | Value::String(_) | Value::Bool(_), Value::Undefined | Value::Null) => Some(false),
                            (Value::String(x), Value::String(y)) => Some(x == y),
                            (Value::Bool(x), Value::Bool(y)) => Some(x == y),
                            _ => None,
                        };
                        if let Some(r) = r {
                            self.heap.val_stack.truncate(n - 2);
                            self.heap.val_stack.fpush(Value::Bool(r == matches!(op, Op::Eq)));
                            continue;
                        }
                    }
                    sync_pc!();
                    let b = self.pop();
                    let a = self.pop();
                    let r = self.loose_equals(&a, &b)?;
                    self.push(Value::Bool(r == matches!(op, Op::Eq)));
                }
                Op::StrictEq | Op::StrictNe => {
                    let b = self.pop_raw();
                    let a = self.pop_raw();
                    let r = Runtime::strict_equals(&a, &b);
                    self.heap.val_stack.fpush(Value::Bool(r == matches!(op, Op::StrictEq)));
                }
                Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                    if let Some((x, y)) = Self::top_nums(&self.heap.val_stack, stack_base) {
                        let r = match op {
                            Op::Lt => x < y,
                            Op::Gt => x > y,
                            Op::Le => x <= y,
                            _ => x >= y,
                        };
                        Self::replace_top2_bool(&mut self.heap.val_stack, r);
                        continue;
                    }
                    sync_pc!();
                    let b = self.pop();
                    let a = self.pop();
                    let r = if let (Value::Number(x), Value::Number(y)) = (&a, &b) {
                        match op {
                            Op::Lt => x < y,
                            Op::Gt => x > y,
                            Op::Le => x <= y,
                            _ => x >= y,
                        }
                    } else {
                        match op {
                            Op::Lt => self.less_than(&a, &b, true)? == Some(true),
                            Op::Gt => self.less_than(&b, &a, false)? == Some(true),
                            Op::Le => self.less_than(&b, &a, false)? == Some(false),
                            _ => self.less_than(&a, &b, true)? == Some(false),
                        }
                    };
                    self.push(Value::Bool(r));
                }
                Op::Not => {
                    let a = self.pop();
                    let r = !self.to_boolean(&a);
                    self.push(Value::Bool(r));
                }
                Op::Neg | Op::BitNot => {
                    sync_pc!();
                    let a = self.pop();
                    let r = self.numeric_unary(&a, op)?;
                    self.push(r);
                }
                Op::Plus => {
                    sync_pc!();
                    let a = self.pop();
                    let n = self.to_num(&a)?;
                    self.push(Value::Number(n));
                }
                Op::ToNumeric => {
                    if self.heap.val_stack.len() > stack_base && matches!(self.heap.val_stack.last(), Some(Value::Number(_))) {
                        continue;
                    }
                    sync_pc!();
                    let a = self.pop();
                    let n = self.to_numeric(&a)?;
                    self.push(n);
                }
                Op::TypeOf => {
                    let a = self.pop();
                    let s = self.type_of_value(&a);
                    self.push(s);
                }
                Op::Inc | Op::Dec => {
                    if self.heap.val_stack.len() > stack_base {
                        if let Some(Value::Number(n)) = self.heap.val_stack.last_mut() {
                            *n = if matches!(op, Op::Inc) { *n + 1.0 } else { *n - 1.0 };
                            continue;
                        }
                    }
                    sync_pc!();
                    let a = self.pop();
                    let r = match a {
                        Value::Number(n) => Value::Number(if matches!(op, Op::Inc) { n + 1.0 } else { n - 1.0 }),
                        _ => self.numeric_unary(&a, op)?,
                    };
                    self.push(r);
                }
                Op::ToStr => {
                    sync_pc!();
                    let a = self.pop();
                    let s = self.to_js_string(&a)?;
                    self.push(Value::String(s));
                }
                Op::ToPropKey => {
                    sync_pc!();
                    let a = self.pop();
                    let r = match &a {
                        Value::String(_) | Value::Symbol(_) | Value::Number(_) => a,
                        _ => {
                            let k = self.to_property_key(&a)?;
                            self.key_to_value(k)
                        }
                    };
                    self.push(r);
                }
                Op::Jump(t) => jump!(t),
                Op::Loop(t) => {
                    jump!(t);
                    if self.temp_roots.len() > tbase {
                        self.temp_roots.truncate(tbase);
                    }
                    // Most trips round a loop have nothing to check: the
                    // full safe point runs when something was allocated
                    // (cells, at once; bytes are checked periodically),
                    // every 1024th trip for interrupts and deadlines,
                    // and every trip while steps are being counted.
                    self.tick = self.tick.wrapping_add(1);
                    if self.tick & 0x3ff == 0 || self.heap.allocated >= self.heap.threshold || self.steps_left.is_some() {
                        self.tick = self.tick.wrapping_sub(1);
                        sync_pc!();
                        self.safepoint(tbase)?;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if jit_enabled {
                        sync_pc!();
                        self.try_run_jit(tbase, Some(t))?;
                        reload_frame!();
                    }
                }
                Op::JumpIfFalse(t) => {
                    let v = self.pop_raw();
                    let b = match v {
                        Value::Bool(b) => b,
                        other => self.to_boolean(&other),
                    };
                    if !b {
                        jump!(t);
                    }
                }
                Op::JumpIfNotCmp { cmp, target } => {
                    let r = if let Some((x, y)) = Self::top_nums(&self.heap.val_stack, stack_base) {
                        let n = self.heap.val_stack.len();
                        // SAFETY: the two entries dropped are numbers.
                        unsafe { self.heap.val_stack.set_len(n - 2) };
                        match cmp {
                            0 => x < y,
                            1 => x > y,
                            2 => x <= y,
                            3 => x >= y,
                            4 => x == y,
                            _ => x != y,
                        }
                    } else {
                        sync_pc!();
                        let b = self.pop();
                        let a = self.pop();
                        match cmp {
                            0 => self.less_than(&a, &b, true)? == Some(true),
                            1 => self.less_than(&b, &a, false)? == Some(true),
                            2 => self.less_than(&b, &a, false)? == Some(false),
                            3 => self.less_than(&a, &b, true)? == Some(false),
                            4 => Runtime::strict_equals(&a, &b),
                            _ => !Runtime::strict_equals(&a, &b),
                        }
                    };
                    if !r {
                        jump!(target);
                    }
                }
                Op::IncLocal { hops, slot, name } | Op::DecLocal { hops, slot, name } => {
                    let inc = matches!(op, Op::IncLocal { .. });
                    let e = self.env_at(hops);
                    let old = match self.heap.env_mut(e).slot_mut(slot as usize) {
                        Some(Some(Value::Number(n))) => {
                            *n = if inc { *n + 1.0 } else { *n - 1.0 };
                            continue;
                        }
                        Some(Some(v)) => v.clone(),
                        _ if name == u32::MAX => Value::Undefined,
                        _ => {
                            sync_pc!();
                            return Err(self.throw_tdz(name));
                        }
                    };
                    sync_pc!();
                    self.keep(&old);
                    let r = self.numeric_unary(&old, if inc { Op::Inc } else { Op::Dec })?;
                    let e = self.env_at(hops);
                    if let Some(s) = self.heap.env_mut(e).slot_mut(slot as usize) {
                        *s = Some(r);
                    }
                }
                Op::JumpIfTrue(t) => {
                    let v = self.pop_raw();
                    if self.to_boolean(&v) {
                        jump!(t);
                    }
                }
                Op::JumpIfFalseKeep(t) => {
                    let v = self.peek(0);
                    if !self.to_boolean(&v) {
                        jump!(t);
                    } else {
                        self.pop_raw();
                    }
                }
                Op::JumpIfTrueKeep(t) => {
                    let v = self.peek(0);
                    if self.to_boolean(&v) {
                        jump!(t);
                    } else {
                        self.pop_raw();
                    }
                }
                Op::JumpIfNotNullishKeep(t) => {
                    let v = self.peek(0);
                    if !v.is_nullish() {
                        jump!(t);
                    } else {
                        self.pop_raw();
                    }
                }
                Op::JumpIfNullish(t) => {
                    if self.peek(0).is_nullish() {
                        self.pop_raw();
                        jump!(t);
                    }
                }
                Op::JumpIfNullish2(t) => {
                    if self.peek(1).is_nullish() {
                        self.pop_raw();
                        self.pop_raw();
                        jump!(t);
                    }
                }
                Op::JumpIfNotUndef(t) => {
                    if !self.peek(0).is_undefined() {
                        jump!(t);
                    } else {
                        self.pop_raw();
                    }
                }
                Op::Throw => {
                    sync_pc!();
                    let v = self.pop();
                    self.last_throw = self.current_pos();
                    return Err(v);
                }
                Op::Return | Op::ReturnRet => {
                    let n = self.frames.len();
                    if n > 0 {
                        let fi = n - 1;
                        let (frame_base, handler_base, env_local, func, env, is_construct, caller_realm) = {
                            let f = &self.frames[fi];
                            (f.frame_base as usize, f.handler_base as usize, f.code.env_local, f.func, f.env, f.is_construct, f.caller_realm)
                        };
                        if env_local {
                            self.free_frame_envs(func, env);
                        }
                        // Fast path: JS-to-JS return where the single return value is already
                        // sitting in place at `val_stack[frame_base]`.
                        if matches!(op, Op::Return) && !is_construct && fi > base && stack_base == frame_base && self.heap.val_stack.len() == stack_base + 1 {
                            if self.heap.reg_stack.len() != reg_base {
                                self.heap.reg_stack.truncate(reg_base);
                            }
                            if self.heap.handler_stack.len() != handler_base {
                                self.heap.handler_stack.truncate(handler_base);
                            }
                            self.frames.truncate(fi);
                            if caller_realm != self.realm {
                                self.switch_realm(caller_realm);
                            }
                            reload_frame!();
                            continue;
                        }
                        let mut v = if matches!(op, Op::Return) {
                            if self.heap.val_stack.len() > stack_base {
                                self.heap.val_stack.pop().unwrap()
                            } else {
                                Value::Undefined
                            }
                        } else {
                            std::mem::replace(&mut self.frames[fi].ret, Value::Undefined)
                        };
                        if is_construct && !v.is_object() {
                            v = std::mem::replace(&mut self.frames[fi].this, Value::Undefined);
                        }
                        self.heap.val_stack.truncate(frame_base);
                        if self.heap.reg_stack.len() != reg_base {
                            self.heap.reg_stack.truncate(reg_base);
                        }
                        if self.heap.handler_stack.len() != handler_base {
                            self.heap.handler_stack.truncate(handler_base);
                        }
                        self.frames.truncate(fi);
                        if caller_realm != self.realm {
                            self.switch_realm(caller_realm);
                        }
                        if fi <= base {
                            return Ok(v);
                        }
                        self.heap.val_stack.fpush(v);
                        reload_frame!();
                    } else {
                        return Ok(Value::Undefined);
                    }
                }
                Op::GetRet => {
                    let v = top!().ret.clone();
                    self.push(v);
                }
                Op::SetRet => {
                    let v = self.pop();
                    top!().ret = v;
                }
                Op::PushCatch(t) | Op::PushFinally(t) => {
                    let env = self.frames[self.frames.len() - 1].env;
                    let kind = if matches!(op, Op::PushCatch(_)) { HKind::Catch } else { HKind::Finally };
                    let h = HandlerRec { kind, pc: t, stack_len: (self.heap.val_stack.len() - stack_base) as u32, env };
                    self.heap.handler_stack.fpush(h);
                }
                Op::PopHandler => {
                    let hb = self.frames[self.frames.len() - 1].handler_base as usize;
                    if self.heap.handler_stack.len() > hb {
                        self.heap.handler_stack.pop();
                    }
                }
                _ => {
                    sync_pc!();
                    if let Some(v) = self.run_cold(op, base, tbase)? {
                        return Ok(v);
                    }
                    if self.frames.len() <= base {
                        return Ok(Value::Undefined);
                    }
                    reload_frame!();
                }
            }
        }
    }

    /// The less frequent instructions, kept out of `run_inner` so that the
    /// hot loop stays small enough for its helpers (stack pushes and pops) to
    /// be inlined. `Ok(Some(v))`: the run finished with `v`.
    #[inline(never)]
    fn run_cold(&mut self, op: Op, base: usize, tbase: usize) -> Result<Option<Value>, Value> {
        macro_rules! top {
            () => {{
                let n = self.frames.len() - 1;
                &mut self.frames[n]
            }};
        }
        macro_rules! jump {
            ($t:expr) => {
                top!().pc = $t as usize
            };
        }
        let _ = tbase;
        match op {
                Op::InitGlobalLex(name) => {
                    let v = self.pop();
                    let is_const = self.global_lex.get(&Atom(name)).map(|e| e.1).unwrap_or(false);
                    self.global_lex.insert(Atom(name), (Some(v), is_const));
                    self.global_lex_gen = self.global_lex_gen.wrapping_add(1);
                }
                Op::DeclGlobals => self.decl_globals()?,
                Op::DefGlobalFunc(name) => {
                    // CreateGlobalFunctionBinding.
                    let v = self.pop();
                    let k = PropKey::Atom(Atom(name));
                    let g = self.global;
                    let existing = self.get_own_property(g, k)?;
                    let desc = match existing {
                        Some(p) if !p.configurable() => PropDesc { value: Some(v.clone()), ..Default::default() },
                        _ => PropDesc::data(v.clone(), if top!().code.eval_code { WEC } else { W | E }),
                    };
                    if !self.define_own_property(g, k, &desc)? {
                        let n = self.interner.atom_string(Atom(name));
                        return Err(self.type_error(&format!("Cannot redefine global function '{}'", n)));
                    }
                    self.set_prop(g, k, v, &Value::Object(g))?;
                }
                Op::AnnexBGlobal(name) => {
                    let v = self.pop();
                    if !self.global_lex.contains_key(&Atom(name)) {
                        let g = self.global;
                        self.set_prop(g, PropKey::Atom(Atom(name)), v, &Value::Object(g))?;
                    }
                }
                Op::DeleteGlobal(name) => {
                    let r = if self.global_lex.contains_key(&Atom(name)) { false } else { self.delete(self.global, PropKey::Atom(Atom(name)))? };
                    self.push(Value::Bool(r));
                }
                Op::ThrowConst(_) => return Err(self.type_error("Assignment to constant variable.")),
                Op::GetImport { module, index } => {
                    let v = self.get_import(module, index)?;
                    self.push(v);
                }
                Op::ImportMeta(module) => {
                    let v = self.import_meta(module);
                    self.push(v);
                }
                Op::DynamicImport => {
                    let spec = self.pop();
                    // The active script or module: code from eval or the
                    // Function constructor counts as the code that made it.
                    let synthetic = |n: &str| n.starts_with('<') && n.ends_with('>');
                    let names = self.frames.iter().rev().map(|f| &f.code.source.name);
                    let referrer = names.clone().find(|n| !synthetic(n)).or(names.clone().next()).cloned().unwrap_or_default();
                    let p = self.dynamic_import(spec, &referrer);
                    self.push(p);
                }
                Op::DynamicImportSource => {
                    let spec = self.pop();
                    let synthetic = |n: &str| n.starts_with('<') && n.ends_with('>');
                    let names = self.frames.iter().rev().map(|f| &f.code.source.name);
                    let referrer = names.clone().find(|n| !synthetic(n)).or(names.clone().next()).cloned().unwrap_or_default();
                    let p = self.dynamic_import_source(spec, &referrer);
                    self.push(p);
                }
                Op::PushEnv(n) => {
                    let parent = top!().env;
                    let e = self.heap.alloc_env(Some(parent), n as usize);
                    top!().env = e;
                }
                Op::PopEnv => {
                    let e = top!().env;
                    if let Some(p) = self.heap.env(e).parent {
                        let f = top!();
                        f.env = p;
                        if f.code.env_local && f.func.is_some() {
                            self.heap.free_env(e);
                        }
                    }
                }
                Op::PushWith => {
                    let v = self.pop();
                    let o = self.to_object(&v)?;
                    let parent = top!().env;
                    let e = self.heap.alloc_env(Some(parent), 0);
                    self.heap.env_mut(e).with_obj = Some(o);
                    top!().env = e;
                }
                Op::WithGet { hops, name, target } | Op::WithGetCall { hops, name, target } => {
                    let e = self.env_at(hops);
                    if let Some(o) = self.heap.env(e).with_obj {
                        let k = PropKey::Atom(Atom(name));
                        if self.with_has(o, k)? {
                            let strict = top!().code.strict;
                            let v = self.with_get_binding_value(o, name, strict)?;
                            self.push(v);
                            if matches!(op, Op::WithGetCall { .. }) {
                                self.push(Value::Object(o));
                            }
                            jump!(target);
                        }
                    } else if let Some(v) = self.heap.env(e).eval_vars.as_ref().and_then(|ev| ev.iter().find(|(a, _)| *a == Atom(name)).map(|(_, v)| v.clone())) {
                        self.push(v);
                        if matches!(op, Op::WithGetCall { .. }) {
                            self.push(Value::Undefined);
                        }
                        jump!(target);
                    }
                }
                Op::WithSet { hops, name, target } => {
                    let e = self.env_at(hops);
                    if let Some(o) = self.heap.env(e).with_obj {
                        let k = PropKey::Atom(Atom(name));
                        if self.with_has(o, k)? {
                            let v = self.pop();
                            self.keep(&v);
                            let strict = top!().code.strict;
                            self.with_set_mutable_binding(o, name, v, strict)?;
                            jump!(target);
                        }
                    } else if self.heap.env(e).eval_vars.as_ref().is_some_and(|ev| ev.iter().any(|(a, _)| *a == Atom(name))) {
                        let v = self.pop();
                        if let Some(ev) = self.heap.env_mut(e).eval_vars.as_mut() {
                            if let Some((_, slot)) = ev.iter_mut().find(|(a, _)| *a == Atom(name)) {
                                *slot = v;
                            }
                        }
                        jump!(target);
                    }
                }
                Op::WithResolve { hops, name, target } => {
                    if hops == u16::MAX {
                        let a = Atom(name);
                        let exists = self.global_lex.contains_key(&a)
                            || self.has_property(self.global, PropKey::Atom(a))?;
                        self.push(Value::Bool(exists));
                    } else {
                        let e = self.env_at(hops);
                        if let Some(o) = self.heap.env(e).with_obj {
                            let k = PropKey::Atom(Atom(name));
                            if self.with_has(o, k)? {
                                self.push(Value::Object(o));
                                jump!(target);
                            }
                        } else if self.heap.env(e).eval_vars.as_ref().is_some_and(|ev| ev.iter().any(|(a, _)| *a == Atom(name))) {
                            self.push(Value::Number(hops as f64));
                            jump!(target);
                        }
                    }
                }
                Op::WithGetRef { name, target } => {
                    let base = self.peek(0);
                    match base {
                        Value::Object(o) => {
                            let strict = top!().code.strict;
                            let v = self.with_get_binding_value(o, name, strict)?;
                            self.push(v);
                            jump!(target);
                        }
                        Value::Number(h) => {
                            let e = self.env_at(h as u16);
                            let v = self.heap.env(e).eval_vars.as_ref()
                                .and_then(|ev| ev.iter().find(|(a, _)| *a == Atom(name)).map(|(_, v)| v.clone()))
                                .unwrap_or(Value::Undefined);
                            self.push(v);
                            jump!(target);
                        }
                        _ => {}
                    }
                }
                Op::WithPutRef { name, target } => {
                    let v = self.pop();
                    let base = self.pop();
                    match base {
                        Value::Object(o) => {
                            self.keep(&base);
                            self.keep(&v);
                            let strict = top!().code.strict;
                            self.with_set_mutable_binding(o, name, v.clone(), strict)?;
                            self.push(v);
                            jump!(target);
                        }
                        Value::Number(h) => {
                            let e = self.env_at(h as u16);
                            let mut updated = false;
                            if let Some(ev) = self.heap.env_mut(e).eval_vars.as_mut() {
                                if let Some((_, slot)) = ev.iter_mut().find(|(a, _)| *a == Atom(name)) {
                                    *slot = v.clone();
                                    updated = true;
                                }
                            }
                            self.push(v);
                            if updated {
                                jump!(target);
                            }
                        }
                        Value::Bool(false) => {
                            let n = self.interner.atom_string(Atom(name));
                            return Err(self.reference_error(&format!("{} is not defined", n)));
                        }
                        _ => {
                            self.push(v);
                        }
                    }
                }
                Op::WithDelete { hops, name, target } => {
                    let e = self.env_at(hops);
                    if let Some(o) = self.heap.env(e).with_obj {
                        let k = PropKey::Atom(Atom(name));
                        if self.with_has(o, k)? {
                            let r = self.delete(o, k)?;
                            self.push(Value::Bool(r));
                            jump!(target);
                        }
                    } else if let Some(ev) = self.heap.env_mut(e).eval_vars.as_mut() {
                        if let Some(i) = ev.iter().position(|(a, _)| *a == Atom(name)) {
                            ev.swap_remove(i);
                            self.push(Value::Bool(true));
                            jump!(target);
                        }
                    }
                }
                Op::DeclEvalVar { hops, name } => {
                    let e = self.env_at(hops);
                    let ev = self.heap.env_mut(e).eval_vars.get_or_insert_with(|| Box::new(Vec::new()));
                    if !ev.iter().any(|(a, _)| *a == Atom(name)) {
                        ev.push((Atom(name), Value::Undefined));
                    }
                }
                Op::InitEvalVar { hops, name } => {
                    let v = self.pop();
                    let e = self.env_at(hops);
                    let ev = self.heap.env_mut(e).eval_vars.get_or_insert_with(|| Box::new(Vec::new()));
                    if let Some((_, slot)) = ev.iter_mut().find(|(a, _)| *a == Atom(name)) {
                        *slot = v;
                    } else {
                        ev.push((Atom(name), v));
                    }
                }

                Op::LoadCallee => {
                    let v = top!().func.map(Value::Object).unwrap_or(Value::Undefined);
                    self.push(v);
                }
                Op::LoadNewTarget => {
                    let v = top!().new_target.clone();
                    self.push(v);
                }
                Op::RestArgs(i) => {
                    let (arg_base, argc) = {
                        let f = top!();
                        (f.arg_base as usize, f.argc as usize)
                    };
                    let start = (i as usize).min(argc);
                    let items: Vec<Value> = self.heap.val_stack[arg_base + start..arg_base + argc].to_vec();
                    let a = self.new_array_from(items);
                    self.push(Value::Object(a));
                }
                Op::CreateArguments => {
                    let (arg_base, argc, func, unmapped, env, map) = {
                        let f = top!();
                        let argc = f.argc as usize;
                        let unmapped = f.code.strict || f.code.arg_map.first() == Some(&crate::bytecode::UNMAPPED_ARGS);
                        let map: Vec<Option<u16>> = if unmapped {
                            Vec::new()
                        } else {
                            let n = argc.min(f.code.arg_map.len());
                            f.code.arg_map[..n].iter().map(|&s| (s != UNMAPPED).then_some(s)).collect()
                        };
                        (f.arg_base as usize, argc, f.func, unmapped, f.env, map)
                    };
                    let args: Vec<Value> = self.heap.val_stack[arg_base..arg_base + argc].to_vec();
                    let p = self.intr.object_proto;
                    let mapped = if unmapped || map.is_empty() { None } else { Some(Box::new(ArgsMap { env, slots: map })) };
                    let o = self.alloc(Object::new(Some(p), Kind::Arguments(mapped)));
                    let n = args.len();
                    for (i, a) in args.into_iter().enumerate() {
                        self.raw_set(o, PropKey::Index(i as u32), a, WEC);
                    }
                    self.raw_set(o, PropKey::Atom(atoms::LENGTH), Value::Number(n as f64), WC);
                    let av = self.intr.array_values;
                    self.raw_set(o, PropKey::Sym(sym::ITERATOR), Value::Object(av), WC);
                    if unmapped {
                        let t = self.intr.throw_type_error;
                        self.heap.get_mut(o).props.insert(PropKey::Atom(atoms::CALLEE), Prop { slot: Slot::Accessor { get: Some(t), set: Some(t) }, flags: 0 });
                    } else if let Some(f) = func {
                        self.raw_set(o, PropKey::Atom(atoms::CALLEE), Value::Object(f), WC);
                    }
                    self.push(Value::Object(o));
                }
                Op::DeleteProp(_) | Op::DeleteElem => {
                    let k = match op {
                        Op::DeleteProp(name) => PropKey::Atom(Atom(name)),
                        _ => {
                            let key = self.pop();
                            let b = self.peek(0);
                            if b.is_nullish() {
                                return Err(self.type_error("Cannot convert undefined or null to object"));
                            }
                            self.to_property_key(&key)?
                        }
                    };
                    let base_v = self.pop();
                    let o = self.to_object(&base_v)?;
                    let ok = self.delete(o, k)?;
                    if !ok && top!().code.strict {
                        let n = self.interner.key_to_str(k);
                        return Err(self.type_error(&format!("Cannot delete property '{}'", n)));
                    }
                    self.push(Value::Bool(ok));
                }
                Op::GetSuper => {
                    let key = self.pop();
                    let this = self.pop();
                    let f = self.pop();
                    let Some(b) = self.super_base(&f)? else {
                        return Err(self.type_error("Cannot read properties of null (reading super property)"));
                    };
                    let k = self.to_property_key(&key)?;
                    let v = self.get_prop(b, k, &this)?;
                    self.push(v);
                }
                Op::SetSuper => {
                    let v = self.pop();
                    let key = self.pop();
                    let this = self.pop();
                    let f = self.pop();
                    let Some(b) = self.super_base(&f)? else {
                        return Err(self.type_error("Cannot set properties of null (setting super property)"));
                    };
                    let k = self.to_property_key(&key)?;
                    let ok = self.set_prop(b, k, v.clone(), &this)?;
                    if !ok && top!().code.strict {
                        return Err(self.type_error("Cannot assign to read only property"));
                    }
                    self.push(v);
                }
                Op::GetPrivate => {
                    let s = self.pop();
                    let o = self.pop();
                    let v = self.private_get(&o, &s)?;
                    self.push(v);
                }
                Op::SetPrivate => {
                    let v = self.pop();
                    let s = self.pop();
                    let o = self.pop();
                    self.private_set(&o, &s, v.clone())?;
                    self.push(v);
                }
                Op::PrivateIn => {
                    let o = self.pop();
                    let s = self.pop();
                    let r = match (&o, &s) {
                        (Value::Object(o), Value::Symbol(s)) => self.heap.get(*o).props.contains(PropKey::Sym(*s)),
                        _ => return Err(self.type_error("Cannot use 'in' operator to search for a private field in a non-object")),
                    };
                    self.push(Value::Bool(r));
                }
                Op::NewPrivateName(name) => {
                    let d = self.interner.get(Atom(name)).clone();
                    let s = self.interner.new_symbol(Some(d), true);
                    self.push(Value::Symbol(s));
                }

                Op::ArrayHole => {
                    if let Value::Object(a) = self.peek(0) {
                        if let Kind::Array(ad) = &mut self.heap.get_mut(a).kind {
                            ad.len += 1;
                        }
                    }
                }
                Op::ArraySpread => {
                    let src = self.pop();
                    let items = self.iterate_to_vec(&src)?;
                    if let Value::Object(a) = self.peek(0) {
                        if let Kind::Array(ad) = &mut self.heap.get_mut(a).kind {
                            while ad.elems.len() < ad.len as usize {
                                ad.elems.push(None);
                            }
                            ad.len += items.len() as u32;
                            ad.elems.extend(items.into_iter().map(Some));
                        }
                    }
                }
                Op::DefMethod { enumerable } | Op::DefGetter { enumerable } | Op::DefSetter { enumerable } => {
                    let fv = self.pop();
                    let key = self.pop();
                    let target = self.peek(0);
                    if let (Value::Object(o), Value::Object(f)) = (&target, &fv) {
                        let k = self.to_property_key(&key)?;
                        if let Kind::Closure(c) = &mut self.heap.get_mut(*f).kind {
                            c.set_home(Some(*o));
                        }
                        let e = if enumerable { E } else { 0 };
                        match op {
                            Op::DefMethod { .. } => {
                                self.set_fn_name(*f, k, "");
                                if matches!(k, PropKey::Sym(s) if self.interner.is_private(s)) {
                                    self.raw_set(*o, k, fv.clone(), 0);
                                } else {
                                    self.define_or_throw(*o, k, &PropDesc::data(fv.clone(), W | C | e))?;
                                }
                            }
                            Op::DefGetter { .. } => {
                                self.set_fn_name(*f, k, "get ");
                                let d = PropDesc { get: Some(fv.clone()), enumerable: Some(enumerable), configurable: Some(true), ..Default::default() };
                                self.define_or_throw(*o, k, &d)?;
                            }
                            _ => {
                                self.set_fn_name(*f, k, "set ");
                                let d = PropDesc { set: Some(fv.clone()), enumerable: Some(enumerable), configurable: Some(true), ..Default::default() };
                                self.define_or_throw(*o, k, &d)?;
                            }
                        }
                    }
                }
                Op::ObjSpread => {
                    let src = self.pop();
                    if let Value::Object(o) = self.peek(0) {
                        self.copy_data_properties(o, &src, &[])?;
                    }
                }
                Op::SetProtoLit => {
                    let v = self.pop();
                    if let Value::Object(o) = self.peek(0) {
                        match v {
                            Value::Object(p) => self.heap.set_proto(o, Some(p)),
                            Value::Null => self.heap.set_proto(o, None),
                            _ => {}
                        }
                    }
                }
                Op::ObjRest => {
                    let excl = self.pop();
                    let src = self.pop();
                    let mut keys = Vec::new();
                    let items = self.list_from_array_like(&excl)?;
                    for it in items {
                        keys.push(self.to_property_key(&it)?);
                    }
                    let o = self.new_plain_object();
                    self.copy_data_properties(o, &src, &keys)?;
                    self.push(Value::Object(o));
                }
                Op::SetFuncName => {
                    let fv = self.peek(0);
                    let key = self.peek(1);
                    if let Value::Object(f) = fv {
                        let anon = match self.heap.get(f).props.get(PropKey::Atom(atoms::NAME)) {
                            Some(Prop { slot: Slot::Data(Value::String(s)), .. }) => s.is_empty(),
                            None => match &self.heap.get(f).kind {
                                Kind::Closure(c) if c.lazy_fn_props => self.interner.get(c.proto.name).is_empty(),
                                _ => true,
                            },
                            _ => false,
                        };
                        if anon && self.heap.get(f).is_callable() {
                            let k = self.to_property_key(&key)?;
                            self.set_fn_name(f, k, "");
                        }
                    }
                }
                Op::TemplateObject(i) => {
                    let o = self.template_object(i);
                    self.push(Value::Object(o));
                }
                Op::RegExp(i) => {
                    let code = top!().code.clone();
                    let r = self.regexp_create_literal(&code, i)?;
                    self.push(Value::Object(r));
                }

                Op::MakeClass { has_super, func } => self.make_class(has_super, func)?,
                Op::AddField(kind) => {
                    let fv = self.pop();
                    let key = self.pop();
                    if let Value::Object(ctor) = self.peek(0) {
                        let k = self.to_property_key(&key)?;
                        let home = self.get_o(ctor, PropKey::Atom(atoms::PROTOTYPE))?.as_object();
                        let func = fv.as_object();
                        if let Some(f) = func {
                            if let Kind::Closure(c) = &mut self.heap.get_mut(f).kind {
                                c.set_home(home);
                            }
                            match kind {
                                1 => self.set_fn_name(f, k, ""),
                                2 => self.set_fn_name(f, k, "get "),
                                3 => self.set_fn_name(f, k, "set "),
                                _ => {}
                            }
                        }
                        if let Kind::Closure(c) = &mut self.heap.get_mut(ctor).kind {
                            c.push_field(FieldDef { key: k, kind, func });
                        }
                    }
                }
                Op::InitStaticField => {
                    let fv = self.pop();
                    let key = self.pop();
                    let ctor = self.peek(0);
                    if let Value::Object(c) = &ctor {
                        let k = self.to_property_key(&key)?;
                        let v = match &fv {
                            Value::Object(f) => {
                                if let Kind::Closure(cl) = &mut self.heap.get_mut(*f).kind {
                                    cl.set_home(Some(*c));
                                }
                                let v = self.call_value(&fv, &ctor, &[])?;
                                self.name_anonymous(&v, k);
                                v
                            }
                            _ => Value::Undefined,
                        };
                        if let PropKey::Sym(s) = k {
                            if self.interner.is_private(s) {
                                self.raw_set(*c, k, v, W);
                                return Ok(None);
                            }
                        }
                        self.define_or_throw(*c, k, &PropDesc::data(v, WEC))?;
                    }
                }
                Op::StaticBlock => {
                    let fv = self.pop();
                    let ctor = self.peek(0);
                    if let (Value::Object(c), Value::Object(f)) = (&ctor, &fv) {
                        if let Kind::Closure(cl) = &mut self.heap.get_mut(*f).kind {
                            cl.set_home(Some(*c));
                        }
                        self.call_value(&fv, &ctor, &[])?;
                    }
                }
                Op::InitFields => {
                    let f = self.pop();
                    let this = self.pop();
                    self.init_fields(&this, &f)?;
                }
                Op::InitThis { hops, slot } => {
                    let v = self.pop();
                    let e = self.env_at(hops);
                    match self.heap.env_mut(e).slot_mut(slot as usize) {
                        Some(s) if s.is_none() => *s = Some(v),
                        _ => return Err(self.reference_error("Super constructor may only be called once")),
                    }
                }
                Op::SuperCall(_) | Op::SuperCallSpread | Op::SuperCallForward => {
                    self.safepoint(tbase)?;
                    let (args, nt, f) = match op {
                        Op::SuperCall(n) => {
                            let sb = self.cur_stack_base();
                            let len = self.heap.val_stack.len();
                            let cut = len.saturating_sub(n as usize).max(sb);
                            let args = self.heap.val_stack.split_off(cut);
                            for a in &args {
                                self.keep(a);
                            }
                            (args, self.pop(), self.pop())
                        }
                        Op::SuperCallSpread => {
                            let arr = self.pop();
                            let args = self.list_from_array_like(&arr)?;
                            (args, self.pop(), self.pop())
                        }
                        _ => {
                            let (arg_base, argc, nt, func) = {
                                let fr = top!();
                                (fr.arg_base as usize, fr.argc as usize, fr.new_target.clone(), fr.func.map(Value::Object).unwrap_or(Value::Undefined))
                            };
                            let args = self.heap.val_stack[arg_base..arg_base + argc].to_vec();
                            (args, nt, func)
                        }
                    };
                    let parent = match &f {
                        Value::Object(fo) => self.get_prototype_of(*fo)?.map(Value::Object).unwrap_or(Value::Null),
                        _ => Value::Undefined,
                    };
                    if !self.is_constructor(&parent) {
                        return Err(self.type_error("Super constructor is not a constructor"));
                    }
                    if let Some(v) = self.enter_construct(parent, args, nt)? {
                        self.push(v);
                    }
                }
                Op::CheckCtorRet { hops, slot } => {
                    let v = self.pop();
                    if v.is_object() {
                        self.push(v);
                    } else if !v.is_undefined() {
                        return Err(self.type_error("Derived constructors may only return object or undefined"));
                    } else {
                        let e = self.env_at(hops);
                        match self.heap.env(e).slot(slot as usize).cloned().flatten() {
                            Some(t) => self.push(t),
                            None => return Err(self.throw_tdz(atoms::THIS.0)),
                        }
                    }
                }

                Op::CallSpread => {
                    self.safepoint(tbase)?;
                    let arr = self.pop();
                    let this = self.pop();
                    let callee = self.pop();
                    let args = self.list_from_array_like(&arr)?;
                    if !self.is_callable(&callee) {
                        return Err(self.call_site_not_callable(&callee));
                    }
                    if let Some(v) = self.enter_call(callee, this, args)? {
                        self.push(v);
                    }
                }
                Op::In => {
                    let b = self.pop();
                    let a = self.pop();
                    let o = match &b {
                        Value::Object(o) => *o,
                        _ => {
                            // V8's wording: the key and the value, strings unquoted.
                            let raw = |rt: &Runtime, v: &Value| match v {
                                Value::String(t) => t.to_rust_string(),
                                other => rt.describe(other),
                            };
                            let (k, d) = (raw(self, &a), raw(self, &b));
                            return Err(self.type_error(&format!("Cannot use 'in' operator to search for '{k}' in {d}")));
                        }
                    };
                    let k = self.to_property_key(&a)?;
                    let r = self.has_property(o, k)?;
                    self.push(Value::Bool(r));
                }
                Op::InstanceOf => {
                    let b = self.pop();
                    let a = self.pop();
                    let r = self.instance_of(&a, &b)?;
                    self.push(Value::Bool(r));
                }
                Op::RequireCoercible => {
                    let v = self.peek(0);
                    if v.is_nullish() {
                        let d = self.describe(&v);
                        return Err(self.type_error(&format!("Cannot destructure '{}' as it is {}.", d, d)));
                    }
                }
                Op::RequireObjCoercibleAt(depth) => {
                    let base = self.cur_stack_base();
                    let n = self.heap.val_stack.len();
                    let d = depth as usize;
                    let nullish = if d < n - base {
                        let v = &self.heap.val_stack[n - 1 - d];
                        if v.is_null() {
                            Some("null")
                        } else if v.is_undefined() {
                            Some("undefined")
                        } else {
                            None
                        }
                    } else {
                        Some("undefined")
                    };
                    if let Some(what) = nullish {
                        return Err(self.type_error(&format!("Cannot read properties of {}", what)));
                    }
                }

                Op::Case(t) => {
                    let test = self.pop();
                    let d = self.peek(0);
                    if Runtime::strict_equals(&d, &test) {
                        self.pop_raw();
                        jump!(t);
                    }
                }
                Op::PushIterClose => {
                    let (stack_base, env) = {
                        let f = top!();
                        (f.stack_base as usize, f.env)
                    };
                    let h = HandlerRec { kind: HKind::IterClose, pc: 0, stack_len: (self.heap.val_stack.len() - stack_base) as u32, env };
                    self.heap.handler_stack.push(h);
                }
                Op::EndFinally => {
                    let kind = self.pop();
                    let payload = self.pop();
                    if matches!(kind, Value::Number(n) if n == 1.0) {
                        return Err(payload);
                    }
                }
                Op::NewDisposeCapability => {
                    let c = self.new_dispose_capability();
                    self.push(c);
                }
                Op::AddDisposable(is_async) => {
                    let cap = self.pop();
                    let v = self.pop();
                    self.add_disposable(&cap, v, is_async)?;
                }
                Op::DisposeSetError => {
                    let cap = self.pop();
                    let e = self.pop();
                    self.dispose_record_error(&cap, e);
                }
                Op::DisposeAll => {
                    let cap = self.pop();
                    let r = self.dispose_all(&cap);
                    if self.terminated {
                        return Err(Value::Undefined);
                    }
                    r?;
                }
                Op::DisposeStep => {
                    let cap = self.pop();
                    let (v, more) = self.dispose_step(&cap);
                    if self.terminated {
                        return Err(Value::Undefined);
                    }
                    self.push(v);
                    self.push(Value::Bool(more));
                }
                Op::DisposeFinish => {
                    let cap = self.pop();
                    self.dispose_finish(&cap)?;
                }
                Op::IfKind { k, target } => {
                    let kind = self.peek(0);
                    if matches!(kind, Value::Number(n) if n == k as f64) {
                        self.pop_raw();
                        self.pop_raw();
                    } else {
                        jump!(target);
                    }
                }
                Op::ThrowError { kind, msg } => {
                    let m = match top!().code.consts.get(msg as usize) {
                        Some(Value::String(s)) => s.to_rust_string(),
                        _ => String::new(),
                    };
                    return Err(match kind {
                        1 => self.reference_error(&m),
                        2 => self.syntax_error(&m),
                        _ => self.type_error(&m),
                    });
                }

                Op::GetIter => {
                    let v = self.pop();
                    let rec = self.get_iterator(&v)?;
                    self.push(Value::Object(rec));
                }
                Op::GetAsyncIter => {
                    let v = self.pop();
                    let rec = self.get_async_iterator(&v)?;
                    self.push(Value::Object(rec));
                }
                Op::IterNext(t) => {
                    if let Value::Object(rec) = self.peek(0) {
                        match self.iter_step(rec)? {
                            Some(v) => self.push(v),
                            None => jump!(t),
                        }
                    } else {
                        jump!(t);
                    }
                }
                Op::IterValue => {
                    let v = match self.peek(0) {
                        Value::Object(rec) => self.iter_step(rec)?.unwrap_or(Value::Undefined),
                        _ => Value::Undefined,
                    };
                    self.push(v);
                }
                Op::IterRest => {
                    let mut items = Vec::new();
                    if let Value::Object(rec) = self.peek(0) {
                        while let Some(v) = self.iter_step(rec)? {
                            items.push(v);
                        }
                    }
                    let a = self.new_array_from(items);
                    self.push(Value::Object(a));
                }
                Op::IterClose => {
                    if let Value::Object(rec) = self.pop() {
                        self.iter_close(rec)?;
                    }
                }
                Op::AsyncIterNext => {
                    let rec = self.peek(0);
                    self.iter_materialize(&rec);
                    let (iter, next) = match &rec {
                        Value::Object(r) => match &self.heap.get(*r).kind {
                            Kind::IterRecord(ir) => (ir.iter.clone(), ir.next.clone()),
                            _ => (Value::Undefined, Value::Undefined),
                        },
                        _ => (Value::Undefined, Value::Undefined),
                    };
                    let r = self.call_value(&next, &iter, &[]);
                    // Mark done while awaiting `next()` so a rejected promise does
                    // not trigger AsyncIteratorClose (§14.7.5.6 step 6.e); restored
                    // by Op::AsyncIterValue once `!done` and `value` succeed.
                    self.iter_mark_done(&rec);
                    match r {
                        Ok(v) => self.push(v),
                        Err(e) => return Err(e),
                    }
                }
                Op::AsyncIterValue(t) => {
                    let r = self.pop();
                    let rec = self.peek(0);
                    let ro = match &r {
                        Value::Object(o) => *o,
                        _ => {
                            self.iter_mark_done(&rec);
                            return Err(self.type_error("Iterator result is not an object"));
                        }
                    };
                    let done = self.get_o(ro, PropKey::Atom(atoms::DONE));
                    let done = match done {
                        Ok(d) => self.to_boolean(&d),
                        Err(e) => {
                            self.iter_mark_done(&rec);
                            return Err(e);
                        }
                    };
                    if done {
                        self.iter_mark_done(&rec);
                        jump!(t);
                    } else {
                        match self.get_o(ro, PropKey::Atom(atoms::VALUE)) {
                            Ok(v) => {
                                if let Value::Object(r) = &rec {
                                    if let Kind::IterRecord(ir) = &mut self.heap.get_mut(*r).kind {
                                        ir.done = false;
                                    }
                                }
                                self.push(v);
                            }
                            Err(e) => {
                                self.iter_mark_done(&rec);
                                return Err(e);
                            }
                        }
                    }
                }
                Op::AsyncIterClose => {
                    let rec = self.pop();
                    let mut out = Value::Undefined;
                    if let Value::Object(r) = &rec {
                        let info = match &self.heap.get(*r).kind {
                            Kind::IterRecord(ir) if !ir.done => Some(ir.iter.clone()),
                            _ => None,
                        };
                        self.iter_mark_done(&rec);
                        if let Some(iter) = info {
                            if let Some(ret) = self.get_method(&iter, PropKey::Atom(atoms::RETURN))? {
                                out = self.call_value(&ret, &iter, &[])?;
                            }
                        }
                    }
                    self.push(out);
                }
                Op::ForInStart => {
                    let v = self.pop();
                    let it = self.for_in_start(&v)?;
                    self.push(Value::Object(it));
                }
                Op::ForInNext(t) => {
                    let it = self.peek(0);
                    match self.for_in_next(&it)? {
                        Some(k) => self.push(k),
                        None => jump!(t),
                    }
                }

                Op::GenStart => {
                    let (is_async, is_gen, func) = {
                        let f = top!();
                        (f.code.is_async, f.code.is_generator, f.func)
                    };
                    let kind = match (is_async, is_gen) {
                        (true, true) => GenKind::AsyncGen,
                        (true, false) => GenKind::AsyncFn,
                        _ => GenKind::Sync,
                    };
                    let proto = if kind == GenKind::AsyncFn {
                        self.intr.object_proto
                    } else {
                        let default = if kind == GenKind::AsyncGen { self.intr.async_generator_proto } else { self.intr.generator_proto };
                        match func {
                            Some(f) => self.proto_from_ctor(&Value::Object(f), default)?,
                            None => default,
                        }
                    };
                    let promise = if kind == GenKind::AsyncFn { Some(self.new_promise()) } else { None };
                    let g = self.alloc(Object::new(Some(proto), Kind::Generator(Box::new(GenData { state: GenState::SuspendedStart, kind, frame: None, resume: None, promise, queue: VecDeque::new() }))));
                    if let Some(mut sf) = self.suspend_frame() {
                        sf.frame.gen_obj = Some(g);
                        if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                            gd.frame = Some(Box::new(sf));
                        }
                    }
                    let result = match promise {
                        Some(p) => {
                            self.async_fn_step(g, ResumeMode::Next, Value::Undefined);
                            if self.terminated {
                                return Err(Value::Undefined);
                            }
                            Value::Object(p)
                        }
                        None => Value::Object(g),
                    };
                    if let Some(v) = self.deliver(result, base) {
                        return Ok(Some(v));
                    }
                }
                Op::Yield(_) => {
                    let v = self.pop();
                    if let Some(sf) = self.suspend_frame() {
                        if let Some(g) = sf.frame.gen_obj {
                            if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                                gd.state = GenState::SuspendedYield;
                                gd.frame = Some(Box::new(sf));
                            }
                        }
                    }
                    return Ok(Some(v));
                }
                Op::YieldStar(ret_label) => {
                    let g_opt = top!().gen_obj;
                    let (mode, val) = g_opt
                        .and_then(|g| match &mut self.heap.get_mut(g).kind {
                            Kind::Generator(gd) => gd.resume.take(),
                            _ => None,
                        })
                        .unwrap_or((ResumeMode::Next, Value::Undefined));
                    self.keep(&val);
                    let rec = self.peek(1);
                    self.iter_materialize(&rec);
                    let (iter, next) = match &rec {
                        Value::Object(r) => match &self.heap.get(*r).kind {
                            Kind::IterRecord(ir) => (ir.iter.clone(), ir.next.clone()),
                            _ => (Value::Undefined, Value::Undefined),
                        },
                        _ => (Value::Undefined, Value::Undefined),
                    };
                    let r = match mode {
                        ResumeMode::Next => self.call_value(&next, &iter, &[val])?,
                        ResumeMode::Throw => match self.get_method(&iter, PropKey::Atom(atoms::THROW))? {
                            Some(t) => self.call_value(&t, &iter, &[val])?,
                            None => {
                                if let Value::Object(r) = &rec {
                                    self.iter_close(*r)?;
                                }
                                return Err(self.type_error("The iterator does not provide a 'throw' method"));
                            }
                        },
                        ResumeMode::Return => match self.get_method(&iter, PropKey::Atom(atoms::RETURN))? {
                            None => {
                                self.pop_raw();
                                self.pop_raw();
                                self.heap.val_stack.fpush(val);
                                jump!(ret_label);
                                return Ok(None);
                            }
                            Some(rf) => {
                                let r = self.call_value(&rf, &iter, &[val])?;
                                let ro = match &r {
                                    Value::Object(o) => *o,
                                    _ => return Err(self.type_error("Iterator result is not an object")),
                                };
                                let d = self.get_o(ro, PropKey::Atom(atoms::DONE))?;
                                if self.to_boolean(&d) {
                                    let v = self.get_o(ro, PropKey::Atom(atoms::VALUE))?;
                                    self.pop_raw();
                                    self.pop_raw();
                                    self.heap.val_stack.fpush(v);
                                    jump!(ret_label);
                                    return Ok(None);
                                }
                                r
                            }
                        },
                    };
                    let ro = match &r {
                        Value::Object(o) => *o,
                        _ => return Err(self.type_error("Iterator result is not an object")),
                    };
                    let d = self.get_o(ro, PropKey::Atom(atoms::DONE))?;
                    if self.to_boolean(&d) {
                        let v = self.get_o(ro, PropKey::Atom(atoms::VALUE))?;
                        self.pop_raw();
                        self.pop_raw();
                        self.heap.val_stack.fpush(v);
                    } else {
                        // Suspend, staying on this instruction.
                        if let Some(mut sf) = self.suspend_frame() {
                            sf.frame.pc -= 1;
                            sf.frame.in_delegate = true;
                            if let Some(g) = sf.frame.gen_obj {
                                if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                                    gd.state = GenState::SuspendedYield;
                                    gd.frame = Some(Box::new(sf));
                                }
                            }
                        }
                        self.yield_raw = true;
                        return Ok(Some(r));
                    }
                }
                Op::AsyncDelegateCall { mode, target } => {
                    let v = self.peek(0);
                    let rec = self.peek(1);
                    self.iter_materialize(&rec);
                    let (iter, next) = match &rec {
                        Value::Object(r) => match &self.heap.get(*r).kind {
                            Kind::IterRecord(ir) => (ir.iter.clone(), ir.next.clone()),
                            _ => (Value::Undefined, Value::Undefined),
                        },
                        _ => (Value::Undefined, Value::Undefined),
                    };
                    let method = match mode {
                        0 => Some(next),
                        1 => self.get_method(&iter, PropKey::Atom(atoms::THROW))?,
                        _ => self.get_method(&iter, PropKey::Atom(atoms::RETURN))?,
                    };
                    match method {
                        Some(m) => {
                            let r = self.call_value(&m, &iter, &[v])?;
                            self.pop_raw();
                            self.push(r);
                        }
                        None => {
                            if mode == 1 {
                                self.pop_raw();
                            }
                            jump!(target);
                        }
                    }
                }
                Op::DelegateResult(target) => {
                    let r = self.pop();
                    let ro = match &r {
                        Value::Object(o) => *o,
                        _ => return Err(self.type_error("Iterator result is not an object")),
                    };
                    let d = self.get_o(ro, PropKey::Atom(atoms::DONE))?;
                    let done = self.to_boolean(&d);
                    let v = self.get_o(ro, PropKey::Atom(atoms::VALUE))?;
                    if done {
                        self.pop_raw();
                        self.push(v);
                        jump!(target);
                    } else {
                        self.push(v);
                    }
                }
                Op::Await => {
                    let v = self.pop();
                    let g = match top!().gen_obj {
                        Some(g) => g,
                        None => return Err(self.syntax_error("await is only valid in async functions")),
                    };
                    self.await_setup(g, &v)?;
                    if let Some(sf) = self.suspend_frame() {
                        if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                            gd.state = GenState::Awaiting;
                            gd.frame = Some(Box::new(sf));
                        }
                    }
                    return Ok(Some(Value::Undefined));
                }
            _ => {}
        }
        Ok(None)
    }

    // ---- helpers for the loop ----

    pub(crate) fn add_slow(&mut self, a: &Value, b: &Value) -> Result<Value, Value> {
        let pa = self.to_primitive(a, Hint::Default)?;
        let pb = self.to_primitive(b, Hint::Default)?;
        if pa.is_string() || pb.is_string() {
            let sa = self.to_js_string(&pa)?;
            let sb = self.to_js_string(&pb)?;
            self.check_str_len((sa.len() + sb.len()) as f64)?;
            return Ok(Value::String(JsStr::concat(&sa, &sb)));
        }
        let x = self.to_numeric(&pa)?;
        let y = self.to_numeric(&pb)?;
        self.numeric_op(&x, &y, Op::Add)
    }

    /// A binary arithmetic or bitwise operator on two numeric values
    /// (Numbers or BigInts, which must not be mixed).
    pub(crate) fn numeric_op(&mut self, x: &Value, y: &Value, op: Op) -> Result<Value, Value> {
        let (a, b) = match (x, y) {
            (Value::Number(a), Value::Number(b)) => {
                let (a, b) = (*a, *b);
                return Ok(Value::Number(match op {
                    Op::Add => a + b,
                    Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                        let (x, y) = (numconv::to_int32(a), numconv::to_uint32(b));
                        match op {
                            Op::BitAnd => (x & y as i32) as f64,
                            Op::BitOr => (x | y as i32) as f64,
                            Op::BitXor => (x ^ y as i32) as f64,
                            Op::Shl => x.wrapping_shl(y & 31) as f64,
                            Op::Shr => (x >> (y & 31)) as f64,
                            _ => ((x as u32) >> (y & 31)) as f64,
                        }
                    }
                    _ => num_op(a, b, op),
                }));
            }
            (Value::BigInt(a), Value::BigInt(b)) => (a.clone(), b.clone()),
            _ => return Err(self.type_error("Cannot mix BigInt and other types, use explicit conversions")),
        };
        use crate::bigint::BigInt;
        let too_big = |rt: &mut Runtime| rt.range_error("Maximum BigInt size exceeded");
        let r = match op {
            Op::Add => a.add(&b),
            Op::Sub => a.sub(&b),
            Op::Mul => {
                if a.bit_len() + b.bit_len() > crate::bigint::MAX_BITS {
                    return Err(too_big(self));
                }
                a.mul(&b)
            }
            Op::Div | Op::Mod => match a.divrem(&b) {
                Some((q, r)) => {
                    if matches!(op, Op::Div) {
                        q
                    } else {
                        r
                    }
                }
                None => return Err(self.range_error("Division by zero")),
            },
            Op::Exp => {
                if b.neg {
                    return Err(self.range_error("Exponent must be non-negative"));
                }
                let e = if b.bit_len() > 63 { u64::MAX } else { b.to_u64_wrapping() };
                match a.pow(e) {
                    Some(r) => r,
                    None => return Err(too_big(self)),
                }
            }
            Op::BitAnd => a.bitop(&b, |x, y| x & y),
            Op::BitOr => a.bitop(&b, |x, y| x | y),
            Op::BitXor => a.bitop(&b, |x, y| x ^ y),
            Op::Shl | Op::Shr => {
                let n = if b.bit_len() > 62 {
                    if b.neg { i64::MIN / 2 } else { i64::MAX / 2 }
                } else {
                    let m = b.to_u64_wrapping() as i64;
                    m
                };
                let n = if matches!(op, Op::Shr) { -n } else { n };
                match a.shl(n) {
                    Some(r) => r,
                    None => return Err(too_big(self)),
                }
            }
            Op::UShr => return Err(self.type_error("BigInts have no unsigned right shift, use >> instead")),
            _ => BigInt::zero(),
        };
        Ok(Value::BigInt(std::rc::Rc::new(r)))
    }

    /// Unary minus, `~`, `++` and `--` on a numeric value.
    pub(crate) fn numeric_unary(&mut self, v: &Value, op: Op) -> Result<Value, Value> {
        let n = self.to_numeric(v)?;
        Ok(match n {
            Value::BigInt(b) => {
                use crate::bigint::BigInt;
                let r = match op {
                    Op::Neg => b.neg(),
                    Op::BitNot => b.not(),
                    Op::Inc => b.add(&BigInt::from_u64(1)),
                    _ => b.sub(&BigInt::from_u64(1)),
                };
                Value::BigInt(std::rc::Rc::new(r))
            }
            Value::Number(n) => Value::Number(match op {
                Op::Neg => -n,
                Op::BitNot => !numconv::to_int32(n) as f64,
                Op::Inc => n + 1.0,
                _ => n - 1.0,
            }),
            _ => Value::Undefined,
        })
    }

    fn with_has(&mut self, o: ObjId, k: PropKey) -> Result<bool, Value> {
        if !self.has_property(o, k)? {
            return Ok(false);
        }
        let u = self.get_o(o, PropKey::Sym(sym::UNSCOPABLES))?;
        if let Value::Object(u) = u {
            let b = self.get_o(u, k)?;
            if self.to_boolean(&b) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// ECMA-262 §9.1.1.2.6 `GetBindingValue(N, S)` for Object Environment Records.
    fn with_get_binding_value(&mut self, o: ObjId, name: u32, strict: bool) -> Result<Value, Value> {
        let k = PropKey::Atom(Atom(name));
        if !self.has_property(o, k)? {
            if strict {
                let n = self.interner.atom_string(Atom(name));
                return Err(self.reference_error(&format!("{} is not defined", n)));
            }
            return Ok(Value::Undefined);
        }
        self.get_o(o, k)
    }

    /// ECMA-262 §9.1.1.2.5 `SetMutableBinding(N, V, S)` for Object Environment Records.
    fn with_set_mutable_binding(&mut self, o: ObjId, name: u32, v: Value, strict: bool) -> Result<(), Value> {
        let k = PropKey::Atom(Atom(name));
        let still_exists = self.has_property(o, k)?;
        if !still_exists && strict {
            let n = self.interner.atom_string(Atom(name));
            return Err(self.reference_error(&format!("{} is not defined", n)));
        }
        self.set_v(&Value::Object(o), k, v, strict)
    }

    pub(crate) fn get_global(&mut self, name: Atom, must_exist: bool) -> Result<Value, Value> {
        if !self.global_lex.is_empty() {
            if let Some((v, _)) = self.global_lex.get(&name) {
                return match v {
                    Some(v) => {
                        let v = v.clone();
                        self.keep(&v);
                        Ok(v)
                    }
                    None => Err(self.throw_tdz(name.0)),
                };
            }
        }
        let g = self.global;
        let k = PropKey::Atom(name);
        let obj = self.heap.get(g);
        if !obj.has_host_hooks {
            if let Some(Prop { slot: Slot::Data(v), .. }) = obj.props.get(k) {
                let v = v.clone();
                self.keep(&v);
                return Ok(v);
            }
        }
        if self.has_property(g, k)? {
            return self.get_o(g, k);
        }
        if must_exist {
            let n = self.interner.atom_string(name);
            return Err(self.reference_error(&format!("{} is not defined", n)));
        }
        Ok(Value::Undefined)
    }

    pub(crate) fn set_global(&mut self, name: Atom, v: Value, strict: bool) -> Result<(), Value> {
        if let Some((cur, is_const)) = self.global_lex.get_mut(&name) {
            if cur.is_none() {
                return Err(self.throw_tdz(name.0));
            }
            if *is_const {
                return Err(self.type_error("Assignment to constant variable."));
            }
            *cur = Some(v);
            return Ok(());
        }
        let g = self.global;
        let k = PropKey::Atom(name);
        if strict && !self.has_property(g, k)? {
            let n = self.interner.atom_string(name);
            return Err(self.reference_error(&format!("{} is not defined", n)));
        }
        self.set_v(&Value::Object(g), k, v, strict)
    }

    /// GlobalDeclarationInstantiation (§16.1.7) / the global part of
    /// EvalDeclarationInstantiation (§19.2.1.3), with Annex B.3.3.2.
    fn decl_globals(&mut self) -> Result<(), Value> {
        let code = self.frames[self.frames.len() - 1].code.clone();
        let g = self.global;
        for (name, _) in &code.global_lex {
            let clash = self.global_lex.contains_key(name) || matches!(self.heap.get(g).props.get(PropKey::Atom(*name)), Some(p) if !p.configurable());
            if clash {
                let n = self.interner.atom_string(*name);
                return Err(self.syntax_error(&format!("Identifier '{}' has already been declared", n)));
            }
        }
        for name in code.global_vars.iter().chain(code.global_fns.iter()) {
            if self.global_lex.contains_key(name) {
                let n = self.interner.atom_string(*name);
                return Err(self.syntax_error(&format!("Identifier '{}' has already been declared", n)));
            }
        }
        // CanDeclareGlobalFunction / CanDeclareGlobalVar.
        for name in &code.global_fns {
            let ok = match self.get_own_property(g, PropKey::Atom(*name))? {
                None => self.is_extensible(g)?,
                Some(p) => p.configurable() || (matches!(p.slot, Slot::Data(_)) && p.writable() && p.enumerable()),
            };
            if !ok {
                let n = self.interner.atom_string(*name);
                return Err(self.type_error(&format!("Cannot redefine global function '{}'", n)));
            }
        }
        for name in &code.global_vars {
            if !self.has_own_property(g, PropKey::Atom(*name))? && !self.is_extensible(g)? {
                let n = self.interner.atom_string(*name);
                return Err(self.type_error(&format!("Cannot define global variable '{}'", n)));
            }
        }
        for (name, is_const) in &code.global_lex {
            self.global_lex.insert(*name, (None, *is_const));
            self.global_lex_gen = self.global_lex_gen.wrapping_add(1);
        }
        let flags = if code.eval_code { W | E | C } else { W | E };
        for name in code.global_vars.iter().chain(code.global_annex_b.iter()) {
            if self.global_lex.contains_key(name) {
                continue;
            }
            let k = PropKey::Atom(*name);
            if !self.has_own_property(g, k)? && self.is_extensible(g)? {
                self.define_own_property(g, k, &PropDesc::data(Value::Undefined, flags))?;
            }
        }
        Ok(())
    }

    /// The object whose prototype `super` resolves against: [[HomeObject]].[[Prototype]].
    fn super_base(&mut self, f: &Value) -> Result<Option<ObjId>, Value> {
        let home = match f {
            Value::Object(fo) => match &self.heap.get(*fo).kind {
                Kind::Closure(c) => c.home(),
                _ => None,
            },
            _ => None,
        };
        match home {
            Some(h) => self.get_prototype_of(h),
            None => Err(self.syntax_error("'super' keyword unexpected here")),
        }
    }

    pub(crate) fn set_fn_name(&mut self, f: ObjId, k: PropKey, prefix: &str) {
        self.materialize_fn_props(f);
        let name = match k {
            PropKey::Sym(s) => {
                let private = self.interner.is_private(s);
                match self.interner.symbols.get(s.0 as usize).and_then(|d| d.description.clone()) {
                    Some(d) if private => d.to_rust_string(),
                    Some(d) => format!("[{}]", d),
                    None => String::new(),
                }
            }
            other => self.interner.key_to_str(other).to_rust_string(),
        };
        let full = format!("{}{}", prefix, name);
        // A class with its own static `name` member keeps it.
        let obj = self.heap.get_mut(f);
        match obj.props.get(PropKey::Atom(atoms::NAME)) {
            Some(Prop { slot: Slot::Data(Value::String(_)), flags }) if *flags == C => {}
            None => {}
            _ => return,
        }
        obj.props.insert(PropKey::Atom(atoms::NAME), Prop::data(Value::str(&full), C));
        self.heap.maybe_bump_proto_epoch(f);
    }

    /// Names an anonymous function/class value after the key it is stored under.
    fn name_anonymous(&mut self, v: &Value, k: PropKey) {
        if let Value::Object(f) = v {
            let anon = match &self.heap.get(*f).kind {
                Kind::Closure(c) => {
                    if c.lazy_fn_props {
                        self.interner.get(c.proto.name).is_empty()
                    } else {
                        matches!(self.heap.get(*f).props.get(PropKey::Atom(atoms::NAME)), Some(Prop { slot: Slot::Data(Value::String(s)), .. }) if s.is_empty())
                    }
                }
                _ => false,
            };
            if anon {
                self.set_fn_name(*f, k, "");
            }
        }
    }

    fn private_get(&mut self, o: &Value, s: &Value) -> Result<Value, Value> {
        if let (Value::Object(o), Value::Symbol(sy)) = (o, s) {
            if let Some(p) = self.heap.get(*o).props.get(PropKey::Sym(*sy)) {
                return match &p.slot {
                    Slot::Data(v) => {
                        let v = v.clone();
                        self.keep(&v);
                        Ok(v)
                    }
                    Slot::Accessor { get: Some(g), .. } => {
                        let g = Value::Object(*g);
                        self.call_value(&g, &Value::Object(*o), &[])
                    }
                    _ => Err(self.type_error("'#x' was defined without a getter")),
                };
            }
        }
        Err(self.type_error("Cannot read private member from an object whose class did not declare it"))
    }

    fn private_set(&mut self, o: &Value, s: &Value, v: Value) -> Result<(), Value> {
        if let (Value::Object(o), Value::Symbol(sy)) = (o, s) {
            if let Some(p) = self.heap.get_mut(*o).props.get_mut(PropKey::Sym(*sy)) {
                return match &mut p.slot {
                    Slot::Data(slot) => {
                        if p.flags & W == 0 {
                            return Err(self.type_error("Private method is not writable"));
                        }
                        *slot = v;
                        Ok(())
                    }
                    Slot::Accessor { set: Some(st), .. } => {
                        let st = Value::Object(*st);
                        self.call_value(&st, &Value::Object(*o), &[v])?;
                        Ok(())
                    }
                    _ => Err(self.type_error("'#x' was defined without a setter")),
                };
            }
        }
        Err(self.type_error("Cannot write private member to an object whose class did not declare it"))
    }

    fn init_fields(&mut self, this: &Value, f: &Value) -> Result<(), Value> {
        let (to, fo) = match (this, f) {
            (Value::Object(t), Value::Object(f)) => (*t, *f),
            _ => return Ok(()),
        };
        let fields: Vec<(PropKey, u8, Option<ObjId>)> = match &self.heap.get(fo).kind {
            Kind::Closure(c) => {
                let fs = c.fields();
                if fs.is_empty() {
                    return Ok(());
                }
                fs.iter().map(|d| (d.key, d.kind, d.func)).collect()
            }
            _ => return Ok(()),
        };
        if fields.is_empty() {
            return Ok(());
        }
        // Private methods and accessors first.
        for (k, kind, func) in &fields {
            if *kind == 0 {
                continue;
            }
            let obj = self.heap.get_mut(to);
            match kind {
                1 => {
                    if obj.props.contains(*k) {
                        return Err(self.type_error("Cannot initialize private methods of class twice on the same object"));
                    }
                    obj.props.insert(*k, Prop::data(func.map(Value::Object).unwrap_or(Value::Undefined), 0));
                }
                _ => {
                    let (mut g, mut s) = match obj.props.get(*k) {
                        Some(Prop { slot: Slot::Accessor { get, set }, .. }) => (*get, *set),
                        Some(_) => {
                            return Err(self.type_error("Cannot initialize private methods of class twice on the same object"));
                        }
                        None => (None, None),
                    };
                    if *kind == 2 {
                        if g.is_some() {
                            return Err(self.type_error("Cannot initialize private methods of class twice on the same object"));
                        }
                        g = *func;
                    } else {
                        if s.is_some() {
                            return Err(self.type_error("Cannot initialize private methods of class twice on the same object"));
                        }
                        s = *func;
                    }
                    obj.props.insert(*k, Prop { slot: Slot::Accessor { get: g, set: s }, flags: 0 });
                }
            }
        }
        for (k, kind, func) in fields {
            if kind != 0 {
                continue;
            }
            let v = match func {
                Some(fnc) => {
                    let v = self.call_value(&Value::Object(fnc), this, &[])?;
                    self.name_anonymous(&v, k);
                    v
                }
                None => Value::Undefined,
            };
            let private = matches!(k, PropKey::Sym(s) if self.interner.is_private(s));
            if private {
                if self.heap.get(to).props.contains(k) {
                    return Err(self.type_error("Cannot initialize a private field twice on the same object"));
                }
                self.raw_set(to, k, v, W);
            } else {
                self.define_or_throw(to, k, &PropDesc::data(v, WEC))?;
            }
        }
        Ok(())
    }

    fn make_class(&mut self, has_super: bool, func: u32) -> Result<(), Value> {
        let (mut proto_parent, mut ctor_parent) = (Some(self.intr.object_proto), self.intr.function_proto);
        if has_super {
            let sup = self.pop();
            if sup.is_null() {
                proto_parent = None;
            } else if !self.is_constructor(&sup) {
                let d = self.describe(&sup);
                return Err(self.type_error(&format!("Class extends value {} is not a constructor or null", d)));
            } else if let Value::Object(so) = &sup {
                let pp = self.get_o(*so, PropKey::Atom(atoms::PROTOTYPE))?;
                proto_parent = match pp {
                    Value::Object(p) => Some(p),
                    Value::Null => None,
                    _ => return Err(self.type_error("Class extends value does not have valid prototype property")),
                };
                ctor_parent = *so;
            }
        }
        let proto = self.new_object_with_proto(proto_parent);
        let (code, env) = {
            let f = &self.frames[self.frames.len() - 1];
            (f.code.funcs.get(func as usize).cloned(), f.env)
        };
        let code = match code {
            Some(c) => c,
            None => return Err(self.type_error("bad class")),
        };
        let ctor = self.make_closure(code, env);
        self.materialize_fn_props(ctor);
        self.heap.set_proto(ctor, Some(ctor_parent));
        {
            let c = self.heap.get_mut(ctor);
            if let Kind::Closure(cl) = &mut c.kind {
                cl.set_home(Some(proto));
                cl.lazy_proto = false;
            }
            c.props.insert(PropKey::Atom(atoms::PROTOTYPE), Prop::data(Value::Object(proto), 0));
        }
        self.raw_set(proto, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(ctor), WC);
        self.push(Value::Object(ctor));
        self.push(Value::Object(proto));
        Ok(())
    }

    fn template_object(&mut self, i: u32) -> ObjId {
        let code = self.frames[self.frames.len() - 1].code.clone();
        let key = (Rc::as_ptr(&code) as usize, i);
        if let Some(o) = self.template_cache.get(&key) {
            return *o;
        }
        let (cooked, raw) = match code.templates.get(i as usize) {
            Some(t) => (t.cooked.clone(), t.raw.clone()),
            None => (Vec::new(), Vec::new()),
        };
        let cooked: Vec<Value> = cooked.into_iter().map(|c| c.map(Value::String).unwrap_or(Value::Undefined)).collect();
        let raw: Vec<Value> = raw.into_iter().map(Value::String).collect();
        let r = self.new_array_from(raw);
        let c = self.new_array_from(cooked);
        self.raw_set(c, PropKey::Atom(atoms::RAW), Value::Object(r), 0);
        let _ = self.set_integrity(r, true);
        let _ = self.set_integrity(c, true);
        // The code object must stay alive for the cache key to remain unique.
        self.template_cache.insert(key, c);
        self.template_keepalive.push(code);
        c
    }

    /// CopyDataProperties (§7.3.26).
    pub(crate) fn copy_data_properties(&mut self, target: ObjId, src: &Value, excluded: &[PropKey]) -> Result<(), Value> {
        if src.is_nullish() {
            return Ok(());
        }
        let from = self.to_object(src)?;
        let keys = self.own_keys(from)?;
        for k in keys {
            if excluded.contains(&k) {
                continue;
            }
            if let Some(p) = self.get_own_property(from, k)? {
                if p.enumerable() {
                    let v = self.get_prop(from, k, src)?;
                    self.create_data_property(target, k, v)?;
                }
            }
        }
        Ok(())
    }

    /// SetIntegrityLevel (§7.3.15): sealed, or frozen when `freeze`.
    pub(crate) fn set_integrity(&mut self, o: ObjId, freeze: bool) -> Result<bool, Value> {
        if !self.prevent_extensions(o)? {
            return Ok(false);
        }
        let keys = self.own_keys(o)?;
        for k in keys {
            let mut d = PropDesc { configurable: Some(false), ..Default::default() };
            if freeze {
                match self.get_own_property(o, k)? {
                    Some(p) => {
                        if matches!(p.slot, Slot::Data(_)) {
                            d.writable = Some(false);
                        }
                    }
                    None => continue,
                }
            }
            self.define_or_throw(o, k, &d)?;
        }
        Ok(true)
    }

    // ---- iteration ----

    fn array_iter_pristine(&self, arr: ObjId) -> bool {
        let a = self.heap.get(arr);
        if a.proto != Some(self.intr.array_proto) || a.has_host_hooks || a.props.contains(PropKey::Sym(sym::ITERATOR)) {
            return false;
        }
        let ok1 = matches!(self.heap.get(self.intr.array_proto).props.get(PropKey::Sym(sym::ITERATOR)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.array_values);
        let ok2 = matches!(self.heap.get(self.intr.array_iter_proto).props.get(PropKey::Atom(atoms::NEXT)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.array_iter_next);
        ok1 && ok2
    }

    fn map_iter_pristine(&self, obj: ObjId) -> bool {
        let m = self.heap.get(obj);
        if m.proto != Some(self.intr.map_proto) || m.has_host_hooks || m.props.contains(PropKey::Sym(sym::ITERATOR)) {
            return false;
        }
        let ok1 = matches!(self.heap.get(self.intr.map_proto).props.get(PropKey::Sym(sym::ITERATOR)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.map_entries_fn);
        let ok2 = matches!(self.heap.get(self.intr.map_iter_proto).props.get(PropKey::Atom(atoms::NEXT)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.map_iter_next);
        ok1 && ok2
    }

    fn set_iter_pristine(&self, obj: ObjId) -> bool {
        let s = self.heap.get(obj);
        if s.proto != Some(self.intr.set_proto) || s.has_host_hooks || s.props.contains(PropKey::Sym(sym::ITERATOR)) {
            return false;
        }
        let ok1 = matches!(self.heap.get(self.intr.set_proto).props.get(PropKey::Sym(sym::ITERATOR)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.set_values_fn);
        let ok2 = matches!(self.heap.get(self.intr.set_iter_proto).props.get(PropKey::Atom(atoms::NEXT)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.set_iter_next);
        ok1 && ok2
    }

    fn string_iter_pristine(&self) -> bool {
        let ok1 = matches!(self.heap.get(self.intr.string_proto).props.get(PropKey::Sym(sym::ITERATOR)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.string_iter_fn);
        let ok2 = matches!(self.heap.get(self.intr.string_iter_proto).props.get(PropKey::Atom(atoms::NEXT)), Some(Prop { slot: Slot::Data(Value::Object(f)), .. }) if *f == self.intr.string_iter_next);
        ok1 && ok2
    }

    /// GetIterator (§7.4.3), producing an iterator record object.
    pub(crate) fn get_iterator(&mut self, v: &Value) -> Result<ObjId, Value> {
        match v {
            Value::Object(o) => match &self.heap.get(*o).kind {
                Kind::Array(_) if self.array_iter_pristine(*o) => {
                    return Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: v.clone(), next: Value::Undefined, done: false, array: Some((*o, 0)) })))));
                }
                Kind::Map(_) if self.map_iter_pristine(*o) => {
                    let cursor = match &mut self.heap.get_mut(*o).kind {
                        Kind::Map(m) => m.open_cursor(),
                        _ => unreachable!(),
                    };
                    let p = self.intr.map_iter_proto;
                    let it = self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Map { obj: *o, cursor, kind: IterKind::Entries, done: false }))));
                    let next = Value::Object(self.intr.map_iter_next);
                    return Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: Value::Object(it), next, done: false, array: None })))));
                }
                Kind::Set(_) if self.set_iter_pristine(*o) => {
                    let cursor = match &mut self.heap.get_mut(*o).kind {
                        Kind::Set(m) => m.open_cursor(),
                        _ => unreachable!(),
                    };
                    let p = self.intr.set_iter_proto;
                    let it = self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Set { obj: *o, cursor, kind: IterKind::Values, done: false }))));
                    let next = Value::Object(self.intr.set_iter_next);
                    return Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: Value::Object(it), next, done: false, array: None })))));
                }
                _ => {}
            },
            Value::String(s) if self.string_iter_pristine() => {
                let p = self.intr.string_iter_proto;
                let it = self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::String { s: s.clone(), pos: 0 }))));
                let next = Value::Object(self.intr.string_iter_next);
                return Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: Value::Object(it), next, done: false, array: None })))));
            }
            _ => {}
        }
        let m = if v.is_nullish() { None } else { self.get_method(v, PropKey::Sym(sym::ITERATOR))? };
        let m = match m {
            Some(m) => m,
            None => {
                let d = self.describe(v);
                return Err(self.type_error(&format!("{} is not iterable", d)));
            }
        };
        self.get_iterator_from_method(v, &m)
    }

    pub(crate) fn get_iterator_from_method(&mut self, v: &Value, m: &Value) -> Result<ObjId, Value> {
        let iter = self.call_value(m, v, &[])?;
        let io = match &iter {
            Value::Object(o) => *o,
            _ => return Err(self.type_error("Result of the Symbol.iterator method is not an object")),
        };
        let next = self.get_o(io, PropKey::Atom(atoms::NEXT))?;
        Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter, next, done: false, array: None })))))
    }

    fn get_async_iterator(&mut self, v: &Value) -> Result<ObjId, Value> {
        let m = if v.is_nullish() { None } else { self.get_method(v, PropKey::Sym(sym::ASYNC_ITERATOR))? };
        match m {
            Some(m) => self.get_iterator_from_method(v, &m),
            None => {
                // CreateAsyncFromSyncIterator.
                let sync = self.get_iterator(v)?;
                let p = self.intr.async_from_sync_proto;
                let wrapper = self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Wrap { rec: sync }))));
                let next = self.get_o(wrapper, PropKey::Atom(atoms::NEXT))?;
                Ok(self.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: Value::Object(wrapper), next, done: false, array: None })))))
            }
        }
    }

    /// Turns a fast-path array record into one with a real iterator object.
    fn iter_materialize(&mut self, rec: &Value) {
        let r = match rec {
            Value::Object(r) => *r,
            _ => return,
        };
        let (arr, idx) = match &self.heap.get(r).kind {
            Kind::IterRecord(ir) => match ir.array {
                Some(x) => x,
                None => return,
            },
            _ => return,
        };
        let p = self.intr.array_iter_proto;
        let it = self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Array { obj: Value::Object(arr), idx, kind: IterKind::Values, done: false }))));
        let next = Value::Object(self.intr.array_iter_next);
        if let Kind::IterRecord(ir) = &mut self.heap.get_mut(r).kind {
            ir.array = None;
            ir.iter = Value::Object(it);
            ir.next = next;
        }
    }

    fn iter_mark_done(&mut self, rec: &Value) {
        if let Value::Object(r) = rec {
            if let Kind::IterRecord(ir) = &mut self.heap.get_mut(*r).kind {
                ir.done = true;
            }
        }
    }

    /// IteratorStepValue: `None` when exhausted.
    pub(crate) fn iter_step(&mut self, rec: ObjId) -> Result<Option<Value>, Value> {
        let (iter, next) = match &mut self.heap.get_mut(rec).kind {
            Kind::IterRecord(ir) => {
                if ir.done {
                    return Ok(None);
                }
                if let Some((arr, i)) = ir.array {
                    ir.array = Some((arr, i + 1));
                    let v = match &self.heap.get(arr).kind {
                        Kind::Array(a) => {
                            if i < a.len {
                                match a.elems.get(i as usize) {
                                    Some(Some(v)) => Some(Ok(v.clone())),
                                    _ => Some(Err(())),
                                }
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    return match v {
                        Some(Ok(v)) => {
                            self.keep(&v);
                            Ok(Some(v))
                        }
                        Some(Err(())) => self.get_o(arr, PropKey::Index(i)).map(Some),
                        None => {
                            if let Kind::IterRecord(ir) = &mut self.heap.get_mut(rec).kind {
                                ir.done = true;
                            }
                            Ok(None)
                        }
                    };
                }
                (ir.iter.clone(), ir.next.clone())
            }
            _ => return Ok(None),
        };
        let recv = Value::Object(rec);
        // Fast direct stepping for all built-in iterators (Map, Set, String, Array, TypedArray, RegExp)
        // without JS call frames or throwaway `{ value, done }` GC allocations.
        if let Value::Object(no) = &next {
            let is_builtin = *no == self.intr.map_iter_next
                || *no == self.intr.set_iter_next
                || *no == self.intr.array_iter_next
                || *no == self.intr.string_iter_next
                || matches!(
                    &self.heap.get(*no).kind,
                    Kind::Native(nat) if nat.special == 0 && matches!(nat.f, NativeFn::Ptr(p) if p as usize == crate::builtins::iter::builtin_next as *const () as usize)
                );
            if is_builtin {
                return match crate::builtins::iter::builtin_next_value(self, &iter) {
                    Ok(Some(v)) => {
                        self.keep(&v);
                        Ok(Some(v))
                    }
                    Ok(None) => {
                        self.iter_mark_done(&recv);
                        Ok(None)
                    }
                    Err(e) => {
                        self.iter_mark_done(&recv);
                        Err(e)
                    }
                };
            }
        }
        let r = match self.call_value(&next, &iter, &[]) {
            Ok(r) => r,
            Err(e) => {
                self.iter_mark_done(&recv);
                return Err(e);
            }
        };
        let ro = match &r {
            Value::Object(o) => *o,
            _ => {
                self.iter_mark_done(&recv);
                return Err(self.type_error("Iterator result is not an object"));
            }
        };
        let done = match self.get_o(ro, PropKey::Atom(atoms::DONE)) {
            Ok(d) => self.to_boolean(&d),
            Err(e) => {
                self.iter_mark_done(&recv);
                return Err(e);
            }
        };
        if done {
            self.iter_mark_done(&recv);
            return Ok(None);
        }
        match self.get_o(ro, PropKey::Atom(atoms::VALUE)) {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                self.iter_mark_done(&recv);
                Err(e)
            }
        }
    }

    /// IteratorClose (§7.4.11) for a normal completion.
    pub(crate) fn iter_close(&mut self, rec: ObjId) -> Result<(), Value> {
        let iter = match &mut self.heap.get_mut(rec).kind {
            Kind::IterRecord(ir) => {
                if ir.done {
                    return Ok(());
                }
                ir.done = true;
                if ir.array.is_some() {
                    return Ok(());
                }
                ir.iter.clone()
            }
            _ => return Ok(()),
        };
        if let Some(ret) = self.get_method(&iter, PropKey::Atom(atoms::RETURN))? {
            let r = self.call_value(&ret, &iter, &[])?;
            if !r.is_object() {
                return Err(self.type_error("Iterator result is not an object"));
            }
        }
        Ok(())
    }

    /// Collects all values of an iterable.
    pub fn iterate_to_vec(&mut self, v: &Value) -> Result<Vec<Value>, Value> {
        // Fast path: dense array with the built-in iterator.
        if let Value::Object(o) = v {
            if let Kind::Array(a) = &self.heap.get(*o).kind {
                if a.sparse == 0 && a.elems.len() == a.len as usize && a.elems.iter().all(|e| e.is_some()) && self.array_iter_pristine(*o) {
                    let out: Vec<Value> = a.elems.iter().map(|e| e.clone().unwrap_or(Value::Undefined)).collect();
                    for x in &out {
                        self.keep(x);
                    }
                    return Ok(out);
                }
            }
        }
        let rec = self.get_iterator(v)?;
        let mut out = Vec::new();
        while let Some(x) = self.iter_step(rec)? {
            out.push(x);
        }
        Ok(out)
    }

    /// The keys `for (k in obj)` visits, without the general walk, when that
    /// is easy: `obj` is an ordinary object without index keys and nothing
    /// on its prototype chain has an enumerable string key (so nothing there
    /// adds keys or is shadowed). `None` otherwise.
    fn for_in_fast_keys(&mut self, obj: ObjId) -> Option<Vec<PropKey>> {
        let o = self.heap.get(obj);
        if !matches!(o.kind, Kind::Ordinary) || o.has_host_hooks {
            return None;
        }
        let mut keys = Vec::with_capacity(o.props.len());
        for (k, p) in o.props.iter() {
            match k {
                PropKey::Index(_) => return None,
                PropKey::Sym(_) => {}
                _ => {
                    if p.enumerable() {
                        keys.push(k);
                    }
                }
            }
        }
        let mut cur = o.proto;
        let mut guard = 0;
        while let Some(p) = cur {
            self.materialize(p);
            let po = self.heap.get(p);
            let plain = matches!(po.kind, Kind::Ordinary | Kind::Closure(_) | Kind::Native(_) | Kind::Error(_) | Kind::Map(_) | Kind::Set(_) | Kind::Promise(_) | Kind::Date(_) | Kind::RegExp(_) | Kind::Boolean(_) | Kind::Number(_) | Kind::Symbol(_));
            if !plain || po.has_host_hooks {
                return None;
            }
            if po.props.iter().any(|(k, pr)| pr.enumerable() && !matches!(k, PropKey::Sym(_))) {
                return None;
            }
            cur = po.proto;
            guard += 1;
            if guard > 10_000 {
                return None;
            }
        }
        Some(keys)
    }

    fn for_in_start(&mut self, v: &Value) -> Result<ObjId, Value> {
        let mut keys = Vec::new();
        let obj = if v.is_nullish() { ObjId(0) } else { self.to_object(v)? };
        if !v.is_nullish() && let Some(k) = self.for_in_fast_keys(obj) {
            keys = k;
        } else if !v.is_nullish() {
            let mut seen: HashSet<PropKey> = HashSet::new();
            let mut cur = Some(obj);
            let mut guard = 0;
            while let Some(o) = cur {
                let own = self.own_keys(o)?;
                for k in own {
                    if matches!(k, PropKey::Sym(_)) {
                        continue;
                    }
                    if seen.contains(&k) {
                        continue;
                    }
                    if let Some(p) = self.get_own_property(o, k)? {
                        seen.insert(k);
                        if p.enumerable() {
                            keys.push(k);
                        }
                    }
                }
                cur = self.get_prototype_of(o)?;
                guard += 1;
                if guard > 10_000 {
                    break;
                }
            }
        }
        Ok(self.alloc(Object::new(None, Kind::ForIn(Box::new(ForInData { obj, keys, pos: 0 })))))
    }

    fn for_in_next(&mut self, it: &Value) -> Result<Option<Value>, Value> {
        let ito = match it {
            Value::Object(o) => *o,
            _ => return Ok(None),
        };
        loop {
            let (obj, k) = match &mut self.heap.get_mut(ito).kind {
                Kind::ForIn(d) => {
                    if d.pos >= d.keys.len() {
                        return Ok(None);
                    }
                    d.pos += 1;
                    (d.obj, d.keys[d.pos - 1])
                }
                _ => return Ok(None),
            };
            // Skip properties deleted during the loop.
            let own = {
                let o = self.heap.get(obj);
                matches!(o.kind, Kind::Ordinary) && !o.has_host_hooks && o.props.contains(k)
            };
            if own || self.has_property(obj, k)? {
                return Ok(Some(self.key_to_value(k)));
            }
        }
    }

    // ---- generators and async functions ----

    /// Moves a suspended frame back onto the stack, applies the resumption and runs it.
    pub(crate) fn resume_frame(&mut self, g: ObjId, mode: ResumeMode, value: Value) -> Result<Value, Value> {
        let (sf, prev) = match &mut self.heap.get_mut(g).kind {
            Kind::Generator(gd) => {
                let prev = gd.state;
                gd.state = GenState::Running;
                (gd.frame.take(), prev)
            }
            _ => (None, GenState::Done),
        };
        let sf = match sf {
            Some(f) => f,
            None => return Err(self.type_error("Generator is already running")),
        };
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let base = self.frames.len();
        self.keep(&value);
        let SuspendedFrame { mut frame, stack, args, regs, handlers } = *sf;
        let frame_base = self.heap.val_stack.len() as u32;
        let arg_base = frame_base;
        let argc = args.len() as u32;
        self.heap.val_stack.extend(args);
        let stack_base = self.heap.val_stack.len() as u32;
        self.heap.val_stack.extend(stack);
        let reg_base = self.heap.reg_stack.len() as u32;
        self.heap.reg_stack.extend(regs);
        let handler_base = self.heap.handler_stack.len() as u32;
        self.heap.handler_stack.extend(handlers);
        frame.frame_base = frame_base;
        frame.arg_base = arg_base;
        frame.argc = argc;
        frame.stack_base = stack_base;
        frame.reg_base = reg_base;
        frame.handler_base = handler_base;
        frame.caller_realm = self.enter_realm(frame.realm);
        self.frames.push(frame);
        if prev != GenState::SuspendedStart {
            let n = self.frames.len() - 1;
            if self.frames[n].in_delegate {
                self.frames[n].in_delegate = false;
                if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                    gd.resume = Some((mode, value));
                }
            } else {
                match mode {
                    ResumeMode::Next => self.heap.val_stack.fpush(value),
                    ResumeMode::Throw => {
                        self.handle_throw(value, base)?;
                    }
                    ResumeMode::Return => {
                        let prev_op = self.frames[n].code.ops.get(self.frames[n].pc.wrapping_sub(1)).copied();
                        self.heap.val_stack.fpush(value);
                        if let Some(Op::Yield(l)) = prev_op {
                            self.frames[n].pc = l as usize;
                        }
                    }
                }
            }
        }
        self.run(base)
    }

    fn gen_state(&self, g: ObjId) -> GenState {
        match &self.heap.get(g).kind {
            Kind::Generator(gd) => gd.state,
            _ => GenState::Done,
        }
    }
    fn set_gen_state(&mut self, g: ObjId, s: GenState) {
        if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
            gd.state = s;
            if s == GenState::Done {
                gd.frame = None;
            }
        }
    }

    pub(crate) fn iter_result(&mut self, value: Value, done: bool) -> Value {
        let o = self.new_plain_object();
        self.raw_set(o, PropKey::Atom(atoms::VALUE), value, WEC);
        self.raw_set(o, PropKey::Atom(atoms::DONE), Value::Bool(done), WEC);
        Value::Object(o)
    }

    /// Generator.prototype.next/throw/return for sync generators.
    pub(crate) fn generator_resume(&mut self, g: ObjId, mode: ResumeMode, value: Value) -> Result<Value, Value> {
        match self.gen_state(g) {
            GenState::Running | GenState::Awaiting => return Err(self.type_error("Generator is already running")),
            GenState::Done => {
                return match mode {
                    ResumeMode::Next => Ok(self.iter_result(Value::Undefined, true)),
                    ResumeMode::Throw => Err(value),
                    ResumeMode::Return => Ok(self.iter_result(value, true)),
                };
            }
            GenState::SuspendedStart => match mode {
                ResumeMode::Throw => {
                    self.set_gen_state(g, GenState::Done);
                    return Err(value);
                }
                ResumeMode::Return => {
                    self.set_gen_state(g, GenState::Done);
                    return Ok(self.iter_result(value, true));
                }
                ResumeMode::Next => {}
            },
            GenState::SuspendedYield => {}
        }
        self.yield_raw = false;
        let r = self.resume_frame(g, mode, value);
        let raw = std::mem::replace(&mut self.yield_raw, false);
        match r {
            Ok(v) => {
                if self.gen_state(g) == GenState::SuspendedYield {
                    Ok(if raw { v } else { self.iter_result(v, false) })
                } else {
                    self.set_gen_state(g, GenState::Done);
                    Ok(self.iter_result(v, true))
                }
            }
            Err(e) => {
                self.set_gen_state(g, GenState::Done);
                Err(e)
            }
        }
    }

    /// Runs an async function until its next await or completion.
    pub(crate) fn async_fn_step(&mut self, g: ObjId, mode: ResumeMode, value: Value) {
        let promise = match &self.heap.get(g).kind {
            Kind::Generator(gd) => gd.promise,
            _ => None,
        };
        let r = self.resume_frame(g, mode, value);
        if self.terminated {
            return;
        }
        match r {
            Ok(v) => {
                if self.gen_state(g) == GenState::Awaiting {
                    return;
                }
                self.set_gen_state(g, GenState::Done);
                if let Some(p) = promise {
                    self.resolve_promise(p, v);
                }
            }
            Err(e) => {
                self.set_gen_state(g, GenState::Done);
                if let Some(p) = promise {
                    self.reject_promise(p, e);
                }
            }
        }
    }

    /// Continuation of an `await` (called from the job queue).
    pub(crate) fn async_resume(&mut self, g: ObjId, mode: ResumeMode, value: Value) {
        let kind = match &self.heap.get(g).kind {
            Kind::Generator(gd) => gd.kind,
            _ => return,
        };
        match kind {
            GenKind::AsyncFn => self.async_fn_step(g, mode, value),
            GenKind::AsyncGen => {
                self.async_gen_run(g, mode, value);
                self.async_gen_drain(g);
            }
            GenKind::Sync => {}
        }
    }

    /// Runs an async generator's frame and settles the current request if it yielded or finished.
    fn async_gen_run(&mut self, g: ObjId, mode: ResumeMode, value: Value) {
        let r = self.resume_frame(g, mode, value);
        if self.terminated {
            return;
        }
        let state = self.gen_state(g);
        if r.is_ok() && state == GenState::Awaiting {
            return;
        }
        let req = match &mut self.heap.get_mut(g).kind {
            Kind::Generator(gd) => gd.queue.pop_front(),
            _ => None,
        };
        match r {
            Ok(v) => {
                let done = state != GenState::SuspendedYield;
                if done {
                    self.set_gen_state(g, GenState::Done);
                }
                if let Some(req) = req {
                    let res = self.iter_result(v, done);
                    self.resolve_promise(req.promise, res);
                }
            }
            Err(e) => {
                self.set_gen_state(g, GenState::Done);
                if let Some(req) = req {
                    self.reject_promise(req.promise, e);
                }
            }
        }
    }

    /// Processes queued next/throw/return requests of an async generator.
    pub(crate) fn async_gen_drain(&mut self, g: ObjId) {
        loop {
            if self.terminated {
                return;
            }
            let (state, req) = match &self.heap.get(g).kind {
                Kind::Generator(gd) => (gd.state, gd.queue.front().map(|r| (r.mode, r.value.clone(), r.promise))),
                _ => return,
            };
            let (mode, value, promise) = match req {
                Some(r) => r,
                None => return,
            };
            match state {
                GenState::Running | GenState::Awaiting => return,
                GenState::Done | GenState::SuspendedStart if state == GenState::Done || mode != ResumeMode::Next => {
                    if mode == ResumeMode::Return {
                        // ECMA-262 §27.6.3.8 AsyncGeneratorAwaitReturn:
                        // Await/unwrap `value` before resolving `{ value, done: true }`.
                        self.set_gen_state(g, GenState::Awaiting);
                        match self.promise_resolve_intrinsic(&value) {
                            Ok(vp) => {
                                self.perform_then(
                                    vp,
                                    Handler::Native(agen_await_return_fulfill, Value::Object(g)),
                                    Handler::Native(agen_await_return_reject, Value::Object(g)),
                                    None,
                                );
                                return;
                            }
                            Err(e) => {
                                self.set_gen_state(g, GenState::Done);
                                if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                                    gd.queue.pop_front();
                                }
                                self.reject_promise(promise, e);
                            }
                        }
                    } else {
                        self.set_gen_state(g, GenState::Done);
                        if let Kind::Generator(gd) = &mut self.heap.get_mut(g).kind {
                            gd.queue.pop_front();
                        }
                        match mode {
                            ResumeMode::Next => {
                                let r = self.iter_result(Value::Undefined, true);
                                self.resolve_promise(promise, r);
                            }
                            ResumeMode::Throw => self.reject_promise(promise, value),
                            ResumeMode::Return => unreachable!(),
                        }
                    }
                }
                _ => self.async_gen_run(g, mode, value),
            }
        }
    }

    // ---- scripts ----

    pub(crate) fn run_script(&mut self, text: &str, name: &str, kind: ScriptKind) -> Result<Value, Value> {
        self.record_script(name, text);
        let units: Vec<u16> = text.encode_utf16().collect();
        self.run_script_units(units, name, kind)
    }

    pub(crate) fn run_script_units(&mut self, units: Vec<u16>, name: &str, kind: ScriptKind) -> Result<Value, Value> {
        let mut source = Source::new(name, units);
        if matches!(kind, ScriptKind::Eval) {
            source.eval_origin = self.eval_origin();
        }
        let source = Rc::new(source);
        let prog = match parser::parse_program(&source.text, &mut self.interner, &ParseOptions::default()) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        let code = match compiler::compile_script(&prog, source.clone(), &mut self.interner, kind) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        drop(prog);
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let env = self.heap.alloc_env(Some(self.global_env), code.nslots as usize);
        let reg_base = push_regs(&mut self.heap.reg_stack, code.nregs as usize);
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

    /// Compiles the code of a direct eval in a scope like `scope` (see
    /// `compiler::compile_direct_eval`); a SyntaxError value on failure.
    fn compile_direct_eval(&mut self, units: Vec<u16>, scope: &crate::bytecode::EvalScope) -> Result<Rc<FuncProto>, Value> {
        let mut source = Source::new("<eval>", units);
        source.eval_origin = self.eval_origin();
        let source = Rc::new(source);
        let opts = ParseOptions {
            strict: scope.strict,
            function_body: false,
            allow_new_target: scope.in_function,
            allow_super_prop: scope.allow_super_prop,
            allow_super_call: scope.allow_super_call,
            in_field_init: scope.in_field_init,
        };
        let prog = match parser::parse_program(&source.text, &mut self.interner, &opts) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        match compiler::compile_direct_eval(&prog, source.clone(), &mut self.interner, scope) {
            Ok(c) => Ok(c),
            Err(e) => Err(self.syntax_error_from(&e, &source)),
        }
    }

    /// CreateDynamicFunction (§20.2.1.1.1).
    pub(crate) fn create_dynamic_function(&mut self, params: &str, body: &str, is_async: bool, is_gen: bool) -> Result<Value, Value> {
        // CreateDynamicFunction (§20.2.1.1.1) source text, which is also what
        // toString returns.
        let prefix = match (is_async, is_gen) {
            (false, false) => "function",
            (false, true) => "function*",
            (true, false) => "async function",
            (true, true) => "async function*",
        };
        let text = format!("{} anonymous({}\n) {{\n{}\n}}", prefix, params, body);
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut source = Source::new("<Function>", units);
        source.eval_origin = self.eval_origin();
        let source = Rc::new(source);
        let func = match parser::parse_function_source(&source.text, &mut self.interner, is_async, is_gen) {
            Ok(f) => f,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        // The body must parse on its own (rejects `}) (function(){`-style injections).
        if let Err(e) = parser::parse_program(&body.encode_utf16().collect::<Vec<u16>>(), &mut self.interner, &ParseOptions { function_body: true, ..Default::default() }) {
            if !is_async && !is_gen {
                return Err(self.syntax_error_from(&e, &source));
            }
        }
        let code = match compiler::compile_function(&func, source.clone(), &mut self.interner) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        let env = self.heap.alloc_env(Some(self.global_env), 0);
        let o = self.make_closure(code, env);
        Ok(Value::Object(o))
    }

    pub(crate) fn new_symbol(&mut self, desc: Option<JsStr>) -> Symbol {
        self.interner.new_symbol(desc, false)
    }
}

/// `SLOP_DEBUG_THROWS`: log every thrown exception (see `handle_throw`).
fn debug_throws() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_THROWS").is_some())
}

fn agen_await_return_fulfill(rt: &mut Runtime, captured: &Value, args: &[Value]) -> Result<Value, Value> {
    if let Value::Object(g) = captured {
        let g = *g;
        let req = match &mut rt.heap.get_mut(g).kind {
            Kind::Generator(gd) => gd.queue.pop_front(),
            _ => None,
        };
        rt.set_gen_state(g, GenState::Done);
        if let Some(req) = req {
            let v = args.first().cloned().unwrap_or(Value::Undefined);
            let r = rt.iter_result(v, true);
            rt.resolve_promise(req.promise, r);
        }
        rt.async_gen_drain(g);
    }
    Ok(Value::Undefined)
}

fn agen_await_return_reject(rt: &mut Runtime, captured: &Value, args: &[Value]) -> Result<Value, Value> {
    if let Value::Object(g) = captured {
        let g = *g;
        let req = match &mut rt.heap.get_mut(g).kind {
            Kind::Generator(gd) => gd.queue.pop_front(),
            _ => None,
        };
        rt.set_gen_state(g, GenState::Done);
        if let Some(req) = req {
            let reason = args.first().cloned().unwrap_or(Value::Undefined);
            rt.reject_promise(req.promise, reason);
        }
        rt.async_gen_drain(g);
    }
    Ok(Value::Undefined)
}
