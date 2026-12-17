//! Bytecode for the stack VM in `interp`.
//!
//! Stack effects are written `[before -> after]`, top of stack on the right.

use crate::ast::FuncKind;
use crate::heap::Shape;
use std::cell::{Cell, RefCell};
use crate::value::{Atom, JsStr, Value};
use std::rc::Rc;

#[derive(Copy, Clone, Debug)]
pub enum Op {
    Nop,
    Debugger,
    Undef,
    Null,
    True,
    False,
    Int(i32),
    Const(u32),
    Pop,
    Dup,
    /// [a b -> a b a b]
    Dup2,
    Swap,
    /// Pushes a copy of the value `n` below the top.
    DupAt(u32),
    /// [a b c -> c a b]
    Rot3,

    // Variables. `hops` environments up, slot `slot`.
    /// var-like binding: an uninitialised slot reads as undefined.
    GetLocal { hops: u16, slot: u16 },
    /// let/const/class binding: throws ReferenceError in the temporal dead zone.
    GetLocalChecked { hops: u16, slot: u16, name: u32 },
    SetLocal { hops: u16, slot: u16 },
    SetLocalChecked { hops: u16, slot: u16, name: u32 },
    /// (Like GetProp, the operand becomes an inline cache index in finished code.)
    GetGlobal(u32),
    /// `typeof ident`: undefined instead of ReferenceError.
    GetGlobalOpt(u32),
    SetGlobal(u32),
    InitGlobalLex(u32),
    DeclGlobals,
    /// [f ->]
    DefGlobalFunc(u32),
    /// [f ->] Annex B.3.3.2: a block-level function's value copied to its
    /// global var binding (skipped if a global lexical binding has the name).
    AnnexBGlobal(u32),
    DeleteGlobal(u32),
    ThrowConst(u32),
    /// Reads an imported binding: import entry `index` of module `module`
    /// (live: the exporting module's variable itself; ReferenceError in its TDZ).
    GetImport { module: u32, index: u32 },
    /// Pushes `import.meta` of module `module`.
    ImportMeta(u32),
    /// [specifier -> promise] `import(specifier)`, resolved against the running script's URL.
    DynamicImport,
    /// [specifier -> promise] `import.source(specifier)`, resolved against the running script's URL.
    DynamicImportSource,
    PushEnv(u32),
    PopEnv,
    /// Fresh copy of the current environment (per-iteration bindings).
    CopyEnv,
    /// [obj ->] pushes an object environment.
    PushWith,
    /// If the with-object `hops` up has `name`: push its value and jump.
    WithGet { hops: u16, name: u32, target: u32 },
    /// Same, pushing [value, object] for a call.
    WithGetCall { hops: u16, name: u32, target: u32 },
    /// [v -> ] if the with-object or eval-vars has `name`: store, pop and jump.
    WithSet { hops: u16, name: u32, target: u32 },
    /// If the with-object or eval-vars `hops` up has `name`: push its base (`Object(o)` or `Number(hops)`) and jump.
    WithResolve { hops: u16, name: u32, target: u32 },
    /// [base -> base, v] if `base` is a resolved with-object or eval-vars ref: read `name` and jump.
    WithGetRef { name: u32, target: u32 },
    /// [base, v -> v] if `base` is a resolved with-object or eval-vars ref: write `name` and jump; else drop `base` and fall through.
    WithPutRef { name: u32, target: u32 },
    /// If the with-object or eval-vars `hops` up has `name`: delete, push bool and jump.
    WithDelete { hops: u16, name: u32, target: u32 },
    /// Create a deletable dynamic binding `(name, undefined)` in `env(hops).eval_vars` if absent.
    DeclEvalVar { hops: u16, name: u32 },
    /// [v ->] set (or create) deletable dynamic binding `(name, v)` in `env(hops).eval_vars`.
    InitEvalVar { hops: u16, name: u32 },

    LoadThis,
    LoadCallee,
    LoadNewTarget,
    LoadArg(u32),
    RestArgs(u32),
    CreateArguments,
    Closure(u32),
    /// Create a closure from `funcs[func]` capturing register `reg` by value into `Closure::captured`.
    ClosureCap { func: u32, reg: u16 },
    /// Load the closure's inline captured value (`Frame::captured`), checking TDZ with atom `u32`.
    GetCaptured(u32),

    // Properties. The u32 operand of GetProp, SetProp, SetPropPop, GetMethod
    // and GetLocalProp is the property name while compiling and the index of
    // the instruction's inline cache (`FuncProto::ics`, which holds the name)
    // in finished code.
    GetProp(u32),
    GetElem,
    /// [obj v -> v]
    SetProp(u32),
    /// Fused `SetProp(name); Pop`: [obj v ->]
    SetPropPop(u32),
    /// Fused `GetLocal; GetProp(name)`: [-> v]
    GetLocalProp { hops: u16, slot: u16, name: u32 },
    /// Fused `GetLocalChecked; GetProp`: `aux[aux]` is the variable's name,
    /// `aux[aux + 1]` the property name (inline cache index in finished code).
    GetLocalCheckedProp { hops: u16, slot: u16, aux: u32 },
    /// Fused `Dup; GetProp(name); Swap` (method call): [obj -> f obj]
    GetMethod(u32),
    /// Fused `SetElem; Pop`: [obj key v ->]
    SetElemPop,
    /// Statement `x++` / `++x` on a local; `name` is `u32::MAX` for a var-like
    /// binding, else the let binding's name for the temporal-dead-zone check.
    IncLocal { hops: u16, slot: u16, name: u32 },
    DecLocal { hops: u16, slot: u16, name: u32 },

    // Registers: variables no closure can capture live in the frame
    // (`Frame::regs`) instead of in an environment. Each instruction is the
    // `…Local` one of the same name, for register `slot`. The compiler emits
    // the `…Local` forms with `REG_FLAG` set in the slot; `to_registers`
    // turns them into these.
    GetReg(u16),
    GetRegChecked { slot: u16, name: u32 },
    SetReg(u16),
    SetRegChecked { slot: u16, name: u32 },
    GetRegProp { slot: u16, name: u32 },
    GetRegCheckedProp { slot: u16, aux: u32 },
    IncReg { slot: u16, name: u32 },
    DecReg { slot: u16, name: u32 },
    // Register fast paths. Each stands in front of the three instructions
    // it is a shortcut for: `<register>; <register, Int or Const>;
    // <operation>`. If its operands are numbers it does the whole thing
    // without touching the operand stack and skips the three; if not, it
    // does nothing and they run as usual. The operation (and a jump's
    // target) is read from the third instruction.
    /// Before `...; JumpIfNotCmp`: compares registers `a` and `b` and jumps.
    CmpRR { a: u16, b: u16 },
    /// The same against an integer.
    CmpRI { a: u16, imm: i32 },
    /// The same against constant `k`.
    CmpRK { a: u16, k: u32 },
    /// Before `...; <arithmetic or bitwise operation>`: pushes the result,
    /// or, if a store to a register follows, stores it there and skips that
    /// too.
    ArithRR { a: u16, b: u16 },
    ArithRI { a: u16, imm: i32 },
    ArithRK { a: u16, k: u32 },
    // The same where the left operand is not a register but whatever is on
    // top of the operand stack: these stand in front of two instructions,
    // `<register, Int or Const>; <operation>`.
    CmpTR { b: u16 },
    CmpTI { imm: i32 },
    CmpTK { k: u32 },
    ArithTR { b: u16 },
    ArithTI { imm: i32 },
    ArithTK { k: u32 },
    /// Entering a block: its `count` registers from `start` are
    /// uninitialised again (the temporal dead zone of its let/const).
    ClearRegs { start: u16, count: u16 },
    /// [obj key v -> v]
    SetElem,
    DeleteProp(u32),
    DeleteElem,
    /// [fn this key -> v]
    GetSuper,
    /// [fn this key v -> v]
    SetSuper,
    /// [obj sym -> v]
    GetPrivate,
    /// [obj sym v -> v]
    SetPrivate,
    /// [sym obj -> bool]
    PrivateIn,
    NewPrivateName(u32),

    // Literals.
    NewObject,
    NewArray,
    /// [arr v -> arr]
    ArrayPush,
    /// [arr v -> arr v]
    ArrayPushKeep,
    ArrayHole,
    ArraySpread,
    /// [obj key v -> obj]
    DefField,
    /// [obj v -> obj] DefField with a static (non-index) key.
    DefFieldKey(u32),
    /// `NewObject` for a literal with this many plain properties: room for
    /// them is reserved at once.
    NewObjectCap(u32),
    /// `[v0 .. v_{k-1} -> obj]`: allocates an ordinary object with the precomputed
    /// shape `FuncProto::obj_shapes[idx]` and the `k` values on the stack.
    NewObjectShape(u32),
    /// [obj key fn -> obj]; sets the home object.
    DefMethod { enumerable: bool },
    DefGetter { enumerable: bool },
    DefSetter { enumerable: bool },
    /// [obj src -> obj]
    ObjSpread,
    /// [obj v -> obj]
    SetProtoLit,
    /// [src excluded -> rest]
    ObjRest,
    /// [key fn -> key fn] names an anonymous function after its property key.
    SetFuncName,
    TemplateObject(u32),
    RegExp(u32),

    // Classes.
    /// [superclass? -> ctor proto]
    MakeClass { has_super: bool, func: u32 },
    /// [ctor key fn -> ctor]; kind: 0 field, 1 method, 2 getter, 3 setter.
    AddField(u8),
    /// [ctor key fn|undefined -> ctor]
    InitStaticField,
    /// [ctor fn -> ctor]
    StaticBlock,
    /// [this fn ->] runs the instance field initialisers of `fn`.
    InitFields,
    /// [v ->] binds `this` after super(); ReferenceError if already bound.
    InitThis { hops: u16, slot: u16 },
    /// [fn newtarget args.. -> result]
    SuperCall(u32),
    SuperCallSpread,
    /// Default derived constructor: forwards the frame's arguments.
    SuperCallForward,
    /// [v -> v'] return value check of a derived constructor.
    CheckCtorRet { hops: u16, slot: u16 },

    // Calls: [f this args.. -> result]
    Call(u32),
    /// `eval(args..)`: a direct eval when `f` is the realm's `eval` and the
    /// first argument a string (the code then sees the variables of
    /// `FuncProto::eval_scopes[scope]`); otherwise `Call(argc)`.
    CallEval { argc: u16, scope: u32 },
    /// [f this array -> result]
    CallSpread,
    /// [f args.. -> result]
    New(u32),
    NewSpread,

    // Operators.
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Gt,
    Le,
    Ge,
    In,
    InstanceOf,
    Not,
    Neg,
    Plus,
    BitNot,
    TypeOf,
    Inc,
    Dec,
    ToNumeric,
    ToStr,
    ToPropKey,
    RequireCoercible,
    /// Check that the stack value `depth` below top is not null/undefined (`RequireObjectCoercible`).
    RequireObjCoercibleAt(u8),

    // Control flow.
    Jump(u32),
    /// Backward jump: safe point for GC and the step budget.
    Loop(u32),
    JumpIfFalse(u32),
    JumpIfTrue(u32),
    /// Fused comparison and `JumpIfFalse`: [a b ->], jumps unless `a cmp b`
    /// (cmp: 0 `<`, 1 `>`, 2 `<=`, 3 `>=`, 4 `===`, 5 `!==`).
    JumpIfNotCmp { cmp: u8, target: u32 },
    /// Jump keeping the value if falsy, else pop.
    JumpIfFalseKeep(u32),
    JumpIfTrueKeep(u32),
    JumpIfNotNullishKeep(u32),
    /// Pop and jump if nullish, else keep.
    JumpIfNullish(u32),
    /// [f this]: if f is nullish pop both and jump.
    JumpIfNullish2(u32),
    /// Jump keeping the value if it is not undefined, else pop.
    JumpIfNotUndef(u32),
    /// [d t]: if d === t pop both and jump, else pop t.
    Case(u32),
    Throw,
    Return,
    SetRet,
    /// Pushes the pending return value.
    GetRet,
    ReturnRet,
    PushCatch(u32),
    PushFinally(u32),
    /// Closes the iterator record on top of the stack if an exception unwinds past.
    PushIterClose,
    PopHandler,
    /// [payload kind]: kind 0 falls through, kind 1 rethrows payload.
    EndFinally,
    /// [payload kind]: if kind == k pop both and fall through, else jump.
    IfKind { k: u32, target: u32 },

    // Explicit resource management (`using`).
    /// -> [cap]: a new DisposeCapability.
    NewDisposeCapability,
    /// [value cap] -> []: AddDisposableResource (sync, or async for `await using`).
    AddDisposable(bool),
    /// [exc cap] -> []: records a throw completion (wrapping an earlier one in a SuppressedError).
    DisposeSetError,
    /// [cap] -> []: disposes every resource synchronously, then throws the
    /// recorded error if there is one.
    DisposeAll,
    /// [cap] -> [v more]: runs disposal until something must be awaited
    /// (`more` true, `v` the value to await) or all is done (`more` false).
    DisposeStep,
    /// [cap] -> []: throws the recorded error if there is one.
    DisposeFinish,
    ThrowError { kind: u8, msg: u32 },

    // Iteration.
    /// [obj -> rec]
    GetIter,
    GetAsyncIter,
    /// [rec -> rec v], or jump with [rec] when done.
    IterNext(u32),
    /// [rec -> rec v] (undefined once exhausted).
    IterValue,
    /// [rec -> rec array]
    IterRest,
    /// [rec ->]
    IterClose,
    /// [rec -> rec promise]
    AsyncIterNext,
    /// [rec result -> rec v], or jump with [rec] when done.
    AsyncIterValue(u32),
    /// [rec -> v] result of calling return(), to be awaited.
    AsyncIterClose,
    /// [obj -> it]
    ForInStart,
    /// [it -> it key], or jump with [it].
    ForInNext(u32),

    // Generators and async functions.
    GenStart,
    /// [v -> resumed]; the operand is where a `return()` resumption continues.
    Yield(u32),
    /// [rec received -> v]
    YieldStar(u32),
    Await,
    /// Async `yield*`: [rec v -> rec result]. mode 0 calls next(v); mode 1
    /// calls throw(v), or pops v and jumps if the iterator has no `throw`;
    /// mode 2 calls return(v), or jumps (stack unchanged) if there is no `return`.
    AsyncDelegateCall { mode: u8, target: u32 },
    /// [rec result -> rec value], or [value] and jump when the result is done.
    DelegateResult(u32),
}

impl Op {
    /// Rewrites the jump target of a jump-like instruction.
    pub fn set_target(&mut self, t: u32) {
        match self {
            Op::Jump(x)
            | Op::Loop(x)
            | Op::JumpIfFalse(x)
            | Op::JumpIfTrue(x)
            | Op::JumpIfFalseKeep(x)
            | Op::JumpIfTrueKeep(x)
            | Op::JumpIfNotNullishKeep(x)
            | Op::JumpIfNullish(x)
            | Op::JumpIfNullish2(x)
            | Op::JumpIfNotUndef(x)
            | Op::Case(x)
            | Op::PushCatch(x)
            | Op::PushFinally(x)
            | Op::IterNext(x)
            | Op::AsyncIterValue(x)
            | Op::ForInNext(x)
            | Op::Yield(x)
            | Op::DelegateResult(x)
            | Op::YieldStar(x) => *x = t,
            Op::AsyncDelegateCall { target, .. } | Op::JumpIfNotCmp { target, .. } => *target = t,
            Op::WithGet { target, .. }
            | Op::WithGetCall { target, .. }
            | Op::WithSet { target, .. }
            | Op::WithResolve { target, .. }
            | Op::WithGetRef { target, .. }
            | Op::WithPutRef { target, .. }
            | Op::WithDelete { target, .. }
            | Op::IfKind { target, .. } => *target = t,
            _ => {}
        }
    }
    /// Returns the jump target of a jump-like instruction, if any.
    pub fn target(&self) -> Option<u32> {
        match *self {
            Op::Jump(x)
            | Op::Loop(x)
            | Op::JumpIfFalse(x)
            | Op::JumpIfTrue(x)
            | Op::JumpIfFalseKeep(x)
            | Op::JumpIfTrueKeep(x)
            | Op::JumpIfNotNullishKeep(x)
            | Op::JumpIfNullish(x)
            | Op::JumpIfNullish2(x)
            | Op::JumpIfNotUndef(x)
            | Op::Case(x)
            | Op::PushCatch(x)
            | Op::PushFinally(x)
            | Op::IterNext(x)
            | Op::AsyncIterValue(x)
            | Op::ForInNext(x)
            | Op::Yield(x)
            | Op::DelegateResult(x)
            | Op::YieldStar(x) => Some(x),
            Op::AsyncDelegateCall { target, .. }
            | Op::JumpIfNotCmp { target, .. }
            | Op::WithGet { target, .. }
            | Op::WithGetCall { target, .. }
            | Op::WithSet { target, .. }
            | Op::WithResolve { target, .. }
            | Op::WithGetRef { target, .. }
            | Op::WithPutRef { target, .. }
            | Op::WithDelete { target, .. }
            | Op::IfKind { target, .. } => Some(target),
            _ => None,
        }
    }
}

pub struct Source {
    pub name: String,
    pub text: Vec<u16>,
    pub line_starts: Vec<u32>,
    /// Code made by `eval` or `Function`: where that was called, as V8
    /// writes it after "eval at " in a stack frame ("f (file:1:2)").
    pub eval_origin: Option<String>,
}

impl Source {
    pub fn new(name: &str, text: Vec<u16>) -> Source {
        let mut line_starts = vec![0];
        let mut i = 0;
        while i < text.len() {
            let u = text[i];
            if u == 13 && text.get(i + 1) == Some(&10) {
                i += 1;
            }
            if matches!(u, 10 | 13 | 0x2028 | 0x2029) {
                line_starts.push(i as u32 + 1);
            }
            i += 1;
        }
        Source { name: name.to_string(), text, line_starts, eval_origin: None }
    }
    /// 1-based (line, column) of an offset.
    pub fn line_col(&self, pos: u32) -> (u32, u32) {
        let i = match self.line_starts.binary_search(&pos) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        (i as u32 + 1, pos - self.line_starts[i] + 1)
    }
}

#[derive(Clone)]
pub struct TemplateSite {
    pub cooked: Vec<Option<JsStr>>,
    pub raw: Vec<JsStr>,
}

/// A compiled function (or script).
/// An `arg_map` entry for a parameter that is not mapped (a duplicate name).
pub const UNMAPPED: u16 = u16::MAX;
/// Sentinel `arg_map = [UNMAPPED_ARGS]` for a sloppy function with a non-simple
/// parameter list: it receives an unmapped `arguments` object (§10.2.11).
pub const UNMAPPED_ARGS: u16 = u16::MAX - 1;

/// One more layout an inline cache remembers: the fields of the same names
/// in [`PropIc`], for an own property (`holder` is u32::MAX) or one of the
/// receiver's prototype.
pub struct PolyEntry {
    pub shape: usize,
    pub holder: u32,
    pub holder_shape: usize,
    pub slot: u32,
    pub keep: (Option<Rc<Shape>>, Option<Rc<Shape>>),
}

/// How many layouts an inline cache remembers besides the current one.
pub const IC_POLY_MAX: usize = 3;
/// `PropIc::poly_len` value indicating the site went megamorphic and uses `Heap::mega_ic`.
pub const IC_MEGA: u8 = u8::MAX;

/// Cold side-table allocated lazily on first inline-cache fill so unexecuted
/// property sites (the vast majority in large bundles) stay compact (48 B vs 136 B).
#[derive(Default)]
pub struct PropIcExtra {
    /// Keeps the cached shapes alive so that their addresses are not reused.
    pub keep: (Option<Rc<Shape>>, Option<Rc<Shape>>),
    /// For [`IC_DEEP`] / [`IC_ADD`] entries: each prototype from the receiver's
    /// up to the holder, with the layout token it had (and its shape, kept alive).
    pub chain: Vec<(u32, usize, Option<Rc<Shape>>)>,
    /// Other receiver layouts this site has seen (a few at most).
    pub poly: Vec<PolyEntry>,
}

/// Inline cache of one property access site. It remembers where the
/// property was found for the last receiver layout (see [`crate::heap::Shape`]).
pub struct PropIc {
    pub name: Atom,
    /// `PropMap::token` of the receiver; 0 = empty cache.
    pub shape: Cell<usize>,
    /// u32::MAX: own property of the receiver; [`IC_DEEP`]: found further up
    /// the prototype chain, along `chain`; else the `ObjId` of the receiver's
    /// prototype, which holds the property.
    pub holder: Cell<u32>,
    pub holder_shape: Cell<usize>,
    pub slot: Cell<u32>,
    /// How often a deep entry was (re)filled; a polymorphic site stops
    /// refilling after a few, as walking the chain each miss costs more
    /// than the lookups it saves.
    pub deep_fills: Cell<u8>,
    /// Number of entries in `extra.poly`, to skip borrowing `extra` when none.
    pub poly_len: Cell<u8>,
    /// Lazily allocated shape-retention / chain / polymorphic storage.
    pub extra: RefCell<Option<Box<PropIcExtra>>>,
}

/// `PropIc::holder` of a property found two or more prototypes up.
pub const IC_DEEP: u32 = u32::MAX - 1;
/// `holder` of a store cache that remembers an added property: a receiver
/// with layout `shape` (and the prototype chain in `chain`, unchanged) gets
/// the property appended, which gives it the layout in `keep.1`.
pub const IC_ADD: u32 = u32::MAX - 2;
/// `PropIc::shape` of an entry for string primitive receivers (the holder is
/// `String.prototype`). Even and below any address, so never a real token.
pub const IC_STRING: usize = 2;
/// How many prototypes up an inline cache follows.
pub const IC_MAX_DEPTH: usize = 8;

impl PropIc {
    pub fn new(name: Atom) -> PropIc {
        PropIc {
            name,
            shape: Cell::new(0),
            holder: Cell::new(u32::MAX),
            holder_shape: Cell::new(0),
            slot: Cell::new(0),
            deep_fills: Cell::new(0),
            poly_len: Cell::new(0),
            extra: RefCell::new(None),
        }
    }

    #[inline]
    pub fn with_extra_mut<R>(&self, f: impl FnOnce(&mut PropIcExtra) -> R) -> R {
        let mut slot = self.extra.borrow_mut();
        let ex = slot.get_or_insert_with(|| Box::new(PropIcExtra::default()));
        f(ex)
    }
}

/// Rewrites property instructions to refer to inline caches (see `Op::GetProp`).
pub fn attach_ics(ops: &mut [Op], aux: &mut [u32]) -> Vec<PropIc> {
    let mut ics = Vec::new();
    let mut new_ic = |name: u32| {
        ics.push(PropIc::new(Atom(name)));
        ics.len() as u32 - 1
    };
    for op in ops.iter_mut() {
        match op {
            Op::GetProp(x) | Op::SetProp(x) | Op::SetPropPop(x) | Op::GetMethod(x) | Op::GetLocalProp { name: x, .. } | Op::GetGlobal(x) | Op::GetGlobalOpt(x) | Op::DefFieldKey(x) => {
                *x = new_ic(*x)
            }
            Op::GetLocalCheckedProp { aux: a, .. } => {
                let i = *a as usize + 1;
                aux[i] = new_ic(aux[i]);
            }
            _ => {}
        }
    }
    ics
}

/// `x <op> y` for numbers, for the operations the register fast paths
/// (`Op::ArithRR` and the rest) take on: `None` for any other instruction.
#[inline(always)]
pub fn fast_arith(op: &Op, x: f64, y: f64) -> Option<f64> {
    use crate::numconv::{to_int32, to_uint32};
    Some(match op {
        Op::Add => x + y,
        Op::Sub => x - y,
        Op::Mul => x * y,
        Op::Div => x / y,
        Op::BitAnd => (to_int32(x) & to_uint32(y) as i32) as f64,
        Op::BitOr => (to_int32(x) | to_uint32(y) as i32) as f64,
        Op::BitXor => (to_int32(x) ^ to_uint32(y) as i32) as f64,
        Op::Shl => to_int32(x).wrapping_shl(to_uint32(y) & 31) as f64,
        Op::Shr => (to_int32(x) >> (to_uint32(y) & 31)) as f64,
        Op::UShr => ((to_int32(x) as u32) >> (to_uint32(y) & 31)) as f64,
        _ => return None,
    })
}

/// Set in the slot of a `…Local` instruction while compiling: the variable
/// is register `slot & !REG_FLAG` of the frame, and `hops` means nothing.
pub const REG_FLAG: u16 = 0x8000;

/// Replaces the `…Local` instructions whose slot has [`REG_FLAG`] by their
/// register forms. Run it after [`attach_ics`] and [`param_prologue`], which
/// look at the `…Local` forms.
pub fn to_registers(ops: &mut [Op]) {
    for op in ops {
        *op = match *op {
            Op::GetLocal { slot, .. } if slot & REG_FLAG != 0 => Op::GetReg(slot & !REG_FLAG),
            Op::GetLocalChecked { slot, name, .. } if slot & REG_FLAG != 0 => Op::GetRegChecked { slot: slot & !REG_FLAG, name },
            Op::SetLocal { slot, .. } if slot & REG_FLAG != 0 => Op::SetReg(slot & !REG_FLAG),
            Op::SetLocalChecked { slot, name, .. } if slot & REG_FLAG != 0 => Op::SetRegChecked { slot: slot & !REG_FLAG, name },
            Op::GetLocalProp { slot, name, .. } if slot & REG_FLAG != 0 => Op::GetRegProp { slot: slot & !REG_FLAG, name },
            Op::GetLocalCheckedProp { slot, aux, .. } if slot & REG_FLAG != 0 => Op::GetRegCheckedProp { slot: slot & !REG_FLAG, aux },
            Op::IncLocal { slot, name, .. } if slot & REG_FLAG != 0 => Op::IncReg { slot: slot & !REG_FLAG, name },
            Op::DecLocal { slot, name, .. } if slot & REG_FLAG != 0 => Op::DecReg { slot: slot & !REG_FLAG, name },
            other => other,
        };
    }
}

/// Fast parameter binding: a function whose code starts with
/// `LoadArg(0); SetLocal{0, s0}; LoadArg(1); SetLocal{0, s1}; ...` gets its
/// arguments stored straight into those slots by the call and starts after
/// that prefix. Returns (slots, entry pc, whether the frame still needs its
/// argument list afterwards).
pub fn param_prologue(ops: &[Op]) -> (Vec<u16>, usize, bool) {
    let mut slots = Vec::new();
    let mut pc = 0;
    while let (Some(Op::LoadArg(i)), Some(Op::SetLocal { hops: 0, slot })) = (ops.get(pc), ops.get(pc + 1)) {
        if *i as usize != slots.len() {
            break;
        }
        slots.push(*slot);
        pc += 2;
    }
    let needs_args = ops[pc..].iter().any(|op| matches!(op, Op::LoadArg(_) | Op::RestArgs(_) | Op::CreateArguments | Op::SuperCallForward));
    (slots, pc, needs_args)
}

/// Fast zero-frame leaf closure descriptor (see [`detect_upval_fast`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UpvalFast {
    Env { hops: u16, slot: u16, tdz_name: u32 },
    Captured { tdz_name: u32 },
    /// `function() { return this.prop; }` / `get() { return this.a; }`.
    ThisProp { ic: u32 },
    /// `function() { c++; return c; }` / `function() { c--; return c; }`.
    IncReturn { hops: u16, slot: u16, inc: bool },
}

/// Detects a trivial zero-frame leaf closure (`() => x`, `get() { return this.a; }`,
/// `function() { c++; return c; }`): starts at pc 0 with no own environment,
/// registers, parameters, or special semantics.
pub fn detect_upval_fast(
    ops: &[Op],
    no_env: bool,
    nregs: u32,
    param_slots: &[u16],
    needs_args: bool,
    entry_pc: usize,
    kind: FuncKind,
    is_async: bool,
    is_generator: bool,
) -> Option<UpvalFast> {
    if !no_env || nregs != 0 || !param_slots.is_empty() || needs_args || entry_pc != 0 || is_async || is_generator {
        return None;
    }
    if matches!(kind, FuncKind::ClassCtor | FuncKind::DerivedCtor) {
        return None;
    }
    match ops {
        [Op::GetLocal { hops, slot }, Op::Return, ..] => {
            Some(UpvalFast::Env { hops: *hops, slot: *slot, tdz_name: u32::MAX })
        }
        [Op::GetLocalChecked { hops, slot, name }, Op::Return, ..] => {
            Some(UpvalFast::Env { hops: *hops, slot: *slot, tdz_name: *name })
        }
        [Op::GetCaptured(name), Op::Return, ..] => Some(UpvalFast::Captured { tdz_name: *name }),
        [Op::LoadThis, Op::GetProp(ic), Op::Return, ..] if kind != FuncKind::Arrow => {
            Some(UpvalFast::ThisProp { ic: *ic })
        }
        [Op::IncLocal { hops, slot, .. }, Op::GetLocal { hops: h2, slot: s2 } | Op::GetLocalChecked { hops: h2, slot: s2, .. }, Op::Return, ..]
            if hops == h2 && slot == s2 =>
        {
            Some(UpvalFast::IncReturn { hops: *hops, slot: *slot, inc: true })
        }
        [Op::DecLocal { hops, slot, .. }, Op::GetLocal { hops: h2, slot: s2 } | Op::GetLocalChecked { hops: h2, slot: s2, .. }, Op::Return, ..]
            if hops == h2 && slot == s2 =>
        {
            Some(UpvalFast::IncReturn { hops: *hops, slot: *slot, inc: false })
        }
        _ => None,
    }
}

/// Detects a fast same-realm register-only call target (zero env alloc, sequential param regs `0..k`,
/// no `arguments`/rest, no generator/async, not a class ctor, and not handled by `upval_fast`).
pub fn detect_fast_reg_call(
    no_env: bool,
    nregs: u32,
    param_slots: &[u16],
    needs_args: bool,
    kind: FuncKind,
    is_async: bool,
    is_generator: bool,
    upval_fast: Option<UpvalFast>,
) -> bool {
    no_env
        && !needs_args
        && !is_async
        && !is_generator
        && upval_fast.is_none()
        && !matches!(kind, FuncKind::ClassCtor | FuncKind::DerivedCtor)
        && param_slots.len() <= nregs as usize
        && param_slots.iter().enumerate().all(|(i, &s)| s == (REG_FLAG | i as u16))
}

pub struct FuncProto {
    pub ops: Vec<Op>,
    /// See [`param_prologue`].
    pub param_slots: Vec<u16>,
    pub entry_pc: usize,
    pub needs_args: bool,
    /// No closure, class, generator object or arguments object can capture
    /// this code's environments, so they die when it returns or leaves a
    /// block and are freed then instead of waiting for a collection.
    pub env_local: bool,
    /// Inline caches of the property instructions.
    pub ics: Vec<PropIc>,
    /// Extra operands of fused instructions.
    pub aux: Vec<u32>,
    pub consts: Vec<Value>,
    pub funcs: Vec<Rc<FuncProto>>,
    pub obj_shapes: Vec<Rc<Shape>>,
    pub templates: Vec<TemplateSite>,
    pub regexes: Vec<(JsStr, JsStr)>,
    pub name: Atom,
    /// Slots of the function-level environment.
    pub nslots: u32,
    /// Registers of a frame running this code.
    pub nregs: u32,
    /// The function-level scope has no environment of its own (every
    /// variable in it is a register): a frame runs in the closure's.
    pub no_env: bool,
    pub length: u32,
    pub kind: FuncKind,
    pub strict: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub source: Rc<Source>,
    pub src_start: u32,
    pub src_end: u32,
    /// (first pc, source offset), ascending by pc.
    pub lines: Vec<(u32, u32)>,
    /// Function-level local variable names and their slot/register index (with `REG_FLAG` if register), for debugger inspection.
    pub local_names: Vec<(Atom, u16)>,
    /// Script-level declarations (DeclGlobals).
    pub global_vars: Vec<Atom>,
    pub global_lex: Vec<(Atom, bool)>,
    /// For a sloppy function with simple parameters that uses `arguments`:
    /// the environment slot of each formal parameter, which the mapped
    /// arguments object aliases. Empty otherwise.
    pub arg_map: Vec<u16>,
    /// Script/eval top-level function names (checked by DeclGlobals before any binding is made).
    pub global_fns: Vec<Atom>,
    /// Block-level functions that get a global var binding if it can be made (Annex B.3.3.2).
    pub global_annex_b: Vec<Atom>,
    /// Eval code: the global bindings it makes are deletable.
    pub eval_code: bool,
    /// The scopes visible at each direct `eval(...)` call (`Op::CallEval`).
    pub eval_scopes: Vec<Rc<EvalScope>>,
    /// (index of a call instruction, its callee as V8 prints it in "x.y is
    /// not a function"), ascending.
    pub call_names: Vec<(u32, Rc<str>)>,
    /// The name V8 infers for an anonymous function from where it is
    /// assigned (`a.b.f = function(){}` is "a.b.f"), shown in stack traces.
    pub inferred_name: Option<Rc<str>>,
    /// Execution/loop back-edge counter used to trigger JIT compilation.
    pub hotness: Cell<u32>,
    /// Fast zero-frame upvalue-getter descriptor (see [`detect_upval_fast`]).
    pub upval_fast: Option<UpvalFast>,
    /// True when the function can use the direct sequential-register call path.
    pub fast_reg_call: bool,
    /// Cached JIT-compiled native code for this function (x86-64 only).
    #[cfg(target_arch = "x86_64")]
    pub jit: RefCell<crate::jit::JitState>,
}

/// What code run by a direct `eval` can see: the caller's environments from
/// the innermost out (each with its named slots, or a `with` object), as the
/// compiler resolved names at the call.
pub struct EvalScope {
    pub levels: Vec<EvalLevel>,
    /// The caller is strict code (so is the eval code then).
    pub strict: bool,
    /// The nearest non-arrow function is one (`new.target` is allowed).
    pub in_function: bool,
    /// The nearest non-arrow function has a `[[HomeObject]]` (`super.x` is allowed).
    pub allow_super_prop: bool,
    /// The nearest non-arrow function is a derived class constructor (`super()` is allowed).
    pub allow_super_call: bool,
    /// The nearest non-arrow function is a class field initializer / static block (`arguments` is forbidden).
    pub in_field_init: bool,
    /// Direct eval is inside a parameter expression (separate parameter environment).
    pub in_param_expr: bool,
    /// Index in `levels` of the caller function's variable environment, or `None` at script top level.
    pub var_env_level: Option<u16>,
}

pub enum EvalLevel {
    /// An environment: (bindings: (name, slot, bind_code), has_eval_vars).
    /// bind_code: 0 var, 1 let, 2 const, 3 function-expression name, 4 simple catch param.
    Env(Vec<(Atom, u16, u8)>, bool),
    With,
}

impl FuncProto {
    pub fn pos_at(&self, pc: usize) -> u32 {
        let pc = pc as u32;
        let i = self.lines.partition_point(|&(p, _)| p <= pc);
        if i == 0 { self.src_start } else { self.lines[i - 1].1 }
    }
    /// The callee text of the call instruction at `pc` (see `call_names`).
    pub fn call_name(&self, pc: usize) -> Option<&str> {
        let pc = pc as u32;
        self.call_names.binary_search_by_key(&pc, |e| e.0).ok().map(|i| &*self.call_names[i].1)
    }
    pub fn is_arrow(&self) -> bool {
        self.kind == FuncKind::Arrow
    }
    pub fn is_class_ctor(&self) -> bool {
        matches!(self.kind, FuncKind::ClassCtor | FuncKind::DerivedCtor)
    }
    /// Clones this `FuncProto` with fresh, empty inline caches, zero hotness,
    /// and uncompiled JIT state so cloned runtimes share no mutable IC/JIT state.
    pub fn clone_fresh(&self) -> Rc<FuncProto> {
        Rc::new(FuncProto {
            ops: self.ops.clone(),
            param_slots: self.param_slots.clone(),
            entry_pc: self.entry_pc,
            needs_args: self.needs_args,
            env_local: self.env_local,
            ics: self.ics.iter().map(|ic| PropIc::new(ic.name)).collect(),
            aux: self.aux.clone(),
            consts: self.consts.clone(),
            funcs: self.funcs.iter().map(|f| f.clone_fresh()).collect(),
            obj_shapes: self.obj_shapes.clone(),
            templates: self.templates.clone(),
            regexes: self.regexes.clone(),
            name: self.name,
            nslots: self.nslots,
            nregs: self.nregs,
            no_env: self.no_env,
            length: self.length,
            kind: self.kind,
            strict: self.strict,
            is_async: self.is_async,
            is_generator: self.is_generator,
            source: self.source.clone(),
            src_start: self.src_start,
            src_end: self.src_end,
            lines: self.lines.clone(),
            local_names: self.local_names.clone(),
            global_vars: self.global_vars.clone(),
            global_lex: self.global_lex.clone(),
            arg_map: self.arg_map.clone(),
            global_fns: self.global_fns.clone(),
            global_annex_b: self.global_annex_b.clone(),
            eval_code: self.eval_code,
            eval_scopes: self.eval_scopes.clone(),
            call_names: self.call_names.clone(),
            inferred_name: self.inferred_name.clone(),
            hotness: Cell::new(0),
            upval_fast: self.upval_fast,
            fast_reg_call: self.fast_reg_call,
            #[cfg(target_arch = "x86_64")]
            jit: RefCell::new(crate::jit::JitState::Uncompiled),
        })
    }
}
